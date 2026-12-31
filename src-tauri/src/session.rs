use crate::acp::{AcpSession, Output};
use crate::agents;
use crate::protocol::{
    require_object, ProcessExit, ProcessLog, SessionEvent, StartSessionOptions, StartSessionResult,
};
use crate::runtime_setup;
use serde_json::Value;
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    future::Future,
    path::PathBuf,
    pin::Pin,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{mpsc, watch, Mutex, RwLock},
    time::{sleep, timeout, Instant},
};

const STOP_GRACE: Duration = Duration::from_secs(5);
/// Agents keep no session files for Studio to wait on, so they get less time to leave.
const AGENT_STOP_GRACE: Duration = Duration::from_secs(2);
const STOP_TASK_GRACE: Duration = Duration::from_secs(8);
const EXIT_POLL: Duration = Duration::from_millis(120);
const SINK_BACKPRESSURE_RETRY: Duration = Duration::from_millis(2);
// Must remain above Studio's maximum WebSocket reconnect backoff plus its full
// open/ready acknowledgement timeout (8 + 15 seconds in src/transport.ts) so
// a slow remote or mobile attachment can still claim an ended runtime.
const EVENT_REATTACH_GRACE_PRODUCTION: Duration = Duration::from_secs(30);
#[cfg(not(test))]
const EVENT_REATTACH_GRACE: Duration = EVENT_REATTACH_GRACE_PRODUCTION;
#[cfg(test)]
const EVENT_REATTACH_GRACE: Duration = Duration::from_millis(200);
pub const DUPLICATE_RESUME_ERROR: &str = "That stored session is already open in Amplifier Studio";
/// Distinct from DUPLICATE_RESUME_ERROR: nothing is attached, rather than something else being
/// attached. The two were conflated, so "already open" was shown when nothing was open at all.
pub const NO_RESUMABLE_RUNTIME_ERROR: &str =
    "No live runtime is attached to that stored session. Resume it to start a new runtime.";

/// Returns `true` when the event was accepted (or no subscriber remains) and
/// `false` when a bounded transport needs the runtime reader to apply
/// backpressure and retry. This keeps a durable history burst larger than the
/// WebSocket queue from silently losing its tail.
pub type EventSink = Arc<
    dyn for<'event> Fn(&'event SessionEvent) -> Pin<Box<dyn Future<Output = bool> + Send + 'event>>
        + Send
        + Sync
        + 'static,
>;
pub type AttachmentId = u64;

#[derive(Debug, Clone)]
pub struct NetworkPrincipal {
    pub id: String,
    pub kind: &'static str,
    pub permissions: &'static str,
}

type AttachedSink = Arc<AttachmentSlot>;

struct AttachmentSlot {
    current: RwLock<Option<(AttachmentId, EventSink)>>,
    detached_reconnect_deadline: Mutex<Option<Instant>>,
    changes: watch::Sender<u64>,
    released: AtomicBool,
}

fn attached_sink(initial: Option<(AttachmentId, EventSink)>) -> AttachedSink {
    let (changes, _) = watch::channel(0);
    Arc::new(AttachmentSlot {
        current: RwLock::new(initial),
        detached_reconnect_deadline: Mutex::new(None),
        changes,
        released: AtomicBool::new(false),
    })
}

#[derive(Clone)]
struct SessionHandle {
    child: Arc<Mutex<Child>>,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    sink: AttachedSink,
    resume_identity: Option<(String, String)>,
    detached_owner: bool,
    /// Present when the process is an external agent rather than the Amplifier runtime.
    agent: Option<Arc<AgentLink>>,
}

/// The live connection to an external agent. Its stdin belongs to a writer task, so translating a
/// message never waits on the agent and message order always matches translation order.
struct AgentLink {
    name: &'static str,
    session: Mutex<AcpSession>,
    writer: std::sync::Mutex<Option<mpsc::UnboundedSender<Value>>>,
    failure: std::sync::Mutex<Option<String>>,
    stopping: AtomicBool,
    /// The agent leads a process group with this id, which its own children share.
    pid: Option<u32>,
}

impl AgentLink {
    fn new(
        name: &'static str,
        session: AcpSession,
        stdin: ChildStdin,
        pid: Option<u32>,
    ) -> Arc<Self> {
        let (writer, mut messages) = mpsc::unbounded_channel::<Value>();
        tokio::spawn(async move {
            let mut stdin = stdin;
            // Closing the channel drops stdin, which is how an agent is told to exit.
            while let Some(message) = messages.recv().await {
                let mut line = message.to_string().into_bytes();
                line.push(b'\n');
                if stdin.write_all(&line).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
        });
        Arc::new(Self {
            name,
            session: Mutex::new(session),
            writer: std::sync::Mutex::new(Some(writer)),
            failure: std::sync::Mutex::new(None),
            stopping: AtomicBool::new(false),
            pid,
        })
    }

    /// End the agent and everything it started. Several agents are launchers that run the real
    /// work in a child process, which would otherwise keep going after Stop.
    async fn end_processes(&self) {
        let Some(pid) = self.pid else { return };
        #[cfg(unix)]
        if let Ok(group) = libc::pid_t::try_from(pid) {
            // SAFETY: killpg takes no pointers. The group was created for this agent at spawn.
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
        #[cfg(windows)]
        {
            let _ = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
    }

    fn write(&self, messages: Vec<Value>) -> bool {
        let writer = self
            .writer
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match writer.as_ref() {
            Some(writer) => messages
                .into_iter()
                .all(|message| writer.send(message).is_ok()),
            None => false,
        }
    }

    fn close(&self) {
        self.writer
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
    }

    /// Translate under the lock and publish before releasing it, so records reach the UI in the
    /// order they were produced even when the user and the agent act at once.
    async fn exchange(
        &self,
        sink: &EventSink,
        gui_id: &str,
        translate: impl FnOnce(&mut AcpSession) -> Output,
    ) -> Result<(), String> {
        let mut session = self.session.lock().await;
        let output = translate(&mut session);
        let delivered = self.write(output.writes);
        for record in output.records {
            deliver_value(sink, gui_id, "record", record).await;
        }
        if let Some(failure) = output.failure {
            *self
                .failure
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(failure);
            self.close();
        }
        if delivered {
            Ok(())
        } else {
            Err(format!("{} is no longer running", self.name))
        }
    }

    async fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let messages = self.session.lock().await.shutdown();
        self.write(messages);
        self.close();
    }

    fn exit(&self, code: Option<i32>) -> ProcessExit {
        let failure = self
            .failure
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if self.stopping.load(Ordering::SeqCst) {
            return ProcessExit {
                code: Some(0),
                message: "Session closed cleanly".to_owned(),
            };
        }
        if let Some(message) = failure {
            // The agent exits cleanly once Studio closes its input, but the session still failed.
            return ProcessExit {
                code: Some(1),
                message,
            };
        }
        ProcessExit {
            code,
            message: match code {
                Some(0) => format!("{} closed the session", self.name),
                Some(code) => format!("{} stopped unexpectedly (code {code})", self.name),
                None => format!("{} stopped unexpectedly", self.name),
            },
        }
    }
}

#[derive(Clone)]
pub struct SessionManager {
    sessions: Arc<Mutex<HashMap<String, SessionHandle>>>,
    accepting: Arc<AtomicBool>,
    next_attachment: Arc<AtomicU64>,
}

impl Default for SessionManager {
    fn default() -> Self {
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            accepting: Arc::new(AtomicBool::new(true)),
            next_attachment: Arc::new(AtomicU64::new(1)),
        }
    }
}

impl SessionManager {
    pub async fn start(
        &self,
        options: StartSessionOptions,
        sink: EventSink,
    ) -> Result<StartSessionResult, String> {
        self.start_attached(options, sink)
            .await
            .map(|(result, _)| result)
    }

    /// Start a runtime and return the attachment lease for its initial event
    /// subscriber. Native Tauri callers use [`start`]; the reconnectable web
    /// bridge keeps this id so a stale socket cannot detach a newer subscriber.
    pub async fn start_attached(
        &self,
        options: StartSessionOptions,
        sink: EventSink,
    ) -> Result<(StartSessionResult, AttachmentId), String> {
        self.start_attached_as(options, sink, None).await
    }

    /// Start a runtime for an authenticated network peer. The host adapter
    /// authenticates transport; amplifier-runtime's StaticPolicy remains the
    /// authority for read/write/control and lease semantics.
    pub async fn start_network_attached(
        &self,
        options: StartSessionOptions,
        sink: EventSink,
        principal: NetworkPrincipal,
    ) -> Result<(StartSessionResult, AttachmentId), String> {
        self.start_attached_as(options, sink, Some(principal)).await
    }

