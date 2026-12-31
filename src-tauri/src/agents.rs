//! The external agents Studio can run, where they are installed, and how to start them.
//!
//! Commands come only from the fixed list below. The UI names an agent by id and can never supply
//! a program or arguments, so script running in the webview cannot turn this into "run anything".

use crate::amplifier_home;
use serde::Serialize;
use std::{
    env,
    ffi::OsString,
    io::IsTerminal,
    path::{Path, PathBuf},
    process::Stdio,
    sync::OnceLock,
    time::Duration,
};
use tokio::{process::Command, sync::Mutex, time::timeout};

const INSTALL_TIMEOUT: Duration = Duration::from_secs(300);
const SHELL_TIMEOUT: Duration = Duration::from_secs(5);

/// A small npm package that lets an agent without built-in ACP support speak it.
#[derive(Debug)]
struct Adapter {
    package: &'static str,
    version: &'static str,
    program: &'static str,
    /// Tells the adapter to use the installed agent, so its own large copy is not downloaded.
    executable_env: &'static str,
}

#[derive(Debug)]
pub struct AgentSpec {
    pub id: &'static str,
    pub name: &'static str,
    maker: &'static str,
    program: &'static str,
    args: &'static [&'static str],
    adapter: Option<Adapter>,
    /// What to run in a terminal to sign in.
    pub sign_in: &'static str,
    website: &'static str,
}

