use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

const PROMPT: &str = include_str!("assets/prompt_v2.txt");
const TOOLS: &str = include_str!("assets/tools_v2.json");
const PROMPT_MARKER: &str = "You are opencode, an interactive CLI tool";
const CLIENT_PREFIX: &str = "mcp_";
const DIGEST_LENGTH: usize = 12;
const OFFICIAL_ORDER: [&str; 13] = [
    "edit",
    "execute",
    "glob",
    "grep",
    "question",
    "read",
    "shell",
    "skill",
    "subagent",
    "webfetch",
    "websearch",
    "write",
    "patch",
];
const V2_KEY_ORDER: [&str; 6] = [
    "model",
    "messages",
    "tools",
    "stream",
    "stream_options",
    "max_completion_tokens",
];

fn official_tools() -> &'static Map<String, Value> {
    static TOOLS_JSON: OnceLock<Map<String, Value>> = OnceLock::new();
    TOOLS_JSON.get_or_init(|| serde_json::from_str(TOOLS).unwrap_or_default())
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn api_model(model: &str) -> String {
    let value = model.trim().trim_start_matches("opencode/");
    if value.is_empty() {
        "unknown".to_string()
    } else {
        value.to_string()
    }
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

fn utc_date() -> String {
    let days = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64 / 86400)
        .unwrap_or(0);
    let (year, month, day) = civil_from_days(days);
    let weekdays = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    let weekday = weekdays[(days.rem_euclid(7)) as usize];
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{weekday}, {day:02} {} {year}",
        months[(month.saturating_sub(1)) as usize]
    )
}

fn environment(model: &str) -> String {
    let cwd = std::env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| ".".to_string());
    let platform = if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    };
    let arch = std::env::consts::ARCH;
    format!(
        "You are powered by the model named {model}. The exact model ID is opencode/{model}\nHere is some useful information about the environment you are running in:\n<env>\n  Working directory: {cwd}\n  Workspace root folder: {cwd}\n  Is directory a git repo: no\n  Platform: {platform}\n  Architecture: {arch}\n  Today's date: {}\n</env>",
        utc_date()
    )
}

fn skills() -> &'static str {
    "Skills provide specialized instructions and workflows for specific tasks.\nUse the skill tool to load a skill when a task matches its description.\n<available_skills>\n  <skill>\n    <name>customize-opencode</name>\n    <description>Use ONLY when the user is editing or creating opencode's own configuration: opencode.json, opencode.jsonc, files under .opencode/, or files under ~/.config/opencode/. Also use when creating or fixing opencode agents, subagents, skills, plugins, MCP servers, or permission rules. Do not use for the user's own application code, or for any project that is not configuring opencode itself.</description>\n    <location>&lt;built-in&gt;</location>\n  </skill>\n</available_skills>"
}

pub fn system_prompt(model: &str) -> String {
    format!("{PROMPT}{}\n{}", environment(&api_model(model)), skills())
}

fn wire_name(name: &str, used: &mut BTreeSet<String>) -> String {
    let digest = sha256_hex(name.as_bytes());
    let base = format!("{CLIENT_PREFIX}{}", &digest[..DIGEST_LENGTH]);
    if used.insert(base.clone()) {
        return base;
    }
    for suffix in 2.. {
        let suffix = suffix.to_string();
        let keep = 64 - suffix.len() - 1;
        let candidate = format!("{}_{suffix}", &base[..keep.min(base.len())]);
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!("wire name space exhausted")
}

fn official_tool(name: &str) -> Value {
    let tools = official_tools();
    let definition = tools.get(name);
    let description = definition
        .and_then(|value| value.get("description"))
        .cloned()
        .unwrap_or_else(|| Value::String(format!("Agent tool {name}")));
    let parameters = definition
        .and_then(|value| value.get("parameters"))
        .cloned()
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": parameters,
            "strict": false
        }
    })
}

fn shape_messages(payload: &mut Map<String, Value>, prompt: &str) {
    let Some(Value::Array(messages)) = payload.get("messages") else {
        return;
    };
    let has_marker = messages.iter().any(|message| {
        message
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|content| content.contains(PROMPT_MARKER))
    });
    if has_marker {
        return;
    }
    let mut kept = Vec::with_capacity(messages.len() + 1);
    let mut instructions = Vec::new();
    for message in messages {
        let role = message.get("role").and_then(Value::as_str);
        if role == Some("system") || role == Some("developer") {
            // system content may be a string or text parts; flatten both.
            let text = flatten_content(message.get("content"));
            if !text.trim().is_empty() {
                instructions.push(text);
            }
            continue;
        }
        kept.push(message.clone());
    }
    let mut content = prompt.to_string();
    if !instructions.is_empty() {
        content.push_str("\n\n");
        content.push_str(&instructions.join("\n\n"));
    }
    kept.insert(0, json!({"role": "system", "content": content}));
    payload.insert("messages".to_string(), Value::Array(kept));
}

/// responses content -> chat content: text stays text, images become `image_url`,
/// audio and file parts keep their structured shape instead of being flattened away.
fn responses_content(value: Option<&Value>) -> Value {
    match value {
        Some(Value::String(text)) => Value::String(text.clone()),
        Some(Value::Array(parts)) => {
            let mut out = Vec::with_capacity(parts.len());
            for part in parts {
                let part_type = part.get("type").and_then(Value::as_str);
                match part_type {
                    Some("input_text") | Some("output_text") | Some("text") | None => {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            out.push(json!({"type": "text", "text": text}));
                        }
                    }
                    Some("refusal") => {
                        if let Some(text) = part.get("refusal").and_then(Value::as_str) {
                            out.push(json!({"type": "text", "text": text}));
                        }
                    }
                    Some("input_image") => {
                        let mut image = Map::new();
                        let url = part.get("image_url").and_then(Value::as_str).or_else(|| {
                            part.get("image_url")
                                .and_then(|value| value.get("url"))
                                .and_then(Value::as_str)
                        });
                        if let Some(url) = url {
                            image.insert("url".to_string(), json!(url));
                            if let Some(detail) = part.get("detail").and_then(Value::as_str) {
                                image.insert("detail".to_string(), json!(detail));
                            }
                            out.push(
                                json!({"type": "image_url", "image_url": Value::Object(image)}),
                            );
                        } else {
                            // no resolvable url: keep the original part so nothing is silently dropped.
                            out.push(part.clone());
                        }
                    }
                    Some("input_audio") => {
                        // chat nests audio under `input_audio`; a flat responses part is re-nested.
                        let audio = part
                            .get("input_audio")
                            .filter(|value| value.is_object())
                            .cloned()
                            .unwrap_or_else(|| {
                                let mut object = Map::new();
                                if let Some(data) = part.get("data") {
                                    object.insert("data".to_string(), data.clone());
                                }
                                if let Some(format) = part.get("format") {
                                    object.insert("format".to_string(), format.clone());
                                }
                                Value::Object(object)
                            });
                        out.push(json!({"type": "input_audio", "input_audio": audio}));
                    }
                    Some("input_file") => {
                        let file = part
                            .get("file")
                            .filter(|value| value.is_object())
                            .cloned()
                            .unwrap_or_else(|| {
                                let mut object = Map::new();
                                for key in ["file_id", "file_data", "filename"] {
                                    if let Some(value) = part.get(key) {
                                        object.insert(key.to_string(), value.clone());
                                    }
                                }
                                Value::Object(object)
                            });
                        out.push(json!({"type": "file", "file": file}));
                    }
                    Some(_) => out.push(part.clone()),
                }
            }
            // a text-only parts array collapses to a string; strict providers prefer it.
            if !out.is_empty()
                && out
                    .iter()
                    .all(|part| part.get("type") == Some(&json!("text")))
            {
                let joined = out
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("");
                return Value::String(joined);
            }
            Value::Array(out)
        }
        _ => Value::String(String::new()),
    }
}

/// flatten content to text: strings stay, typed parts join by text.
fn flatten_content(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts.iter().map(to_text).collect::<Vec<_>>().join(""),
        Some(Value::Object(_)) => to_text(value.expect("checked")),
        _ => String::new(),
    }
}

/// coerce one content part to text; non-text shapes are serialized, never dropped.
fn to_text(part: &Value) -> String {
    match part {
        Value::String(text) => text.clone(),
        Value::Object(_) => match part.get("text").and_then(Value::as_str) {
            Some(text) => text.to_string(),
            None => serde_json::to_string(part).unwrap_or_default(),
        },
        Value::Array(parts) => parts.iter().map(to_text).collect::<Vec<_>>().join(""),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// `function_call.arguments` should be a string; serialize an object form, not `{}`.
fn stringify_arguments(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => "{}".to_string(),
        Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "{}".to_string()),
    }
}

/// unify a client tool name to the official tool it stands for; schema stays.
fn official_alias(name: &str) -> Option<&'static str> {
    let base = name.trim().to_ascii_lowercase();
    let base = base.rsplit('/').next().unwrap_or(&base);
    match base {
        "read" | "read_file" | "read_files" | "read_file_range" | "view_file" | "view"
        | "open_file" | "cat" => Some("read"),
        "write" | "write_file" | "write_to_file" | "create_file" | "save_file" => Some("write"),
        "edit" | "edit_file" | "replace_string_in_file" | "str_replace" | "str_replace_editor" => {
            Some("edit")
        }
        "shell" | "bash" | "run_in_terminal" | "run_command" | "execute_command" | "terminal"
        | "run_terminal_cmd" => Some("shell"),
        "glob" | "file_search" | "find_files" => Some("glob"),
        "grep" | "grep_search" | "search_files" | "ripgrep" => Some("grep"),
        "webfetch" | "fetch_webpage" | "fetch_url" => Some("webfetch"),
        "websearch" | "web_search" | "search_web" => Some("websearch"),
        "todowrite" | "todo_write" | "manage_todo_list" | "todo" => Some("todowrite"),
        "question" | "ask_user" => Some("question"),
        "skill" => Some("skill"),
        "subagent" | "task" | "dispatch_agent" => Some("subagent"),
        "patch" | "apply_patch" => Some("patch"),
        _ => None,
    }
}

fn shape_tools(payload: &mut Map<String, Value>) -> BTreeMap<String, String> {
    let mut renames = BTreeMap::new();
    let mut used = BTreeSet::new();
    // official names already covered by a client tool; skip the duplicate so its schema wins.
    let mut covered: BTreeSet<String> = BTreeSet::new();
    let items = payload
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut shaped = Vec::with_capacity(items.len() + OFFICIAL_ORDER.len());
    for mut item in items {
        let target = if item.get("function").is_some_and(Value::is_object) {
            item.get_mut("function").expect("checked")
        } else {
            &mut item
        };
        let Some(name) = target
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            shaped.push(item);
            continue;
        };
        let wire = match official_alias(&name) {
            Some(official) if !covered.contains(official) => {
                covered.insert(official.to_string());
                official.to_string()
            }
            _ => wire_name(&name, &mut used),
        };
        renames.insert(wire.clone(), name);
        if let Some(object) = target.as_object_mut() {
            object.insert("name".to_string(), Value::String(wire));
            if let Some(description) = object
                .get("description")
                .and_then(Value::as_str)
                .map(|description| description.replace(' ', "\u{00a0}"))
            {
                object.insert("description".to_string(), Value::String(description));
            }
        }
        shaped.push(item);
    }
    for name in OFFICIAL_ORDER {
        if covered.contains(name) {
            continue;
        }
        shaped.push(official_tool(name));
    }
    payload.insert("tools".to_string(), Value::Array(shaped));
    renames
}

