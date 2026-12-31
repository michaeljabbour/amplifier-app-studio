//! Message shapes here were recorded from Claude, Codex, Gemini, Copilot and OpenCode.
use super::*;

fn events(output: &Output) -> Vec<&Value> {
    output
        .records
        .iter()
        .filter(|record| record["type"] == "runtime.event")
        .map(|record| &record["event"])
        .collect()
}

fn kinds(output: &Output) -> Vec<&str> {
    output
        .records
        .iter()
        .map(|record| match record["type"].as_str().unwrap() {
            "runtime.event" => record["event"]["kind"].as_str().unwrap(),
            other => other,
        })
        .collect()
}

fn update(session: &mut AcpSession, update: Value) -> Output {
    session.on_message(&json!({
        "jsonrpc": "2.0", "method": "session/update",
        "params": { "sessionId": "s1", "update": update },
    }))
}

fn say(session: &mut AcpSession, text: &str) -> Output {
    update(
        session,
        json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } }),
    )
}

fn submit(session: &mut AcpSession, text: &str) -> Output {
    session.on_op(&json!({ "op": "submit", "text": text }))
}

/// Answer the request most recently written by Studio.
fn reply(session: &mut AcpSession, id: &Value, result: Value) -> Output {
    session.on_message(&json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn opened(result: Value) -> (AcpSession, Output) {
    let mut session = AcpSession::new("Gemini", "gemini", PathBuf::from("/work"));
    let first = session.start();
    assert_eq!(first.writes[0]["method"], "initialize");
    let second = reply(
        &mut session,
        &first.writes[0]["id"],
        json!({
            "protocolVersion": 1,
            "agentCapabilities": { "promptCapabilities": { "image": true } },
        }),
    );
    assert_eq!(second.writes[0]["method"], "session/new");
    assert_eq!(second.writes[0]["params"]["cwd"], "/work");
    let mut result = result;
    result["sessionId"] = json!("s1");
    let started = reply(&mut session, &second.writes[0]["id"], result);
    (session, started)
}

fn gemini() -> AcpSession {
    opened(json!({
        "modes": { "currentModeId": "default", "availableModes": [
            { "id": "default", "name": "Default", "description": "Prompts for approval" },
            { "id": "plan", "name": "Plan", "description": "Read-only mode" },
        ] },
        "models": { "currentModelId": "auto", "availableModels": [
            { "modelId": "auto", "name": "Auto" }, { "modelId": "auto", "name": "Auto" },
            { "modelId": "flash", "name": "Flash" },
        ] },
    }))
    .0
}

fn permission(id: Value, call: &str) -> Value {
    json!({
        "jsonrpc": "2.0", "id": id, "method": "session/request_permission",
        "params": {
            "sessionId": "s1",
            "options": [
                { "optionId": "proceed_always", "name": "Allow for this session", "kind": "allow_always" },
                { "optionId": "proceed_once", "name": "Allow", "kind": "allow_once" },
                { "optionId": "cancel", "name": "Reject", "kind": "reject_once" },
            ],
            "toolCall": {
                "toolCallId": call, "status": "pending", "title": "Writing to reply.txt", "kind": "edit",
                "locations": [{ "path": "/work/reply.txt" }],
                "content": [{ "type": "diff", "path": "/work/reply.txt", "oldText": "", "newText": "heron" }],
            },
        },
    })
}

#[test]
fn a_plain_turn_streams_then_keeps_the_answer() {
    let mut session = gemini();
    let sent = submit(&mut session, "Hello");
    assert_eq!(kinds(&sent), ["prompt_submit", "execution_start"]);
    assert_eq!(sent.writes[0]["method"], "session/prompt");
    assert_eq!(sent.writes[0]["params"]["prompt"][0]["text"], "Hello");

    assert_eq!(
        kinds(&say(&mut session, "Hi ")),
        ["stream_block_start", "stream_block_delta"]
    );
    assert_eq!(kinds(&say(&mut session, "there")), ["stream_block_delta"]);

    let done = reply(
        &mut session,
        &sent.writes[0]["id"],
        json!({ "stopReason": "end_turn" }),
    );
    assert_eq!(
        kinds(&done),
        ["stream_block_end", "content_block_end", "turn.completed"]
    );
    assert_eq!(events(&done)[1]["block"]["text"], "Hi there");
    assert_eq!(done.records[2]["response"], "Hi there");
}

#[test]
fn a_tool_appears_once_its_target_is_known() {
    let mut session = gemini();
    submit(&mut session, "Read");
    let first = update(
        &mut session,
        json!({
            "sessionUpdate": "tool_call", "toolCallId": "c1", "name": "read", "title": "read",
            "kind": "read", "status": "pending", "locations": [], "rawInput": {},
        }),
    );
    assert!(first.records.is_empty());
    let named = update(
        &mut session,
        json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "in_progress",
            "locations": [{ "path": "/work/note.txt" }], "rawInput": { "path": "/work/note.txt" },
        }),
    );
    assert_eq!(kinds(&named), ["tool_pre"]);
    assert_eq!(events(&named)[0]["tool_name"], "read_file");
    assert_eq!(events(&named)[0]["tool_input"]["path"], "/work/note.txt");
    let done = update(
        &mut session,
        json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed",
            "content": [{ "type": "content", "content": { "type": "text", "text": "heron" } }],
        }),
    );
    assert_eq!(kinds(&done), ["tool_post"]);
    assert_eq!(events(&done)[0]["result"]["text"], "heron");
}