const AGENTS: &[AgentSpec] = &[
    AgentSpec {
        id: "claude",
        name: "Claude",
        maker: "Anthropic",
        program: "claude",
        args: &[],
        adapter: Some(Adapter {
            package: "@agentclientprotocol/claude-agent-acp",
            version: "0.120.1",
            program: "claude-agent-acp",
            executable_env: "CLAUDE_CODE_EXECUTABLE",
        }),
        sign_in: "claude auth login",
        website: "claude.com/claude-code",
    },
    AgentSpec {
        id: "codex",
        name: "Codex",
        maker: "OpenAI",
        program: "codex",
        args: &[],
        adapter: Some(Adapter {
            package: "@agentclientprotocol/codex-acp",
            version: "2.18.0",
            program: "codex-acp",
            executable_env: "CODEX_PATH",
        }),
        sign_in: "codex login",
        website: "developers.openai.com/codex",
    },
    AgentSpec {
        id: "gemini",
        name: "Gemini",
        maker: "Google",
        program: "gemini",
        args: &["--acp"],
        adapter: None,
        sign_in: "gemini",
        website: "geminicli.com",
    },
    AgentSpec {
        id: "copilot",
        name: "GitHub Copilot",
        maker: "GitHub",
        program: "copilot",
        args: &["--acp"],
        adapter: None,
        sign_in: "copilot login",
        website: "github.com/features/copilot/cli",
    },
    AgentSpec {
        id: "opencode",
        name: "OpenCode",
        maker: "Open source",
        program: "opencode",
        args: &["acp"],
        adapter: None,
        sign_in: "opencode auth login",
        website: "opencode.ai",
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentState {
    Ready,
    /// The agent is installed; Studio's connector for it is not.
    NeedsConnector,
    NotInstalled,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStatus {
    pub id: &'static str,
    pub name: &'static str,
    pub maker: &'static str,
    pub state: AgentState,
    pub sign_in: &'static str,
    pub website: &'static str,
    /// Where the agent was found.
    pub path: Option<String>,
    /// The package Studio would install, so the user can see it before agreeing.
    pub connector: Option<String>,
}

#[derive(Debug)]
pub struct AgentCommand {
    pub spec: &'static AgentSpec,
    pub program: PathBuf,
    pub path: OsString,
    pub env: Vec<(&'static str, PathBuf)>,
}

impl AgentCommand {
    pub fn args(&self) -> &'static [&'static str] {
        self.spec.args
    }
}

fn find(id: &str) -> Result<&'static AgentSpec, String> {
    AGENTS
        .iter()
        .find(|agent| agent.id == id)
        .ok_or_else(|| "Studio does not know that agent".to_owned())
}

fn connectors_dir() -> PathBuf {
    amplifier_home::amplifier_home()
        .join("studio")
        .join("agents")
}

impl Adapter {
    fn dir(&self, root: &Path) -> PathBuf {
        root.join(format!("{}-{}", self.program, self.version))
    }

    fn executable(&self, root: &Path) -> Option<PathBuf> {
        find_program(
            self.program,
            &[self.dir(root).join("node_modules").join(".bin")],
        )
    }

    fn requirement(&self) -> String {
        format!("{}@{}", self.package, self.version)
    }
}

pub async fn list() -> Vec<AgentStatus> {
    let directories = search_directories().await;
    let root = connectors_dir();
    AGENTS
        .iter()
        .map(|agent| status(agent, directories, &root))
        .collect()
}

fn status(agent: &'static AgentSpec, directories: &[PathBuf], root: &Path) -> AgentStatus {
    let found = find_program(agent.program, directories);
    let connector_missing = agent
        .adapter
        .as_ref()
        .is_some_and(|adapter| adapter.executable(root).is_none());
    AgentStatus {
        id: agent.id,
        name: agent.name,
        maker: agent.maker,
        state: match (&found, connector_missing) {
            (None, _) => AgentState::NotInstalled,
            (Some(_), true) => AgentState::NeedsConnector,
            (Some(_), false) => AgentState::Ready,
        },
        sign_in: agent.sign_in,
        website: agent.website,
        path: found.map(|path| path.display().to_string()),
        connector: agent.adapter.as_ref().map(Adapter::requirement),
    }
}

/// Resolve an agent id to the exact program to start.
pub async fn command(id: &str) -> Result<AgentCommand, String> {
    let agent = find(id)?;
    let directories = search_directories().await;
    resolve(agent, directories, &connectors_dir())
}

fn resolve(
    agent: &'static AgentSpec,
    directories: &[PathBuf],
    root: &Path,
) -> Result<AgentCommand, String> {
    let installed = find_program(agent.program, directories).ok_or_else(|| {
        format!(
            "{} is not installed on this computer. Get it from {}.",
            agent.name, agent.website
        )
    })?;
    let path = env::join_paths(directories).map_err(|error| {
        format!(
            "Could not build the search path for {}: {error}",
            agent.name
        )
    })?;
    let (program, env) = match &agent.adapter {
        None => (installed, Vec::new()),
        Some(adapter) => {
            let program = adapter.executable(root).ok_or_else(|| {
                format!(
                    "{} needs its connector first. Open Settings, then Agents.",
                    agent.name
                )
            })?;
            (program, vec![(adapter.executable_env, installed)])
        }
    };
    Ok(AgentCommand {
        spec: agent,
        program,
        path,
        env,
    })
}

/// Install an agent's connector. Only ever called because the user asked for it.
pub async fn install(id: &str) -> Result<Vec<AgentStatus>, String> {
    static INSTALLING: Mutex<()> = Mutex::const_new(());
    let _guard = INSTALLING.lock().await;

    let agent = find(id)?;
    let Some(adapter) = &agent.adapter else {
        return Err(format!("{} does not need a connector", agent.name));
    };
    let root = connectors_dir();
    if adapter.executable(&root).is_some() {
        return Ok(list().await);
    }
    let directories = search_directories().await;
    let npm = find_program("npm", directories).ok_or_else(|| {
        format!(
            "The {} connector needs Node.js, which was not found. Install it from nodejs.org.",
            agent.name
        )
    })?;
    amplifier_home::create_private_dir(&root)?;
    // Install beside the final location and rename, so an interrupted download is never mistaken
    // for a working connector.
    let staging = root.join(format!(".installing-{}-{}", agent.id, std::process::id()));
    remove_dir(&staging)?;
    amplifier_home::create_private_dir(&staging)?;
    let result = run_npm(&npm, adapter, &staging, directories).await;
    let result = result.and_then(|()| {
        find_program(
            adapter.program,
            &[staging.join("node_modules").join(".bin")],
        )
        .ok_or_else(|| "npm finished without installing the connector".to_owned())?;
        let target = adapter.dir(&root);
        remove_dir(&target)?;
        std::fs::rename(&staging, &target)
            .map_err(|error| format!("could not save the connector: {error}"))
    });
    if let Err(error) = result {
        let _ = remove_dir(&staging);
        return Err(format!(
            "Could not install the {} connector: {error}",
            agent.name
        ));
    }
    Ok(list().await)
}

async fn run_npm(
    npm: &Path,
    adapter: &Adapter,
    directory: &Path,
    directories: &[PathBuf],
) -> Result<(), String> {
    let path = env::join_paths(directories).map_err(|error| error.to_string())?;
    let output = Command::new(npm)
        .arg("install")
        .arg("--prefix")
        .arg(directory)
        // The optional packages are full copies of the agent, which is already installed.
        .args([
            "--omit=optional",
            "--ignore-scripts",
            "--no-audit",
            "--no-fund",
        ])
        .arg(adapter.requirement())
        .current_dir(directory)
        .env("PATH", path)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = timeout(INSTALL_TIMEOUT, output)
        .await
        .map_err(|_| "the download took longer than five minutes".to_owned())?
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines: Vec<_> = stderr
        .lines()
        .filter(|line| line.starts_with("npm error") && !line.contains("complete log"))
        .take(4)
        .map(|line| line.trim_start_matches("npm error").trim())
        .filter(|line| !line.is_empty())
        .collect();
    Err(if lines.is_empty() {
        "npm reported a failure without details".to_owned()
    } else {
        lines.join(" ")
    })
}

fn remove_dir(path: &Path) -> Result<(), String> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("could not clear {}: {error}", path.display()))
        }
        _ => Ok(()),
    }
}