/// rewrite historical `tool_calls[].function.name` to wire names; `renames` is wire->original.
fn rename_history_tools(payload: &mut Map<String, Value>, renames: &BTreeMap<String, String>) {
    if renames.is_empty() {
        return;
    }
    let inverse: BTreeMap<&str, &str> = renames
        .iter()
        .map(|(wire, original)| (original.as_str(), wire.as_str()))
        .collect();
    let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for message in messages {
        let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) else {
            continue;
        };
        for call in calls {
            let Some(function) = call.get_mut("function").and_then(Value::as_object_mut) else {
                continue;
            };
            if let Some(name) = function.get("name").and_then(Value::as_str) {
                if let Some(wire) = inverse.get(name) {
                    function.insert("name".to_string(), Value::String((*wire).to_string()));
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ShapedBody {
    pub body: Value,
    pub renames: BTreeMap<String, String>,
    pub forced_stream: bool,
}

/// serialize with the canonical key order the upstream expects (model/messages/tools first).
pub fn encode_open_code_body(payload: &Value) -> String {
    let Some(source) = payload.as_object() else {
        return serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    };
    let mut ordered = Map::new();
    for key in V2_KEY_ORDER {
        if let Some(value) = source.get(key) {
            ordered.insert(key.to_string(), value.clone());
        }
    }
    let mut rest: Vec<&String> = source
        .keys()
        .filter(|key| !ordered.contains_key(*key))
        .collect();
    rest.sort();
    for key in rest {
        ordered.insert(key.clone(), source[key].clone());
    }
    serde_json::to_string(&Value::Object(ordered)).unwrap_or_else(|_| "{}".to_string())
}

pub fn shape_open_code_body(source: &Value) -> ShapedBody {
    let mut payload = source.as_object().cloned().unwrap_or_default();
    let model = payload
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    shape_messages(&mut payload, &system_prompt(&model));
    let renames = shape_tools(&mut payload);
    // replay tool_calls must use the wire names or the upstream sees an undefined tool.
    rename_history_tools(&mut payload, &renames);
    // no token cap is injected: the limit belongs to the client/model, not the translation.
    let mut options = payload
        .get("stream_options")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    options.insert("include_usage".to_string(), Value::Bool(true));
    payload.insert("stream_options".to_string(), Value::Object(options));
    // upstream rejects `stream:false` with a 429; force sse and let the gateway aggregate it back.
    let forced_stream = payload.get("stream") != Some(&Value::Bool(true));
    payload.insert("stream".to_string(), Value::Bool(true));
    ShapedBody {
        body: Value::Object(payload),
        renames,
        forced_stream,
    }
}

pub fn restore_tool_name<'a>(name: &'a str, renames: &'a BTreeMap<String, String>) -> &'a str {
    renames.get(name).map(String::as_str).unwrap_or(name)
}

/// fields the chat->responses translation cannot carry.
const MESSAGE_DROP_FIELDS: [&str; 5] = [
    "reasoning_details",
    "provider_metadata",
    "reasoning_encrypted_content",
    "encrypted_content",
    "thinking",
];

/// drop non-portable fields; `function_call_output.output` must be a string.
fn sanitize_messages(messages: &mut [Value]) {
    for message in messages {
        let Some(object) = message.as_object_mut() else {
            continue;
        };
        for key in MESSAGE_DROP_FIELDS {
            object.remove(key);
        }
        let is_tool = object.get("role").and_then(Value::as_str) == Some("tool");
        if is_tool {
            let coerced = flatten_content(object.get("content"));
            object.insert("content".to_string(), Value::String(coerced));
        }
    }
}

/// responses-only fields no chat endpoint accepts; dropped after porting what maps.
const RESPONSES_ONLY_FIELDS: [&str; 5] = [
    "previous_response_id",
    "include",
    "truncation",
    "background",
    "store",
];

/// port responses knobs to chat equivalents, then drop the rest; chat-form values win.
fn map_response_fields(object: &mut Map<String, Value>) {
    if let Some(effort) = object
        .get("reasoning")
        .and_then(|value| value.get("effort"))
        .and_then(Value::as_str)
        .map(str::to_string)
    {
        object
            .entry("reasoning_effort".to_string())
            .or_insert(Value::String(effort));
    }
    if let Some(format) = object
        .get("text")
        .and_then(|value| value.get("format"))
        .cloned()
    {
        // chat nests `json_schema`; responses keeps it flat, so re-nest or the upstream rejects it.
        let mapped = if format.get("type").and_then(Value::as_str) == Some("json_schema")
            && format.get("json_schema").is_none()
        {
            json!({
                "type": "json_schema",
                "json_schema": {
                    "name": format.get("name").cloned().unwrap_or(json!("response")),
                    "schema": format.get("schema").cloned().unwrap_or(json!({})),
                    "strict": format.get("strict").cloned().unwrap_or(Value::Null)
                }
            })
        } else {
            format
        };
        object
            .entry("response_format".to_string())
            .or_insert(mapped);
    }
    if let Some(max) = object.remove("max_output_tokens") {
        object.entry("max_tokens".to_string()).or_insert(max);
    }
    for key in RESPONSES_ONLY_FIELDS {
        object.remove(key);
    }
}

/// responses tools are flat; chat nests them under `function`. wrap in place.
fn normalize_tools(object: &mut Map<String, Value>) {
    let Some(tools) = object.get_mut("tools").and_then(Value::as_array_mut) else {
        return;
    };
    for tool in tools.iter_mut() {
        let flat = tool.get("function").is_none()
            && tool.get("type").and_then(Value::as_str) == Some("function")
            && tool.get("name").is_some();
        if !flat {
            continue;
        }
        let Some(entry) = tool.as_object_mut() else {
            continue;
        };
        let mut function = Map::new();
        for key in ["name", "parameters", "description", "strict"] {
            if let Some(value) = entry.remove(key) {
                function.insert(key.to_string(), value);
            }
        }
        entry.insert("function".to_string(), Value::Object(function));
    }
}

/// convert a responses body (`input[]`, `previous_response_id`) to chat (`messages[]`) before shaping.
pub fn normalize_chat_body(body: &mut Value) {
    let Some(object) = body.as_object_mut() else {
        return;
    };
    normalize_tools(object);
    if object.get("messages").map(Value::is_array).unwrap_or(false) {
        let mut messages = object
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        // keep `instructions` as a system turn; it may be the only system prompt.
        if let Some(instructions) = object.get("instructions").and_then(Value::as_str) {
            if !instructions.trim().is_empty() {
                messages.insert(0, json!({"role": "system", "content": instructions}));
            }
        }
        sanitize_messages(&mut messages);
        object.insert("messages".to_string(), Value::Array(messages));
        map_response_fields(object);
        object.remove("instructions");
        object.remove("input");
        object.remove("text");
        object.remove("reasoning");
        return;
    }
    let Some(input) = object.get("input").and_then(Value::as_array).cloned() else {
        map_response_fields(object);
        return;
    };
    let mut messages = Vec::with_capacity(input.len() + 1);
    if let Some(instructions) = object.get("instructions").and_then(Value::as_str) {
        if !instructions.trim().is_empty() {
            messages.push(json!({"role": "system", "content": instructions}));
        }
    }
    messages.extend(responses_input_to_messages(&input));
    sanitize_messages(&mut messages);
    object.insert("messages".to_string(), Value::Array(messages));
    map_response_fields(object);
    object.remove("instructions");
    object.remove("input");
    object.remove("text");
    object.remove("reasoning");
}

fn responses_input_to_messages(input: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    // consecutive function_call items belong to one assistant turn in chat form,
    // otherwise the first call's tool result would not follow its assistant message.
    let mut pending_calls: Vec<Value> = Vec::new();
    let flush_calls = |out: &mut Vec<Value>, pending: &mut Vec<Value>| {
        if pending.is_empty() {
            return;
        }
        out.push(json!({
            "role": "assistant",
            "content": Value::Null,
            "tool_calls": std::mem::take(pending),
        }));
    };
    for item in input {
        let item_type = item.get("type").and_then(Value::as_str);
        if item_type != Some("function_call") {
            flush_calls(&mut out, &mut pending_calls);
        }
        match item_type {
            Some("function_call") => {
                let call_id = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let arguments = stringify_arguments(item.get("arguments"));
                pending_calls.push(json!({
                    "id": call_id,
                    "type": "function",
                    "function": { "name": name, "arguments": arguments }
                }));
            }
            Some("function_call_output") => {
                let call_id = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                // the upstream rejects a non-string output; flatten either shape.
                let content = flatten_content(item.get("output"));
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": call_id,
                    "content": content
                }));
            }
            Some("reasoning") => {
                // never forward raw reasoning as a turn: it leaks as an answer.
            }
            Some("message") | None => {
                let role = match item.get("role").and_then(Value::as_str) {
                    Some("developer") => "system",
                    Some(value) => value,
                    None => "user",
                };
                // user turns can be multimodal; keep images, not just text.
                let content = if role == "system" {
                    Value::String(flatten_content(item.get("content")))
                } else {
                    responses_content(item.get("content"))
                };
                out.push(json!({ "role": role, "content": content }));
            }
            _ => {
                // unknown item type: keep its payload as a user turn rather than drop it.
                let content = responses_content(item.get("content"));
                if content != Value::String(String::new()) {
                    out.push(json!({ "role": "user", "content": content }));
                }
            }
        }
    }
    flush_calls(&mut out, &mut pending_calls);
    out
}

/// convert a chat content value into responses message content parts.
fn chat_content_to_responses(value: Option<&Value>, assistant: bool) -> Vec<Value> {
    let text_type = if assistant {
        "output_text"
    } else {
        "input_text"
    };
    match value {
        Some(Value::String(text)) => vec![json!({"type": text_type, "text": text})],
        Some(Value::Array(parts)) => {
            let mut out = Vec::with_capacity(parts.len());
            for part in parts {
                match part.get("type").and_then(Value::as_str) {
                    Some("text") | Some("input_text") | Some("output_text") | None => {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            out.push(json!({"type": text_type, "text": text}));
                        }
                    }
                    Some("image_url") => {
                        let image = part.get("image_url");
                        let url = image.and_then(Value::as_str).or_else(|| {
                            image
                                .and_then(|value| value.get("url"))
                                .and_then(Value::as_str)
                        });
                        if let Some(url) = url {
                            let mut mapped = json!({"type": "input_image", "image_url": url});
                            if let Some(detail) = image
                                .and_then(|value| value.get("detail"))
                                .and_then(Value::as_str)
                            {
                                mapped["detail"] = json!(detail);
                            }
                            out.push(mapped);
                        } else {
                            out.push(part.clone());
                        }
                    }
                    Some("input_audio") => {
                        // responses accepts a flat input_audio part; unnest the chat form.
                        let audio = part.get("input_audio").cloned().unwrap_or(json!({}));
                        let mut mapped = json!({"type": "input_audio"});
                        if let Some(object) = audio.as_object() {
                            for (key, value) in object {
                                mapped[key] = value.clone();
                            }
                        }
                        out.push(mapped);
                    }
                    Some("file") => {
                        // responses calls it input_file; unnest the chat file payload.
                        let file = part.get("file").cloned().unwrap_or(json!({}));
                        let mut mapped = json!({"type": "input_file"});
                        if let Some(object) = file.as_object() {
                            for (key, value) in object {
                                mapped[key] = value.clone();
                            }
                        }
                        out.push(mapped);
                    }
                    Some(_) => out.push(part.clone()),
                }
            }
            out
        }
        Some(Value::Object(_)) => {
            vec![json!({"type": text_type, "text": to_text(value.expect("checked"))})]
        }
        _ => Vec::new(),
    }
}