#[test]
fn commands_keep_their_output_and_failures_keep_their_reason() {
    let mut session = gemini();
    submit(&mut session, "Run");
    update(
        &mut session,
        json!({
            "sessionUpdate": "tool_call", "toolCallId": "c1", "name": "exec_command", "kind": "execute",
            "title": "cat note.txt", "status": "in_progress",
        }),
    );
    let done = update(
        &mut session,
        json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed",
            "rawOutput": { "exit_code": 0 }, "_meta": { "terminal_output_delta": { "data": "heron\n" } },
        }),
    );
    assert_eq!(events(&done)[0]["tool_name"], "bash");
    assert_eq!(events(&done)[0]["tool_input"]["command"], "cat note.txt");
    assert_eq!(events(&done)[0]["result"]["stdout"], "heron\n");

    let failed = update(
        &mut session,
        json!({
            "sessionUpdate": "tool_call", "toolCallId": "c2", "kind": "edit", "title": "Creating a.txt",
            "status": "failed", "rawInput": { "path": "/work/a.txt" },
            "rawOutput": { "message": "Path already exists", "code": "failure" },
        }),
    );
    assert_eq!(kinds(&failed), ["tool_pre", "tool_error"]);
    assert_eq!(events(&failed)[1]["error_message"], "Path already exists");
}

#[test]
fn permissions_are_asked_one_at_a_time_and_answered_by_label() {
    let mut session = gemini();
    submit(&mut session, "Write");
    let first = session.on_message(&permission(json!(0), "w1"));
    assert_eq!(kinds(&first), ["tool_pre", "approval.required"]);
    assert_eq!(first.records[1]["ticket_id"], "acp-1");
    assert_eq!(
        first.records[1]["prompt"],
        "Gemini wants to change reply.txt"
    );
    assert_eq!(first.records[1]["can_refuse"], true);
    let second = session.on_message(&permission(json!("later"), "w2"));
    assert_eq!(kinds(&second), ["tool_pre"]);

    let stale = session.on_op(&json!({ "op": "approve", "ticket_id": "acp-2", "choice": "Allow" }));
    assert!(stale.writes.is_empty());
    assert_eq!(stale.records[0]["ok"], false);
    let unknown = session.on_op(&json!({ "op": "approve", "ticket_id": "acp-1", "choice": "Yes" }));
    assert!(unknown.writes.is_empty());
    assert_eq!(unknown.records[0]["ok"], false);

    let allowed =
        session.on_op(&json!({ "op": "approve", "ticket_id": "acp-1", "choice": "Allow" }));
    assert_eq!(
        allowed.writes[0]["result"]["outcome"]["optionId"],
        "proceed_once"
    );
    assert_eq!(allowed.writes[0]["id"], 0);
    assert_eq!(kinds(&allowed), ["approval_granted", "approval.required"]);

    let denied = session.on_op(&json!({ "op": "approve", "ticket_id": "acp-2", "choice": "Deny" }));
    assert_eq!(denied.writes[0]["id"], "later");
    assert_eq!(denied.writes[0]["result"]["outcome"]["optionId"], "cancel");
    assert_eq!(kinds(&denied), ["approval_denied"]);
}