    async fn start_attached_as(
        &self,
        options: StartSessionOptions,
        sink: EventSink,
        network_principal: Option<NetworkPrincipal>,
    ) -> Result<(StartSessionResult, AttachmentId), String> {
        if !self.accepting.load(Ordering::SeqCst) {
            return Err(
                "Amplifier Studio is shutting down and cannot start another runtime".to_owned(),
            );
        }
        let options = options.trimmed();
        validate_gui_id(&options.gui_id)?;
        if options.project_dir.is_empty() {
            return Err("Choose a project directory before starting a session".to_owned());
        }
        if options.model.is_some() != options.provider.is_some() {
            return Err("Model and provider overrides must be supplied together".to_owned());
        }
        reject_known_incompatible_tool_route(
            options.provider.as_deref(),
            options.model.as_deref(),
        )?;
        let agent = match options.agent.as_deref() {
            None => None,
            Some(id) => {
                // An external agent follows its own permission rules. The runtime policy that
                // protects a shared computer cannot constrain it, so it stays with whoever is
                // sitting at this one.
                if network_principal.is_some() {
                    return Err(
                        "External agents run only in Studio on this computer, not over a connection."
                            .to_owned(),
                    );
                }
                if options.resume_id.is_some() {
                    return Err("Studio cannot reopen an external agent's session yet".to_owned());
                }
                if options.bundle.is_some() || options.model.is_some() || options.mode.is_some() {
                    return Err(
                        "Bundles, modes and model overrides apply only to Amplifier sessions"
                            .to_owned(),
                    );
                }
                Some(agents::command(id).await?)
            }
        };

        let project_dir = canonical_project_dir(&options.project_dir)?;
        let project_dir_string = project_dir.to_string_lossy().into_owned();

        {
            let sessions = self.sessions.lock().await;
            if sessions.contains_key(&options.gui_id) {
                return Err(format!("session '{}' already exists", options.gui_id));
            }
            if let Some(resume_id) = options.resume_id.as_deref() {
                let duplicate = sessions.values().any(|handle| {
                    handle
                        .resume_identity
                        .as_ref()
                        .is_some_and(|(project, session)| {
                            project == &project_dir_string && session == resume_id
                        })
                });
                if duplicate {
                    return Err(DUPLICATE_RESUME_ERROR.to_owned());
                }
            }
        }

        let detached_owner = network_principal.is_some();
        let program = agent
            .as_ref()
            .map_or_else(runtime_setup::binary_or_command, |agent| {
                agent.program.clone()
            });
        let mut command = Command::new(&program);
        if let Some(agent) = &agent {
            command.args(agent.args()).env("PATH", &agent.path);
            command.envs(agent.env.iter().map(|(name, value)| (name, value)));
            // Set when Studio itself was started by Claude Code, which refuses to nest.
            command.env_remove("CLAUDECODE");
            #[cfg(unix)]
            command.process_group(0);
        } else {
            configure_runtime(&mut command, &program, &options, network_principal);
        }
        command
            .current_dir(&project_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(!detached_owner);
        let durable_stderr = if detached_owner {
            let path = detached_runtime_log_path(&options.gui_id)?;
            // Runtime stderr carries prompts, paths and occasionally provider errors that echo
            // request context, so it is owner-only. It was previously created at the process
            // umask (0644) under a 0755 directory.
            let mut options_builder = OpenOptions::new();
            options_builder.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options_builder.mode(0o600);
            }
            let file = options_builder.open(&path).map_err(|error| {
                format!(
                    "Could not open durable runtime log {}: {error}",
                    path.display()
                )
            })?;
            command.stderr(Stdio::from(file));
            Some(path)
        } else {
            command.stderr(Stdio::piped());
            None
        };

        let mut child = command.spawn().map_err(|error| {
            match &agent {
                Some(agent) => format!("Could not start {}: {error}", agent.spec.name),
                None => format!(
                    "Could not start {}: {error}. Install the Amplifier runtime at ~/.local/bin or on PATH.",
                    program.display()
                ),
            }
        })?;
        // Serialize the post-spawn gate and insertion with stop_all's map
        // snapshot. If shutdown won the race, this child never becomes owned
        // state; if insertion won, stop_all necessarily sees it.
        let mut sessions = self.sessions.lock().await;
        if !self.accepting.load(Ordering::SeqCst) {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err("Amplifier Studio is shutting down and stopped the new runtime".to_owned());
        }
        if sessions.contains_key(&options.gui_id) {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(format!("session '{}' already exists", options.gui_id));
        }
        if let Some(resume_id) = options.resume_id.as_deref() {
            let duplicate = sessions.values().any(|handle| {
                handle
                    .resume_identity
                    .as_ref()
                    .is_some_and(|(project, session)| {
                        project == &project_dir_string && session == resume_id
                    })
            });
            if duplicate {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(DUPLICATE_RESUME_ERROR.to_owned());
            }
        }
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "The Amplifier runtime did not expose stdin".to_owned())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "The Amplifier runtime did not expose stdout".to_owned())?;
        let stderr = child.stderr.take();
        let attachment_id = self.next_attachment.fetch_add(1, Ordering::Relaxed);
        let attached_sink = attached_sink(Some((attachment_id, sink)));
        let (stdin, agent) = match agent {
            None => (Some(stdin), None),
            Some(agent) => {
                let session =
                    AcpSession::new(agent.spec.name, agent.spec.sign_in, project_dir.clone());
                let link = AgentLink::new(agent.spec.name, session, stdin, child.id());
                (None, Some(link))
            }
        };
        let handle = SessionHandle {
            child: Arc::new(Mutex::new(child)),
            stdin: Arc::new(Mutex::new(stdin)),
            sink: attached_sink.clone(),
            resume_identity: options
                .resume_id
                .clone()
                .map(|resume_id| (project_dir_string.clone(), resume_id)),
            detached_owner,
            agent,
        };
        tracing::info!(
            gui_id = %options.gui_id,
            project_dir = %project_dir_string,
            resume_id = ?options.resume_id,
            agent = ?options.agent,
            detached_owner,
            "runtime session started",
        );
        sessions.insert(options.gui_id.clone(), handle.clone());
        drop(sessions);

        let routed_sink = routed_sink(attached_sink.clone());
        if let Some(agent) = &handle.agent {
            // A failed first write means the process already ended, which the exit reports.
            let _ = agent
                .exchange(&routed_sink, &options.gui_id, AcpSession::start)
                .await;
        }
        let mut readers = vec![spawn_stdout_reader(
            routed_sink.clone(),
            options.gui_id.clone(),
            stdout,
            handle.agent.clone(),
        )];
        if let Some(stderr) = stderr {
            readers.push(spawn_stderr_reader(
                routed_sink.clone(),
                options.gui_id.clone(),
                stderr,
            ));
        } else if let Some(path) = durable_stderr {
            let log_sink = routed_sink.clone();
            let log_gui_id = options.gui_id.clone();
            readers.push(tokio::spawn(async move {
                deliver_log(
                    &log_sink,
                    &log_gui_id,
                    "host",
                    format!("Detached runtime diagnostics: {}", path.display()),
                )
                .await;
            }));
        }
        self.spawn_exit_monitor(
            routed_sink,
            attached_sink,
            options.gui_id.clone(),
            handle.child.clone(),
            handle.agent.clone(),
            readers,
        );

        Ok((
            StartSessionResult {
                gui_id: options.gui_id,
                project_dir: project_dir_string,
            },
            attachment_id,
        ))
    }

    /// Replace the current event subscriber without changing the runtime.
    pub async fn attach(&self, gui_id: &str, sink: EventSink) -> Result<AttachmentId, String> {
        // Hold the session map lock through sink replacement. Final exit uses
        // the same lock to capture the last subscriber and remove the handle,
        // so attach either wins and receives exit or fails before `ready`.
        let sessions = self.sessions.lock().await;
        let handle = sessions
            .get(gui_id)
            .ok_or_else(|| format!("live session '{gui_id}' was not found"))?;
        let attachment_id = self.next_attachment.fetch_add(1, Ordering::Relaxed);
        replace_sink(&handle.sink, Some((attachment_id, sink))).await?;
        Ok(attachment_id)
    }

    /// Attach a newly opened Studio client to the live runtime that already
    /// owns a durable session. Network runtimes intentionally outlive a phone
    /// WebView, so a fresh app process may only know the durable session id.
    pub async fn attach_resume(
        &self,
        project_dir: &str,
        resume_id: &str,
        sink: EventSink,
    ) -> Result<(String, AttachmentId), String> {
        let canonical_project = canonical_project_dir(project_dir)?
            .to_string_lossy()
            .into_owned();
        let sessions = self.sessions.lock().await;
        let (gui_id, handle) = sessions
            .iter()
            .find(|(_, handle)| {
                handle
                    .resume_identity
                    .as_ref()
                    .is_some_and(|(project, session)| {
                        project == &canonical_project && session == resume_id
                    })
            })
            // A missing handle means nothing is attached to this durable session, which is the
            // opposite of DUPLICATE_RESUME_ERROR ("already open in another tab"). Reporting the
            // duplicate error here sent users hunting for a tab that did not exist.
            .ok_or_else(|| NO_RESUMABLE_RUNTIME_ERROR.to_owned())?;
        let attachment_id = self.next_attachment.fetch_add(1, Ordering::Relaxed);
        replace_sink(&handle.sink, Some((attachment_id, sink))).await?;
        Ok((gui_id.clone(), attachment_id))
    }

    /// Remove a subscriber only if it still owns the current attachment lease.
    /// The child process, stdin, and durable session remain alive.
    pub async fn detach(&self, gui_id: &str, attachment_id: AttachmentId) -> Result<bool, String> {
        tracing::debug!(gui_id, attachment_id, "detach requested");
        let sessions = self.sessions.lock().await;
        let handle = match sessions.get(gui_id) {
            Some(handle) => handle,
            None => return Ok(false),
        };
        let mut slot = handle.sink.current.write().await;
        if slot
            .as_ref()
            .is_some_and(|(current_id, _)| *current_id == attachment_id)
        {
            *handle.sink.detached_reconnect_deadline.lock().await =
                Some(Instant::now() + EVENT_REATTACH_GRACE);
            *slot = None;
            handle
                .sink
                .changes
                .send_modify(|generation| *generation += 1);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Check that a web connection still owns the active subscriber lease.
    /// A reconnect replaces the lease, making operations from a stale socket
    /// harmless instead of creating a second writer.
    pub async fn attachment_is_current(
        &self,
        gui_id: &str,
        attachment_id: AttachmentId,
    ) -> Result<bool, String> {
        let sessions = self.sessions.lock().await;
        let handle = match sessions.get(gui_id) {
            Some(handle) => handle,
            None => return Ok(false),
        };
        let slot = handle.sink.current.read().await;
        Ok(slot
            .as_ref()
            .is_some_and(|(current_id, _)| *current_id == attachment_id))
    }

    pub async fn send(&self, gui_id: &str, op: Value) -> Result<(), String> {
        if !self.accepting.load(Ordering::SeqCst) {
            return Err(
                "Amplifier Studio is shutting down and cannot accept more operations".to_owned(),
            );
        }
        require_object(&op)?;
        let handle = self
            .sessions
            .lock()
            .await
            .get(gui_id)
            .cloned()
            .ok_or_else(|| format!("live session '{gui_id}' was not found"))?;
        if let Some(agent) = &handle.agent {
            let sink = routed_sink(handle.sink.clone());
            return agent
                .exchange(&sink, gui_id, |session| session.on_op(&op))
                .await;
        }
        let mut stdin = handle.stdin.lock().await;
        let stdin = stdin
            .as_mut()
            .ok_or_else(|| "session input is already closed".to_owned())?;
        let mut line = serde_json::to_vec(&op)
            .map_err(|error| format!("Could not serialize protocol operation: {error}"))?;
        line.push(b'\n');
        stdin
            .write_all(&line)
            .await
            .map_err(|error| format!("Could not write to the Amplifier runtime: {error}"))?;
        stdin
            .flush()
            .await
            .map_err(|error| format!("Could not flush Amplifier runtime input: {error}"))
    }

    pub async fn stop(&self, gui_id: &str) -> Result<bool, String> {
        let handle = match self.sessions.lock().await.get(gui_id).cloned() {
            Some(handle) => handle,
            None => return Ok(false),
        };

        if let Some(agent) = &handle.agent {
            agent.stop().await;
        }

        // A network owner deliberately survives EOF, so an explicit stop must
        // send quit. Local desktop owners retain the older interrupt + EOF
        // drain used by app updates and ordinary window shutdown.
        if let Some(mut stdin) = handle.stdin.lock().await.take() {
            let operation = if handle.detached_owner {
                b"{\"op\":\"quit\"}\n".as_slice()
            } else {
                b"{\"op\":\"interrupt\"}\n".as_slice()
            };
            let _ = stdin.write_all(operation).await;
            let _ = stdin.flush().await;
            drop(stdin);
        }

        let grace = if handle.agent.is_some() {
            AGENT_STOP_GRACE
        } else {
            STOP_GRACE
        };
        let deadline = Instant::now() + grace;
        loop {
            let exited = {
                let mut child = handle.child.lock().await;
                child
                    .try_wait()
                    .map_err(|error| format!("Could not inspect the Amplifier runtime: {error}"))?
                    .is_some()
            };
            if exited {
                if let Some(agent) = &handle.agent {
                    agent.end_processes().await;
                }
                return Ok(true);
            }
            if Instant::now() >= deadline {
                break;
            }
            sleep(EXIT_POLL).await;
        }

        if let Some(agent) = &handle.agent {
            agent.end_processes().await;
        }

        let mut child = handle.child.lock().await;
        child
            .kill()
            .await
            .map_err(|error| format!("Could not stop the Amplifier runtime: {error}"))?;
        Ok(true)
    }

    /// Stop every runtime owned by this Studio process.
    ///
    /// Tauri restarts replace the GUI process. If its children are not
    /// explicitly drained first, an attachable Amplifier runtime process
    /// can survive with stdout still pointing at the departed GUI. A later
    /// Studio process then attaches to a live-but-unreadable owner and appears
    /// to accept messages without ever receiving their events.
    pub async fn stop_all(&self) -> Result<(), String> {
        self.accepting.store(false, Ordering::SeqCst);
        let gui_ids = self
            .sessions
            .lock()
            .await
            .keys()
            .cloned()
            .collect::<Vec<_>>();

        let results = futures_util::future::join_all(gui_ids.into_iter().map(|gui_id| {
            let manager = self.clone();
            async move {
                match timeout(STOP_TASK_GRACE, manager.stop(&gui_id)).await {
                    Ok(result) => result.map_err(|error| format!("{gui_id}: {error}")),
                    Err(_) => Err(format!(
                        "{gui_id}: timed out while draining the Amplifier runtime"
                    )),
                }
            }
        }))
        .await;

        let errors = results
            .into_iter()
            .filter_map(Result::err)
            .collect::<Vec<_>>();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "Could not stop every Amplifier runtime: {}",
                errors.join("; ")
            ))
        }
    }

    /// Release every network-owned runtime without stopping it.
    ///
    /// The runtime's detached owner keeps the durable session and attach
    /// socket alive after this host adapter exits. A replacement host does not
    /// yet reconstruct this manager's process handles, so deployments keep the
    /// host stable and use stored resume after a host-process restart.
    pub async fn release_all(&self) -> Result<(), String> {
        self.accepting.store(false, Ordering::SeqCst);
        let handles = {
            let mut sessions = self.sessions.lock().await;
            sessions
                .drain()
                .map(|(_, handle)| handle)
                .collect::<Vec<_>>()
        };
        for handle in handles {
            handle.stdin.lock().await.take();
            release_sink(&handle.sink).await;
        }
        Ok(())
    }

    /// Re-open the manager after an updater failure that happened *after* the
    /// current runtimes were drained.
    ///
    /// Ordinary quit/restart paths never call this: once shutdown begins they
    /// remain closed. The updater is the sole recovery path because a failed
    /// install leaves the current Studio process alive and usable.
    #[cfg(desktop)]
    pub fn resume_after_failed_update(&self) {
        self.accepting.store(true, Ordering::SeqCst);
    }

    fn spawn_exit_monitor(
        &self,
        sink: EventSink,
        attached_sink: AttachedSink,
        gui_id: String,
        child: Arc<Mutex<Child>>,
        agent: Option<Arc<AgentLink>>,
        readers: Vec<tokio::task::JoinHandle<()>>,
    ) {
        let sessions = self.sessions.clone();
        tokio::spawn(async move {
            let status = loop {
                let result = {
                    let mut child = child.lock().await;
                    child.try_wait()
                };
                match result {
                    Ok(Some(status)) => break Some(status),
                    Ok(None) => sleep(EXIT_POLL).await,
                    Err(error) => {
                        deliver_log(
                            &sink,
                            &gui_id,
                            "bridge",
                            format!("process monitor failed: {error}"),
                        )
                        .await;
                        break None;
                    }
                }
            };

            let code = status.as_ref().and_then(std::process::ExitStatus::code);
            let Some(agent) = agent else {
                deliver_exit_and_remove_session(&sessions, &attached_sink, &gui_id, readers, code)
                    .await;
                return;
            };
            // A surviving child would also hold the output open and keep the readers waiting.
            agent.end_processes().await;
            // The agent's last message can explain the exit, so read all of it first.
            for reader in readers {
                let _ = reader.await;
            }
            let exit = agent.exit(code);
            deliver_exit_and_remove_session(&sessions, &attached_sink, &gui_id, Vec::new(), exit)
                .await;
        });
    }
}