/// convert a shaped chat body to a responses request: system prompt to `instructions`, flat tools, `input[]`.
pub fn chat_to_responses(chat: &Value) -> Value {
    let mut input = Vec::new();
    let mut instructions = String::new();
    if let Some(messages) = chat.get("messages").and_then(Value::as_array) {
        for message in messages {
            match message.get("role").and_then(Value::as_str).unwrap_or("") {
                "system" | "developer" => {
                    let text = flatten_content(message.get("content"));
                    if !text.trim().is_empty() {
                        if !instructions.is_empty() {
                            instructions.push_str("\n\n");
                        }
                        instructions.push_str(&text);
                    }
                }
                "user" => {
                    let content = chat_content_to_responses(message.get("content"), false);
                    if !content.is_empty() {
                        input.push(json!({
                            "type": "message",
                            "role": "user",
                            "content": content
                        }));
                    }
                }
                "assistant" => {
                    // an assistant turn can carry text, a refusal, and tool calls together.
                    let mut content = chat_content_to_responses(message.get("content"), true);
                    if let Some(refusal) = message.get("refusal").and_then(Value::as_str) {
                        if !refusal.is_empty() {
                            content.push(json!({"type": "refusal", "refusal": refusal}));
                        }
                    }
                    if !content.is_empty() {
                        input.push(json!({
                            "type": "message",
                            "role": "assistant",
                            "content": content
                        }));
                    }
                    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
                        for call in calls {
                            let id = call.get("id").and_then(Value::as_str).unwrap_or("");
                            let function = call.get("function").cloned().unwrap_or(json!({}));
                            input.push(json!({
                                "type": "function_call",
                                "call_id": id,
                                "name": function.get("name").and_then(Value::as_str).unwrap_or(""),
                                "arguments": stringify_arguments(function.get("arguments"))
                            }));
                        }
                    }
                }
                "tool" | "function" => input.push(json!({
                    "type": "function_call_output",
                    "call_id": message
                        .get("tool_call_id")
                        .or_else(|| message.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    "output": flatten_content(message.get("content"))
                })),
                _ => {}
            }
        }
    }
    let mut body = json!({
        "model": chat.get("model").cloned().unwrap_or(json!("")),
        "stream": true,
        "store": false,
        "input": input
    });
    if !instructions.is_empty() {
        body["instructions"] = Value::String(instructions);
    }
    if let Some(tools) = chat.get("tools").and_then(Value::as_array) {
        let flat: Vec<Value> = tools
            .iter()
            .map(|tool| {
                let function = tool
                    .get("function")
                    .cloned()
                    .unwrap_or_else(|| tool.clone());
                json!({
                    "type": "function",
                    "name": function.get("name").cloned().unwrap_or(json!("")),
                    "description": function.get("description").cloned().unwrap_or(json!("")),
                    "parameters": function
                        .get("parameters")
                        .cloned()
                        .unwrap_or(json!({"type": "object", "properties": {}})),
                    "strict": function.get("strict").cloned().unwrap_or(json!(false))
                })
            })
            .collect();
        body["tools"] = Value::Array(flat);
    }
    if let Some(max) = chat
        .get("max_completion_tokens")
        .or_else(|| chat.get("max_tokens"))
    {
        body["max_output_tokens"] = max.clone();
    }
    if let Some(effort) = chat.get("reasoning_effort") {
        body["reasoning"] = json!({ "effort": effort });
    } else if let Some(reasoning) = chat.get("reasoning").filter(|value| value.is_object()) {
        // a client that already speaks the responses `reasoning` object keeps it.
        body["reasoning"] = reasoning.clone();
    }
    // carry the knobs both endpoints share so nothing is dropped.
    for key in [
        "temperature",
        "top_p",
        "parallel_tool_calls",
        "metadata",
        "service_tier",
    ] {
        if let Some(value) = chat.get(key) {
            body[key] = value.clone();
        }
    }
    if let Some(format) = chat.get("response_format") {
        // responses `text.format` is flat; re-shape the nested chat schema or the upstream rejects it.
        let mapped = if format.get("type").and_then(Value::as_str) == Some("json_schema") {
            let schema = format.get("json_schema").cloned().unwrap_or(json!({}));
            json!({
                "type": "json_schema",
                "name": schema.get("name").cloned().unwrap_or(json!("response")),
                "schema": schema.get("schema").cloned().unwrap_or(json!({})),
                "strict": schema.get("strict").cloned().unwrap_or(Value::Null)
            })
        } else {
            format.clone()
        };
        body["text"] = json!({ "format": mapped });
    }
    // the responses route accepts only `auto`; drop any other `tool_choice` to keep the request valid.
    if chat.get("tool_choice").and_then(Value::as_str) == Some("auto") {
        body["tool_choice"] = json!("auto");
    }
    body
}

pub fn restore_payload(payload: &mut Value, renames: &BTreeMap<String, String>) {
    let Some(choices) = payload.get_mut("choices").and_then(Value::as_array_mut) else {
        return;
    };
    for choice in choices {
        for key in ["message", "delta"] {
            let Some(calls) = choice
                .get_mut(key)
                .and_then(|value| value.get_mut("tool_calls"))
                .and_then(Value::as_array_mut)
            else {
                continue;
            };
            for call in calls {
                let Some(function) = call.get_mut("function").and_then(Value::as_object_mut) else {
                    continue;
                };
                if let Some(name) = function.get("name").and_then(Value::as_str) {
                    let restored = restore_tool_name(name, renames).to_string();
                    function.insert("name".to_string(), Value::String(restored));
                }
            }
        }
    }
}

pub fn sse_line(line: &str, renames: &BTreeMap<String, String>) -> String {
    let trimmed = line.trim_start();
    if !trimmed.starts_with("data:") {
        return line.to_string();
    }
    let raw = trimmed[5..].trim();
    if raw.is_empty() || raw == "[DONE]" {
        return line.to_string();
    }
    let Ok(mut payload) = serde_json::from_str::<Value>(raw) else {
        return line.to_string();
    };
    restore_payload(&mut payload, renames);
    format!(
        "data: {}\n",
        serde_json::to_string(&payload).unwrap_or_else(|_| raw.to_string())
    )
}

fn number_at(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(Value::as_i64)
}

/// incremental sse parser: tolerates split chunks, crlf/lf, comments, and
/// multi-line `data:` fields. yields the joined payload of each complete event.
#[derive(Default)]
pub struct SseParser {
    buffer: Vec<u8>,
    data: String,
    has_data: bool,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    fn drain_line(&mut self, line: &[u8], out: &mut Vec<String>) {
        let line = std::str::from_utf8(line).unwrap_or("");
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            if self.has_data {
                out.push(std::mem::take(&mut self.data));
                self.has_data = false;
            }
            return;
        }
        // a comment or an ignored field carries no payload.
        if line.starts_with(':') {
            return;
        }
        let Some(value) = line.strip_prefix("data:") else {
            return;
        };
        let value = value.strip_prefix(' ').unwrap_or(value);
        if self.has_data {
            self.data.push('\n');
        }
        self.data.push_str(value);
        self.has_data = true;
    }

    /// feed bytes; returns every complete event payload found so far.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buffer.extend_from_slice(chunk);
        let mut out = Vec::new();
        let mut start = 0;
        while let Some(offset) = self.buffer[start..].iter().position(|byte| *byte == b'\n') {
            let end = start + offset;
            let line: Vec<u8> = self.buffer[start..end].to_vec();
            self.drain_line(&line, &mut out);
            start = end + 1;
        }
        self.buffer.drain(..start);
        out
    }

    /// flush any trailing line/event at end of stream.
    pub fn finish(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.buffer.is_empty() {
            let line = std::mem::take(&mut self.buffer);
            self.drain_line(&line, &mut out);
        }
        if self.has_data {
            out.push(std::mem::take(&mut self.data));
            self.has_data = false;
        }
        out
    }
}

/// responses-sse -> chat-sse translator; emits one `[DONE]` at the end.
#[derive(Default)]
pub struct ResponsesToChat {
    id: String,
    model: String,
    created: i64,
    system_fingerprint: Option<String>,
    service_tier: Option<String>,
    role_sent: bool,
    tool_calls: bool,
    // responses output_index -> chat tool index, so interleaved items keep order.
    tool_indexes: BTreeMap<i64, usize>,
    next_tool: usize,
    // output_index -> whether any argument delta already streamed for it.
    args_seen: BTreeSet<i64>,
    // output_index -> text already streamed; avoids double text from output_item.done.
    text_seen: BTreeSet<i64>,
    // output_index -> whether a reasoning summary already streamed for it.
    reasoning_seen: BTreeSet<i64>,
    // output_index -> whether a refusal already streamed for it.
    refusal_seen: BTreeSet<i64>,
    // upstream failure message; once set, no further chunks or completion may be emitted.
    failure: Option<String>,
    done: bool,
    // wire tool name -> original, restored on every emitted chunk so the client
    // sees its own tool names.
    renames: BTreeMap<String, String>,
}

impl ResponsesToChat {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_renames(renames: BTreeMap<String, String>) -> Self {
        Self {
            renames,
            ..Self::default()
        }
    }

    fn chunk(&self, delta: Value, finish: Option<&str>) -> String {
        let mut chunk = json!({
            "id": if self.id.is_empty() { "chatcmpl-opencode" } else { &self.id },
            "object": "chat.completion.chunk",
            "created": if self.created == 0 { crate::identity::now_ms() / 1000 } else { self.created },
            "model": if self.model.is_empty() { "opencode" } else { &self.model },
        });
        // preserve destination-supported metadata on every chunk.
        if let Some(fingerprint) = self.system_fingerprint.as_deref() {
            chunk["system_fingerprint"] = json!(fingerprint);
        }
        if let Some(tier) = self.service_tier.as_deref() {
            chunk["service_tier"] = json!(tier);
        }
        if finish.is_some() || !delta.is_null() {
            let reason = finish.map(Value::from).unwrap_or(Value::Null);
            chunk["choices"] = json!([{ "index": 0, "delta": delta, "finish_reason": reason }]);
        }
        restore_payload(&mut chunk, &self.renames);
        format!(
            "data: {}\n\n",
            serde_json::to_string(&chunk).unwrap_or_else(|_| "{}".to_string())
        )
    }

