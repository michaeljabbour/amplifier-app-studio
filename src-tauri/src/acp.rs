//! Translates between Studio's session protocol and the Agent Client Protocol (ACP) v1.
//!
//! An external agent (Claude, Codex, Gemini, ...) speaks JSON-RPC over stdio. Studio's UI speaks
//! the Amplifier runtime's operations and records. This module maps one to the other, so the
//! conversation, approval and activity screens work unchanged. It performs no I/O: every call
//! returns the records to show and the lines to write, which keeps the mapping testable.

use serde_json::{json, Map, Value};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
};

const PROTOCOL_VERSION: u64 = 1;
const AUTH_REQUIRED: i64 = -32000;
const METHOD_NOT_FOUND: i64 = -32601;
const MAX_TOOL_TEXT: usize = 20_000;
const MAX_QUEUED: usize = 32;

#[derive(Debug, Default)]
pub struct Output {
    /// Records for the UI, in order.
    pub records: Vec<Value>,
    /// JSON-RPC messages for the agent, in order.
    pub writes: Vec<Value>,
    /// The session could not start; the process should be closed and this shown to the user.
    pub failure: Option<String>,
}

impl Output {
    fn event(&mut self, event: Value) {
        self.records
            .push(json!({ "type": "runtime.event", "event": event }));
    }
}

#[derive(Debug, Clone)]
enum Request {
    Initialize,
    NewSession,
    Prompt,
    Model(String),
    Mode(String),
    Effort,
}

#[derive(Debug, Clone, PartialEq)]
struct Choice {
    id: String,
    name: String,
    description: String,
}

/// A setting the agent offers. `config_id` is set when it is a session config option, and absent
/// when the agent uses the older dedicated model/mode methods.
#[derive(Debug, Clone, Default)]
struct Setting {
    config_id: Option<String>,
    choices: Vec<Choice>,
    current: String,
}

impl Setting {
    fn current_name(&self) -> &str {
        self.choices
            .iter()
            .find(|choice| choice.id == self.current)
            .map_or(self.current.as_str(), |choice| choice.name.as_str())
    }

    fn by_name(&self, name: &str) -> Option<&Choice> {
        self.choices.iter().find(|choice| choice.name == name)
    }
}

#[derive(Debug, Default)]
struct Tool {
    fields: Map<String, Value>,
    streamed_output: String,
    announced: bool,
    settled: bool,
}

#[derive(Debug)]
struct Permission {
    ticket: String,
    rpc_id: Value,
    prompt: String,
    tool_call_id: String,
    /// Label shown to the user, option id, and whether it rejects.
    options: Vec<(String, String, bool)>,
}

#[derive(Debug)]
struct QueuedPrompt {
    text: String,
    blocks: Vec<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum StreamKind {
    Text,
    Thinking,
}

impl StreamKind {
    fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Thinking => "thinking",
        }
    }
}

#[derive(Debug)]
struct OpenStream {
    kind: StreamKind,
    message_id: Option<String>,
    index: u64,
    text: String,
}

pub struct AcpSession {
    agent: String,
    sign_in: String,
    project_dir: PathBuf,
    next_request: u64,
    requests: HashMap<u64, Request>,
    session_id: Option<String>,
    accepts_images: bool,
    models: Setting,
    modes: Setting,
    efforts: Setting,
    turn: u64,
    active: bool,
    cancelling: bool,
    queue: VecDeque<QueuedPrompt>,
    stream: Option<OpenStream>,
    next_stream: u64,
    /// Finished answer text since the last tool call, which is the turn's final response.
    response: Vec<String>,
    tools: HashMap<String, Tool>,
    tool_order: Vec<String>,
    permissions: VecDeque<Permission>,
    next_ticket: u64,
    next_plan: u64,
    context_used: u64,
    context_size: u64,
    cost_usd: Option<f64>,
}

impl AcpSession {
    pub fn new(agent: &str, sign_in: &str, project_dir: PathBuf) -> Self {
        Self {
            agent: agent.to_owned(),
            sign_in: sign_in.to_owned(),
            project_dir,
            next_request: 0,
            requests: HashMap::new(),
            session_id: None,
            accepts_images: false,
            models: Setting::default(),
            modes: Setting::default(),
            efforts: Setting::default(),
            turn: 0,
            active: false,
            cancelling: false,
            queue: VecDeque::new(),
            stream: None,
            next_stream: 0,
            response: Vec::new(),
            tools: HashMap::new(),
            tool_order: Vec::new(),
            permissions: VecDeque::new(),
            next_ticket: 1,
            next_plan: 1,
            context_used: 0,
            context_size: 0,
            cost_usd: None,
        }
    }