async fn deliver_exit_and_remove_session(
    sessions: &Arc<Mutex<HashMap<String, SessionHandle>>>,
    attached_sink: &AttachedSink,
    gui_id: &str,
    readers: Vec<tokio::task::JoinHandle<()>>,
    exit: impl Into<ProcessExit>,
) {
    deliver_exit_and_remove_session_with_grace(
        sessions,
        attached_sink,
        gui_id,
        readers,
        exit,
        EVENT_REATTACH_GRACE,
    )
    .await;
}

async fn deliver_exit_and_remove_session_with_grace(
    sessions: &Arc<Mutex<HashMap<String, SessionHandle>>>,
    attached_sink: &AttachedSink,
    gui_id: &str,
    readers: Vec<tokio::task::JoinHandle<()>>,
    exit: impl Into<ProcessExit>,
    reattach_grace: Duration,
) {
    // Keep the handle and attachment lease available while the final reader
    // tail drains. If the WebSocket is replaced in this interval, routed_sink
    // can move the remaining records to the new subscriber.
    for reader in readers {
        let _ = reader.await;
    }

    let exit: ProcessExit = exit.into();
    let code = exit.code;
    let exit = SessionEvent {
        gui_id: gui_id.to_owned(),
        channel: "exit",
        payload: serde_json::to_value(exit).unwrap_or_else(|error| {
            serde_json::json!({
                "code": code,
                "message": format!("Could not serialize runtime exit: {error}"),
            })
        }),
    };

    let mut changes = attached_sink.changes.subscribe();
    let mut reconnect_deadline: Option<Instant> = None;
    loop {
        // Snapshot the current attachment without holding either lock across
        // a potentially backpressured WebSocket write.
        let candidate = {
            let sessions = sessions.lock().await;
            let Some(handle) = sessions.get(gui_id) else {
                return;
            };
            if !Arc::ptr_eq(&handle.sink, attached_sink) {
                return;
            }
            let candidate = attached_sink.current.read().await.clone();
            candidate
        };

        let Some((attachment_id, sink)) = candidate else {
            // A clean WebSocket detach leaves no failed writer from which to
            // establish a reconnect deadline. Keep the ended handle available
            // for the same bounded grace so Studio's scheduled reattach can
            // still claim the lease and receive the terminal exit.
            let deadline =
                *reconnect_deadline.get_or_insert_with(|| Instant::now() + reattach_grace);
            if timeout(
                deadline.saturating_duration_since(Instant::now()),
                changes.changed(),
            )
            .await
            .is_ok()
            {
                continue;
            }
            // No client remains. Serialize absence with attach: either this
            // removes the ended session first, or a new attachment wins and
            // the loop delivers exit to that exact lease.
            let mut sessions = sessions.lock().await;
            let remove = if let Some(handle) = sessions.get(gui_id) {
                Arc::ptr_eq(&handle.sink, attached_sink)
                    && attached_sink.current.read().await.is_none()
            } else {
                return;
            };
            if remove {
                sessions.remove(gui_id);
                return;
            }
            continue;
        };

        if !sink(&exit).await {
            if attached_sink.released.load(Ordering::SeqCst) {
                return;
            }
            let deadline = Instant::now() + reattach_grace;
            reconnect_deadline = Some(deadline);
            if timeout(
                deadline.saturating_duration_since(Instant::now()),
                changes.changed(),
            )
            .await
            .is_err()
            {
                // No replacement arrived. The runtime has already durably
                // recorded its tail, so release this ended handle rather than
                // spin forever on a dead writer.
                let mut sessions = sessions.lock().await;
                let current_attachment = if let Some(handle) = sessions.get(gui_id) {
                    if !Arc::ptr_eq(&handle.sink, attached_sink) {
                        return;
                    }
                    attached_sink.current.read().await.clone()
                } else {
                    return;
                };
                if current_attachment
                    .as_ref()
                    .map_or(true, |(current_id, _)| *current_id == attachment_id)
                {
                    sessions.remove(gui_id);
                    return;
                }
                // A replacement attachment won while the finalizer waited for
                // the manager lock. Deliver exit to that exact lease before
                // removing the ended session.
                continue;
            }
            continue;
        }

        // Queue acceptance is insufficient: EventSink resolves true only
        // after the WebSocket writer confirms the frame was sent. Remove the
        // session iff the same attachment still owns the lease. If a newer
        // attachment won during delivery, it must receive its own exit before
        // Studio can acknowledge it as terminal.
        let mut sessions = sessions.lock().await;
        let remove = if let Some(handle) = sessions.get(gui_id) {
            Arc::ptr_eq(&handle.sink, attached_sink)
                && attached_sink
                    .current
                    .read()
                    .await
                    .as_ref()
                    .is_some_and(|(current_id, _)| *current_id == attachment_id)
        } else {
            return;
        };
        if remove {
            sessions.remove(gui_id);
            return;
        }
    }
}

#[cfg(test)]
async fn deliver_exit_after_readers(
    sink: &EventSink,
    gui_id: &str,
    readers: Vec<tokio::task::JoinHandle<()>>,
    code: Option<i32>,
) {
    // The process has exited, but BufReader may still hold the final
    // stdout/stderr lines. Wait for both ordered readers to drain before
    // publishing the terminal exit frame; the WebSocket writer closes after
    // exit and must never overtake replay history.
    for reader in readers {
        let _ = reader.await;
    }
    let payload = ProcessExit {
        code,
        message: exit_message(code),
    };
    tracing::info!(gui_id = %gui_id, exit_code = ?code, "runtime session exited");
    deliver_serialized(sink, gui_id, "exit", payload).await;
}