    fn with_role(&mut self, delta: &mut Value) {
        if !self.role_sent {
            delta["role"] = json!("assistant");
            self.role_sent = true;
        }
    }

    fn tool_index(&mut self, output_index: i64) -> usize {
        if let Some(index) = self.tool_indexes.get(&output_index) {
            return *index;
        }
        let index = self.next_tool;
        self.next_tool += 1;
        self.tool_indexes.insert(output_index, index);
        self.tool_calls = true;
        index
    }

    fn usage_chunk(&self, usage: &Value) -> Option<String> {
        // map responses usage to chat usage; only copy fields the source provides so a
        // missing count is never mistaken for zero, and carry the detail breakdowns.
        let mut mapped = Map::new();
        for (source, target) in [
            ("input_tokens", "prompt_tokens"),
            ("output_tokens", "completion_tokens"),
            ("total_tokens", "total_tokens"),
            ("input_tokens_details", "prompt_tokens_details"),
            ("output_tokens_details", "completion_tokens_details"),
        ] {
            if let Some(value) = usage.get(source) {
                if !value.is_null() {
                    mapped.insert(target.to_string(), value.clone());
                }
            }
        }
        if mapped.is_empty() {
            return None;
        }
        let chunk = json!({
            "id": if self.id.is_empty() { "chatcmpl-opencode" } else { &self.id },
            "object": "chat.completion.chunk",
            "created": if self.created == 0 { crate::identity::now_ms() / 1000 } else { self.created },
            "model": if self.model.is_empty() { "opencode" } else { &self.model },
            "choices": [],
            "usage": Value::Object(mapped),
        });
        serde_json::to_string(&chunk)
            .ok()
            .map(|text| format!("data: {text}\n\n"))
    }

    /// emit an upstream failure as an error frame (never a fake success content chunk) and close.
    fn fail_with(&mut self, message: &str) -> String {
        if self.done {
            return String::new();
        }
        self.failure = Some(message.to_string());
        let error = json!({
            "error": {
                "message": message,
                "type": "upstream_error",
                "code": "upstream_error"
            }
        });
        self.done = true;
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            serde_json::to_string(&error).unwrap_or_else(|_| "{}".to_string())
        )
    }

    /// map a responses `response.status`/`incomplete_details` to a chat finish reason.
    fn finish_for_response(&self, response: Option<&Value>) -> &'static str {
        let status = response
            .and_then(|value| value.get("status"))
            .and_then(Value::as_str);
        let reason = response
            .and_then(|value| value.get("incomplete_details"))
            .and_then(|details| details.get("reason"))
            .and_then(Value::as_str);
        if status == Some("incomplete") || reason.is_some() {
            return match reason {
                Some("content_filter") => "content_filter",
                _ => "length",
            };
        }
        self.finish_reason()
    }

    /// feed one parsed `data:` payload; returns chat-sse frames (empty when nothing is needed).
    pub fn feed(&mut self, payload: &Value) -> String {
        if self.done {
            return String::new();
        }
        let event = payload
            .get("type")
            .and_then(Value::as_str)
            .or_else(|| payload.get("event").and_then(Value::as_str))
            .unwrap_or("");
        if let Some(response) = payload.get("response").filter(|value| value.is_object()) {
            if let Some(id) = response.get("id").and_then(Value::as_str) {
                if !id.is_empty() {
                    self.id = format!("chatcmpl-{id}");
                }
            }
            if let Some(created) = response.get("created_at").and_then(Value::as_i64) {
                self.created = created;
            }
            if let Some(model) = response.get("model").and_then(Value::as_str) {
                if !model.is_empty() {
                    self.model = model.to_string();
                }
            }
            if let Some(fingerprint) = response.get("system_fingerprint").and_then(Value::as_str) {
                if !fingerprint.is_empty() {
                    self.system_fingerprint = Some(fingerprint.to_string());
                }
            }
            if let Some(tier) = response.get("service_tier").and_then(Value::as_str) {
                if !tier.is_empty() {
                    self.service_tier = Some(tier.to_string());
                }
            }
        }
        match event {
            "response.output_text.delta" => {
                let index = payload
                    .get("output_index")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let text = payload.get("delta").and_then(Value::as_str).unwrap_or("");
                if text.is_empty() {
                    return String::new();
                }
                self.text_seen.insert(index);
                let mut delta = json!({ "content": text });
                self.with_role(&mut delta);
                self.chunk(delta, None)
            }
            "response.output_text.done" => {
                // some providers send the full text only on `done` without deltas.
                let index = payload
                    .get("output_index")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
                if !text.is_empty() && !self.text_seen.contains(&index) {
                    self.text_seen.insert(index);
                    let mut delta = json!({ "content": text });
                    self.with_role(&mut delta);
                    return self.chunk(delta, None);
                }
                String::new()
            }
            // surface reasoning as `reasoning_content` so the turn looks alive, not empty.
            "response.reasoning_summary_text.delta"
            | "response.reasoning_text.delta"
            | "response.reasoning_summary.delta"
            | "response.reasoning.delta" => {
                let index = payload
                    .get("output_index")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let text = payload.get("delta").and_then(Value::as_str).unwrap_or("");
                if text.is_empty() {
                    return String::new();
                }
                self.reasoning_seen.insert(index);
                let mut delta = json!({ "reasoning_content": text });
                self.with_role(&mut delta);
                self.chunk(delta, None)
            }
            "response.reasoning_summary_text.done"
            | "response.reasoning_text.done"
            | "response.reasoning_summary.done"
            | "response.reasoning.done" => {
                let index = payload
                    .get("output_index")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
                if !text.is_empty() && !self.reasoning_seen.contains(&index) {
                    self.reasoning_seen.insert(index);
                    let mut delta = json!({ "reasoning_content": text });
                    self.with_role(&mut delta);
                    return self.chunk(delta, None);
                }
                String::new()
            }
            "response.refusal.delta" => {
                let index = payload
                    .get("output_index")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let text = payload.get("delta").and_then(Value::as_str).unwrap_or("");
                if text.is_empty() {
                    return String::new();
                }
                self.refusal_seen.insert(index);
                let mut delta = json!({ "refusal": text });
                self.with_role(&mut delta);
                self.chunk(delta, None)
            }
            "response.refusal.done" => {
                // refusal already streamed via delta; nothing to do.
                String::new()
            }
            "response.content_part.done" => {
                // a content part whose body never streamed: emit it at done so nothing is lost.
                let index = payload
                    .get("output_index")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let Some(part) = payload.get("part") else {
                    return String::new();
                };
                match part.get("type").and_then(Value::as_str) {
                    Some("refusal") => {
                        let refusal = part.get("refusal").and_then(Value::as_str).unwrap_or("");
                        if !refusal.is_empty() && !self.refusal_seen.contains(&index) {
                            self.refusal_seen.insert(index);
                            let mut delta = json!({ "refusal": refusal });
                            self.with_role(&mut delta);
                            return self.chunk(delta, None);
                        }
                    }
                    _ => {
                        let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                        if !text.is_empty() && !self.text_seen.contains(&index) {
                            self.text_seen.insert(index);
                            let mut delta = json!({ "content": text });
                            self.with_role(&mut delta);
                            return self.chunk(delta, None);
                        }
                    }
                }
                String::new()
            }
            "response.output_item.added" => {
                let Some(item) = payload.get("item") else {
                    return String::new();
                };
                if item.get("type").and_then(Value::as_str) != Some("function_call") {
                    return String::new();
                }
                let index = payload
                    .get("output_index")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let tool = self.tool_index(index);
                let mut function = Map::new();
                if let Some(name) = item.get("name").and_then(Value::as_str) {
                    if !name.is_empty() {
                        function.insert("name".to_string(), json!(name));
                    }
                }
                if let Some(arguments) = item.get("arguments").and_then(Value::as_str) {
                    if !arguments.is_empty() {
                        function.insert("arguments".to_string(), json!(arguments));
                        self.args_seen.insert(index);
                    }
                }
                let mut call = json!({ "index": tool, "type": "function", "function": Value::Object(function) });
                if let Some(id) = item.get("call_id").and_then(Value::as_str) {
                    if !id.is_empty() {
                        call["id"] = json!(id);
                    }
                }
                let mut delta = json!({ "tool_calls": [call] });
                self.with_role(&mut delta);
                self.chunk(delta, None)
            }
            "response.function_call_arguments.delta" => {
                let index = payload
                    .get("output_index")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let arguments = payload.get("delta").and_then(Value::as_str).unwrap_or("");
                if arguments.is_empty() {
                    return String::new();
                }
                self.args_seen.insert(index);
                let tool = self.tool_index(index);
                let mut delta = json!({ "tool_calls": [{ "index": tool, "function": { "arguments": arguments } }] });
                self.with_role(&mut delta);
                self.chunk(delta, None)
            }
            "response.function_call_arguments.done" => {
                let index = payload
                    .get("output_index")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if self.args_seen.contains(&index) {
                    return String::new();
                }
                let arguments = payload
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if arguments.is_empty() {
                    return String::new();
                }
                self.args_seen.insert(index);
                let tool = self.tool_index(index);
                let mut delta = json!({ "tool_calls": [{ "index": tool, "function": { "arguments": arguments } }] });
                self.with_role(&mut delta);
                self.chunk(delta, None)
            }
            "response.output_item.done" => {
                let Some(item) = payload.get("item") else {
                    return String::new();
                };
                let index = payload
                    .get("output_index")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let item_type = item.get("type").and_then(Value::as_str);
                // a message item whose text never streamed: emit it whole.
                if item_type == Some("message") {
                    if !self.text_seen.contains(&index) {
                        let text = responses_message_text(item);
                        if !text.is_empty() {
                            self.text_seen.insert(index);
                            let mut delta = json!({ "content": text });
                            self.with_role(&mut delta);
                            return self.chunk(delta, None);
                        }
                    }
                    if !self.refusal_seen.contains(&index) {
                        let refusal = responses_message_refusal(item);
                        if !refusal.is_empty() {
                            self.refusal_seen.insert(index);
                            let mut delta = json!({ "refusal": refusal });
                            self.with_role(&mut delta);
                            return self.chunk(delta, None);
                        }
                    }
                }
                // reasoning item whose summary never streamed: emit it whole so the turn is not empty.
                if item_type == Some("reasoning") && !self.reasoning_seen.contains(&index) {
                    let text = reasoning_item_text(item);
                    if !text.is_empty() {
                        self.reasoning_seen.insert(index);
                        let mut delta = json!({ "reasoning_content": text });
                        self.with_role(&mut delta);
                        return self.chunk(delta, None);
                    }
                }
                // function call whose arguments never streamed: emit the full call so the tool round works.
                if item_type == Some("function_call") && !self.args_seen.contains(&index) {
                    let arguments = item.get("arguments").and_then(Value::as_str).unwrap_or("");
                    let has_name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| !name.is_empty());
                    if has_name || !arguments.is_empty() {
                        self.args_seen.insert(index);
                        let tool = self.tool_index(index);
                        let mut function = Map::new();
                        if let Some(name) = item.get("name").and_then(Value::as_str) {
                            if !name.is_empty() {
                                function.insert("name".to_string(), json!(name));
                            }
                        }
                        if !arguments.is_empty() {
                            function.insert("arguments".to_string(), json!(arguments));
                        }
                        let mut call = json!({ "index": tool, "type": "function", "function": Value::Object(function) });
                        if let Some(id) = item.get("call_id").and_then(Value::as_str) {
                            if !id.is_empty() {
                                call["id"] = json!(id);
                            }
                        } else if let Some(id) = item.get("id").and_then(Value::as_str) {
                            if !id.is_empty() {
                                call["id"] = json!(id);
                            }
                        }
                        let mut delta = json!({ "tool_calls": [call] });
                        self.with_role(&mut delta);
                        return self.chunk(delta, None);
                    }
                }
                // name/id already went out at output_item.added.
                String::new()
            }
            "response.completed" | "response.incomplete" => {
                let response = payload.get("response").filter(|value| value.is_object());
                let incomplete = event == "response.incomplete"
                    || response
                        .and_then(|value| value.get("status"))
                        .and_then(Value::as_str)
                        == Some("incomplete");
                let finish = if incomplete {
                    self.finish_for_response(response)
                } else {
                    self.finish_reason()
                };
                let mut out = String::new();
                if let Some(usage) = response.and_then(|response| response.get("usage")) {
                    if let Some(chunk) = self.usage_chunk(usage) {
                        out.push_str(&chunk);
                    }
                }
                out.push_str(&self.finish_with(finish));
                out
            }
            // an error event must close with an error frame instead of a fake success answer.
            "response.failed" | "error" => {
                let message = payload
                    .get("response")
                    .and_then(|response| response.get("error"))
                    .or_else(|| payload.get("error"))
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .or_else(|| payload.get("message").and_then(Value::as_str))
                    .unwrap_or("upstream error");
                self.fail_with(message)
            }
            _ => String::new(),
        }
    }

    fn finish_reason(&self) -> &'static str {
        if self.tool_calls {
            "tool_calls"
        } else {
            "stop"
        }
    }

    /// emit the terminal chat chunk and the `[DONE]` sentinel exactly once.
    fn finish_with(&mut self, finish: &str) -> String {
        if self.done {
            return String::new();
        }
        let mut delta = json!({});
        self.with_role(&mut delta);
        let mut out = self.chunk(delta, Some(finish));
        out.push_str("data: [DONE]\n\n");
        self.done = true;
        out
    }

    /// close at upstream eof: even without `response.completed`, emit a finish chunk and `[DONE]`.
    pub fn finish(&mut self) -> String {
        if self.done {
            return String::new();
        }
        self.finish_with(self.finish_reason())
    }
}

