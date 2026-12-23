//! Codex app-server v2 request routing. Replies use the server's original id
//! and the response schema associated with that request, even for children.
use super::{
    CommandMessage, DriverEvent, DriverEventSink, HashMap, Mutex, PendingControlRpcs,
    PermissionOption, Sender, UserInputAnswer, UserInputOption, UserInputQuestion, Value, json,
    non_empty_string, parse_rpc_id, rpc_id_string,
};

#[derive(Default)]
pub(super) struct Pending(HashMap<String, Request>);

struct Request {
    thread: Option<String>,
    turn: Option<String>,
    reply: Reply,
}

enum Reply {
    Decision(Vec<String>),
    Permissions(Value),
    Tool(Vec<String>),
    McpConfirm { url: bool },
    McpForm(Vec<Field>),
}

struct Field {
    id: String,
    schema: Value,
    skip_label: Option<String>,
}

impl Pending {
    /// The server can withdraw a prompt before any client answers it.
    pub(super) fn resolve(&mut self, params: &Value) -> Option<String> {
        let id = rpc_id_string(params.get("requestId")?);
        let request = self.0.get(&id)?;
        if request
            .thread
            .as_deref()
            .is_some_and(|thread| params["threadId"] != thread)
        {
            return None;
        }
        self.0.remove(&id);
        Some(id)
    }

    /// Child completion does not produce a foreground terminal event, so
    /// explicitly withdraw its prompts without affecting siblings.
    pub(super) fn finish_child(&mut self, thread: &str, turn: Option<&str>) -> Vec<String> {
        self.0
            .extract_if(|_, request| {
                request.thread.as_deref() == Some(thread)
                    && request.turn.as_deref().is_some_and(|id| Some(id) == turn)
            })
            .map(|(id, _)| id)
            .collect()
    }

    /// The daemon removes all challenges when the foreground turn finishes.
    /// Its own callbacks have expired, but a child or standalone MCP request
    /// can remain live. Close those with their native negative responses.
    pub(super) fn finish_root(
        self,
        thread: Option<&str>,
        turn: Option<&str>,
        commands: &Sender<CommandMessage>,
    ) {
        for (id, request) in self.0 {
            if turn.is_some()
                && request.turn.as_deref() == turn
                && request.thread.as_deref() == thread
            {
                continue;
            }
            let result = match request.reply {
                Reply::Decision(allowed) if allowed.iter().any(|choice| choice == "cancel") => {
                    json!({"decision":"cancel"})
                }
                Reply::Decision(_) => json!({"decision":"decline"}),
                Reply::Permissions(_) => json!({"permissions":{},"scope":"turn"}),
                Reply::Tool(_) => json!({"answers":{}}),
                Reply::McpConfirm { .. } | Reply::McpForm(_) => mcp_cancel(),
            };
            let _ = commands.send(CommandMessage::ServerReply(
                json!({"id":parse_rpc_id(&id),"result":result}),
            ));
        }
    }

    pub(super) fn respond(&mut self, request_id: &str, choice: &str) -> Option<Value> {
        if matches!(
            self.0.get(request_id)?.reply,
            Reply::Tool(_) | Reply::McpForm(_)
        ) {
            return None;
        }
        let result = match self.0.remove(request_id)?.reply {
            Reply::Decision(allowed) => {
                // Older clients may submit a saved choice from a different
                // request. Never manufacture a persistent authorization.
                let decision = if allowed.iter().any(|id| id == choice) {
                    choice
                } else if allowed.iter().any(|id| id == "decline") {
                    "decline"
                } else {
                    "cancel"
                };
                json!({"decision":decision})
            }
            Reply::Permissions(requested) => permission_grant(requested, choice),
            Reply::McpConfirm { url } => match choice {
                "confirmMcpUrl" if url => json!({"action":"accept","content":null}),
                "accept" if !url => json!({"action":"accept","content":{}}),
                "decline" => json!({"action":"decline","content":null}),
                _ => mcp_cancel(),
            },
            Reply::Tool(_) | Reply::McpForm(_) => return None,
        };
        Some(json!({"id":parse_rpc_id(request_id),"result":result}))
    }