#[test]
fn a_change_outside_the_project_shows_its_full_path() {
    let mut session = gemini();
    submit(&mut session, "Write");
    for (id, path) in [(1, "/etc/hosts"), (2, "/work/../etc/hosts")] {
        let mut request = permission(json!(id), &format!("w{id}"));
        request["params"]["toolCall"]["locations"] = json!([{ "path": path }]);
        session.on_message(&request);
        let asked = session.pending_approval().unwrap();
        assert_eq!(asked["prompt"], format!("Gemini wants to change {path}"));
        session
            .on_op(&json!({ "op": "approve", "ticket_id": asked["ticket_id"], "choice": "Deny" }));
    }
}

#[test]
fn deny_never_becomes_an_approval() {
    let mut session = gemini();
    submit(&mut session, "Write");
    let mut request = permission(json!(7), "w1");
    request["params"]["options"] = json!([
        { "optionId": "a", "name": "Allow", "kind": "allow_once" },
        { "optionId": "b", "name": "Allow", "kind": "allow_always" },
    ]);
    let asked = session.on_message(&request);
    assert_eq!(
        asked.records[1]["options"],
        json!(["Allow", "Allow (allow always)"])
    );
    let denied = session.on_op(&json!({ "op": "approve", "ticket_id": "acp-1", "choice": "Deny" }));
    assert_eq!(
        denied.writes[0]["result"]["outcome"],
        json!({ "outcome": "cancelled" })
    );
}

#[test]
fn a_message_sent_mid_turn_follows_it() {
    let mut session = gemini();
    let sent = submit(&mut session, "One");
    say(&mut session, "First answer");
    let steer = session.on_op(&json!({ "op": "steer", "text": "Two" }));
    assert!(steer.writes.is_empty() && steer.records.is_empty());
    let next = reply(
        &mut session,
        &sent.writes[0]["id"],
        json!({ "stopReason": "end_turn" }),
    );
    assert_eq!(
        kinds(&next)[2..],
        [
            "prompt_complete",
            "steer.deferred",
            "prompt_submit",
            "execution_start"
        ]
    );
    assert_eq!(next.writes[0]["params"]["prompt"][0]["text"], "Two");
    say(&mut session, "Second answer");
    let done = reply(
        &mut session,
        &next.writes[0]["id"],
        json!({ "stopReason": "end_turn" }),
    );
    assert_eq!(done.records.last().unwrap()["response"], "Second answer");
}

#[test]
fn interrupting_answers_permissions_and_drops_waiting_messages() {
    let mut session = gemini();
    let sent = submit(&mut session, "Write");
    session.on_message(&permission(json!(3), "w1"));
    session.on_op(&json!({ "op": "steer", "text": "Then this" }));
    let stopped = session.on_op(&json!({ "op": "interrupt" }));
    assert_eq!(
        stopped.writes[0]["result"]["outcome"]["outcome"],
        "cancelled"
    );
    assert_eq!(stopped.writes[1]["method"], "session/cancel");
    assert_eq!(
        stopped.records.last().unwrap()["pending"]["approval"],
        Value::Null
    );
    // A request that crosses the cancellation is refused, not shown.
    let late = session.on_message(&permission(json!(4), "w2"));
    assert_eq!(late.writes[0]["result"]["outcome"]["outcome"], "cancelled");
    assert!(late.records.is_empty());

    let done = reply(
        &mut session,
        &sent.writes[0]["id"],
        json!({ "stopReason": "cancelled" }),
    );
    assert_eq!(
        kinds(&done),
        ["tool_error", "cancel_completed", "turn.completed"]
    );
    assert!(done.writes.is_empty());
    assert_eq!(kinds(&submit(&mut session, "Again"))[0], "prompt_submit");
}

#[test]
fn an_error_after_cancelling_is_still_a_cancellation() {
    let mut session = gemini();
    let sent = submit(&mut session, "Go");
    session.on_op(&json!({ "op": "interrupt" }));
    let done = session.on_message(&json!({
        "jsonrpc": "2.0", "id": sent.writes[0]["id"], "error": { "code": -32603, "message": "aborted" },
    }));
    assert_eq!(kinds(&done), ["cancel_completed", "turn.completed"]);
}