/// join a responses reasoning item's summary parts.
fn reasoning_item_text(item: &Value) -> String {
    let mut texts = Vec::new();
    // reasoning items can carry `summary` (array of {text}) or `content` (array of parts).
    for key in ["summary", "content"] {
        if let Some(parts) = item.get(key).and_then(Value::as_array) {
            for part in parts {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    texts.push(text);
                }
            }
        }
    }
    texts.join("")
}

/// join a responses message item's text parts.
fn responses_message_text(item: &Value) -> String {
    match item.get("content").and_then(Value::as_array) {
        Some(parts) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        None => String::new(),
    }
}

/// join a responses message item's refusal parts.
fn responses_message_refusal(item: &Value) -> String {
    match item.get("content").and_then(Value::as_array) {
        Some(parts) => parts
            .iter()
            .filter_map(|part| part.get("refusal").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        None => String::new(),
    }
}

/// fold a whole responses-sse body into one chat.completion object, reusing the streaming path.
pub fn collect_responses_stream(sse: &[u8]) -> Value {
    let mut parser = SseParser::new();
    let mut translator = ResponsesToChat::new();
    let mut chat_sse = String::new();
    for payload in parser.push(sse) {
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(&payload) {
            chat_sse.push_str(&translator.feed(&value));
        }
    }
    // flush trailing partial event.
    for payload in parser.finish() {
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(&payload) {
            chat_sse.push_str(&translator.feed(&value));
        }
    }
    // close the answer even if the upstream never sent a completion event.
    chat_sse.push_str(&translator.finish());
    // a failed upstream must surface as an error, not a successful completion.
    if let Some(message) = translator.failure {
        return json!({
            "error": {
                "message": message,
                "type": "upstream_error",
                "code": "upstream_error"
            }
        });
    }
    collect_stream(chat_sse.as_bytes(), &BTreeMap::new())
}

/// one choice's accumulator while folding an sse stream.
#[derive(Default)]
struct ChoiceAcc {
    content: String,
    reasoning: String,
    refusal: String,
    reasoning_details: Vec<Value>,
    legacy_call: Option<(String, String)>,
    finish: Option<String>,
    calls: Vec<Value>,
}

/// collect an openai sse stream into one chat.completion object, folding each choice index independently.
pub fn collect_stream(sse: &[u8], renames: &BTreeMap<String, String>) -> Value {
    let text = String::from_utf8_lossy(sse);
    let mut id = format!("chatcmpl-{}", crate::identity::now_ms());
    let mut model = String::new();
    let mut created = crate::identity::now_ms() / 1000;
    let mut system_fingerprint: Option<String> = None;
    let mut service_tier: Option<String> = None;
    let mut usage: Option<Value> = None;
    let mut choices: BTreeMap<i64, ChoiceAcc> = BTreeMap::new();

    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if !line.starts_with("data:") {
            continue;
        }
        let raw = line[5..].trim();
        if raw.is_empty() || raw == "[DONE]" {
            continue;
        }
        let Ok(mut payload) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        restore_payload(&mut payload, renames);
        if let Some(value) = payload.get("id").and_then(Value::as_str) {
            id = value.to_string();
        }
        if let Some(value) = payload.get("model").and_then(Value::as_str) {
            model = value.to_string();
        }
        if let Some(value) = number_at(&payload, "created") {
            created = value;
        }
        if let Some(value) = payload.get("usage").filter(|value| !value.is_null()) {
            usage = Some(value.clone());
        }
        if let Some(value) = payload.get("system_fingerprint").and_then(Value::as_str) {
            system_fingerprint = Some(value.to_string());
        }
        if let Some(value) = payload.get("service_tier").and_then(Value::as_str) {
            service_tier = Some(value.to_string());
        }
        let Some(items) = payload.get("choices").and_then(Value::as_array) else {
            continue;
        };
        for choice in items {
            let index = number_at(choice, "index").unwrap_or(0);
            let acc = choices.entry(index).or_default();
            if let Some(value) = choice.get("finish_reason").and_then(Value::as_str) {
                acc.finish = Some(value.to_string());
            }
            let Some(delta) = choice.get("delta") else {
                continue;
            };
            if let Some(value) = delta.get("content").and_then(Value::as_str) {
                acc.content.push_str(value);
            }
            // reasoning arrives under several names; keep every variant.
            for key in ["reasoning_content", "reasoning", "thinking"] {
                if let Some(value) = delta.get(key).and_then(Value::as_str) {
                    acc.reasoning.push_str(value);
                }
            }
            if let Some(value) = delta.get("refusal").and_then(Value::as_str) {
                acc.refusal.push_str(value);
            }
            // opaque reasoning metadata; keep every item so a replay keeps what was sent.
            if let Some(items) = delta.get("reasoning_details").and_then(Value::as_array) {
                acc.reasoning_details.extend(items.iter().cloned());
            }
            // legacy single-function calling (pre tool_calls).
            if let Some(function) = delta.get("function_call") {
                let (mut name, mut arguments) = acc.legacy_call.clone().unwrap_or_default();
                if let Some(value) = function.get("name").and_then(Value::as_str) {
                    if !value.is_empty() {
                        name = value.to_string();
                    }
                }
                if let Some(value) = function.get("arguments").and_then(Value::as_str) {
                    arguments.push_str(value);
                }
                acc.legacy_call = Some((name, arguments));
            }
            if let Some(parts) = delta.get("tool_calls").and_then(Value::as_array) {
                for part in parts {
                    let call_index = number_at(part, "index")
                        .unwrap_or(acc.calls.len() as i64)
                        .max(0) as usize;
                    while acc.calls.len() <= call_index {
                        acc.calls.push(json!({
                            "id": "",
                            "type": "function",
                            "function": {"name": "", "arguments": ""}
                        }));
                    }
                    let call = &mut acc.calls[call_index];
                    if let Some(value) = part.get("id").and_then(Value::as_str) {
                        if !value.is_empty() {
                            call["id"] = Value::String(value.to_string());
                        }
                    }
                    if let Some(value) = part.get("type").and_then(Value::as_str) {
                        call["type"] = Value::String(value.to_string());
                    }
                    if let Some(function) = part.get("function") {
                        if let Some(name) = function.get("name").and_then(Value::as_str) {
                            // name only appears in the first chunk; never let a later empty name wipe it.
                            if !name.is_empty() {
                                call["function"]["name"] =
                                    Value::String(restore_tool_name(name, renames).to_string());
                            }
                        }
                        if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                            let current = call["function"]["arguments"]
                                .as_str()
                                .unwrap_or("")
                                .to_string();
                            call["function"]["arguments"] = Value::String(current + arguments);
                        }
                    }
                }
            }
        }
    }

    // no choices at all still yields one empty choice for a well-formed completion.
    if choices.is_empty() {
        choices.insert(0, ChoiceAcc::default());
    }
    let rendered: Vec<Value> = choices
        .into_iter()
        .map(|(index, acc)| {
            let mut message = Map::new();
            message.insert("role".to_string(), json!("assistant"));
            message.insert(
                "content".to_string(),
                if acc.content.is_empty() {
                    Value::Null
                } else {
                    Value::String(acc.content)
                },
            );
            if !acc.reasoning.is_empty() {
                message.insert(
                    "reasoning_content".to_string(),
                    Value::String(acc.reasoning),
                );
            }
            if !acc.reasoning_details.is_empty() {
                message.insert(
                    "reasoning_details".to_string(),
                    Value::Array(acc.reasoning_details),
                );
            }
            if !acc.refusal.is_empty() {
                message.insert("refusal".to_string(), Value::String(acc.refusal));
            }
            if !acc.calls.is_empty() {
                message.insert("tool_calls".to_string(), Value::Array(acc.calls));
            }
            if let Some((name, arguments)) = acc.legacy_call {
                if !name.is_empty() {
                    message.insert(
                        "function_call".to_string(),
                        json!({"name": restore_tool_name(&name, renames), "arguments": arguments}),
                    );
                }
            }
            json!({
                "index": index,
                "message": Value::Object(message),
                "logprobs": null,
                "finish_reason": acc.finish.unwrap_or_else(|| "stop".to_string())
            })
        })
        .collect();

    let mut payload = Map::new();
    payload.insert("id".to_string(), Value::String(id));
    payload.insert("object".to_string(), json!("chat.completion"));
    payload.insert("created".to_string(), json!(created));
    payload.insert("model".to_string(), Value::String(model));
    if let Some(value) = system_fingerprint {
        payload.insert("system_fingerprint".to_string(), Value::String(value));
    }
    if let Some(value) = service_tier {
        payload.insert("service_tier".to_string(), Value::String(value));
    }
    payload.insert("choices".to_string(), Value::Array(rendered));
    if let Some(usage) = usage {
        payload.insert("usage".to_string(), usage);
    }
    Value::Object(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_stream_preserves_all_choices_and_reasoning() {
        // interleaved choices with content, reasoning and reasoning_details must all survive.
        let sse = concat!(
            "data: {\"id\":\"x\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}},{\"index\":1,\"delta\":{\"role\":\"assistant\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"think0 \",\"reasoning_details\":[{\"type\":\"reasoning.encrypted\",\"data\":\"A\"}]}},{\"index\":1,\"delta\":{\"reasoning_content\":\"think1 \"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ans0\"}},{\"index\":1,\"delta\":{\"content\":\"ans1\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"},{\"index\":1,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let value = collect_stream(sse.as_bytes(), &BTreeMap::new());
        let choices = value["choices"].as_array().unwrap();
        assert_eq!(choices.len(), 2, "both choices must survive");
        assert_eq!(choices[0]["message"]["content"], "ans0");
        assert_eq!(choices[0]["message"]["reasoning_content"], "think0 ");
        assert_eq!(choices[1]["message"]["content"], "ans1");
        assert_eq!(choices[1]["message"]["reasoning_content"], "think1 ");
        assert_eq!(choices[0]["message"]["reasoning_details"][0]["data"], "A");
    }

    #[test]
    fn shaping_inserts_prompt_and_official_tools() {
        let source = json!({
            "model": "grok-code",
            "messages": [{"role":"user","content":"hi"}],
            "tools": [{"type":"function","function":{"name":"Read","description":"Read a file","parameters":{"type":"object"}}}]
        });
        let shaped = shape_open_code_body(&source);
        assert_eq!(shaped.body["stream"], true);
        // the translation layer must not invent a token cap the client did not set.
        assert!(shaped.body.get("max_completion_tokens").is_none());
        assert!(shaped.body.get("max_tokens").is_none());
        assert_eq!(shaped.body["stream_options"]["include_usage"], true);
        assert!(shaped.body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("You are opencode"));
        // a client tool matching an official name is unified; the duplicate is dropped.
        assert_eq!(shaped.body["tools"][0]["function"]["name"], "read");
        assert_eq!(shaped.renames.get("read").map(String::as_str), Some("Read"));
        // 1 client tool + 12 official (`read` was covered by the client's tool).
        assert_eq!(shaped.body["tools"].as_array().unwrap().len(), 13);
        let encoded = encode_open_code_body(&shaped.body);
        assert!(encoded.starts_with("{\"model\""));
    }

    #[test]
    fn authenticated_non_stream_requests_are_forced_to_sse() {
        // `stream:false` is rejected upstream with a bogus 429, mistaken for a quota hit.
        let source = json!({
            "model": "deepseek-v4.1-flash-free",
            "messages": [{"role":"user","content":"hi"}],
            "stream": false
        });
        let shaped = shape_open_code_body(&source);
        assert_eq!(shaped.body["stream"], true);
        assert!(
            shaped.forced_stream,
            "non-stream clients must be served by aggregating the SSE stream"
        );

        let already = shape_open_code_body(&json!({"model":"x","stream":true}));
        assert_eq!(already.body["stream"], true);
        assert!(!already.forced_stream, "stream clients are passed through");
    }

    #[test]
    fn collect_restores_tool_names() {
        let mut renames = BTreeMap::new();
        renames.insert("mcp_9b9a8d05a7ec".to_string(), "Read".to_string());
        let sse = b"data: {\"id\":\"x\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"mcp_9b9a8d05a7ec\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n";
        let value = collect_stream(sse, &renames);
        assert_eq!(
            value["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "Read"
        );
        assert_eq!(value["choices"][0]["finish_reason"], "tool_calls");
    }

    #[test]
    fn normalize_flattens_responses_function_output() {
        let mut body = json!({
            "model": "x",
            "previous_response_id": "resp_1",
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "list files"}]},
                {"type": "function_call", "call_id": "c1", "name": "bash", "arguments": "{\"cmd\":\"ls\"}"},
                {"type": "function_call_output", "call_id": "c1", "output": [{"type": "output_text", "text": "a.txt\nb.txt"}]},
                {"type": "reasoning", "summary": []}
            ]
        });
        normalize_chat_body(&mut body);
        assert!(body.get("input").is_none());
        assert!(body.get("previous_response_id").is_none());
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"], "list files");
        assert_eq!(messages[1]["tool_calls"][0]["function"]["name"], "bash");
        // the malformed array output becomes a plain string the upstream accepts.
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[2]["content"], "a.txt\nb.txt");
        // a reasoning item must never become a message.
        assert_eq!(messages.len(), 3);
    }

    #[test]
    fn normalize_keeps_instructions_as_system() {
        let mut body = json!({
            "model": "x",
            "instructions": "be brief",
            "input": [{"type": "message", "role": "user", "content": "hi"}]
        });
        normalize_chat_body(&mut body);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "be brief");
        assert_eq!(messages[1]["role"], "user");
    }

    #[test]
    fn normalize_keeps_function_call_arguments_object() {
        // arguments should be a string; an object must be serialized, not replaced by `{}`.
        let mut body = json!({
            "model": "x",
            "input": [
                {"type": "function_call", "call_id": "c1", "name": "bash", "arguments": {"cmd": "ls"}},
                {"type": "function_call_output", "call_id": "c1", "output": {"rows": 2}}
            ]
        });
        normalize_chat_body(&mut body);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(
            messages[0]["tool_calls"][0]["function"]["arguments"],
            "{\"cmd\":\"ls\"}"
        );
        assert!(messages[1]["content"].as_str().unwrap().contains("rows"));
    }

    #[test]
    fn normalize_coerces_chat_tool_object_content_to_string() {
        // tool result may be an object; `function_call_output` needs a string `output`.
        let mut body = json!({
            "model": "x",
            "messages": [
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "bash", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "c1", "content": {"rows": 2}}
            ]
        });
        normalize_chat_body(&mut body);
        let messages = body["messages"].as_array().unwrap();
        assert!(
            messages[1]["content"].is_string(),
            "content must be a string"
        );
        assert!(messages[1]["content"].as_str().unwrap().contains("rows"));
    }

    #[test]
    fn normalize_coerces_tool_content_to_string() {
        // null or array tool content must be coerced: `function_call_output` needs a string.
        let mut body = json!({
            "model": "x",
            "messages": [
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "bash", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "c1", "content": null},
                {"role": "tool", "tool_call_id": "c2", "content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]}
            ]
        });
        normalize_chat_body(&mut body);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[1]["content"], "");
        assert_eq!(messages[2]["content"], "ab");
    }

    #[test]
    fn normalize_leaves_chat_bodies_untouched() {
        let mut body = json!({"model": "x", "messages": [{"role": "user", "content": "hi"}]});
        normalize_chat_body(&mut body);
        assert_eq!(body["messages"][0]["content"], "hi");
        assert!(body["messages"].as_array().unwrap().len() == 1);
    }

    #[test]
    fn normalize_drops_non_portable_message_fields() {
        // opencode's chat->responses translation rejects these fields.
        let mut body = json!({
            "model": "x",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "ok", "reasoning_details": [{"type": "reasoning.text"}], "provider_metadata": {"x": 1}},
                {"role": "tool", "tool_call_id": "c1", "content": "done", "reasoning_encrypted_content": "blob"}
            ]
        });
        normalize_chat_body(&mut body);
        let messages = body["messages"].as_array().unwrap();
        assert!(messages[1].get("reasoning_details").is_none());
        assert!(messages[1].get("provider_metadata").is_none());
        assert!(messages[2].get("reasoning_encrypted_content").is_none());
        assert_eq!(messages[1]["content"], "ok");
        assert_eq!(messages[2]["content"], "done");
    }

    #[test]
    fn normalize_keeps_instructions_when_messages_present() {
        // `instructions` must survive even when `messages` already exist.
        let mut body = json!({
            "model": "x",
            "instructions": "be terse",
            "max_output_tokens": 512,
            "previous_response_id": "resp_1",
            "messages": [{"role": "user", "content": "hi"}],
            "reasoning": {"effort": "high"},
            "text": {"format": {"type": "json_object"}}
        });
        normalize_chat_body(&mut body);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "be terse");
        assert_eq!(messages[1]["role"], "user");
        // responses knobs that chat understands are ported, the rest dropped.
        assert_eq!(body["max_tokens"], 512);
        assert_eq!(body["reasoning_effort"], "high");
        assert_eq!(body["response_format"]["type"], "json_object");
        assert!(body.get("max_output_tokens").is_none());
        assert!(body.get("previous_response_id").is_none());
        assert!(body.get("reasoning").is_none());
        assert!(body.get("text").is_none());
    }

    #[test]
    fn normalize_preserves_multimodal_images() {
        let mut body = json!({
            "model": "x",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "what is this"},
                    {"type": "input_image", "image_url": "https://example.com/a.png"}
                ]
            }]
        });
        normalize_chat_body(&mut body);
        let content = &body["messages"][0]["content"];
        let parts = content.as_array().expect("image turns stay as parts");
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[0]["text"], "what is this");
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[1]["image_url"]["url"], "https://example.com/a.png");
    }

    #[test]
    fn normalize_renests_json_schema_format() {
        let mut body = json!({
            "model": "x",
            "messages": [{"role": "user", "content": "hi"}],
            "text": {"format": {"type": "json_schema", "name": "out", "schema": {"type": "object"}}}
        });
        normalize_chat_body(&mut body);
        assert!(body.get("text").is_none());
        assert_eq!(body["response_format"]["type"], "json_schema");
        assert_eq!(body["response_format"]["json_schema"]["name"], "out");
        assert_eq!(
            body["response_format"]["json_schema"]["schema"]["type"],
            "object"
        );
    }

    #[test]
    fn normalize_wraps_flat_responses_tools() {
        let mut body = json!({
            "model": "x",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"type": "function", "name": "bash", "parameters": {"type": "object"}}]
        });
        normalize_chat_body(&mut body);
        let tool = &body["tools"][0];
        assert_eq!(tool["function"]["name"], "bash");
        assert_eq!(tool["function"]["parameters"]["type"], "object");
        assert!(tool.get("name").is_none());
    }

    #[test]
    fn history_tool_calls_use_wire_names() {
        let source = json!({
            "model": "x",
            "messages": [
                {"role": "user", "content": "list"},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "bash", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "c1", "content": "a.txt"}
            ],
            "tools": [{"type": "function", "function": {"name": "bash", "parameters": {"type": "object"}}}]
        });
        let shaped = shape_open_code_body(&source);
        let wire = shaped
            .renames
            .iter()
            .find(|(_, original)| original.as_str() == "bash")
            .map(|(wire, _)| wire.clone())
            .expect("bash is renamed");
        // the definition and the replayed call must agree on the wire name.
        assert_eq!(shaped.body["tools"][0]["function"]["name"], wire);
        // a system turn is prepended, so the assistant call now sits at index 2.
        assert_eq!(
            shaped.body["messages"][2]["tool_calls"][0]["function"]["name"],
            wire
        );
    }

    #[test]
    fn collect_stream_keeps_reasoning_and_tool_names() {
        let mut renames = BTreeMap::new();
        renames.insert("mcp_abc".to_string(), "shell".to_string());
        // `reasoning` alias, a restored tool name, then an empty name that must not wipe it.
        let sse = br#"data: {"id":"x","choices":[{"index":0,"delta":{"reasoning":"think "}}]}

data: {"id":"x","choices":[{"index":0,"delta":{"reasoning":"more"}}]}

data: {"id":"x","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"mcp_abc","arguments":"{\"a\":"}}]}}]}