    pub(super) fn answer(
        &mut self,
        request_id: &str,
        answers: Vec<UserInputAnswer>,
    ) -> Option<Value> {
        if !matches!(
            self.0.get(request_id)?.reply,
            Reply::Tool(_) | Reply::McpForm(_)
        ) {
            return None;
        }
        let result = match self.0.remove(request_id)?.reply {
            Reply::Tool(questions) => {
                let answers = answers
                    .into_iter()
                    .filter(|answer| questions.contains(&answer.question_id))
                    .map(|a| (a.question_id, json!({"answers":a.answers})))
                    .collect::<serde_json::Map<_, _>>();
                json!({"answers":answers})
            }
            Reply::McpForm(fields) => form_response(fields, answers).unwrap_or_else(mcp_cancel),
            _ => return None,
        };
        Some(json!({"id":parse_rpc_id(request_id),"result":result}))
    }
}

fn option(id: &str, label: String, allow: bool) -> PermissionOption {
    PermissionOption {
        id: id.to_owned(),
        label,
        allow,
    }
}

fn decision(id: &str) -> Option<PermissionOption> {
    Some(match id {
        "accept" => option(id, tr!("permission.allow_once"), true),
        "acceptForSession" => option(id, tr!("permission.allow_for_session"), true),
        "decline" => option(id, tr!("common.deny"), false),
        "cancel" => option(id, tr!("common.cancel"), false),
        _ => return None,
    })
}

fn decision_options(params: &Value) -> Vec<PermissionOption> {
    // Structured policy amendments change future commands. Only display
    // choices that can be explained and encoded by the current clients.
    let mut options: Vec<_> = if let Some(choices) = params["availableDecisions"].as_array() {
        choices
            .iter()
            .filter_map(Value::as_str)
            .filter_map(decision)
            .collect()
    } else if params["availableDecisions"].is_null() {
        ["accept", "acceptForSession", "decline"]
            .into_iter()
            .filter_map(decision)
            .collect()
    } else {
        Vec::new()
    };
    if params["kind"] == "humanCommand" {
        options.retain(|choice: &PermissionOption| choice.id != "acceptForSession");
    }
    options
}