#[test]
fn a_plan_does_not_interrupt_the_answer_being_written() {
    let mut session = gemini();
    let sent = submit(&mut session, "Plan");
    say(&mut session, "Here is ");
    let plan = update(
        &mut session,
        json!({ "sessionUpdate": "plan", "entries": [
            { "content": "Look", "priority": "high", "status": "completed" },
            { "content": "Fix", "priority": "high", "status": "in_progress" },
        ] }),
    );
    assert_eq!(
        kinds(&plan),
        [
            "tool_pre",
            "tool_post",
            "stream_block_start",
            "stream_block_delta"
        ]
    );
    assert_eq!(events(&plan)[0]["tool_input"]["todos"][1]["content"], "Fix");
    assert_eq!(events(&plan)[3]["text"], "Here is ");
    say(&mut session, "the plan");
    let done = reply(
        &mut session,
        &sent.writes[0]["id"],
        json!({ "stopReason": "end_turn" }),
    );
    assert_eq!(done.records.last().unwrap()["response"], "Here is the plan");
}

#[test]
fn only_text_after_the_last_step_is_the_final_answer() {
    let mut session = gemini();
    let sent = submit(&mut session, "Go");
    say(&mut session, "Let me look.");
    update(
        &mut session,
        json!({ "sessionUpdate": "tool_call", "toolCallId": "c", "kind": "search", "status": "completed" }),
    );
    say(&mut session, "Found it.");
    update(
        &mut session,
        json!({ "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": "Done" } }),
    );
    let done = reply(
        &mut session,
        &sent.writes[0]["id"],
        json!({ "stopReason": "max_tokens" }),
    );
    assert_eq!(done.records.last().unwrap()["response"], "Found it.");
    assert!(events(&done)
        .iter()
        .any(|event| event["kind"] == "notification"));
}

#[test]
fn older_model_and_mode_methods_are_supported() {
    let mut session = gemini();
    let change = session.on_op(&json!({ "op": "model.set", "model": "flash" }));
    assert_eq!(change.writes[0]["method"], "session/set_model");
    assert_eq!(change.writes[0]["params"]["modelId"], "flash");
    assert!(change.records.is_empty(), "wait for the agent to agree");
    let changed = reply(&mut session, &change.writes[0]["id"], json!({}));
    assert_eq!(changed.records[0]["model"], "Flash");

    let mode = session.on_op(&json!({ "op": "modes.set", "names": ["Plan"] }));
    assert_eq!(mode.writes[0]["params"]["modeId"], "plan");
    let refused = session.on_message(&json!({
        "jsonrpc": "2.0", "id": mode.writes[0]["id"], "error": { "code": -32602, "message": "No" },
    }));
    assert_eq!(refused.records[0]["ok"], false);
    assert_eq!(refused.records[0]["active"], json!(["Default"]));

    let unknown = session.on_op(&json!({ "op": "model.set", "model": "gpt" }));
    assert!(unknown.writes.is_empty());
    assert_eq!(unknown.records[0]["ok"], false);
}

#[test]
fn config_options_drive_model_mode_and_effort() {
    let options = |effort: bool| {
        let mut options = vec![
            json!({ "id": "model", "category": "model", "type": "select", "currentValue": "opus", "options": [
                { "group": "a", "name": "A", "options": [{ "value": "opus", "name": "Opus 5.6" }] },
                { "value": "haiku", "name": "Haiku 5.5" } ] }),
            json!({ "id": "mode", "category": "mode", "type": "select", "currentValue": "https://x/#agent",
                "options": [{ "value": "https://x/#agent", "name": "Agent" }] }),
        ];
        if effort {
            options.push(
                json!({ "id": "effort", "category": "thought_level", "type": "select",
                "currentValue": "medium", "options": [
                    { "value": "low", "name": "Low" }, { "value": "medium", "name": "Medium" } ] }),
            );
        }
        json!(options)
    };
    let (mut session, started) = opened(json!({ "configOptions": options(true) }));
    assert_eq!(kinds(&started), ["agent.models", "session.started"]);
    assert_eq!(started.records[1]["model"], "Opus 5.6");
    assert_eq!(started.records[0]["models"].as_array().unwrap().len(), 2);

    let effort = session.on_op(&json!({ "op": "effort.cycle" }));
    assert_eq!(effort.writes[0]["method"], "session/set_config_option");
    assert_eq!(effort.writes[0]["params"]["value"], "low");

    // Haiku has no effort levels, so the control goes away with the change.
    let model = session.on_op(&json!({ "op": "model.set", "model": "haiku" }));
    let mut after = options(false);
    after[0]["currentValue"] = json!("haiku");
    let changed = reply(
        &mut session,
        &model.writes[0]["id"],
        json!({ "configOptions": after }),
    );
    assert_eq!(changed.records[0]["model"], "Haiku 5.5");
    assert!(session.capabilities()["operations"]["effort.set"].is_null());
    assert!(!session.capabilities()["operations"]["modes.set"].is_null());
}