    /// First message to the agent.
    pub fn start(&mut self) -> Output {
        let mut out = Output::default();
        out.records.push(json!({
            "type": "boot.progress", "action": "starting", "detail": self.agent,
        }));
        self.request(
            &mut out,
            Request::Initialize,
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                // Studio offers no file or terminal access of its own, so the agent uses its own
                // tools under its own permission rules.
                "clientCapabilities": {
                    "fs": { "readTextFile": false, "writeTextFile": false },
                    "terminal": false,
                },
                "clientInfo": {
                    "name": "amplifier-studio",
                    "title": "Amplifier Studio",
                    "version": env!("CARGO_PKG_VERSION"),
                },
            }),
        );
        out
    }

    /// Messages that end a session cleanly before its input is closed.
    pub fn shutdown(&mut self) -> Vec<Value> {
        let mut out = Output::default();
        if self.active {
            self.cancel(&mut out);
        }
        out.writes
    }

    // ---- Studio -> agent -------------------------------------------------------------------

    pub fn on_op(&mut self, op: &Value) -> Output {
        let mut out = Output::default();
        match text(op, "op") {
            "submit" | "steer" => self.submit(&mut out, op),
            "interrupt" => {
                if self.active {
                    self.cancel(&mut out);
                    out.event(json!({ "kind": "cancel_requested" }));
                }
                out.records.push(self.status());
            }
            "approve" => self.approve(&mut out, text(op, "ticket_id"), text(op, "choice")),
            "runtime.capabilities" => out.records.push(self.capabilities()),
            "session.status" => out.records.push(self.status()),
            "context.get" => out.records.push(self.context()),
            "modes.get" => out.records.push(self.mode_state(None)),
            "modes.set" => self.set_mode(&mut out, op),
            "model.set" => self.set_model(&mut out, text(op, "model")),
            "effort.get" => {
                if !self.efforts.choices.is_empty() {
                    out.records.push(self.effort_state(None));
                }
            }
            "effort.set" => self.set_effort(&mut out, text(op, "effort")),
            "effort.cycle" => {
                let choices = &self.efforts.choices;
                if !choices.is_empty() {
                    let next = choices
                        .iter()
                        .position(|choice| choice.id == self.efforts.current)
                        .map_or(0, |index| (index + 1) % choices.len());
                    let name = choices[next].name.clone();
                    self.set_effort(&mut out, &name);
                }
            }
            // Studio asks every session for these; an external agent has neither.
            "goal.status" | "history.replay" => {}
            _ => self.notice(
                &mut out,
                "warning",
                format!("{} does not support that control.", self.agent),
            ),
        }
        out
    }

    fn submit(&mut self, out: &mut Output, op: &Value) {
        let prompt = text(op, "text").to_owned();
        if self.session_id.is_none() {
            out.records.push(json!({
                "type": "error", "error": format!("{} is still starting. Try again in a moment.", self.agent),
            }));
            return;
        }
        let mut blocks = vec![json!({ "type": "text", "text": prompt })];
        let images = op.get("attachments").and_then(Value::as_array);
        if let Some(images) = images.filter(|images| !images.is_empty()) {
            if self.accepts_images {
                blocks.extend(images.iter().map(|image| {
                    json!({
                        "type": "image",
                        "mimeType": text(image, "media_type"),
                        "data": text(image, "data"),
                    })
                }));
            } else {
                self.notice(
                    out,
                    "warning",
                    format!(
                        "{} cannot read images, so only the text was sent.",
                        self.agent
                    ),
                );
            }
        }
        let queued = QueuedPrompt {
            text: prompt,
            blocks,
        };
        if !self.active {
            self.begin_turn(out, vec![queued]);
        } else if self.queue.len() < MAX_QUEUED {
            // ACP v1 has no way to steer a running turn, so the message follows it.
            self.queue.push_back(queued);
        } else {
            self.notice(
                out,
                "warning",
                format!("{MAX_QUEUED} messages are already waiting. That one was not sent."),
            );
        }
    }

    fn begin_turn(&mut self, out: &mut Output, prompts: Vec<QueuedPrompt>) {
        let Some(session_id) = self.session_id.clone() else {
            return;
        };
        self.turn += 1;
        self.active = true;
        self.cancelling = false;
        self.response.clear();
        self.stream = None;
        self.tools.clear();
        self.tool_order.clear();
        let mut blocks = Vec::new();
        for prompt in prompts {
            out.event(json!({
                "kind": "prompt_submit", "session_id": session_id, "prompt": prompt.text,
            }));
            blocks.extend(prompt.blocks);
        }
        out.event(json!({ "kind": "execution_start", "session_id": session_id }));
        self.request(
            out,
            Request::Prompt,
            "session/prompt",
            json!({ "sessionId": session_id, "prompt": blocks }),
        );
    }

    fn cancel(&mut self, out: &mut Output) {
        self.cancelling = true;
        self.queue.clear();
        for permission in self.permissions.drain(..) {
            out.writes.push(json!({
                "jsonrpc": "2.0", "id": permission.rpc_id,
                "result": { "outcome": { "outcome": "cancelled" } },
            }));
        }
        out.writes.push(json!({
            "jsonrpc": "2.0", "method": "session/cancel",
            "params": { "sessionId": self.session_id },
        }));
    }

    fn approve(&mut self, out: &mut Output, ticket: &str, choice: &str) {
        let selected = self
            .permissions
            .front()
            .filter(|permission| permission.ticket == ticket)
            .map(|permission| {
                permission
                    .options
                    .iter()
                    .find(|(label, _, _)| label == choice)
                    .or_else(|| {
                        // Studio adds its own Deny button when no option is called that.
                        choice
                            .eq_ignore_ascii_case("deny")
                            .then(|| permission.options.iter().find(|(_, _, rejects)| *rejects))
                            .flatten()
                    })
                    .cloned()
            });
        let selected = match selected {
            None => {
                out.records.push(json!({
                    "type": "approval.result", "ok": false, "ticket_id": ticket,
                    "error": "that request is no longer waiting for an answer",
                }));
                return;
            }
            Some(None) if !choice.eq_ignore_ascii_case("deny") => {
                out.records.push(json!({
                    "type": "approval.result", "ok": false, "ticket_id": ticket,
                    "error": format!("{choice} is not one of the choices"),
                }));
                return;
            }
            Some(selected) => selected,
        };
        let Some(permission) = self.permissions.pop_front() else {
            return;
        };
        // No reject option exists: cancelling the request is ACP's only remaining way to say no.
        let (outcome, rejected) = match &selected {
            Some((_, id, rejects)) => (json!({ "outcome": "selected", "optionId": id }), *rejects),
            None => (json!({ "outcome": "cancelled" }), true),
        };
        out.writes.push(json!({
            "jsonrpc": "2.0", "id": permission.rpc_id, "result": { "outcome": outcome },
        }));
        if rejected {
            out.event(json!({
                "kind": "approval_denied", "ticket_id": ticket,
                "continuation": format!("Denied: {}", permission.prompt),
            }));
        } else {
            out.event(json!({
                "kind": "approval_granted", "ticket_id": ticket,
                "choice": choice, "prompt": permission.prompt,
            }));
        }
        self.ask_next_permission(out);
    }

    fn set_model(&mut self, out: &mut Output, model: &str) {
        if !self.models.choices.iter().any(|choice| choice.id == model) {
            out.records.push(json!({
                "type": "model.state", "ok": false,
                "detail": format!("{} does not offer that model.", self.agent),
            }));
            return;
        }
        let config_id = self.models.config_id.clone();
        self.set_option(
            out,
            Request::Model(model.to_owned()),
            config_id,
            ("session/set_model", "modelId"),
            model,
        );
    }

    fn set_mode(&mut self, out: &mut Output, op: &Value) {
        let name = op
            .get("names")
            .and_then(Value::as_array)
            .and_then(|names| names.first())
            .and_then(Value::as_str);
        // An agent always has a mode, so clearing the selection keeps the current one.
        let Some(name) = name else {
            out.records.push(self.mode_state(None));
            return;
        };
        let Some(id) = self.modes.by_name(name).map(|choice| choice.id.clone()) else {
            let error = format!("{} does not offer that mode.", self.agent);
            out.records.push(self.mode_state(Some(&error)));
            return;
        };
        let config_id = self.modes.config_id.clone();
        self.set_option(
            out,
            Request::Mode(id.clone()),
            config_id,
            ("session/set_mode", "modeId"),
            &id,
        );
    }

    fn set_effort(&mut self, out: &mut Output, name: &str) {
        let target = self.efforts.by_name(name).map(|choice| choice.id.clone());
        let (Some(id), Some(config_id)) = (target, self.efforts.config_id.clone()) else {
            let error = format!("{} does not offer that effort level.", self.agent);
            out.records.push(self.effort_state(Some(&error)));
            return;
        };
        self.set_option(out, Request::Effort, Some(config_id), ("", ""), &id);
    }

    fn set_option(
        &mut self,
        out: &mut Output,
        request: Request,
        config_id: Option<String>,
        legacy: (&str, &str),
        value: &str,
    ) {
        let session_id = self.session_id.clone();
        match config_id {
            Some(config_id) => self.request(
                out,
                request,
                "session/set_config_option",
                json!({ "sessionId": session_id, "configId": config_id, "value": value }),
            ),
            None => {
                let (method, key) = legacy;
                self.request(
                    out,
                    request,
                    method,
                    json!({ "sessionId": session_id, key: value }),
                );
            }
        }
    }

    // ---- Agent -> Studio -------------------------------------------------------------------

    pub fn on_message(&mut self, message: &Value) -> Output {
        let mut out = Output::default();
        let method = message.get("method").and_then(Value::as_str);
        let id = message.get("id").filter(|id| !id.is_null());
        match (method, id) {
            (Some("session/request_permission"), Some(id)) => {
                self.permission_requested(&mut out, id, &message["params"]);
            }
            (Some(_), Some(id)) => out.writes.push(json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": METHOD_NOT_FOUND, "message": "Amplifier Studio does not provide this method" },
            })),
            (Some("session/update"), None) => {
                let params = &message["params"];
                // Some agents also report their own sub-sessions here.
                if self.session_id.as_deref() == params["sessionId"].as_str() {
                    self.update(&mut out, &params["update"]);
                }
            }
            (Some(_), None) => {}
            (None, Some(id)) => {
                if let Some(request) = id.as_u64().and_then(|id| self.requests.remove(&id)) {
                    self.answered(&mut out, request, message);
                }
            }
            (None, None) => {}
        }
        out
    }

    fn answered(&mut self, out: &mut Output, request: Request, message: &Value) {
        let error = message.get("error").filter(|error| !error.is_null());
        let result = &message["result"];
        match (request, error) {
            (Request::Initialize | Request::NewSession, Some(error)) => {
                out.failure = Some(self.explain(error));
            }
            (Request::Initialize, None) => {
                let version = result["protocolVersion"].as_u64();
                if version != Some(PROTOCOL_VERSION) {
                    out.failure = Some(format!(
                        "This version of {} uses a protocol Studio does not support yet.",
                        self.agent
                    ));
                    return;
                }
                self.accepts_images =
                    result["agentCapabilities"]["promptCapabilities"]["image"] == json!(true);
                out.records.push(json!({
                    "type": "boot.progress", "action": "opening_session", "detail": self.agent,
                }));
                let params = json!({ "cwd": self.project_dir, "mcpServers": [] });
                self.request(out, Request::NewSession, "session/new", params);
            }
            (Request::NewSession, None) => {
                let Some(session_id) = result["sessionId"].as_str() else {
                    out.failure = Some(format!("{} did not open a session.", self.agent));
                    return;
                };
                self.session_id = Some(session_id.to_owned());
                self.read_settings(result);
                out.records.push(self.model_list());
                out.records.push(json!({
                    "type": "session.started", "session_id": session_id,
                    "model": self.model_label(), "bundle": self.agent,
                }));
            }
            (Request::Prompt, error) => self.finish_turn(out, result, error),
            (Request::Model(model), None) => {
                self.models.current = model;
                self.read_settings(result);
                out.records.push(
                    json!({ "type": "model.state", "ok": true, "model": self.model_label() }),
                );
                self.push_settings(out);
            }
            (Request::Model(_), Some(error)) => out.records.push(json!({
                "type": "model.state", "ok": false, "detail": self.explain(error),
            })),
            (Request::Mode(mode), None) => {
                self.modes.current = mode;
                self.read_settings(result);
                self.push_settings(out);
            }
            (Request::Mode(_), Some(error)) => {
                let error = self.explain(error);
                out.records.push(self.mode_state(Some(&error)));
            }
            (Request::Effort, None) => {
                self.read_settings(result);
                self.push_settings(out);
            }
            (Request::Effort, Some(error)) => {
                let error = self.explain(error);
                out.records.push(self.effort_state(Some(&error)));
            }
        }
    }

    fn update(&mut self, out: &mut Output, update: &Value) {
        match text(update, "sessionUpdate") {
            "agent_message_chunk" => self.stream_chunk(out, StreamKind::Text, update),
            "agent_thought_chunk" => self.stream_chunk(out, StreamKind::Thinking, update),
            "tool_call" | "tool_call_update" => self.tool_changed(out, update),
            "plan" => self.plan_changed(out, update),
            "usage_update" => {
                self.context_used = update["used"].as_u64().unwrap_or(self.context_used);
                self.context_size = update["size"].as_u64().unwrap_or(self.context_size);
                if update["cost"]["currency"] == "USD" {
                    self.cost_usd = update["cost"]["amount"].as_f64().or(self.cost_usd);
                }
                out.records.push(self.context());
            }
            "config_option_update" => {
                self.read_settings(update);
                self.push_settings(out);
            }
            "current_mode_update" => {
                if let Some(mode) = update["currentModeId"].as_str() {
                    self.modes.current = mode.to_owned();
                    out.records.push(self.mode_state(None));
                }
            }
            _ => {}
        }
    }

    fn stream_chunk(&mut self, out: &mut Output, kind: StreamKind, update: &Value) {
        // Late chunks after a turn has ended have no turn to belong to.
        let chunk = text(&update["content"], "text");
        if !self.active || chunk.is_empty() {
            return;
        }
        let message_id = update["messageId"].as_str().map(str::to_owned);
        let continues = self
            .stream
            .as_ref()
            .is_some_and(|open| open.kind == kind && open.message_id == message_id);
        if !continues {
            self.close_stream(out);
            self.stream = Some(OpenStream {
                kind,
                message_id,
                index: self.next_stream,
                text: String::new(),
            });
            self.next_stream += 1;
            self.stream_event(out, "stream_block_start", None);
        }
        if let Some(open) = self.stream.as_mut() {
            open.text.push_str(chunk);
        }
        self.stream_event(out, "stream_block_delta", Some(chunk));
    }

    fn stream_event(&self, out: &mut Output, kind: &str, delta: Option<&str>) {
        if let Some(open) = &self.stream {
            out.event(json!({
                "kind": kind, "session_id": self.session_id,
                "request_id": format!("turn-{}", self.turn),
                "block_index": open.index, "block_type": open.kind.name(),
                "text": delta,
            }));
        }
    }

    /// Turn the live text into a permanent block.
    fn close_stream(&mut self, out: &mut Output) {
        self.stream_event(out, "stream_block_end", None);
        let Some(open) = self.stream.take() else {
            return;
        };
        let content = open.text.trim();
        if content.is_empty() {
            return;
        }
        let name = open.kind.name();
        if open.kind == StreamKind::Thinking {
            self.response.clear();
            out.event(json!({
                "kind": "content_block_start", "session_id": self.session_id, "block_type": name,
            }));
        } else {
            self.response.push(content.to_owned());
        }
        out.event(json!({
            "kind": "content_block_end", "session_id": self.session_id, "block_type": name,
            "block": { "type": name, name: content },
        }));
    }

    fn tool_changed(&mut self, out: &mut Output, update: &Value) {
        let (Some(id), Some(changes)) = (update["toolCallId"].as_str(), update.as_object()) else {
            return;
        };
        if !self.tools.contains_key(id) {
            self.tool_order.push(id.to_owned());
        }
        let tool = self.tools.entry(id.to_owned()).or_default();
        for (key, value) in changes {
            if !value.is_null() && key != "_meta" && key != "sessionUpdate" {
                tool.fields.insert(key.clone(), value.clone());
            }
        }
        // Codex reports command output outside the standard fields.
        if let Some(delta) = update["_meta"]["terminal_output_delta"]["data"].as_str() {
            if tool.streamed_output.len() < MAX_TOOL_TEXT {
                tool.streamed_output.push_str(delta);
            }
        }
        let status = tool_text(tool, "status").to_owned();
        // An agent can announce a call before it knows the target. Waiting for something to show
        // avoids an activity row that never says what it did.
        let ready = !matches!(status.as_str(), "" | "pending") || !tool_input(tool).is_empty();
        if ready {
            self.announce_tool(out, id);
        }
        match status.as_str() {
            "completed" => self.settle_tool(out, id, None),
            "failed" => {
                let message = self
                    .tools
                    .get(id)
                    .map(tool_output)
                    .filter(|message| !message.is_empty())
                    .unwrap_or_else(|| "The tool reported a failure".to_owned());
                self.settle_tool(out, id, Some(message));
            }
            _ => {}
        }
    }

    fn announce_tool(&mut self, out: &mut Output, id: &str) {
        if self.tools.get(id).is_none_or(|tool| tool.announced) {
            return;
        }
        self.close_stream(out);
        self.response.clear();
        if let Some(tool) = self.tools.get_mut(id) {
            tool.announced = true;
            out.event(json!({
                "kind": "tool_pre", "session_id": self.session_id,
                "tool_name": tool_name(tool), "tool_call_id": id, "tool_input": tool_input(tool),
            }));
        }
    }

    fn settle_tool(&mut self, out: &mut Output, id: &str, error: Option<String>) {
        let Some(tool) = self.tools.get_mut(id).filter(|tool| !tool.settled) else {
            return;
        };
        tool.settled = true;
        let name = tool_name(tool);
        let mut event = json!({
            "session_id": self.session_id, "tool_name": name, "tool_call_id": id,
            "tool_input": tool_input(tool),
        });
        match error {
            Some(message) => {
                event["kind"] = json!("tool_error");
                event["error_message"] = json!(message);
            }
            None => {
                let key = if name == "bash" { "stdout" } else { "text" };
                event["kind"] = json!("tool_post");
                event["result"] = json!({ "success": true, key: tool_output(tool) });
            }
        }
        out.event(event);
    }

    fn plan_changed(&mut self, out: &mut Output, update: &Value) {
        let todos: Vec<Value> = update["entries"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| json!({ "content": entry["content"], "status": entry["status"] }))
            .collect();
        if todos.is_empty() {
            return;
        }
        let id = format!("plan-{}", self.next_plan);
        self.next_plan += 1;
        for kind in ["tool_pre", "tool_post"] {
            out.event(json!({
                "kind": kind, "session_id": self.session_id, "tool_name": "todo",
                "tool_call_id": id, "tool_input": { "todos": todos },
                "result": { "success": true },
            }));
        }
        // The UI drops provisional text at every tool boundary. A plan is not a boundary in the
        // answer, so put the text being written back.
        let written = self.stream.as_ref().map(|open| open.text.clone());
        if let Some(written) = written {
            self.stream_event(out, "stream_block_start", None);
            self.stream_event(out, "stream_block_delta", Some(&written));
        }
    }

    fn permission_requested(&mut self, out: &mut Output, id: &Value, params: &Value) {
        let options = params["options"]
            .as_array()
            .map_or_else(Vec::new, |options| {
                let mut seen: Vec<(String, String, bool)> = Vec::new();
                for option in options {
                    let (id, kind) = (text(option, "optionId"), text(option, "kind"));
                    let name = text(option, "name");
                    let mut label = if name.is_empty() { id } else { name }.to_owned();
                    // Two choices with one label would make "once" and "always" indistinguishable.
                    if seen.iter().any(|(other, _, _)| *other == label) {
                        label = format!("{label} ({})", kind.replace('_', " "));
                    }
                    seen.push((label, id.to_owned(), kind.starts_with("reject")));
                }
                seen
            });
        if self.cancelling || !self.active || options.is_empty() {
            out.writes.push(json!({
                "jsonrpc": "2.0", "id": id, "result": { "outcome": { "outcome": "cancelled" } },
            }));
            return;
        }
        let call = &params["toolCall"];
        let tool_call_id = text(call, "toolCallId").to_owned();
        let mut prompt = String::new();
        if !tool_call_id.is_empty() {
            self.tool_changed(out, call);
            self.announce_tool(out, &tool_call_id);
            if let Some(tool) = self.tools.get(&tool_call_id) {
                prompt = permission_prompt(tool, &self.project_dir);
            }
        }
        if prompt.is_empty() {
            prompt = "use a tool".to_owned();
        }
        let ticket = format!("acp-{}", self.next_ticket);
        self.next_ticket += 1;
        self.permissions.push_back(Permission {
            ticket,
            rpc_id: id.clone(),
            prompt: format!("{} wants to {prompt}", self.agent),
            tool_call_id,
            options,
        });
        if self.permissions.len() == 1 {
            self.ask_next_permission(out);
        }
    }

    /// Studio shows one request at a time, so later ones wait their turn.
    fn ask_next_permission(&self, out: &mut Output) {
        if let Some(mut approval) = self.pending_approval() {
            approval["type"] = json!("approval.required");
            out.records.push(approval);
        }
    }

    fn pending_approval(&self) -> Option<Value> {
        self.permissions.front().map(|permission| {
            json!({
                "ticket_id": permission.ticket, "prompt": permission.prompt,
                "options": permission.options.iter().map(|(label, _, _)| label).collect::<Vec<_>>(),
                "can_refuse": permission.options.iter().any(|(_, _, rejects)| *rejects),
                "session_id": self.session_id, "tool_call_id": permission.tool_call_id,
            })
        })
    }

    fn finish_turn(&mut self, out: &mut Output, result: &Value, error: Option<&Value>) {
        let trailing_thought = self
            .stream
            .as_ref()
            .is_some_and(|open| open.kind == StreamKind::Thinking)
            && !self.response.is_empty();
        if trailing_thought {
            // Keep the answer last: a thought after it would read as an unfinished turn.
            self.stream_event(out, "stream_block_end", None);
            self.stream = None;
        } else {
            self.close_stream(out);
        }
        let cancelled = self.cancelling || result["stopReason"] == "cancelled";
        for id in std::mem::take(&mut self.tool_order) {
            if self
                .tools
                .get(&id)
                .is_some_and(|tool| tool.announced && !tool.settled)
            {
                let reason = if cancelled {
                    "Stopped before it finished"
                } else {
                    "The turn ended without a result for this step"
                };
                self.settle_tool(out, &id, Some(reason.to_owned()));
            }
        }
        self.active = false;
        self.cancelling = false;
        if !self.permissions.is_empty() {
            self.permissions.clear();
            out.records.push(self.status());
        }
        let response = self.response.join("\n\n");

        if let (Some(error), false) = (error, cancelled) {
            let mut message = self.explain(error);
            if !self.queue.is_empty() {
                self.queue.clear();
                message.push_str(" Messages waiting behind this turn were not sent.");
            }
            out.records
                .push(json!({ "type": "error", "error": message }));
            return;
        }
        if cancelled {
            out.event(json!({ "kind": "cancel_completed", "session_id": self.session_id }));
        } else if let Some(reason) = match text(result, "stopReason") {
            "max_tokens" => Some("reached its output limit before finishing"),
            "max_turn_requests" => Some("reached its step limit before finishing"),
            "refusal" => Some("declined to continue"),
            _ => None,
        } {
            self.notice(out, "warning", format!("{} {reason}.", self.agent));
        }
        if !cancelled && !self.queue.is_empty() {
            let waiting: Vec<_> = self.queue.drain(..).collect();
            out.event(json!({
                "kind": "prompt_complete", "session_id": self.session_id, "response": response,
            }));
            out.records
                .push(json!({ "type": "steer.deferred", "count": waiting.len() }));
            self.begin_turn(out, waiting);
            return;
        }
        out.records
            .push(json!({ "type": "turn.completed", "response": response }));
    }

    // ---- State -----------------------------------------------------------------------------

    /// Read models, modes and effort from any message that carries them. Config options replace
    /// the older `models` and `modes` fields when an agent sends both.
    fn read_settings(&mut self, source: &Value) {
        if let Some(models) = source["models"].as_object() {
            self.models = Setting {
                config_id: None,
                choices: choices(&models["availableModels"], "modelId"),
                current: models["currentModelId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            };
        }
        if let Some(modes) = source["modes"].as_object() {
            self.modes = Setting {
                config_id: None,
                choices: choices(&modes["availableModes"], "id"),
                current: modes["currentModeId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            };
        }
        let Some(options) = source["configOptions"].as_array() else {
            return;
        };
        // The list is the agent's complete state: a model without effort levels omits them.
        for setting in [&mut self.models, &mut self.modes, &mut self.efforts] {
            if setting.config_id.is_some() {
                *setting = Setting::default();
            }
        }
        for option in options {
            let target = match text(option, "category") {
                "model" => &mut self.models,
                "mode" => &mut self.modes,
                "thought_level" => &mut self.efforts,
                _ => continue,
            };
            if text(option, "type") != "select" {
                continue;
            }
            *target = Setting {
                config_id: Some(text(option, "id").to_owned()),
                choices: choices(&option["options"], "value"),
                current: text(option, "currentValue").to_owned(),
            };
        }
    }

    fn push_settings(&self, out: &mut Output) {
        out.records.push(self.model_list());
        out.records.push(self.capabilities());
        if !self.modes.choices.is_empty() {
            out.records.push(self.mode_state(None));
        }
        if !self.efforts.choices.is_empty() {
            out.records.push(self.effort_state(None));
        }
    }

    fn model_label(&self) -> &str {
        let name = self.models.current_name();
        if name.is_empty() {
            "Agent default"
        } else {
            name
        }
    }

    fn model_list(&self) -> Value {
        json!({
            "type": "agent.models", "current": self.models.current, "label": self.model_label(),
            "models": self.models.choices.iter().map(|choice| json!({
                "id": choice.id, "name": choice.name, "description": choice.description,
            })).collect::<Vec<_>>(),
        })
    }

    fn mode_state(&self, error: Option<&str>) -> Value {
        json!({
            "type": "modes.state", "ok": error.is_none(), "detail": error, "max_active": 1,
            "active": [self.modes.current_name()],
            "modes": self.modes.choices.iter().map(|choice| json!({
                "name": choice.name, "description": choice.description, "source": self.agent,
            })).collect::<Vec<_>>(),
        })
    }

    fn effort_state(&self, error: Option<&str>) -> Value {
        json!({
            "type": "effort.state", "ok": error.is_none(), "detail": error,
            "effort": self.efforts.current_name(),
            "levels": self.efforts.choices.iter().map(|choice| &choice.name).collect::<Vec<_>>(),
        })
    }

    fn capabilities(&self) -> Value {
        let mut operations = Map::new();
        let mut allow = |name: &str| {
            operations.insert(name.to_owned(), json!({ "permission": "write" }));
        };
        [
            "submit",
            "steer",
            "interrupt",
            "approve",
            "session.status",
            "context.get",
        ]
        .into_iter()
        .for_each(&mut allow);
        if !self.models.choices.is_empty() {
            allow("model.set");
        }
        if !self.modes.choices.is_empty() {
            allow("modes.get");
            allow("modes.set");
        }
        if !self.efforts.choices.is_empty() {
            allow("effort.set");
        }
        json!({
            "type": "runtime.capabilities", "protocol": { "version": PROTOCOL_VERSION },
            "features": [], "operations": operations,
        })
    }

    fn context(&self) -> Value {
        json!({
            "type": "context.state", "context_tokens": self.context_used,
            "context_window": self.context_size, "context_pct": self.context_percent(),
            "cost_usd": self.cost_usd,
        })
    }

    fn context_percent(&self) -> f64 {
        if self.context_size == 0 {
            0.0
        } else {
            self.context_used as f64 * 100.0 / self.context_size as f64
        }
    }

    fn status(&self) -> Value {
        let state = if !self.permissions.is_empty() {
            "awaiting_approval"
        } else if self.active {
            "busy"
        } else {
            "idle"
        };
        json!({
            "type": "session.status", "state": state,
            "turn": { "active": self.active, "queued_steers": self.queue.len() },
            "pending": { "approval": self.pending_approval() },
            "session": { "model": self.model_label(), "bundle": self.agent },
            "context": {
                "context_tokens": self.context_used, "context_window": self.context_size,
                "context_pct": self.context_percent(), "cost_usd": self.cost_usd,
            },
        })
    }

    // ---- Helpers ---------------------------------------------------------------------------

    fn request(&mut self, out: &mut Output, request: Request, method: &str, params: Value) {
        let id = self.next_request;
        self.next_request += 1;
        self.requests.insert(id, request);
        out.writes
            .push(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
    }

    fn notice(&self, out: &mut Output, level: &str, message: String) {
        out.event(json!({ "kind": "notification", "level": level, "message": message }));
    }

    fn explain(&self, error: &Value) -> String {
        let message = text(error, "message");
        let data = &error["data"];
        let detail = data
            .as_str()
            .or_else(|| data["details"].as_str())
            .or_else(|| data["message"].as_str())
            .filter(|detail| !detail.is_empty() && *detail != message);
        let lower = message.to_ascii_lowercase();
        // -32000 is also the generic server error, so the wording has to agree.
        if error["code"].as_i64() == Some(AUTH_REQUIRED)
            && ["auth", "log in", "login", "sign in"]
                .iter()
                .any(|word| lower.contains(word))
        {
            return format!(
                "{} needs you to sign in. Run `{}` in Terminal, then try again.",
                self.agent, self.sign_in
            );
        }
        match (message, detail) {
            ("", None) => format!("{} reported an error without details.", self.agent),
            (message, None) => format!("{}: {message}", self.agent),
            ("" | "Internal error", Some(detail)) => format!("{}: {detail}", self.agent),
            (message, Some(detail)) => format!("{}: {message} ({detail})", self.agent),
        }
    }
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn choices(value: &Value, id_key: &str) -> Vec<Choice> {
    let mut found: Vec<Choice> = Vec::new();
    for entry in value.as_array().into_iter().flatten() {
        // Options may be grouped, for example by provider.
        if entry["options"].is_array() {
            for choice in choices(&entry["options"], id_key) {
                push_choice(&mut found, choice);
            }
            continue;
        }
        let id = text(entry, id_key);
        if id.is_empty() {
            continue;
        }
        let name = text(entry, "name");
        push_choice(
            &mut found,
            Choice {
                id: id.to_owned(),
                name: if name.is_empty() { id } else { name }.to_owned(),
                description: text(entry, "description").to_owned(),
            },
        );
    }
    found
}

fn push_choice(found: &mut Vec<Choice>, choice: Choice) {
    if !found.iter().any(|existing| existing.id == choice.id) {
        found.push(choice);
    }
}

fn tool_text<'a>(tool: &'a Tool, key: &str) -> &'a str {
    tool.fields
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn tool_items<'a>(tool: &'a Tool, key: &str) -> impl Iterator<Item = &'a Value> {
    tool.fields
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// The names Studio already knows how to describe and to collect written files from.
fn tool_name(tool: &Tool) -> String {
    let given = match tool_text(tool, "name") {
        "" => tool_text(tool, "title"),
        name => name,
    };
    match tool_text(tool, "kind") {
        "read" => "read_file",
        "edit" => {
            let creates = tool_items(tool, "content").any(|item| {
                item["type"] == "diff" && item["oldText"].as_str().unwrap_or_default().is_empty()
            });
            let lower = given.to_ascii_lowercase();
            if creates || lower.contains("write") || lower.contains("creat") {
                "write_file"
            } else {
                "edit_file"
            }
        }
        "delete" => "delete_file",
        "move" => "move_file",
        "search" => "search",
        "execute" => "bash",
        "fetch" => "web_fetch",
        _ if given.is_empty() => "tool",
        _ => given,
    }
    .to_owned()
}

/// Input as Studio expects it. Empty until the agent has said what the call is about.
fn tool_input(tool: &Tool) -> Map<String, Value> {
    let mut input = tool
        .fields
        .get("rawInput")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let path = tool_items(tool, "locations")
        .chain(tool_items(tool, "content").filter(|item| item["type"] == "diff"))
        .find_map(|item| item["path"].as_str());
    let has_path = ["path", "file_path", "filePath"]
        .iter()
        .any(|key| input.contains_key(*key));
    if let (Some(path), false) = (path, has_path) {
        input.insert("file_path".to_owned(), json!(path));
    }
    if tool_text(tool, "kind") == "execute"
        && !input.contains_key("command")
        && tool_text(tool, "status") != "pending"
    {
        input.insert("command".to_owned(), json!(tool_text(tool, "title")));
    }
    input
}

fn tool_output(tool: &Tool) -> String {
    let mut parts: Vec<String> = Vec::new();
    for item in tool_items(tool, "content") {
        match text(item, "type") {
            "content" => parts.push(text(&item["content"], "text").to_owned()),
            "diff" => parts.push(format!("Updated {}", text(item, "path"))),
            _ => {}
        }
    }
    parts.retain(|part| !part.trim().is_empty());
    if parts.is_empty() && !tool.streamed_output.is_empty() {
        parts.push(tool.streamed_output.clone());
    }
    if parts.is_empty() {
        if let Some(raw) = tool.fields.get("rawOutput") {
            let plain = raw.as_str().or_else(|| {
                ["content", "message", "output", "stdout", "error"]
                    .iter()
                    .find_map(|key| raw[*key].as_str())
            });
            parts.push(plain.map_or_else(|| raw.to_string(), str::to_owned));
        }
    }
    truncate(parts.join("\n"))
}

fn truncate(value: String) -> String {
    match value.char_indices().nth(MAX_TOOL_TEXT) {
        Some((end, _)) => format!("{}\n… output shortened", &value[..end]),
        None => value,
    }
}

fn permission_prompt(tool: &Tool, project_dir: &Path) -> String {
    let input = tool_input(tool);
    let value = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| input.get(*key).and_then(Value::as_str))
            .map(str::to_owned)
    };
    // Paths outside the project stay absolute, which is exactly when the user should notice them.
    let path = value(&["file_path", "path", "filePath"]).map(|path| {
        Path::new(&path)
            .strip_prefix(project_dir)
            .ok()
            .filter(|inside| {
                inside
                    .components()
                    .all(|part| matches!(part, std::path::Component::Normal(_)))
            })
            .map_or_else(|| path.clone(), |inside| inside.display().to_string())
    });
    let title = tool_text(tool, "title");
    match (tool_text(tool, "kind"), path) {
        ("execute", _) => format!(
            "run: {}",
            value(&["command"]).unwrap_or_else(|| title.to_owned())
        ),
        ("edit", Some(path)) => format!("change {path}"),
        ("delete", Some(path)) => format!("delete {path}"),
        ("read", Some(path)) => format!("read {path}"),
        _ if title.is_empty() => String::new(),
        _ => format!("use: {title}"),
    }
}

#[cfg(test)]
#[path = "acp_tests.rs"]
mod tests;