fn detail(params: &Value, fields: &[&str]) -> String {
    fields
        .iter()
        .filter_map(|key| {
            let value = params.get(key)?;
            if value.is_null() {
                return None;
            }
            Some(match value.as_str() {
                Some(text) => format!("{key} = {text}"),
                None => format!("{key} = {value}"),
            })
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn approval_copy(command: bool, params: &Value) -> (String, String) {
    let title = if !command {
        tr!("codex.file_approval")
    } else if params["networkApprovalContext"].is_object() {
        tr!("codex.network_approval")
    } else if params["kind"] == "writeStdin" {
        tr!("codex.stdin_approval")
    } else {
        tr!("codex.command_approval")
    };
    let detail = detail(
        params,
        &[
            "networkApprovalContext",
            "command",
            "grantRoot",
            "cwd",
            "environmentId",
            "additionalPermissions",
            "reason",
        ],
    );
    (title, detail)
}

fn requested_groups(permissions: &Value) -> (bool, bool) {
    (
        permissions["network"]["enabled"] == true,
        permissions["fileSystem"].as_object().is_some_and(|fs| {
            ["read", "write", "entries"].iter().any(|k| {
                fs.get(*k)
                    .and_then(Value::as_array)
                    .is_some_and(|v| !v.is_empty())
            })
        }),
    )
}

fn permission_grant(requested: Value, choice: &str) -> Value {
    // Never accept a profile from the client. The only possible grants are
    // the displayed groups of the original server request, or no grant.
    let (network, files) = requested_groups(&requested);
    let all = matches!(choice, "accept" | "acceptForSession");
    let mut permissions = json!({});
    if network && (all || choice == "network") {
        permissions["network"] = json!({"enabled":true});
    }
    if files && (all || choice == "fileSystem") {
        permissions["fileSystem"] = requested["fileSystem"].clone();
    }
    let scope = if choice == "acceptForSession" {
        "session"
    } else {
        "turn"
    };
    json!({"permissions":permissions,"scope":scope})
}

fn mcp_cancel() -> Value {
    json!({"action":"cancel","content":null})
}

fn mcp_url(raw: &str) -> Option<String> {
    // Reject ambiguous authorities before URL parsing can repair them.
    // Show and open the same canonical URL, including the ASCII host.
    let authority = raw
        .strip_prefix("https://")?
        .split(['/', '?', '#'])
        .next()?;
    if authority.is_empty()
        || authority.contains('@')
        || raw.contains('\\')
        || raw.contains(char::is_whitespace)
        || raw.contains(char::is_control)
        || raw.contains(|c| matches!(c, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
    {
        return None;
    }
    let url = url::Url::parse(raw).ok()?;
    // A URL elicitation opens on the approving device. The provider's
    // localhost must never become a link to an unrelated device service.
    let on_device = match url.host()? {
        url::Host::Domain(host) => {
            let host = host.trim_end_matches('.');
            host == "localhost" || host.ends_with(".localhost")
        }
        url::Host::Ipv4(ip) => ip.is_loopback() || ip.is_unspecified(),
        url::Host::Ipv6(ip) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|ip| ip.is_loopback() || ip.is_unspecified())
        }
    };
    (url.scheme() == "https" && !on_device && url.username().is_empty() && url.password().is_none())
        .then(|| url.to_string())
}

// Clients store drafts in plain objects indexed by question id.
fn usable_question_id(id: &str) -> bool {
    !id.trim().is_empty()
        && !matches!(
            id,
            "__proto__"
                | "constructor"
                | "toString"
                | "valueOf"
                | "toLocaleString"
                | "hasOwnProperty"
                | "isPrototypeOf"
                | "propertyIsEnumerable"
                | "__defineGetter__"
                | "__defineSetter__"
                | "__lookupGetter__"
                | "__lookupSetter__"
        )
}

fn mcp_form(params: &Value) -> Option<(Vec<UserInputQuestion>, Vec<Field>)> {
    let schema = &params["requestedSchema"];
    let properties = schema["properties"].as_object()?;
    if schema["type"] != "object" || properties.len() > 16 {
        return None;
    }
    if !schema["required"].is_null()
        && !schema["required"]
            .as_array()?
            .iter()
            .all(|key| key.as_str().is_some_and(|id| properties.contains_key(id)))
    {
        return None;
    }
    let mut questions = Vec::new();
    let mut fields = Vec::new();
    for (id, field) in properties {
        if !usable_question_id(id) {
            return None;
        }
        let mut options = Vec::new();
        let mut add = |label: &str, description: Option<String>| {
            options.push(UserInputOption {
                label: label.to_owned(),
                description,
            });
        };
        match field["type"].as_str()? {
            "boolean" => {
                add("true", None);
                add("false", None);
            }
            "string" | "array" => {
                let multi = field["type"] == "array";
                let choices = if multi { &field["items"] } else { field };
                if let Some(values) = choices.get("enum").filter(|v| !v.is_null()) {
                    let values = values.as_array().filter(|v| (1..=64).contains(&v.len()))?;
                    for (i, value) in values.iter().enumerate() {
                        add(
                            value.as_str()?,
                            field["enumNames"][i].as_str().map(str::to_owned),
                        );
                    }
                } else if let Some(values) = choices
                    .get(if multi { "anyOf" } else { "oneOf" })
                    .filter(|v| !v.is_null())
                {
                    for value in values.as_array().filter(|v| (1..=64).contains(&v.len()))? {
                        add(
                            value["const"].as_str()?,
                            value["title"].as_str().map(str::to_owned),
                        );
                    }
                } else if multi {
                    return None;
                }
            }
            "number" | "integer" => {}
            _ => return None,
        }
        // Every client requires a selection or text to advance. An explicit
        // skip leaves the property absent, so the server can apply defaults.
        let required = schema["required"]
            .as_array()
            .is_some_and(|keys| keys.iter().any(|key| key == id));
        let skip_label = (!required).then(|| {
            let mut label = tr!("codex.skip_optional");
            while options.iter().any(|option| option.label == label) {
                label.push('…');
            }
            options.push(UserInputOption {
                label: label.clone(),
                description: None,
            });
            label
        });
        let title = non_empty_string(field.get("title")).unwrap_or(id);
        let description = non_empty_string(field.get("description")).unwrap_or_default();
        questions.push(UserInputQuestion {
            id: id.clone(),
            header: format!("MCP · {} · {title}", params["serverName"].as_str()?),
            question: format!("{}\n{id} {description}", params["message"].as_str()?),
            options,
            multi_select: field["type"] == "array",
        });
        fields.push(Field {
            id: id.clone(),
            schema: field.clone(),
            skip_label,
        });
    }
    Some((questions, fields))
}

fn form_response(fields: Vec<Field>, answers: Vec<UserInputAnswer>) -> Option<Value> {
    if fields.len() != answers.len() {
        return None;
    }
    let mut content = json!({});
    for Field {
        id,
        schema,
        skip_label,
    } in fields
    {
        let answer = answers.iter().find(|a| a.question_id == id)?;
        if let Some(skip) = skip_label
            && answer.answers.contains(&skip)
        {
            if answer.answers.len() != 1 {
                return None;
            }
            continue;
        }
        if schema["type"] == "array" {
            let count = answer.answers.len() as u64;
            let choices = &schema["items"];
            let mut seen = std::collections::HashSet::new();
            if schema["minItems"].as_u64().is_some_and(|n| count < n)
                || schema["maxItems"].as_u64().is_some_and(|n| count > n)
                || !answer.answers.iter().all(|value| {
                    seen.insert(value)
                        && (choices["enum"]
                            .as_array()
                            .is_some_and(|v| v.iter().any(|s| s == value))
                            || choices["anyOf"]
                                .as_array()
                                .is_some_and(|v| v.iter().any(|s| s["const"] == *value)))
                })
            {
                return None;
            }
            content[id] = json!(answer.answers);
            continue;
        }
        let [value] = answer.answers.as_slice() else {
            return None;
        };
        let typed = match schema["type"].as_str()? {
            "string" => {
                let len = value.chars().count() as u64;
                if schema["enum"]
                    .as_array()
                    .is_some_and(|v| !v.iter().any(|s| s == value))
                    || schema["oneOf"]
                        .as_array()
                        .is_some_and(|v| !v.iter().any(|s| s["const"] == *value))
                    || schema["minLength"].as_u64().is_some_and(|n| len < n)
                    || schema["maxLength"].as_u64().is_some_and(|n| len > n)
                {
                    return None;
                }
                json!(value)
            }
            "boolean" => json!(value.parse::<bool>().ok()?),
            "number" | "integer" => {
                let n = value.parse::<serde_json::Number>().ok()?;
                let numeric = n.as_f64()?;
                if (schema["type"] == "integer" && !n.is_i64() && !n.is_u64())
                    || schema["minimum"]
                        .as_f64()
                        .is_some_and(|bound| numeric < bound)
                    || schema["maximum"]
                        .as_f64()
                        .is_some_and(|bound| numeric > bound)
                {
                    return None;
                }
                Value::Number(n)
            }
            _ => return None,
        };
        content[id] = typed;
    }
    Some(json!({"action":"accept","content":content}))
}

/// Returns false for methods that are not interactive server requests.
pub(super) fn handle(
    id: &Value,
    method: &str,
    params: &Value,
    pending: &Mutex<PendingControlRpcs>,
    commands: &Sender<CommandMessage>,
    events: &impl DriverEventSink,
) -> bool {
    let request_id = rpc_id_string(id);
    if pending.lock().requests.0.contains_key(&request_id) {
        return true;
    }
    let respond_now = |result: Value| {
        let _ = commands.send(CommandMessage::ServerReply(
            json!({"id":id,"result":result}),
        ));
        true
    };
    let approval =
        |title: String, detail: String, options: Vec<PermissionOption>| DriverEvent::Permission {
            request_id: request_id.clone(),
            title,
            detail,
            options,
        };
    let input = |questions: Vec<UserInputQuestion>| DriverEvent::UserInputRequested {
        request_id: request_id.clone(),
        questions,
    };
    let (reply, event) = match method {
        "item/tool/requestUserInput" => {
            let questions = super::codex_user_input_questions(params);
            // Shared question controls are unmasked. Never ask for secrets
            // through them or accept forged answers for hidden questions.
            if questions.is_empty()
                || questions.iter().any(|q| !usable_question_id(&q.id))
                || params["questions"]
                    .as_array()
                    .is_some_and(|questions| questions.iter().any(|q| q["isSecret"] == true))
            {
                return respond_now(json!({"answers":{}}));
            }
            (
                Reply::Tool(questions.iter().map(|q| q.id.clone()).collect()),
                input(questions),
            )
        }
        "item/fileChange/requestApproval" | "item/commandExecution/requestApproval" => {
            let options = decision_options(params);
            if !options.iter().any(|o| !o.allow) {
                return respond_now(json!({"decision":"cancel"}));
            }
            let allowed = options.iter().map(|o| o.id.clone()).collect();
            let (title, detail) =
                approval_copy(method == "item/commandExecution/requestApproval", params);
            (Reply::Decision(allowed), approval(title, detail, options))
        }
        "item/permissions/requestApproval" => {
            let requested = &params["permissions"];
            let groups = requested_groups(requested);
            let title = match groups {
                (true, true) => tr!("codex.permissions_approval"),
                (true, false) => tr!("codex.network_approval"),
                (false, true) => tr!("codex.filesystem_approval"),
                (false, false) => return respond_now(json!({"permissions":{},"scope":"turn"})),
            };
            let mut options = vec![
                option("accept", tr!("codex.allow_turn"), true),
                option(
                    "acceptForSession",
                    tr!("permission.allow_for_session"),
                    true,
                ),
            ];
            if groups == (true, true) {
                options.push(option("network", tr!("codex.network_only"), true));
                options.push(option("fileSystem", tr!("codex.files_only"), true));
            }
            options.push(option("decline", tr!("common.deny"), false));
            let detail = detail(params, &["permissions", "cwd", "environmentId", "reason"]);
            (
                Reply::Permissions(requested.clone()),
                approval(title, detail, options),
            )
        }
        "mcpServer/elicitation/request" => {
            let target = match params["mode"].as_str() {
                Some("url") => match params["url"].as_str().and_then(mcp_url) {
                    Some(url) => Some(url),
                    None => return respond_now(mcp_cancel()),
                },
                Some("form") => None,
                _ => return respond_now(mcp_cancel()),
            };
            let url = target.is_some();
            let Some(server) = params["serverName"].as_str() else {
                return respond_now(mcp_cancel());
            };
            let Some(message) = params["message"].as_str() else {
                return respond_now(mcp_cancel());
            };
            let Some((questions, fields)) = (if url {
                Some((Vec::new(), Vec::new()))
            } else {
                mcp_form(params)
            }) else {
                return respond_now(mcp_cancel());
            };
            if !fields.is_empty() {
                (Reply::McpForm(fields), input(questions))
            } else {
                // A URL is only actionable for this specific option. Keep it
                // separate from untrusted prose. Opening it does not approve.
                let (title, detail, confirm) = if let Some(target) = target {
                    (
                        format!("MCP · {server} · {message}"),
                        target,
                        option("confirmMcpUrl", tr!("codex.url_done"), true),
                    )
                } else {
                    (
                        format!("MCP · {server}"),
                        message.to_owned(),
                        decision("accept").unwrap(),
                    )
                };
                let options = vec![
                    confirm,
                    decision("decline").unwrap(),
                    decision("cancel").unwrap(),
                ];
                (Reply::McpConfirm { url }, approval(title, detail, options))
            }
        }
        _ => return false,
    };
    let request = Request {
        thread: params["threadId"].as_str().map(str::to_owned),
        turn: params["turnId"].as_str().map(str::to_owned),
        reply,
    };
    pending.lock().requests.0.insert(request_id, request);
    let _ = events.send(event);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::unbounded;

    #[test]
    fn choices_are_limited_by_server_and_never_invent_policy_amendments() {
        let options = decision_options(&json!({"availableDecisions":[
            {"acceptWithExecpolicyAmendment":{"execpolicyAmendment":["git"]}},
            "accept", "decline", "cancel"
        ]}));
        assert_eq!(
            options.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
            ["accept", "decline", "cancel"]
        );
        assert_eq!(decision_options(&json!({"kind":"humanCommand"})).len(), 2);
        assert_eq!(decision_options(&json!({})).len(), 3);
        assert!(decision_options(&json!({"availableDecisions":"unexpected"})).is_empty());
        let (commands, _) = unbounded();
        let (events, received) = unbounded();
        let state = Mutex::new(PendingControlRpcs::default());
        assert!(handle(
            &json!("5"),
            "item/commandExecution/requestApproval",
            &json!({"threadId":"t","command":"git status","availableDecisions":["accept","decline"]}),
            &state,
            &commands,
            &events
        ));
        assert!(
            matches!(received.try_recv(), Ok(DriverEvent::Permission { detail, .. }) if detail.contains("git status"))
        );
        let mut state = state.lock();
        assert!(state.requests.answer(":5", vec![]).is_none());
        assert_eq!(
            state.requests.respond(":5", "acceptForSession"),
            Some(json!({"id":"5","result":{"decision":"decline"}}))
        );
        assert!(state.requests.respond(":5", "accept").is_none());
    }

    #[test]
    fn child_completion_only_withdraws_prompts_from_its_turn() {
        let (commands, _) = unbounded();
        let (events, _) = unbounded();
        let state = Mutex::new(PendingControlRpcs::default());
        for (id, thread, turn) in [(1, "root", "one"), (2, "child", "one"), (3, "child", "two")] {
            handle(
                &json!(id),
                "item/fileChange/requestApproval",
                &json!({"threadId":thread,"turnId":turn}),
                &state,
                &commands,
                &events,
            );
        }
        let pending = &mut state.lock().requests;
        assert_eq!(pending.finish_child("child", Some("one")), ["2"]);
        assert!(pending.respond("2", "accept").is_none());
        assert!(pending.respond("1", "accept").is_some());
        assert!(pending.respond("3", "accept").is_some());
    }

    #[test]
    fn permission_profile_can_only_grant_requested_groups() {
        let fs = json!({"entries":[{"path":{"type":"path","path":"/tmp/demo"},"access":"read"}]});
        let network = json!({"enabled":true});
        let both = json!({"network":network,"fileSystem":fs});
        for (choice, permissions, scope) in [
            ("accept", both.clone(), "turn"),
            ("acceptForSession", both.clone(), "session"),
            ("network", json!({"network":network}), "turn"),
            ("fileSystem", json!({"fileSystem":fs}), "turn"),
            ("decline", json!({}), "turn"),
            ("forged", json!({}), "turn"),
        ] {
            assert_eq!(
                permission_grant(both.clone(), choice),
                json!({"permissions":permissions,"scope":scope})
            );
        }
        assert_eq!(
            permission_grant(json!({"network":network}), "fileSystem")["permissions"],
            json!({})
        );
        assert_eq!(
            permission_grant(json!({"fileSystem":{"read":["/tmp/demo"]}}), "network")["permissions"],
            json!({})
        );
        assert_eq!(
            requested_groups(&json!({"network":{"enabled":false},"fileSystem":{"entries":[]}})),
            (false, false)
        );
    }

    fn form() -> Value {
        json!({"serverName":"test","mode":"form","message":"Review","requestedSchema":{
            "type":"object","properties":{
                "count":{"type":"integer","minimum":1,"maximum":5},
                "ok":{"type":"boolean"},
                "name":{"type":"string","oneOf":[{"const":"a","title":"Alice"}]}
            },"required":["ok","count","name"]
        }})
    }

    fn answers(count: &str) -> Vec<UserInputAnswer> {
        [("name", "a"), ("count", count), ("ok", "false")]
            .into_iter()
            .map(|(q, v)| UserInputAnswer {
                question_id: q.into(),
                answers: vec![v.into()],
            })
            .collect()
    }

    #[test]
    fn mcp_form_uses_typed_answers_and_cancels_invalid_input() {
        let (questions, fields) = mcp_form(&form()).unwrap();
        assert_eq!(questions.len(), 3);
        assert!(questions.iter().all(|q| q.header.contains("test")));
        assert_eq!(
            form_response(fields, answers("2")),
            Some(json!({
                "action":"accept","content":{"count":2,"ok":false,"name":"a"}
            }))
        );
        for invalid in [vec![], answers("1.2"), answers("6"), answers("no")] {
            let (commands, _) = unbounded();
            let (events, _) = unbounded();
            let state = Mutex::new(PendingControlRpcs::default());
            handle(
                &json!(7),
                "mcpServer/elicitation/request",
                &form(),
                &state,
                &commands,
                &events,
            );
            assert_eq!(
                state.lock().requests.answer("7", invalid),
                Some(json!({"id":7,"result":mcp_cancel()}))
            );
        }
    }

    #[test]
    fn mcp_multi_select_preserves_order_and_rejects_forged_choices() {
        let mut params = form();
        params["requestedSchema"] = json!({"type":"object","properties":{"tags":{
            "type":"array","minItems":1,"maxItems":2,
            "items":{"anyOf":[{"const":"a","title":"A"},{"const":"b","title":"B"}]}
        }}});
        let (questions, fields) = mcp_form(&params).unwrap();
        assert!(questions[0].multi_select);
        assert_eq!(questions[0].options[1].label, "b");
        let selected = |tags: &[&str]| {
            vec![UserInputAnswer {
                question_id: "tags".into(),
                answers: tags.iter().map(|t| t.to_string()).collect(),
            }]
        };
        assert_eq!(
            form_response(fields, selected(&["b", "a"])).unwrap()["content"]["tags"],
            json!(["b", "a"])
        );
        for invalid in [selected(&["unknown"]), selected(&["a", "a"]), selected(&[])] {
            assert!(form_response(mcp_form(&params).unwrap().1, invalid).is_none());
        }
    }

    #[test]
    fn optional_fields_can_be_omitted_without_overwriting_server_defaults() {
        let mut params = form();
        let skip = tr!("codex.skip_optional");
        params["requestedSchema"]["properties"]["note"] =
            json!({"type":"string","enum":[skip, "custom"],"default":"custom"});
        params["requestedSchema"]["properties"]["tags"] =
            json!({"type":"array","items":{"enum":["x"]},"minItems":1});
        let (questions, fields) = mcp_form(&params).unwrap();
        let options = |id: &str| &questions.iter().find(|q| q.id == id).unwrap().options;
        assert_eq!(options("ok").len(), 2);
        let skip_note = options("note").last().unwrap().label.clone();
        assert_ne!(skip_note, skip);
        let mut reply = answers("3");
        reply.push(UserInputAnswer {
            question_id: "note".into(),
            answers: vec![skip_note],
        });
        reply.push(UserInputAnswer {
            question_id: "tags".into(),
            answers: vec![skip.clone()],
        });
        let content = &form_response(fields, reply.clone()).unwrap()["content"];
        assert_eq!(content, &json!({"count":3,"ok":false,"name":"a"}));
        reply[3].answers = vec![skip.clone()];
        let response = form_response(mcp_form(&params).unwrap().1, reply.clone()).unwrap();
        assert_eq!(response["content"]["note"], skip);
        reply[4].answers.push("x".into());
        assert!(form_response(mcp_form(&params).unwrap().1, reply).is_none());
    }

    #[test]
    fn input_requests_never_expose_secrets_or_accept_unasked_questions() {
        let (commands, replies) = unbounded();
        let (events, received) = unbounded();
        let state = Mutex::new(PendingControlRpcs::default());
        let send = |question| {
            handle(
                &json!(8),
                "item/tool/requestUserInput",
                &json!({"questions":[question]}),
                &state,
                &commands,
                &events,
            )
        };
        for question in [
            json!({"id":"token","question":"Token","isSecret":true}),
            json!({"id":"hasOwnProperty","question":"Test"}),
        ] {
            assert!(send(question));
            assert!(
                matches!(replies.try_recv(), Ok(CommandMessage::ServerReply(value))
                if value == json!({"id":8,"result":{"answers":{}}}))
            );
            assert!(received.is_empty());
        }
        assert!(send(json!({"id":"name","question":"Name"})));
        assert!(matches!(
            received.try_recv(),
            Ok(DriverEvent::UserInputRequested { .. })
        ));
        assert!(send(
            json!({"id":"token","question":"Token","isSecret":true})
        ));
        assert!(replies.is_empty());
        assert_eq!(
            state.lock().requests.answer("8", answers("5")),
            Some(json!({"id":8,"result":{"answers":{"name":{"answers":["a"]}}}}))
        );
    }

    #[test]
    fn mcp_urls_use_a_canonical_target_and_reject_ambiguous_authority() {
        for raw in [
            "https:///example.org",
            "https://localhost:8443",
            "https://service.LOCALHOST./login",
            "https://127.1:9000/",
            "https://2130706433/",
            "https://0.0.0.0/",
            "https://[::1]/",
            "https://[::]/",
            "https://[::ffff:127.0.0.1]/",
            "https://@example.org",
            "https://a\\@b",
            "https://example.org/\u{202e}txt",
            "https://example.org/\t",
        ] {
            assert_eq!(mcp_url(raw), None);
        }
        assert_eq!(
            mcp_url("https://BÜCHER.example/sign?flow=a%2Bb").as_deref(),
            Some("https://xn--bcher-kva.example/sign?flow=a%2Bb")
        );
    }

    #[test]
    fn mcp_unsupported_requests_are_cancelled_and_urls_need_confirmation() {
        let (commands, replies) = unbounded();
        let (events, received) = unbounded();
        let state = Mutex::new(PendingControlRpcs::default());
        let send = |params: Value| {
            handle(
                &json!(7),
                "mcpServer/elicitation/request",
                &params,
                &state,
                &commands,
                &events,
            )
        };
        for params in [
            json!({"mode":"openai/userVerification","challenge":"opaque"}),
            json!({"mode":"url","url":"https://localhost/auth","serverName":"test","message":"go"}),
            json!({"mode":"url","url":"file:///tmp/test","serverName":"test","message":"go"}),
            json!({"mode":"url","url":"https://user:secret@example.org","serverName":"test","message":"go"}),
            json!({"mode":"form","serverName":"test","message":"go","requestedSchema":{"type":"object","properties":{"nested":{"type":"object"}}}}),
        ] {
            assert!(send(params));
            assert!(
                matches!(replies.try_recv(),Ok(CommandMessage::ServerReply(value)) if value==json!({"id":7,"result":mcp_cancel()}))
            );
            assert!(received.is_empty());
        }
        assert!(send(
            json!({"mode":"url","url":"https://example.org/login","serverName":"test","message":"go"})
        ));
        assert!(replies.is_empty());
        assert!(
            matches!(received.try_recv(),Ok(DriverEvent::Permission{detail,..}) if detail.contains("https://example.org/login"))
        );
        assert_eq!(
            state.lock().requests.respond("7", "confirmMcpUrl"),
            Some(json!({"id":7,"result":{"action":"accept","content":null}}))
        );
    }
}