fn find_program(name: &str, directories: &[PathBuf]) -> Option<PathBuf> {
    let suffixes: &[&str] = if cfg!(target_os = "windows") {
        &[".exe", ".cmd"]
    } else {
        &[""]
    };
    directories
        .iter()
        .flat_map(|directory| {
            suffixes
                .iter()
                .map(move |suffix| directory.join(format!("{name}{suffix}")))
        })
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    path.is_file()
}

/// Every place an agent, or the Node.js it runs on, may be installed.
///
/// An app opened from Finder does not get the PATH a terminal has, and version managers add
/// theirs in shell startup files. Asking the user's own shell once is the only general answer.
async fn search_directories() -> &'static [PathBuf] {
    static DIRECTORIES: OnceLock<Vec<PathBuf>> = OnceLock::new();
    if let Some(directories) = DIRECTORIES.get() {
        return directories;
    }
    let shell = login_shell_path().await;
    DIRECTORIES.get_or_init(|| {
        combine_directories(env::var_os("PATH"), shell, dirs::home_dir().as_deref())
    })
}

fn combine_directories(
    inherited: Option<OsString>,
    shell: Option<OsString>,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut directories: Vec<PathBuf> = Vec::new();
    let known = home
        .into_iter()
        .flat_map(|home| {
            [
                ".local/bin",
                ".opencode/bin",
                ".bun/bin",
                ".volta/bin",
                ".npm-global/bin",
                ".nodenv/shims",
                ".asdf/shims",
                ".local/share/mise/shims",
                "AppData/Roaming/npm",
            ]
            .map(|directory| home.join(directory))
        })
        .chain(
            [
                "/opt/homebrew/bin",
                "/usr/local/bin",
                "/usr/bin",
                "/bin",
                "/usr/sbin",
                "/sbin",
            ]
            .into_iter()
            .map(PathBuf::from),
        );
    let from = |value: &Option<OsString>| -> Vec<PathBuf> {
        value
            .as_ref()
            .map(|value| env::split_paths(value).collect())
            .unwrap_or_default()
    };
    for directory in from(&shell)
        .into_iter()
        .chain(from(&inherited))
        .chain(known)
    {
        // A relative entry would resolve inside the project the agent works on.
        if directory.is_absolute() && !directories.contains(&directory) {
            directories.push(directory);
        }
    }
    directories
}