fn detached_runtime_log_path(gui_id: &str) -> Result<PathBuf, String> {
    let root = std::env::var_os("AMPLIFIER_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".amplifier")))
        .unwrap_or_else(|| PathBuf::from(".amplifier"));
    let directory = root.join("host-logs");
    fs::create_dir_all(&directory).map_err(|error| {
        format!(
            "Could not create detached runtime log directory {}: {error}",
            directory.display()
        )
    })?;
    Ok(directory.join(format!("{gui_id}.stderr.log")))
}

fn reject_known_incompatible_tool_route(
    provider: Option<&str>,
    model: Option<&str>,
) -> Result<(), String> {
    let provider = provider.unwrap_or_default().to_ascii_lowercase();
    let model = model.unwrap_or_default().to_ascii_lowercase();
    let direct_experiment = matches!(
        provider.as_str(),
        "runpod-kimi" | "runpod-glm" | "runpod-next"
    );
    let incompatible_model = model.contains("kimi-k3") || model.contains("glm-5.2");
    if direct_experiment || incompatible_model {
        return Err(
            "This RunPod route does not pass Amplifier's exact streaming tool-call contract. Use the checked runpod routing matrix or runpod-qwen instead."
                .to_owned(),
        );
    }
    Ok(())
}

fn routed_sink(slot: AttachedSink) -> EventSink {
    Arc::new(move |event| {
        let slot = slot.clone();
        Box::pin(async move {
            let mut changes = slot.changes.subscribe();
            let mut reconnect_deadline: Option<Instant> = None;
            loop {
                // Snapshot and release the lease before awaiting network I/O;
                // attach must never hold the global manager lock behind a
                // stalled WebSocket. If the attachment changes after a
                // confirmed send, repeat the event for the new lease so the
                // cutover may duplicate one record but can never lose it.
                if slot.released.load(Ordering::SeqCst) {
                    return true;
                }
                // Snapshot the attachment and its clean-detach deadline under
                // the same lock order used by attach/detach. Otherwise attach
                // could install a sink and clear the deadline between these
                // reads, making this event miss the new lease.
                let (candidate, detached_deadline) = {
                    let current = slot.current.read().await;
                    let deadline = if current.is_none() {
                        *slot.detached_reconnect_deadline.lock().await
                    } else {
                        None
                    };
                    (current.clone(), deadline)
                };
                let Some((attachment_id, sink)) = candidate else {
                    let Some(deadline) = reconnect_deadline.or(detached_deadline) else {
                        return true;
                    };
                    reconnect_deadline = Some(deadline);
                    if timeout(
                        deadline.saturating_duration_since(Instant::now()),
                        changes.changed(),
                    )
                    .await
                    .is_err()
                    {
                        let current = slot.current.read().await.clone();
                        if current.is_some() {
                            reconnect_deadline = None;
                            continue;
                        }
                        return true;
                    }
                    continue;
                };
                if !sink(event).await {
                    // This event was selected for a concrete client but the
                    // writer did not flush it. Keep the reader parked across
                    // detach until a replacement arrives; treating an empty
                    // slot as success here would recreate the lost-tail bug.
                    reconnect_deadline = Some(Instant::now() + EVENT_REATTACH_GRACE);
                    let deadline = reconnect_deadline.expect("set above");
                    if timeout(
                        deadline.saturating_duration_since(Instant::now()),
                        changes.changed(),
                    )
                    .await
                    .is_err()
                    {
                        let current = slot.current.read().await.clone();
                        if current
                            .as_ref()
                            .is_some_and(|(current_id, _)| *current_id != attachment_id)
                        {
                            reconnect_deadline = None;
                            continue;
                        }
                        return true;
                    }
                    continue;
                }
                let current = slot.current.read().await.clone();
                match current {
                    Some((current_id, _)) if current_id == attachment_id => return true,
                    Some(_) => {
                        reconnect_deadline = None;
                    }
                    // The exact client accepted the frame before detaching;
                    // no duplicate is required until another lease exists.
                    None => return true,
                }
            }
        })
    })
}

async fn replace_sink(
    slot: &AttachedSink,
    next: Option<(AttachmentId, EventSink)>,
) -> Result<(), String> {
    let mut current = slot.current.write().await;
    *slot.detached_reconnect_deadline.lock().await = if next.is_none() {
        Some(Instant::now() + EVENT_REATTACH_GRACE)
    } else {
        None
    };
    *current = next;
    drop(current);
    slot.changes.send_modify(|generation| *generation += 1);
    Ok(())
}

async fn release_sink(slot: &AttachedSink) {
    slot.released.store(true, Ordering::SeqCst);
    *slot.current.write().await = None;
    slot.changes.send_modify(|generation| *generation += 1);
}

fn spawn_stdout_reader(
    sink: EventSink,
    gui_id: String,
    stdout: tokio::process::ChildStdout,
    agent: Option<Arc<AgentLink>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => match serde_json::from_str::<Value>(&line) {
                    Ok(record) if record.is_object() => match &agent {
                        // A write fails only when the agent is ending, which its exit reports.
                        Some(agent) => {
                            let _ = agent
                                .exchange(&sink, &gui_id, |session| session.on_message(&record))
                                .await;
                        }
                        None => deliver_value(&sink, &gui_id, "record", record).await,
                    },
                    _ => deliver_log(&sink, &gui_id, "stdout", line).await,
                },
                Ok(None) => {
                    tracing::debug!(gui_id = %gui_id, "runtime stdout closed");
                    break;
                }
                Err(error) => {
                    // A read error here ends the reader exactly like EOF, so the session goes
                    // quiet with the runtime still alive. Before this line it did so with no
                    // trace anywhere, which made a wedged session undiagnosable after the fact.
                    tracing::error!(
                        gui_id = %gui_id,
                        %error,
                        "runtime stdout read failed; ending reader with the child still running",
                    );
                    deliver_log(
                        &sink,
                        &gui_id,
                        "bridge",
                        format!("stdout read failed: {error}"),
                    )
                    .await;
                    break;
                }
            }
        }
    })
}

fn spawn_stderr_reader(
    sink: EventSink,
    gui_id: String,
    stderr: tokio::process::ChildStderr,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => deliver_log(&sink, &gui_id, "stderr", line).await,
                Ok(None) => break,
                Err(error) => {
                    deliver_log(
                        &sink,
                        &gui_id,
                        "bridge",
                        format!("stderr read failed: {error}"),
                    )
                    .await;
                    break;
                }
            }
        }
    })
}

async fn deliver_log(sink: &EventSink, gui_id: &str, stream: &'static str, message: String) {
    deliver_serialized(sink, gui_id, "log", ProcessLog { stream, message }).await;
}

async fn deliver_serialized<T: serde::Serialize>(
    sink: &EventSink,
    gui_id: &str,
    channel: &'static str,
    payload: T,
) {
    match serde_json::to_value(payload) {
        Ok(payload) => deliver_value(sink, gui_id, channel, payload).await,
        Err(error) => {
            deliver_value(
                sink,
                gui_id,
                "log",
                serde_json::json!({
                    "stream": "bridge",
                    "message": format!("could not serialize bridge event: {error}"),
                }),
            )
            .await
        }
    }
}

async fn deliver_value(sink: &EventSink, gui_id: &str, channel: &'static str, payload: Value) {
    let event = SessionEvent {
        gui_id: gui_id.to_owned(),
        channel,
        payload,
    };
    while !sink(&event).await {
        sleep(SINK_BACKPRESSURE_RETRY).await;
    }
}

impl From<Option<i32>> for ProcessExit {
    fn from(code: Option<i32>) -> Self {
        Self {
            code,
            message: exit_message(code),
        }
    }
}

fn exit_message(code: Option<i32>) -> String {
    match code {
        Some(0) => "Session closed cleanly".to_owned(),
        Some(2) => "Stored session was not found in this project".to_owned(),
        Some(3) => "Session id matched more than one stored session".to_owned(),
        Some(4) => "Stored session is damaged and cannot be resumed".to_owned(),
        Some(code) => format!("Amplifier runtime exited with code {code}"),
        None => "Amplifier runtime ended without an exit code".to_owned(),
    }
}

fn canonical_project_dir(value: &str) -> Result<PathBuf, String> {
    // Now trims. attach_resume passes a caller-supplied &str straight through, so this path
    // previously rejected a directory that store.rs accepted.
    crate::project_dir::canonical_project_dir(value)
}

fn configure_runtime(
    command: &mut Command,
    program: &std::path::Path,
    options: &StartSessionOptions,
    network_principal: Option<NetworkPrincipal>,
) {
    let detached_owner = network_principal.is_some();
    if let Some(path) = runtime_setup::runtime_path(program) {
        command.env("PATH", path);
    }
    command.arg("serve");
    push_option(command, "--bundle", options.bundle.as_deref());
    push_option(command, "--model", options.model.as_deref());
    push_option(command, "--provider", options.provider.as_deref());
    push_option(command, "--mode", options.mode.as_deref());
    if let Some(resume_id) = options.resume_id.as_deref() {
        // `--attach` first joins a live owner and only falls back to a
        // stored resume. This preserves serve's no-double-writer rule if
        // a terminal process happens to own the selected session.
        command.arg("--attach").arg(resume_id);
    }
    command.arg("--attachable");
    if detached_owner {
        command.arg("--detached");
    }
    if let Some(principal) = network_principal {
        command
            .arg("--peer-principal")
            .arg(principal.id)
            .arg("--peer-kind")
            .arg(principal.kind)
            .arg("--peer-permissions")
            .arg(principal.permissions);
    }
}

fn push_option(command: &mut Command, flag: &str, value: Option<&str>) {
    if let Some(value) = value {
        command.arg(flag).arg(value);
    }
}