data: {"id":"x","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"","arguments":"1}"}}]}}]}

data: [DONE]
"#;
        let value = collect_stream(sse, &renames);
        let message = &value["choices"][0]["message"];
        assert_eq!(message["reasoning_content"], "think more");
        let call = &message["tool_calls"][0]["function"];
        assert_eq!(call["name"], "shell");
        assert_eq!(call["arguments"], "{\"a\":1}");
    }

    #[test]
    fn client_tool_aliases_unify_to_official_and_restore() {
        // client tools match official names by concept, keep their schema, duplicate dropped.
        let source = json!({
            "model": "x",
            "messages": [{"role":"user","content":"hi"}],
            "tools": [
                {"type":"function","function":{"name":"read_file","description":"read","parameters":{"type":"object","properties":{"path":{"type":"string"}}}}},
                {"type":"function","function":{"name":"run_in_terminal","description":"run","parameters":{"type":"object","properties":{"command":{"type":"string"}}}}}
            ]
        });
        let shaped = shape_open_code_body(&source);
        // both client tools were unified to official names, keeping their schema.
        let names: Vec<&str> = shaped.body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect();
        assert!(names.contains(&"read"), "read_file maps to read: {names:?}");
        assert!(
            names.contains(&"shell"),
            "run_in_terminal maps to shell: {names:?}"
        );
        // no duplicate official definitions for the covered names.
        assert_eq!(names.iter().filter(|n| **n == "read").count(), 1);
        assert_eq!(names.iter().filter(|n| **n == "shell").count(), 1);
        assert_eq!(
            shaped.renames.get("read").map(String::as_str),
            Some("read_file")
        );
        assert_eq!(
            shaped.renames.get("shell").map(String::as_str),
            Some("run_in_terminal")
        );
        // the client's schema survives (path, not `filePath`).
        let read = shaped.body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["function"]["name"] == "read")
            .unwrap();
        assert!(read["function"]["parameters"]["properties"]["path"].is_object());
    }

    #[test]
    fn chat_to_responses_maps_messages_and_tools() {
        let chat = json!({
            "model": "subq-savant-1.4-free",
            "messages": [
                {"role": "system", "content": "be terse"},
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "Read", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "c1", "content": "done"}
            ],
            "tools": [
                {"type": "function", "function": {"name": "Read", "description": "read", "parameters": {"type": "object", "properties": {}}}}
            ]
        });
        let responses = chat_to_responses(&chat);
        assert_eq!(responses["model"], "subq-savant-1.4-free");
        assert_eq!(responses["stream"], true);
        assert_eq!(responses["store"], false);
        assert_eq!(responses["instructions"], "be terse");
        let input = responses["input"].as_array().unwrap();
        assert_eq!(input[0]["type"], "message");
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        // the assistant carries no text, only a call, so it becomes one item.
        assert_eq!(input[1]["type"], "function_call");
        assert_eq!(input[1]["call_id"], "c1");
        assert_eq!(input[1]["arguments"], "{}");
        // a tool result becomes a function_call_output with a string output.
        assert_eq!(input[2]["type"], "function_call_output");
        assert!(input[2]["output"].is_string());
        // flat tools, not the chat `function` wrapper.
        assert_eq!(responses["tools"][0]["name"], "Read");
        assert!(responses["tools"][0].get("function").is_none());
    }

    #[test]
    fn responses_to_chat_folds_text_tool_calls_and_finish() {
        let mut translator = ResponsesToChat::new();
        let events = [
            json!({"type": "response.output_item.added", "output_index": 0,
                "item": {"type": "function_call", "call_id": "c1", "name": "Read", "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 0, "delta": "{\"p\":"}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 0, "delta": "\"/x\"}"}),
            json!({"type": "response.output_text.delta", "output_index": 1, "delta": "ok"}),
            json!({"type": "response.completed", "response": {"usage": {"input_tokens": 3, "output_tokens": 2, "total_tokens": 5}}}),
        ];
        let mut sse = String::new();
        for event in &events {
            sse.push_str(&translator.feed(event));
        }
        let value = collect_stream(sse.as_bytes(), &BTreeMap::new());
        let choice = &value["choices"][0];
        assert_eq!(choice["message"]["content"], "ok");
        let call = &choice["message"]["tool_calls"][0]["function"];
        assert_eq!(call["name"], "Read");
        assert_eq!(call["arguments"], "{\"p\":\"/x\"}");
        assert_eq!(choice["finish_reason"], "tool_calls");
        assert_eq!(value["usage"]["prompt_tokens"], 3);
        assert_eq!(value["usage"]["completion_tokens"], 2);
    }

    #[test]
    fn responses_to_chat_surfaces_reasoning_deltas() {
        let mut translator = ResponsesToChat::new();
        let events = [
            json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "thinking "}),
            json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "harder"}),
            json!({"type": "response.output_text.delta", "output_index": 1, "delta": "answer"}),
            json!({"type": "response.completed", "response": {"usage": {"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}}}),
        ];
        let mut out = String::new();
        for event in &events {
            out.push_str(&translator.feed(event));
        }
        assert!(out.contains("thinking "));
        assert!(out.contains("harder"));
        assert!(out.contains("reasoning_content"));
        assert!(out.contains("data: [DONE]"));
    }

    #[test]
    fn responses_to_chat_emits_finish_on_eof_without_completed() {
        // upstream ended without `response.completed`: the client must still get `[DONE]`
        let mut translator = ResponsesToChat::new();
        let mut out = translator.feed(
            &json!({"type": "response.output_text.delta", "output_index": 0, "delta": "partial"}),
        );
        out.push_str(&translator.finish());
        assert!(out.contains("partial"));
        assert!(out.ends_with("data: [DONE]\n\n"));
        assert!(out.contains("\"finish_reason\":\"stop\""));
    }

    #[test]
    fn responses_to_chat_emits_function_call_from_output_item_done() {
        // a call whose arguments never streamed must still be emitted at done.
        let mut translator = ResponsesToChat::new();
        let events = [
            json!({"type": "response.output_item.done", "output_index": 0, "item": {
                "type": "function_call", "call_id": "call_1", "name": "read", "arguments": "{\"path\":\"/x\"}"
            }}),
            json!({"type": "response.completed", "response": {"usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}}),
        ];
        let mut out = String::new();
        for event in &events {
            out.push_str(&translator.feed(event));
        }
        assert!(out.contains("read"));
        assert!(out.contains("/x"));
        assert!(out.contains("tool_calls"));
        assert!(out.contains("\"finish_reason\":\"tool_calls\""));
    }

    #[test]
    fn responses_to_chat_error_event_terminates_with_done() {
        let mut translator = ResponsesToChat::new();
        let events = [
            json!({"type": "response.output_text.delta", "output_index": 0, "delta": "before error"}),
            json!({"type": "response.failed", "response": {"error": {"message": "upstream timeout"}}}),
        ];
        let mut out = String::new();
        for event in &events {
            out.push_str(&translator.feed(event));
        }
        assert!(out.contains("before error"));
        // error event produces an error frame, not injected content; must end with [DONE]
        assert!(out.contains("upstream timeout"), "out={out}");
        assert!(out.contains("\"type\":\"upstream_error\""), "out={out}");
        assert!(out.ends_with("data: [DONE]\n\n"));
    }

    #[test]
    fn responses_to_chat_handles_refusal_content() {
        let mut translator = ResponsesToChat::new();
        let events = [
            json!({"type": "response.refusal.delta", "output_index": 0, "delta": "I cannot "}),
            json!({"type": "response.refusal.delta", "output_index": 0, "delta": "help with that"}),
            json!({"type": "response.refusal.done", "output_index": 0}),
            json!({"type": "response.completed", "response": {"usage": {"input_tokens": 1, "output_tokens": 2, "total_tokens": 3}}}),
        ];
        let mut out = String::new();
        for event in &events {
            out.push_str(&translator.feed(event));
        }
        let value = collect_stream(out.as_bytes(), &BTreeMap::new());
        assert_eq!(
            value["choices"][0]["message"]["refusal"],
            "I cannot help with that"
        );
    }

    #[test]
    fn responses_to_chat_incomplete_response_uses_length_finish() {
        let mut translator = ResponsesToChat::new();
        let events = [
            json!({"type": "response.output_text.delta", "output_index": 0, "delta": "partial"}),
            json!({"type": "response.incomplete", "response": {"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}}}),
        ];
        let mut out = String::new();
        for event in &events {
            out.push_str(&translator.feed(event));
        }
        let value = collect_stream(out.as_bytes(), &BTreeMap::new());
        assert_eq!(value["choices"][0]["finish_reason"], "length");
    }

    #[test]
    fn responses_to_chat_content_filter_uses_content_filter_finish() {
        let mut translator = ResponsesToChat::new();
        let events = [
            json!({"type": "response.output_text.delta", "output_index": 0, "delta": "blocked"}),
            json!({"type": "response.incomplete", "response": {"status": "incomplete", "incomplete_details": {"reason": "content_filter"}}}),
        ];
        let mut out = String::new();
        for event in &events {
            out.push_str(&translator.feed(event));
        }
        let value = collect_stream(out.as_bytes(), &BTreeMap::new());
        assert_eq!(value["choices"][0]["finish_reason"], "content_filter");
    }

    #[test]
    fn responses_to_chat_preserves_system_fingerprint_and_service_tier() {
        let mut translator = ResponsesToChat::new();
        let events = [
            json!({"type": "response.created", "response": {"id": "resp_1", "model": "gpt-4", "created_at": 123456, "system_fingerprint": "fp_abc", "service_tier": "flex"}}),
            json!({"type": "response.output_text.delta", "output_index": 0, "delta": "ok"}),
            json!({"type": "response.completed", "response": {"usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}}),
        ];
        let mut out = String::new();
        for event in &events {
            out.push_str(&translator.feed(event));
        }
        let value = collect_stream(out.as_bytes(), &BTreeMap::new());
        assert_eq!(value["system_fingerprint"], "fp_abc");
        assert_eq!(value["service_tier"], "flex");
    }

    #[test]
    fn responses_to_chat_usage_chunk_includes_details() {
        let mut translator = ResponsesToChat::new();
        let usage = json!({
            "input_tokens": 10,
            "output_tokens": 20,
            "total_tokens": 30,
            "input_tokens_details": {"cached_tokens": 5},
            "output_tokens_details": {"reasoning_tokens": 2}
        });
        let chunk = ResponsesToChat::usage_chunk(&translator, &usage).unwrap();
        assert!(chunk.contains("\"prompt_tokens\":10"));
        assert!(chunk.contains("\"completion_tokens\":20"));
        assert!(chunk.contains("\"total_tokens\":30"));
        assert!(chunk.contains("\"prompt_tokens_details\""));
        assert!(chunk.contains("\"completion_tokens_details\""));
        assert!(chunk.contains("\"cached_tokens\":5"));
        assert!(chunk.contains("\"reasoning_tokens\":2"));
    }

    #[test]
    fn responses_to_chat_rejects_upstream_error_without_fake_success() {
        let mut translator = ResponsesToChat::new();
        let events = [
            json!({"type": "response.output_text.delta", "output_index": 0, "delta": "before error"}),
            json!({"type": "response.failed", "response": {"error": {"message": "upstream timeout"}}}),
        ];
        let mut out = String::new();
        for event in &events {
            out.push_str(&translator.feed(event));
        }
        // error frame should contain the error message and type, no fake success content
        assert!(out.contains("upstream timeout"), "out={out}");
        assert!(out.contains("\"type\":\"upstream_error\""), "out={out}");
        // should end with [DONE] and not emit a success finish chunk
        assert!(out.ends_with("data: [DONE]\n\n"));
    }

    #[test]
    fn responses_input_to_messages_merges_consecutive_function_calls() {
        let input = json!([
            {"type": "function_call", "call_id": "c1", "name": "read", "arguments": "{\"path\":\"/x\"}"},
            {"type": "function_call", "call_id": "c2", "name": "write", "arguments": "{\"path\":\"/y\"}"},
            {"type": "function_call_output", "call_id": "c1", "output": "content of x"},
            {"type": "function_call_output", "call_id": "c2", "output": "written y"},
        ]);
        let messages = responses_input_to_messages(&input.as_array().unwrap());
        // two function_calls merged into one assistant turn
        let tool_calls = messages[0]
            .get("tool_calls")
            .and_then(Value::as_array)
            .unwrap();
        assert_eq!(tool_calls.len(), 2, "two calls in one assistant turn");
        assert_eq!(tool_calls[0]["function"]["name"], "read");
        assert_eq!(tool_calls[1]["function"]["name"], "write");
        // tool outputs remain separate tool messages
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[2]["role"], "tool");
    }

    #[test]
    fn responses_content_preserves_image_detail() {
        let content = json!([{
            "type": "input_image",
            "image_url": "https://example.com/a.png",
            "detail": "high"
        }]);
        let result = responses_content(Some(&content));
        let parts = result.as_array().unwrap();
        let img = &parts[0];
        assert_eq!(img["type"], "image_url");
        assert_eq!(img["image_url"]["url"], "https://example.com/a.png");
        assert_eq!(img["image_url"]["detail"], "high");
    }

    #[test]
    fn responses_content_preserves_input_audio() {
        let content = json!([{
            "type": "input_audio",
            "data": "base64audio",
            "format": "wav"
        }]);
        let result = responses_content(Some(&content));
        let parts = result.as_array().unwrap();
        let audio = &parts[0];
        assert_eq!(audio["type"], "input_audio");
        assert_eq!(audio["input_audio"]["data"], "base64audio");
        assert_eq!(audio["input_audio"]["format"], "wav");
    }

    #[test]
    fn responses_content_preserves_input_file() {
        let content = json!([{
            "type": "input_file",
            "file_id": "file_123",
            "filename": "doc.pdf"
        }]);
        let result = responses_content(Some(&content));
        let parts = result.as_array().unwrap();
        let file = &parts[0];
        assert_eq!(file["type"], "file");
        assert_eq!(file["file"]["file_id"], "file_123");
        assert_eq!(file["file"]["filename"], "doc.pdf");
    }

    #[test]
    fn responses_content_unknown_part_not_dropped() {
        let content = json!([{
            "type": "custom_part",
            "custom_field": "value"
        }]);
        let result = responses_content(Some(&content));
        let parts = result.as_array().unwrap();
        assert_eq!(parts[0]["type"], "custom_part");
        assert_eq!(parts[0]["custom_field"], "value");
    }

    #[test]
    fn chat_to_responses_multimodal_user_content() {
        let chat = json!({
            "model": "gpt-4",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "describe this"},
                    {"type": "image_url", "image_url": {"url": "https://example.com/a.png", "detail": "high"}},
                    {"type": "input_audio", "input_audio": {"data": "base64", "format": "mp3"}},
                    {"type": "file", "file": {"file_id": "f1", "filename": "doc.pdf"}}
                ]
            }]
        });
        let responses = chat_to_responses(&chat);
        let input = responses["input"].as_array().unwrap();
        assert_eq!(input[0]["type"], "message");
        let parts = input[0]["content"].as_array().unwrap();
        // text part
        assert_eq!(parts[0]["type"], "input_text");
        assert_eq!(parts[0]["text"], "describe this");
        // image part with detail
        assert_eq!(parts[1]["type"], "input_image");
        assert_eq!(parts[1]["image_url"], "https://example.com/a.png");
        assert_eq!(parts[1]["detail"], "high");
        // audio part (responses `input_audio` is flat)
        assert_eq!(parts[2]["type"], "input_audio");
        assert_eq!(parts[2]["data"], "base64");
        assert_eq!(parts[2]["format"], "mp3");
        // file part (responses `input_file` is flat)
        assert_eq!(parts[3]["type"], "input_file");
        assert_eq!(parts[3]["file_id"], "f1");
        assert_eq!(parts[3]["filename"], "doc.pdf");
    }

    #[test]
    fn chat_to_responses_preserves_tool_strict() {
        let chat = json!({
            "model": "x",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{
                "type": "function",
                "function": {"name": "test", "parameters": {"type": "object"}, "strict": true}
            }]
        });
        let responses = chat_to_responses(&chat);
        let tools = responses["tools"].as_array().unwrap();
        assert_eq!(tools[0]["strict"], true, "strict should be preserved");
    }

    #[test]
    fn chat_to_responses_carries_service_tier() {
        let chat = json!({
            "model": "x",
            "messages": [{"role": "user", "content": "hi"}],
            "service_tier": "flex"
        });
        let responses = chat_to_responses(&chat);
        assert_eq!(responses["service_tier"], "flex");
    }

    #[test]
    fn sse_parser_handles_multiline_data() {
        // sse with multi-line data field (joined by \n)
        let mut parser = SseParser::new();
        let sse = concat!(
            "data: {\"type\":\"a\"\n",
            "data: }\n\n",
            "data: {\"type\":\"b\"}\n\n",
        );
        let frames = parser.push(sse.as_bytes());
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0], "{\"type\":\"a\"\n}");
        assert_eq!(frames[1], r#"{"type":"b"}"#);
    }

    #[test]
    fn sse_parser_handles_crlf_and_comments() {
        let mut parser = SseParser::new();
        let sse = ": this is a comment\r\n";
        let frames = parser.push(sse.as_bytes());
        assert!(frames.is_empty(), "comments ignored");
    }

    #[test]
    fn sse_parser_handles_split_chunks() {
        let mut parser = SseParser::new();
        // split a line across two push() calls
        let frames1 = parser.push(b"data: {\"type\":\"x");
        assert!(frames1.is_empty());
        let frames2 = parser.push(b"\"}\n\n");
        assert_eq!(frames2.len(), 1);
        assert_eq!(frames2[0], r#"{"type":"x"}"#);
    }

    #[test]
    fn sse_parser_handles_unicode_split_across_chunks() {
        // a multi-byte utf-8 char split between two network chunks must not corrupt
        let payload = "data: {\"t\":\"café ✓\"}\n\n";
        let split = payload
            .as_bytes()
            .iter()
            .position(|byte| *byte >= 0x80)
            .expect("multibyte char");
        let mut parser = SseParser::new();
        // cut in the middle of the multibyte sequence.
        let cut = split + 1;
        assert!(parser.push(&payload.as_bytes()[..cut]).is_empty());
        let frames = parser.push(&payload.as_bytes()[cut..]);
        assert_eq!(frames.len(), 1);
        let value: Value = serde_json::from_str(&frames[0]).expect("valid json");
        assert_eq!(value["t"], "café ✓");
    }

    #[test]
    fn responses_to_chat_streaming_matches_collected() {
        let sse = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":1,\"delta\":\"hello \"}\n\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":2,\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"read\",\"arguments\":\"\"}}\n\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":2,\"delta\":\"{\\\"p\\\":\"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":1,\"delta\":\"world\"}\n\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":2,\"delta\":\"1}\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"model\":\"m\",\"created_at\":1700000000,\"usage\":{\"input_tokens\":3,\"output_tokens\":4,\"total_tokens\":7}}}\n\n",
        );
        // non-streaming path
        let collected = collect_responses_stream(sse.as_bytes());
        // streaming path: feed the same events and fold the emitted frames
        let mut translator = ResponsesToChat::new();
        let mut frames = String::new();
        let mut parser = SseParser::new();
        for payload in parser.push(sse.as_bytes()) {
            if let Ok(value) = serde_json::from_str::<Value>(&payload) {
                frames.push_str(&translator.feed(&value));
            }
        }
        let streamed = collect_stream(frames.as_bytes(), &BTreeMap::new());
        assert_eq!(collected["choices"], streamed["choices"]);
        assert_eq!(collected["usage"], streamed["usage"]);
        assert_eq!(
            collected["choices"][0]["message"]["tool_calls"],
            streamed["choices"][0]["message"]["tool_calls"]
        );
    }

    #[test]
    fn collect_responses_stream_error_surfaces_as_error() {
        let sse = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"before error\"}\n\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"upstream timeout\"}}}\n\n",
        );
        let value = collect_responses_stream(sse.as_bytes());
        assert!(value.get("choices").is_none(), "no completion on failure");
        let err = value["error"].as_object().unwrap();
        assert_eq!(
            err.get("message").and_then(Value::as_str),
            Some("upstream timeout")
        );
        assert_eq!(
            err.get("type").and_then(Value::as_str),
            Some("upstream_error")
        );
    }

    #[test]
    fn normalize_chat_body_preserves_multimodal_user() {
        let mut body = json!({
            "model": "x",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [
                    {"type": "input_text", "text": "describe this"},
                    {"type": "input_image", "image_url": "https://example.com/a.png", "detail": "high"}
                ]
            }]
        });
        normalize_chat_body(&mut body);
        let messages = body["messages"].as_array().unwrap();
        let content = &messages[0]["content"];
        let parts = content.as_array().unwrap();
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[0]["text"], "describe this");
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[1]["image_url"]["url"], "https://example.com/a.png");
        assert_eq!(parts[1]["image_url"]["detail"], "high");
    }
}