async fn login_shell_path() -> Option<OsString> {
    // Started from a terminal, Studio already has the full PATH, and an interactive shell could
    // disturb that terminal.
    if cfg!(target_os = "windows") || cfg!(test) || std::io::stdin().is_terminal() {
        return None;
    }
    let shell = env::var_os("SHELL").map(PathBuf::from)?;
    let name = shell.file_name()?.to_str()?;
    if !["zsh", "bash"].contains(&name) {
        return None;
    }
    const MARKER: &str = "__STUDIO_PATH__";
    let output = Command::new(&shell)
        .args(["-ilc", &format!("printf '{MARKER}%s{MARKER}' \"$PATH\"")])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = timeout(SHELL_TIMEOUT, output).await.ok()?.ok()?;
    let printed = String::from_utf8(output.stdout).ok()?;
    let path = printed.split(MARKER).nth(1)?;
    (!path.is_empty()).then(|| OsString::from(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(id: &str) -> &'static AgentSpec {
        find(id).unwrap()
    }

    #[cfg(unix)]
    fn program(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn only_listed_agents_can_run() {
        assert!(find("/bin/sh").is_err());
        assert!(find("claude --dangerous").is_err());
        assert_eq!(AGENTS.len(), 5);
    }

    #[cfg(unix)]
    #[test]
    fn an_agent_moves_from_missing_to_needing_its_connector_to_ready() {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join("bin");
        let root = home.path().join("agents");
        let directories = [bin.clone()];
        let claude = agent("claude");

        assert_eq!(
            status(claude, &directories, &root).state,
            AgentState::NotInstalled
        );
        assert!(resolve(claude, &directories, &root)
            .unwrap_err()
            .contains("not installed"));

        program(&bin.join("claude"));
        assert_eq!(
            status(claude, &directories, &root).state,
            AgentState::NeedsConnector
        );
        assert!(resolve(claude, &directories, &root)
            .unwrap_err()
            .contains("Settings"));

        let connector = root.join("claude-agent-acp-0.120.1/node_modules/.bin/claude-agent-acp");
        program(&connector);
        assert_eq!(status(claude, &directories, &root).state, AgentState::Ready);
        let command = resolve(claude, &directories, &root).unwrap();
        assert_eq!(command.program, connector);
        assert_eq!(
            command.env,
            [("CLAUDE_CODE_EXECUTABLE", bin.join("claude"))]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_run_is_not_an_agent() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("gemini"), "notes").unwrap();
        assert_eq!(find_program("gemini", &[home.path().to_owned()]), None);
    }

    #[cfg(unix)]
    #[test]
    fn search_order_is_shell_then_inherited_then_known_without_relative_entries() {
        let directories = combine_directories(
            Some("/usr/bin:.:tools".into()),
            Some("/shell/bin:/usr/bin".into()),
            Some(Path::new("/home/me")),
        );
        assert_eq!(directories[0], Path::new("/shell/bin"));
        assert_eq!(directories[1], Path::new("/usr/bin"));
        assert_eq!(directories[2], Path::new("/home/me/.local/bin"));
        assert!(directories.iter().all(|directory| directory.is_absolute()));
    }

    /// Downloads both connectors into `AMPLIFIER_HOME`, so it is opt-in:
    /// `AMPLIFIER_HOME=/tmp/x cargo test --lib live_connectors -- --ignored`
    #[tokio::test]
    #[ignore = "downloads packages from npm"]
    async fn live_connectors_install_once_and_become_ready() {
        for id in ["claude", "codex"] {
            let agents = install(id).await.unwrap();
            let agent = agents.iter().find(|agent| agent.id == id).unwrap();
            assert_eq!(agent.state, AgentState::Ready);
            install(id).await.unwrap();
        }
        let leftovers = std::fs::read_dir(connectors_dir())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with('.'))
            .count();
        assert_eq!(leftovers, 0);
        assert!(install("gemini").await.is_err());
    }
}