fn validate_gui_id(gui_id: &str) -> Result<(), String> {
    let valid = !gui_id.is_empty()
        && gui_id.len() <= 80
        && gui_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    if valid {
        Ok(())
    } else {
        Err("guiId must contain only letters, numbers, '-' or '_'".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    fn sync_sink(deliver: impl Fn(&SessionEvent) -> bool + Send + Sync + 'static) -> EventSink {
        let deliver = Arc::new(deliver);
        Arc::new(move |event| {
            let deliver = deliver.clone();
            Box::pin(async move { deliver(event) })
        })
    }

    #[test]
    fn validates_event_safe_gui_ids() {
        assert!(validate_gui_id("7c833764-b757-44a8").is_ok());
        assert!(validate_gui_id("bad/id").is_err());
        assert!(validate_gui_id("").is_err());
    }

    #[test]
    fn production_exit_grace_exceeds_reconnect_and_ready_handshake_budget() {
        const STUDIO_MAXIMUM_RECONNECT_BACKOFF: Duration = Duration::from_secs(8);
        const STUDIO_READY_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
        const TRANSPORT_SOURCE: &str = include_str!("../../src/transport.ts");

        assert!(TRANSPORT_SOURCE.contains("Math.min(8_000, 300 *"));
        assert!(TRANSPORT_SOURCE.contains("}, 15_000);"));
        assert!(
            EVENT_REATTACH_GRACE_PRODUCTION
                > STUDIO_MAXIMUM_RECONNECT_BACKOFF + STUDIO_READY_HANDSHAKE_TIMEOUT
        );
    }

    #[test]
    fn exit_codes_are_friendly() {
        assert!(exit_message(Some(2)).contains("not found"));
        assert!(exit_message(Some(3)).contains("more than one"));
        assert!(exit_message(Some(4)).contains("damaged"));
    }

    #[test]
    fn rejects_known_runpod_routes_that_corrupt_tool_calls() {
        assert!(reject_known_incompatible_tool_route(
            Some("runpod-kimi"),
            Some("moonshotai/Kimi-K3")
        )
        .is_err());
        assert!(reject_known_incompatible_tool_route(
            Some("runpod-next"),
            Some("zai-org/GLM-5.2-FP8")
        )
        .is_err());
        assert!(reject_known_incompatible_tool_route(
            Some("runpod"),
            Some("deepseek-ai/DeepSeek-V4-Flash-0731")
        )
        .is_ok());
        assert!(reject_known_incompatible_tool_route(
            Some("runpod-qwen"),
            Some("Qwen/Qwen3-Coder-30B-A3B-Instruct")
        )
        .is_ok());
    }

    #[tokio::test]
    async fn stopping_an_empty_manager_is_safe() {
        SessionManager::default().stop_all().await.unwrap();
    }

    #[tokio::test]
    async fn draining_manager_rejects_new_starts_and_operations() {
        let manager = SessionManager::default();
        manager.stop_all().await.unwrap();
        let sink = sync_sink(|_| true);
        let error = manager
            .start(
                StartSessionOptions {
                    gui_id: "late-start".to_owned(),
                    project_dir: "/unused".to_owned(),
                    bundle: None,
                    model: None,
                    provider: None,
                    mode: None,
                    resume_id: None,
                    agent: None,
                },
                sink,
            )
            .await
            .unwrap_err();
        assert!(error.contains("shutting down"));
        assert!(manager
            .send(
                "late-start",
                serde_json::json!({ "op": "submit", "text": "no" })
            )
            .await
            .unwrap_err()
            .contains("shutting down"));
    }

    #[tokio::test]
    async fn failed_update_recovery_reopens_a_drained_manager() {
        let manager = SessionManager::default();
        manager.stop_all().await.unwrap();
        manager.resume_after_failed_update();

        let error = manager
            .send(
                "not-running",
                serde_json::json!({ "op": "submit", "text": "try again" }),
            )
            .await
            .unwrap_err();
        assert!(error.contains("not found"));
        assert!(!error.contains("shutting down"));
    }

    #[tokio::test]
    async fn bounded_sink_backpressure_retries_the_same_event_until_accepted() {
        use std::sync::atomic::AtomicUsize;

        let attempts = Arc::new(AtomicUsize::new(0));
        let accepted = Arc::new(StdMutex::new(Vec::new()));
        let attempts_for_sink = attempts.clone();
        let accepted_for_sink = accepted.clone();
        let sink = sync_sink(move |event| {
            let attempt = attempts_for_sink.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt < 4 {
                return false;
            }
            accepted_for_sink.lock().unwrap().push(event.clone());
            true
        });

        deliver_value(
            &sink,
            "restored-session",
            "record",
            serde_json::json!({ "type": "history.end", "count": 298 }),
        )
        .await;

        assert_eq!(attempts.load(Ordering::SeqCst), 4);
        let accepted = accepted.lock().unwrap();
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].payload["type"], "history.end");
    }

    #[tokio::test]
    async fn exit_waits_for_the_final_reader_event() {
        let delivered = Arc::new(StdMutex::new(Vec::new()));
        let delivered_for_sink = delivered.clone();
        let sink = sync_sink(move |event| {
            delivered_for_sink.lock().unwrap().push(event.clone());
            true
        });
        let reader_sink = sink.clone();
        let reader = tokio::spawn(async move {
            tokio::task::yield_now().await;
            deliver_value(
                &reader_sink,
                "ordered-session",
                "record",
                serde_json::json!({ "type": "history.end", "count": 300 }),
            )
            .await;
        });

        deliver_exit_after_readers(&sink, "ordered-session", vec![reader], Some(0)).await;

        let delivered = delivered.lock().unwrap();
        assert_eq!(delivered.len(), 2);
        assert_eq!(delivered[0].channel, "record");
        assert_eq!(delivered[0].payload["type"], "history.end");
        assert_eq!(delivered[1].channel, "exit");
    }

    #[tokio::test]
    async fn session_remains_attachable_until_the_reader_tail_and_exit_are_delivered() {
        let manager = SessionManager::default();
        let delivered = Arc::new(StdMutex::new(Vec::new()));
        let delivered_for_sink = delivered.clone();
        let sink = sync_sink(move |event| {
            delivered_for_sink.lock().unwrap().push(event.clone());
            true
        });
        #[cfg(windows)]
        let child = Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let child = Command::new("true").spawn().unwrap();
        let sink_slot = attached_sink(Some((1, sink.clone())));
        manager.sessions.lock().await.insert(
            "ordered-session".to_owned(),
            SessionHandle {
                child: Arc::new(Mutex::new(child)),
                stdin: Arc::new(Mutex::new(None)),
                sink: sink_slot.clone(),
                resume_identity: None,
                detached_owner: false,
                agent: None,
            },
        );

        let sessions_for_reader = manager.sessions.clone();
        let reader_sink = sink.clone();
        let attachable_during_drain = Arc::new(AtomicBool::new(false));
        let attachable_for_reader = attachable_during_drain.clone();
        let reader = tokio::spawn(async move {
            attachable_for_reader.store(
                sessions_for_reader
                    .lock()
                    .await
                    .contains_key("ordered-session"),
                Ordering::SeqCst,
            );
            deliver_value(
                &reader_sink,
                "ordered-session",
                "record",
                serde_json::json!({ "type": "history.end", "count": 300 }),
            )
            .await;
        });

        deliver_exit_and_remove_session(
            &manager.sessions,
            &sink_slot,
            "ordered-session",
            vec![reader],
            Some(0),
        )
        .await;

        assert!(attachable_during_drain.load(Ordering::SeqCst));
        assert!(!manager
            .sessions
            .lock()
            .await
            .contains_key("ordered-session"));
        let delivered = delivered.lock().unwrap();
        assert_eq!(delivered.len(), 2);
        assert_eq!(delivered[0].payload["type"], "history.end");
        assert_eq!(delivered[1].channel, "exit");
    }

    #[tokio::test]
    async fn attach_during_reader_drain_receives_the_tail_and_exit() {
        let manager = SessionManager::default();
        let original_events = Arc::new(StdMutex::new(Vec::new()));
        let original_capture = original_events.clone();
        let original_sink = sync_sink(move |event| {
            original_capture.lock().unwrap().push(event.clone());
            true
        });
        let sink_slot = attached_sink(Some((1, original_sink)));
        #[cfg(windows)]
        let child = Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let child = Command::new("true").spawn().unwrap();
        manager.sessions.lock().await.insert(
            "reattach-during-drain".to_owned(),
            SessionHandle {
                child: Arc::new(Mutex::new(child)),
                stdin: Arc::new(Mutex::new(None)),
                sink: sink_slot.clone(),
                resume_identity: None,
                detached_owner: false,
                agent: None,
            },
        );

        let (reader_started_tx, reader_started_rx) = tokio::sync::oneshot::channel();
        let (release_reader_tx, release_reader_rx) = tokio::sync::oneshot::channel();
        let reader_sink = routed_sink(sink_slot.clone());
        let reader = tokio::spawn(async move {
            let _ = reader_started_tx.send(());
            let _ = release_reader_rx.await;
            deliver_value(
                &reader_sink,
                "reattach-during-drain",
                "record",
                serde_json::json!({ "type": "history.end", "count": 300 }),
            )
            .await;
        });
        let sessions = manager.sessions.clone();
        let finalizer = tokio::spawn(async move {
            deliver_exit_and_remove_session(
                &sessions,
                &sink_slot,
                "reattach-during-drain",
                vec![reader],
                Some(0),
            )
            .await;
        });
        reader_started_rx.await.unwrap();

        let replacement_events = Arc::new(StdMutex::new(Vec::new()));
        let replacement_capture = replacement_events.clone();
        let replacement_sink = sync_sink(move |event| {
            replacement_capture.lock().unwrap().push(event.clone());
            true
        });
        manager
            .attach("reattach-during-drain", replacement_sink)
            .await
            .unwrap();
        release_reader_tx.send(()).unwrap();
        finalizer.await.unwrap();

        assert!(original_events.lock().unwrap().is_empty());
        let replacement_events = replacement_events.lock().unwrap();
        assert_eq!(replacement_events.len(), 2);
        assert_eq!(replacement_events[0].payload["type"], "history.end");
        assert_eq!(replacement_events[1].channel, "exit");
        assert!(!manager
            .sessions
            .lock()
            .await
            .contains_key("reattach-during-drain"));
    }

    #[tokio::test]
    async fn clean_detach_before_exit_preserves_tail_and_exit_through_reattach() {
        let manager = SessionManager::default();
        let delivered = Arc::new(StdMutex::new(Vec::new()));
        let original_capture = delivered.clone();
        let sink_slot = attached_sink(Some((
            1,
            sync_sink(move |event| {
                original_capture.lock().unwrap().push(event.clone());
                true
            }),
        )));
        #[cfg(windows)]
        let child = Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let child = Command::new("true").spawn().unwrap();
        manager.sessions.lock().await.insert(
            "clean-detach-before-exit".to_owned(),
            SessionHandle {
                child: Arc::new(Mutex::new(child)),
                stdin: Arc::new(Mutex::new(None)),
                sink: sink_slot.clone(),
                resume_identity: None,
                detached_owner: false,
                agent: None,
            },
        );

        // The final reader tail was writer-confirmed immediately before the
        // socket detached. Finalization must preserve that ordering while it
        // gives Studio's replacement socket a bounded chance to receive exit.
        deliver_value(
            &routed_sink(sink_slot.clone()),
            "clean-detach-before-exit",
            "record",
            serde_json::json!({ "type": "history.end", "count": 300 }),
        )
        .await;
        assert!(manager.detach("clean-detach-before-exit", 1).await.unwrap());

        // Hold the manager while the finalizer snapshots the empty attachment,
        // then queue a lock gate directly behind that snapshot. On the old
        // immediate-removal path the finalizer queues behind the gate before
        // attach; with the bounded grace, attach is the only queued claimant.
        // This makes the grace regression deterministic without wall-clock
        // sleeps.
        let sessions_guard = manager.sessions.lock().await;
        let sessions = manager.sessions.clone();
        let finalizer_slot = sink_slot.clone();
        let finalizer = tokio::spawn(async move {
            deliver_exit_and_remove_session(
                &sessions,
                &finalizer_slot,
                "clean-detach-before-exit",
                Vec::new(),
                Some(0),
            )
            .await;
        });
        while sink_slot.changes.receiver_count() == 0 {
            tokio::task::yield_now().await;
        }

        let gate_sessions = manager.sessions.clone();
        let (gate_started_tx, gate_started_rx) = tokio::sync::oneshot::channel();
        let (gate_acquired_tx, gate_acquired_rx) = tokio::sync::oneshot::channel();
        let (release_gate_tx, release_gate_rx) = tokio::sync::oneshot::channel();
        let gate = tokio::spawn(async move {
            let _ = gate_started_tx.send(());
            let guard = gate_sessions.lock().await;
            let _ = gate_acquired_tx.send(());
            let _ = release_gate_rx.await;
            drop(guard);
        });
        gate_started_rx.await.unwrap();
        drop(sessions_guard);
        gate_acquired_rx.await.unwrap();

        let replacement_capture = delivered.clone();
        let attach_manager = manager.clone();
        let (attach_started_tx, attach_started_rx) = tokio::sync::oneshot::channel();
        let attach = tokio::spawn(async move {
            let _ = attach_started_tx.send(());
            attach_manager
                .attach(
                    "clean-detach-before-exit",
                    sync_sink(move |event| {
                        replacement_capture.lock().unwrap().push(event.clone());
                        true
                    }),
                )
                .await
        });
        attach_started_rx.await.unwrap();
        let _ = release_gate_tx.send(());
        gate.await.unwrap();
        attach.await.unwrap().unwrap();
        timeout(Duration::from_secs(1), finalizer)
            .await
            .expect("reattached client receives exit within grace")
            .unwrap();

        let delivered = delivered.lock().unwrap();
        assert_eq!(delivered.len(), 2);
        assert_eq!(delivered[0].payload["type"], "history.end");
        assert_eq!(delivered[1].channel, "exit");
        drop(delivered);
        assert!(!manager
            .sessions
            .lock()
            .await
            .contains_key("clean-detach-before-exit"));
    }

    #[tokio::test(start_paused = true)]
    async fn ended_session_survives_max_backoff_and_delayed_handshake() {
        let project = tempfile::tempdir().unwrap();
        let project_path = project
            .path()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let manager = SessionManager::default();
        let sink_slot = attached_sink(Some((1, sync_sink(|_| true))));
        #[cfg(windows)]
        let child = Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let child = Command::new("true").spawn().unwrap();
        manager.sessions.lock().await.insert(
            "delayed-reconnect".to_owned(),
            SessionHandle {
                child: Arc::new(Mutex::new(child)),
                stdin: Arc::new(Mutex::new(None)),
                sink: sink_slot.clone(),
                resume_identity: Some((project_path.clone(), "durable-delayed".to_owned())),
                detached_owner: true,
                agent: None,
            },
        );
        assert!(manager.detach("delayed-reconnect", 1).await.unwrap());

        let sessions = manager.sessions.clone();
        let finalizer_slot = sink_slot.clone();
        let finalizer = tokio::spawn(async move {
            deliver_exit_and_remove_session_with_grace(
                &sessions,
                &finalizer_slot,
                "delayed-reconnect",
                Vec::new(),
                Some(0),
                EVENT_REATTACH_GRACE_PRODUCTION,
            )
            .await;
        });
        while sink_slot.changes.receiver_count() == 0 {
            tokio::task::yield_now().await;
        }

        // Studio may wait the full 8-second reconnect backoff before the
        // WebSocket opens, then spend additional time awaiting ready. Eleven
        // seconds crosses the former 10-second retention while remaining well
        // inside the current 15-second handshake budget.
        tokio::time::advance(Duration::from_secs(11)).await;
        assert!(manager
            .sessions
            .lock()
            .await
            .contains_key("delayed-reconnect"));

        let replacement_events = Arc::new(StdMutex::new(Vec::new()));
        let replacement_capture = replacement_events.clone();
        let (gui_id, _) = manager
            .attach_resume(
                &project_path,
                "durable-delayed",
                sync_sink(move |event| {
                    replacement_capture.lock().unwrap().push(event.clone());
                    true
                }),
            )
            .await
            .unwrap();
        assert_eq!(gui_id, "delayed-reconnect");
        finalizer.await.unwrap();

        let replacement_events = replacement_events.lock().unwrap();
        assert_eq!(replacement_events.len(), 1);
        assert_eq!(replacement_events[0].channel, "exit");
        drop(replacement_events);
        assert!(!manager
            .sessions
            .lock()
            .await
            .contains_key("delayed-reconnect"));
        assert!(manager
            .attach_resume(&project_path, "durable-delayed", sync_sink(|_| true),)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn post_detach_tail_waits_for_reattach_and_precedes_exit() {
        let manager = SessionManager::default();
        let original_events = Arc::new(StdMutex::new(Vec::new()));
        let original_capture = original_events.clone();
        let sink_slot = attached_sink(Some((
            1,
            sync_sink(move |event| {
                original_capture.lock().unwrap().push(event.clone());
                true
            }),
        )));
        #[cfg(windows)]
        let child = Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let child = Command::new("true").spawn().unwrap();
        manager.sessions.lock().await.insert(
            "post-detach-tail".to_owned(),
            SessionHandle {
                child: Arc::new(Mutex::new(child)),
                stdin: Arc::new(Mutex::new(None)),
                sink: sink_slot.clone(),
                resume_identity: None,
                detached_owner: false,
                agent: None,
            },
        );
        assert!(manager.detach("post-detach-tail", 1).await.unwrap());

        // Model stdout consuming history.end only after the socket cleanly
        // detached. The reader must remain parked until the replacement lease
        // arrives; the finalizer in turn cannot overtake that reader tail.
        let reader_sink = routed_sink(sink_slot.clone());
        let reader = tokio::spawn(async move {
            deliver_value(
                &reader_sink,
                "post-detach-tail",
                "record",
                serde_json::json!({ "type": "history.end", "count": 300 }),
            )
            .await;
        });
        let sessions = manager.sessions.clone();
        let finalizer_slot = sink_slot.clone();
        let finalizer = tokio::spawn(async move {
            deliver_exit_and_remove_session(
                &sessions,
                &finalizer_slot,
                "post-detach-tail",
                vec![reader],
                Some(0),
            )
            .await;
        });
        timeout(Duration::from_secs(1), async {
            while sink_slot.changes.receiver_count() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("detached tail waits for an attachment change");

        let replacement_events = Arc::new(StdMutex::new(Vec::new()));
        let replacement_capture = replacement_events.clone();
        manager
            .attach(
                "post-detach-tail",
                sync_sink(move |event| {
                    replacement_capture.lock().unwrap().push(event.clone());
                    true
                }),
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(1), finalizer)
            .await
            .expect("reattached client receives tail and exit")
            .unwrap();

        assert!(original_events.lock().unwrap().is_empty());
        let replacement_events = replacement_events.lock().unwrap();
        assert_eq!(replacement_events.len(), 2);
        assert_eq!(replacement_events[0].payload["type"], "history.end");
        assert_eq!(replacement_events[1].channel, "exit");
        drop(replacement_events);
        assert!(!manager
            .sessions
            .lock()
            .await
            .contains_key("post-detach-tail"));
    }

    #[tokio::test]
    async fn resume_attach_during_reader_drain_receives_the_tail_and_exit() {
        let project = tempfile::tempdir().unwrap();
        let project_path = project
            .path()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let manager = SessionManager::default();
        let original_sink = sync_sink(|_| true);
        let sink_slot = attached_sink(Some((1, original_sink)));
        #[cfg(windows)]
        let child = Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let child = Command::new("true").spawn().unwrap();
        manager.sessions.lock().await.insert(
            "resume-during-drain".to_owned(),
            SessionHandle {
                child: Arc::new(Mutex::new(child)),
                stdin: Arc::new(Mutex::new(None)),
                sink: sink_slot.clone(),
                resume_identity: Some((project_path.clone(), "durable-restore".to_owned())),
                detached_owner: true,
                agent: None,
            },
        );

        let (reader_started_tx, reader_started_rx) = tokio::sync::oneshot::channel();
        let (release_reader_tx, release_reader_rx) = tokio::sync::oneshot::channel();
        let reader_sink = routed_sink(sink_slot.clone());
        let reader = tokio::spawn(async move {
            let _ = reader_started_tx.send(());
            let _ = release_reader_rx.await;
            deliver_value(
                &reader_sink,
                "resume-during-drain",
                "record",
                serde_json::json!({ "type": "history.end", "count": 300 }),
            )
            .await;
        });
        let sessions = manager.sessions.clone();
        let finalizer = tokio::spawn(async move {
            deliver_exit_and_remove_session(
                &sessions,
                &sink_slot,
                "resume-during-drain",
                vec![reader],
                Some(0),
            )
            .await;
        });
        reader_started_rx.await.unwrap();

        let replacement_events = Arc::new(StdMutex::new(Vec::new()));
        let replacement_capture = replacement_events.clone();
        let replacement_sink = sync_sink(move |event| {
            replacement_capture.lock().unwrap().push(event.clone());
            true
        });
        let (gui_id, _) = manager
            .attach_resume(&project_path, "durable-restore", replacement_sink)
            .await
            .unwrap();
        assert_eq!(gui_id, "resume-during-drain");
        release_reader_tx.send(()).unwrap();
        finalizer.await.unwrap();

        let replacement_events = replacement_events.lock().unwrap();
        assert_eq!(replacement_events.len(), 2);
        assert_eq!(replacement_events[0].payload["type"], "history.end");
        assert_eq!(replacement_events[1].channel, "exit");
        assert!(manager
            .attach_resume(&project_path, "durable-restore", sync_sink(|_| true))
            .await
            .is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn in_flight_tail_replays_to_attachment_that_wins_during_ack() {
        use std::sync::Barrier;

        let manager = SessionManager::default();
        let original_events = Arc::new(StdMutex::new(Vec::new()));
        let original_capture = original_events.clone();
        let acceptance_gate = Arc::new(Barrier::new(2));
        let acceptance_gate_for_sink = acceptance_gate.clone();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let original_sink = sync_sink(move |event| {
            entered_tx.send(()).unwrap();
            acceptance_gate_for_sink.wait();
            original_capture.lock().unwrap().push(event.clone());
            true
        });
        let sink_slot = attached_sink(Some((0, original_sink)));
        #[cfg(windows)]
        let child = Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let child = Command::new("true").spawn().unwrap();
        manager.sessions.lock().await.insert(
            "in-flight-cutover".to_owned(),
            SessionHandle {
                child: Arc::new(Mutex::new(child)),
                stdin: Arc::new(Mutex::new(None)),
                sink: sink_slot.clone(),
                resume_identity: None,
                detached_owner: false,
                agent: None,
            },
        );

        let route = routed_sink(sink_slot.clone());
        let route_task = tokio::spawn(async move {
            route(&SessionEvent {
                gui_id: "in-flight-cutover".to_owned(),
                channel: "record",
                payload: serde_json::json!({ "type": "history.end", "count": 300 }),
            })
            .await
        });
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        let replacement_events = Arc::new(StdMutex::new(Vec::new()));
        let replacement_capture = replacement_events.clone();
        let replacement_sink = sync_sink(move |event| {
            replacement_capture.lock().unwrap().push(event.clone());
            true
        });
        let manager_for_attach = manager.clone();
        let attach_task = tokio::spawn(async move {
            manager_for_attach
                .attach("in-flight-cutover", replacement_sink)
                .await
        });
        timeout(Duration::from_secs(1), attach_task)
            .await
            .expect("reattach is not blocked by the old socket")
            .unwrap()
            .unwrap();

        acceptance_gate.wait();
        assert!(route_task.await.unwrap());

        assert_eq!(original_events.lock().unwrap().len(), 1);
        assert_eq!(replacement_events.lock().unwrap().len(), 1);
        let next_route = routed_sink(sink_slot);
        assert!(
            next_route(&SessionEvent {
                gui_id: "in-flight-cutover".to_owned(),
                channel: "record",
                payload: serde_json::json!({ "type": "session.status" }),
            })
            .await
        );
        assert_eq!(replacement_events.lock().unwrap().len(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_tail_delivery_waits_through_detach_for_replacement() {
        let (failed_tx, failed_rx) = std::sync::mpsc::channel();
        let failed_tx = Arc::new(StdMutex::new(Some(failed_tx)));
        let failed_tx_for_sink = failed_tx.clone();
        let failing_sink = sync_sink(move |_| {
            if let Some(sender) = failed_tx_for_sink.lock().unwrap().take() {
                sender.send(()).unwrap();
            }
            false
        });
        let slot = attached_sink(Some((1, failing_sink)));
        let route = routed_sink(slot.clone());
        let delivery = tokio::spawn(async move {
            route(&SessionEvent {
                gui_id: "retry-tail".to_owned(),
                channel: "record",
                payload: serde_json::json!({ "type": "history.end", "count": 300 }),
            })
            .await
        });
        failed_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        replace_sink(&slot, None).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!delivery.is_finished());

        let replacement_events = Arc::new(StdMutex::new(Vec::new()));
        let replacement_capture = replacement_events.clone();
        replace_sink(
            &slot,
            Some((
                2,
                sync_sink(move |event| {
                    replacement_capture.lock().unwrap().push(event.clone());
                    true
                }),
            )),
        )
        .await
        .unwrap();

        assert!(timeout(Duration::from_secs(1), delivery)
            .await
            .expect("replacement receives failed tail")
            .unwrap());
        assert_eq!(replacement_events.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn failed_tail_delivery_expires_to_durable_replay_without_busy_waiting() {
        let attempts = Arc::new(AtomicU64::new(0));
        let attempts_for_sink = attempts.clone();
        let slot = attached_sink(Some((
            1,
            sync_sink(move |_| {
                attempts_for_sink.fetch_add(1, Ordering::SeqCst);
                false
            }),
        )));
        let route = routed_sink(slot.clone());
        let delivery = tokio::spawn(async move {
            route(&SessionEvent {
                gui_id: "durable-fallback".to_owned(),
                channel: "record",
                payload: serde_json::json!({ "type": "history.end", "count": 300 }),
            })
            .await
        });
        while attempts.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        replace_sink(&slot, None).await.unwrap();

        assert!(timeout(Duration::from_secs(1), delivery)
            .await
            .expect("bounded reconnect grace expires")
            .unwrap());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn expired_clean_detach_grace_is_not_restarted_per_event() {
        let slot = attached_sink(Some((1, sync_sink(|_| true))));
        replace_sink(&slot, None).await.unwrap();
        *slot.detached_reconnect_deadline.lock().await =
            Some(Instant::now() - Duration::from_millis(1));
        let route = routed_sink(slot);

        for count in [301, 302] {
            assert!(timeout(
                Duration::from_millis(50),
                route(&SessionEvent {
                    gui_id: "expired-detach-grace".to_owned(),
                    channel: "record",
                    payload: serde_json::json!({ "type": "history.end", "count": count }),
                }),
            )
            .await
            .expect("expired detach grace does not stall each later event"));
        }
    }

    #[tokio::test]
    async fn replacement_visible_at_tail_grace_expiry_receives_the_event() {
        let (failed_tx, failed_rx) = tokio::sync::oneshot::channel();
        let failed_tx = Arc::new(StdMutex::new(Some(failed_tx)));
        let failed_tx_for_sink = failed_tx.clone();
        let slot = attached_sink(Some((
            1,
            sync_sink(move |_| {
                if let Some(sender) = failed_tx_for_sink.lock().unwrap().take() {
                    let _ = sender.send(());
                }
                false
            }),
        )));
        let route = routed_sink(slot.clone());
        let delivery = tokio::spawn(async move {
            route(&SessionEvent {
                gui_id: "tail-grace-boundary".to_owned(),
                channel: "record",
                payload: serde_json::json!({ "type": "history.end", "count": 300 }),
            })
            .await
        });
        failed_rx.await.unwrap();

        let replacement_events = Arc::new(StdMutex::new(Vec::new()));
        let replacement_capture = replacement_events.clone();
        *slot.current.write().await = Some((
            2,
            sync_sink(move |event| {
                replacement_capture.lock().unwrap().push(event.clone());
                true
            }),
        ));
        // Deliberately do not publish the generation. The timeout path must
        // re-read the lease and observe an attachment installed at the exact
        // grace boundary instead of treating the failed tail as delivered.
        timeout(Duration::from_secs(1), delivery)
            .await
            .expect("replacement receives the grace-boundary tail")
            .unwrap();
        let replacement_events = replacement_events.lock().unwrap();
        assert_eq!(replacement_events.len(), 1);
        assert_eq!(replacement_events[0].channel, "record");
    }

    #[tokio::test]
    async fn release_wakes_a_failed_delivery_without_waiting_for_grace() {
        let (failed_tx, failed_rx) = tokio::sync::oneshot::channel();
        let failed_tx = Arc::new(StdMutex::new(Some(failed_tx)));
        let failed_tx_for_sink = failed_tx.clone();
        let slot = attached_sink(Some((
            1,
            sync_sink(move |_| {
                if let Some(sender) = failed_tx_for_sink.lock().unwrap().take() {
                    let _ = sender.send(());
                }
                false
            }),
        )));
        let route = routed_sink(slot.clone());
        let delivery = tokio::spawn(async move {
            route(&SessionEvent {
                gui_id: "release-tail".to_owned(),
                channel: "record",
                payload: serde_json::json!({ "type": "history.end", "count": 300 }),
            })
            .await
        });
        failed_rx.await.unwrap();

        release_sink(&slot).await;
        assert!(timeout(Duration::from_millis(50), delivery)
            .await
            .expect("release wakes delivery waiter")
            .unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reattach_during_final_exit_flush_receives_its_own_exit() {
        use std::sync::Barrier;

        let project = tempfile::tempdir().unwrap();
        let project_path = project
            .path()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let manager = SessionManager::default();
        let exit_gate = Arc::new(Barrier::new(2));
        let exit_gate_for_sink = exit_gate.clone();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let sink = sync_sink(move |event| {
            assert_eq!(event.channel, "exit");
            entered_tx.send(()).unwrap();
            exit_gate_for_sink.wait();
            true
        });
        #[cfg(windows)]
        let child = Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let child = Command::new("true").spawn().unwrap();
        let sink_slot = attached_sink(Some((0, sink)));
        manager.sessions.lock().await.insert(
            "finalizer-wins".to_owned(),
            SessionHandle {
                child: Arc::new(Mutex::new(child)),
                stdin: Arc::new(Mutex::new(None)),
                sink: sink_slot.clone(),
                resume_identity: Some((project_path.clone(), "durable-final".to_owned())),
                detached_owner: true,
                agent: None,
            },
        );

        let sessions = manager.sessions.clone();
        let finalizer = tokio::spawn(async move {
            deliver_exit_and_remove_session(
                &sessions,
                &sink_slot,
                "finalizer-wins",
                Vec::new(),
                Some(0),
            )
            .await;
        });
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        let replacement_events = Arc::new(StdMutex::new(Vec::new()));
        let replacement_capture = replacement_events.clone();
        manager
            .attach(
                "finalizer-wins",
                sync_sink(move |event| {
                    replacement_capture.lock().unwrap().push(event.clone());
                    true
                }),
            )
            .await
            .unwrap();

        exit_gate.wait();
        finalizer.await.unwrap();

        let replacement_events = replacement_events.lock().unwrap();
        assert_eq!(replacement_events.len(), 1);
        assert_eq!(replacement_events[0].channel, "exit");
        assert!(manager
            .attach_resume(&project_path, "durable-final", sync_sink(|_| true))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn confirmed_terminal_cleanup_releases_gui_id_without_grace() {
        let project = tempfile::tempdir().unwrap();
        let project_path = project
            .path()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let manager = SessionManager::default();
        let (exit_entered_tx, exit_entered_rx) = tokio::sync::oneshot::channel();
        let exit_entered_tx = Arc::new(StdMutex::new(Some(exit_entered_tx)));
        let exit_entered_for_sink = exit_entered_tx.clone();
        let (release_exit_tx, release_exit_rx) = tokio::sync::oneshot::channel();
        let release_exit_rx = Arc::new(Mutex::new(Some(release_exit_rx)));
        let release_exit_for_sink = release_exit_rx.clone();
        let sink: EventSink = Arc::new(move |_| {
            let entered = exit_entered_for_sink.lock().unwrap().take();
            let release = release_exit_for_sink.clone();
            Box::pin(async move {
                if let Some(entered) = entered {
                    let _ = entered.send(());
                }
                if let Some(release) = release.lock().await.take() {
                    let _ = release.await;
                }
                true
            })
        });
        let sink_slot = attached_sink(Some((1, sink)));
        #[cfg(windows)]
        let child = Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let child = Command::new("true").spawn().unwrap();
        manager.sessions.lock().await.insert(
            "confirmed-terminal".to_owned(),
            SessionHandle {
                child: Arc::new(Mutex::new(child)),
                stdin: Arc::new(Mutex::new(None)),
                sink: sink_slot.clone(),
                resume_identity: Some((project_path.clone(), "durable-terminal".to_owned())),
                detached_owner: true,
                agent: None,
            },
        );

        let sessions = manager.sessions.clone();
        let finalizer = tokio::spawn(async move {
            deliver_exit_and_remove_session(
                &sessions,
                &sink_slot,
                "confirmed-terminal",
                Vec::new(),
                Some(0),
            )
            .await;
        });
        exit_entered_rx.await.unwrap();

        // Model the exact peer-close race: the reader sees a false marker,
        // then the writer confirms exit before cleanup can acquire the session
        // map. Cleanup must quiesce that writer and use the fresh marker.
        let terminal_exit_delivered = Arc::new(AtomicBool::new(false));
        let stale_peer_close_snapshot = terminal_exit_delivered.load(Ordering::Acquire);
        assert!(!stale_peer_close_snapshot);
        let sessions_guard = manager.sessions.lock().await;
        let writer_terminal_exit = terminal_exit_delivered.clone();
        let (writer_marked_tx, writer_marked_rx) = tokio::sync::oneshot::channel();
        let mut writer = tokio::spawn(async move {
            writer_terminal_exit.store(true, Ordering::Release);
            let _ = release_exit_tx.send(());
            let _ = writer_marked_tx.send(());
            std::future::pending::<()>().await;
        });
        writer_marked_rx.await.unwrap();

        crate::web_server::finish_socket_attachment(
            &manager,
            Some(("confirmed-terminal".to_owned(), 1)),
            &terminal_exit_delivered,
            &mut writer,
            false,
        )
        .await;
        drop(sessions_guard);
        timeout(EVENT_REATTACH_GRACE / 2, finalizer)
            .await
            .expect("confirmed exit removes the handle without reconnect grace")
            .unwrap();

        assert!(!manager
            .sessions
            .lock()
            .await
            .contains_key("confirmed-terminal"));
        assert!(manager
            .attach_resume(&project_path, "durable-terminal", sync_sink(|_| true))
            .await
            .is_err());

        let replacement_slot = attached_sink(Some((2, sync_sink(|_| true))));
        #[cfg(windows)]
        let replacement_child = Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let replacement_child = Command::new("true").spawn().unwrap();
        manager.sessions.lock().await.insert(
            "confirmed-terminal".to_owned(),
            SessionHandle {
                child: Arc::new(Mutex::new(replacement_child)),
                stdin: Arc::new(Mutex::new(None)),
                sink: replacement_slot,
                resume_identity: None,
                detached_owner: false,
                agent: None,
            },
        );
        assert!(manager
            .attach("confirmed-terminal", sync_sink(|_| true))
            .await
            .is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn attachment_that_wins_at_exit_grace_expiry_receives_exit() {
        let manager = SessionManager::default();
        let (failed_tx, failed_rx) = tokio::sync::oneshot::channel();
        let failed_tx = Arc::new(StdMutex::new(Some(failed_tx)));
        let failed_tx_for_sink = failed_tx.clone();
        let old_sink = sync_sink(move |_| {
            if let Some(sender) = failed_tx_for_sink.lock().unwrap().take() {
                let _ = sender.send(());
            }
            false
        });
        let sink_slot = attached_sink(Some((1, old_sink)));
        #[cfg(windows)]
        let child = Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let child = Command::new("true").spawn().unwrap();
        manager.sessions.lock().await.insert(
            "grace-boundary-attach".to_owned(),
            SessionHandle {
                child: Arc::new(Mutex::new(child)),
                stdin: Arc::new(Mutex::new(None)),
                sink: sink_slot.clone(),
                resume_identity: None,
                detached_owner: false,
                agent: None,
            },
        );

        let sessions = manager.sessions.clone();
        let finalizer_slot = sink_slot.clone();
        let finalizer = tokio::spawn(async move {
            deliver_exit_and_remove_session(
                &sessions,
                &finalizer_slot,
                "grace-boundary-attach",
                Vec::new(),
                Some(0),
            )
            .await;
        });
        failed_rx.await.unwrap();

        // Model attach's critical section precisely: it holds the manager lock
        // while replacing the lease, then publishes the generation before it
        // releases that lock. Let the finalizer's grace expire in between.
        let sessions_guard = manager.sessions.lock().await;
        let replacement_events = Arc::new(StdMutex::new(Vec::new()));
        let replacement_capture = replacement_events.clone();
        *sink_slot.current.write().await = Some((
            2,
            sync_sink(move |event| {
                replacement_capture.lock().unwrap().push(event.clone());
                true
            }),
        ));
        tokio::time::sleep(EVENT_REATTACH_GRACE + Duration::from_millis(20)).await;
        sink_slot.changes.send_modify(|generation| *generation += 1);
        drop(sessions_guard);

        timeout(Duration::from_secs(1), finalizer)
            .await
            .expect("replacement receives exit after the grace-boundary race")
            .unwrap();
        let replacement_events = replacement_events.lock().unwrap();
        assert_eq!(replacement_events.len(), 1);
        assert_eq!(replacement_events[0].channel, "exit");
        assert!(!manager
            .sessions
            .lock()
            .await
            .contains_key("grace-boundary-attach"));
    }

    #[tokio::test]
    async fn old_finalizer_cannot_target_a_reused_gui_id() {
        let manager = SessionManager::default();
        let old_slot = attached_sink(Some((1, sync_sink(|_| true))));
        let new_events = Arc::new(StdMutex::new(Vec::new()));
        let new_capture = new_events.clone();
        let new_slot = attached_sink(Some((
            2,
            sync_sink(move |event| {
                new_capture.lock().unwrap().push(event.clone());
                true
            }),
        )));
        #[cfg(windows)]
        let child = Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let child = Command::new("true").spawn().unwrap();
        manager.sessions.lock().await.insert(
            "reused-gui-id".to_owned(),
            SessionHandle {
                child: Arc::new(Mutex::new(child)),
                stdin: Arc::new(Mutex::new(None)),
                sink: new_slot.clone(),
                resume_identity: None,
                detached_owner: false,
                agent: None,
            },
        );

        deliver_exit_and_remove_session(
            &manager.sessions,
            &old_slot,
            "reused-gui-id",
            Vec::new(),
            Some(0),
        )
        .await;

        let sessions = manager.sessions.lock().await;
        assert!(sessions
            .get("reused-gui-id")
            .is_some_and(|handle| Arc::ptr_eq(&handle.sink, &new_slot)));
        assert!(new_events.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn routed_sink_can_be_replaced_and_stale_detach_is_detectable() {
        let first_events = Arc::new(StdMutex::new(Vec::new()));
        let second_events = Arc::new(StdMutex::new(Vec::new()));
        let first_capture = first_events.clone();
        let second_capture = second_events.clone();
        let first = sync_sink(move |event| {
            first_capture.lock().unwrap().push(event.gui_id.clone());
            true
        });
        let second = sync_sink(move |event| {
            second_capture.lock().unwrap().push(event.gui_id.clone());
            true
        });
        let slot = attached_sink(Some((1, first)));
        let route = routed_sink(slot.clone());

        route(&SessionEvent {
            gui_id: "one".into(),
            channel: "record",
            payload: Value::Null,
        })
        .await;
        replace_sink(&slot, Some((2, second))).await.unwrap();
        route(&SessionEvent {
            gui_id: "two".into(),
            channel: "record",
            payload: Value::Null,
        })
        .await;

        assert_eq!(*first_events.lock().unwrap(), vec!["one"]);
        assert_eq!(*second_events.lock().unwrap(), vec!["two"]);
        assert_eq!(
            slot.current.read().await.as_ref().map(|(id, _)| *id),
            Some(2)
        );
    }

    #[tokio::test]
    async fn fresh_mobile_client_can_attach_by_durable_resume_identity() {
        let project = tempfile::tempdir().unwrap();
        let project_path = project
            .path()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let manager = SessionManager::default();
        let child = Arc::new(Mutex::new(Command::new("sleep").arg("60").spawn().unwrap()));
        let original_sink = sync_sink(|_| true);
        let sink_slot = attached_sink(Some((1, original_sink)));
        manager.sessions.lock().await.insert(
            "live-mobile-session".to_owned(),
            SessionHandle {
                child: child.clone(),
                stdin: Arc::new(Mutex::new(None)),
                sink: sink_slot,
                resume_identity: Some((project_path.clone(), "durable-123".to_owned())),
                detached_owner: true,
                agent: None,
            },
        );

        let replacement_sink = sync_sink(|_| true);
        let (gui_id, attachment_id) = manager
            .attach_resume(&project_path, "durable-123", replacement_sink)
            .await
            .unwrap();

        assert_eq!(gui_id, "live-mobile-session");
        assert!(manager
            .attachment_is_current(&gui_id, attachment_id)
            .await
            .unwrap());
        child.lock().await.kill().await.unwrap();
    }

    fn agent_options(agent: &str, project_dir: &std::path::Path) -> StartSessionOptions {
        StartSessionOptions {
            gui_id: "external-agent".to_owned(),
            project_dir: project_dir.to_string_lossy().into_owned(),
            bundle: None,
            model: None,
            provider: None,
            mode: None,
            resume_id: None,
            agent: Some(agent.to_owned()),
        }
    }

    /// Gemini's command is a launcher: killing only it left the real agent running after Stop.
    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_an_agent_ends_the_processes_it_started() {
        use tokio::io::AsyncReadExt;
        let mut child = Command::new("sh")
            .args(["-c", "trap '' TERM; sleep 60 & echo $!; wait"])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut started = [0_u8; 16];
        assert!(stdout.read(&mut started).await.unwrap() > 0);
        let session = AcpSession::new("Gemini", "Sign in.", std::env::temp_dir());
        let stdin = child.stdin.take().unwrap();
        let agent = AgentLink::new("Gemini", session, stdin, child.id());
        let manager = SessionManager::default();
        manager.sessions.lock().await.insert(
            "launcher".to_owned(),
            SessionHandle {
                child: Arc::new(Mutex::new(child)),
                stdin: Arc::new(Mutex::new(None)),
                sink: attached_sink(None),
                resume_identity: None,
                detached_owner: false,
                agent: Some(agent),
            },
        );
        assert!(manager.stop("launcher").await.unwrap());
        // The worker held stdout open, so the end of output proves it is gone.
        let mut rest = Vec::new();
        timeout(Duration::from_secs(5), stdout.read_to_end(&mut rest))
            .await
            .expect("the agent's own process survived")
            .unwrap();
    }

    #[tokio::test]
    async fn external_agents_are_refused_over_the_network_and_with_amplifier_options() {
        let project = tempfile::tempdir().unwrap();
        let manager = SessionManager::default();
        let principal = NetworkPrincipal {
            id: "studio-web:test".to_owned(),
            kind: "human",
            permissions: "read,write,control",
        };
        let refused = manager
            .start_network_attached(
                agent_options("gemini", project.path()),
                sync_sink(|_| true),
                principal,
            )
            .await
            .unwrap_err();
        assert!(refused.contains("only in Studio on this computer"));

        let mut resumed = agent_options("gemini", project.path());
        resumed.resume_id = Some("old".to_owned());
        assert!(manager
            .start(resumed, sync_sink(|_| true))
            .await
            .unwrap_err()
            .contains("cannot reopen"));

        let mut bundled = agent_options("gemini", project.path());
        bundled.bundle = Some("foundation".to_owned());
        assert!(manager
            .start(bundled, sync_sink(|_| true))
            .await
            .unwrap_err()
            .contains("apply only to Amplifier"));

        assert!(manager
            .start(
                agent_options("/bin/sh", project.path()),
                sync_sink(|_| true)
            )
            .await
            .unwrap_err()
            .contains("does not know"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_agent_start_reaches_the_user_instead_of_a_clean_exit() {
        let mut child = Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let session = AcpSession::new("Gemini", "gemini", PathBuf::from("/tmp"));
        let link = AgentLink::new("Gemini", session, child.stdin.take().unwrap(), None);
        let sink = sync_sink(|_| true);
        link.exchange(&sink, "gui", AcpSession::start)
            .await
            .unwrap();
        let denied = serde_json::json!({
            "jsonrpc": "2.0", "id": 0,
            "error": { "code": -32000, "message": "Authentication required" },
        });
        let _ = link
            .exchange(&sink, "gui", |session| session.on_message(&denied))
            .await;

        // Closing the connection lets the process end by itself.
        let status = timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap();
        let exit = link.exit(status.code());
        assert_eq!(exit.code, Some(1));
        assert!(exit.message.contains("Run `gemini` in Terminal"));
        let late = serde_json::json!({ "op": "submit", "text": "hi" });
        assert!(
            !link.write(vec![late]),
            "a closed connection must refuse writes"
        );
    }

    /// Runs a real agent with the user's own login, so it is opt-in:
    /// `STUDIO_LIVE_AGENT=gemini cargo test --lib live_agent -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "uses a real agent and its account"]
    async fn live_agent_completes_a_file_task() {
        let agent = std::env::var("STUDIO_LIVE_AGENT").expect("set STUDIO_LIVE_AGENT");
        let project = tempfile::tempdir().unwrap();
        std::fs::write(
            project.path().join("note.txt"),
            "The launch code is heron.\n",
        )
        .unwrap();
        let manager = SessionManager::default();
        let (records, mut incoming) = mpsc::unbounded_channel::<(String, Value)>();
        let sink = sync_sink(move |event| {
            let _ = records.send((event.channel.to_owned(), event.payload.clone()));
            true
        });
        let gui_id = manager
            .start(agent_options(&agent, project.path()), sink)
            .await
            .unwrap()
            .gui_id;
        let mut log = Vec::new();
        let finished = timeout(Duration::from_secs(90), async {
            while let Some((channel, payload)) = incoming.recv().await {
                if channel == "log" {
                    continue;
                }
                let kind = payload["type"].as_str().unwrap_or(&channel).to_owned();
                log.push(payload.clone());
                match kind.as_str() {
                    "session.started" => manager
                        .send(&gui_id, serde_json::json!({ "op": "submit", "text":
                            "Read note.txt, then create a file reply.txt containing only the launch code. Then answer in one short sentence." }))
                        .await
                        .unwrap(),
                    "approval.required" => {
                        let choice = payload["options"].as_array().unwrap().iter()
                            .filter_map(Value::as_str)
                            .find(|name| !name.contains("session") && !name.to_lowercase().contains("always"))
                            .unwrap();
                        manager.send(&gui_id, serde_json::json!({ "op": "approve",
                            "ticket_id": payload["ticket_id"], "choice": choice })).await.unwrap();
                    }
                    "turn.completed" | "error" | "exit" => return payload,
                    _ => {}
                }
            }
            Value::Null
        })
        .await;
        if let Ok(path) = std::env::var("STUDIO_LIVE_LOG") {
            let lines: Vec<_> = log.iter().map(Value::to_string).collect();
            std::fs::write(path, lines.join("\n")).unwrap();
        }
        let finished = finished.expect("the agent did not finish in time");
        println!("{agent}: {finished}");
        assert_eq!(finished["type"], "turn.completed");
        assert!(!finished["response"].as_str().unwrap().is_empty());
        let reply = std::fs::read_to_string(project.path().join("reply.txt")).unwrap();
        assert_eq!(reply.trim(), "heron");
        assert!(manager.stop(&gui_id).await.unwrap());
        let exit = timeout(Duration::from_secs(10), async {
            loop {
                let (channel, payload) = incoming.recv().await.unwrap();
                if channel == "exit" {
                    return payload;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(exit["code"], 0);
    }
}