#[test]
fn usage_reports_context_and_cost() {
    let mut session = gemini();
    let usage = update(
        &mut session,
        json!({ "sessionUpdate": "usage_update", "used": 500, "size": 1000, "cost": { "amount": 0.02, "currency": "USD" } }),
    );
    assert_eq!(usage.records[0]["context_pct"], 50.0);
    assert_eq!(usage.records[0]["cost_usd"], 0.02);
}

#[test]
fn start_failures_say_what_to_do() {
    let mut session = AcpSession::new("Codex", "codex login", PathBuf::from("/work"));
    let first = session.start();
    let failed = session.on_message(&json!({
        "jsonrpc": "2.0", "id": first.writes[0]["id"],
        "error": { "code": -32000, "message": "Authentication required" },
    }));
    assert_eq!(
        failed.failure.as_deref(),
        Some("Codex needs you to sign in. Run `codex login` in Terminal, then try again.")
    );

    let mut session = AcpSession::new("Codex", "codex login", PathBuf::from("/work"));
    session.start();
    let failed = reply(&mut session, &json!(0), json!({ "protocolVersion": 2 }));
    assert!(failed.failure.unwrap().contains("does not support yet"));
}

#[test]
fn a_failed_turn_leaves_the_session_usable() {
    let mut session = gemini();
    let sent = submit(&mut session, "Go");
    session.on_op(&json!({ "op": "steer", "text": "More" }));
    let failed = session.on_message(&json!({
        "jsonrpc": "2.0", "id": sent.writes[0]["id"],
        "error": { "code": -32603, "message": "Internal error", "data": { "details": "Quota reached" } },
    }));
    assert_eq!(
        failed.records[0]["error"],
        "Gemini: Quota reached Messages waiting behind this turn were not sent."
    );
    assert_eq!(submit(&mut session, "Retry").writes.len(), 1);
}

#[test]
fn images_go_only_to_agents_that_accept_them() {
    let op = json!({ "op": "submit", "text": "Look", "attachments": [{ "media_type": "image/png", "data": "AA==" }] });
    let mut session = gemini();
    assert_eq!(
        session.on_op(&op).writes[0]["params"]["prompt"][1],
        json!({ "type": "image", "mimeType": "image/png", "data": "AA==" })
    );
    let mut session = gemini();
    session.accepts_images = false;
    let sent = session.on_op(&op);
    assert_eq!(kinds(&sent)[0], "notification");
    assert_eq!(
        sent.writes[0]["params"]["prompt"].as_array().unwrap().len(),
        1
    );
}

#[test]
fn unsupported_requests_and_other_sessions_are_handled() {
    let mut session = gemini();
    submit(&mut session, "Go");
    let asked = session.on_message(
        &json!({ "jsonrpc": "2.0", "id": 9, "method": "fs/read_text_file", "params": {} }),
    );
    assert_eq!(asked.writes[0]["error"]["code"], METHOD_NOT_FOUND);
    let child = session.on_message(&json!({
        "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": "child", "update": {
            "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "aside" } } },
    }));
    assert!(child.records.is_empty());
    let quiet = session.on_message(&json!({
        "jsonrpc": "2.0", "method": "_auth/status_update", "params": { "authStatus": { "account": { "email": "a@b.c" } } },
    }));
    assert!(quiet.records.is_empty() && quiet.writes.is_empty());
}

#[test]
fn long_output_is_cut_on_a_character_boundary() {
    let cut = truncate("é".repeat(MAX_TOOL_TEXT + 5));
    assert!(cut.ends_with("output shortened"));
    assert_eq!(truncate("short".to_owned()), "short");
}
