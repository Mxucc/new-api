use std::{
    collections::{HashMap, HashSet},
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use aho_corasick::AhoCorasick;
use regex::Regex;
use serde_json::{Map, Value, json};

pub const MODE_PASSTHROUGH: &str = "passthrough";
pub const MODE_FLATTEN: &str = "flatten";
pub const MODE_FUNCTION_WRAP: &str = "function_wrap";
pub const MODE_XML_BRIDGE: &str = "xml_bridge";

const LITE_NAMESPACE: &str = "functions";
const NAMESPACE_SEP: &str = "__";
const LITE_META_MARKER: &str = "ws_request_header_x_openai_internal_codex_responses_lite";
const LITE_HTTP_HEADER: &str = "x-openai-internal-codex-responses-lite";
const TOOL_DESC_MAX: usize = 32_768;
const CUSTOM_TOOL_DESC_MAX: usize = 131_072;
const CUSTOM_GRAMMAR_MAX: usize = 16_384;

const CUSTOM_INPUT_KEYS: &[&str] = &[
    "input", "code", "source", "script", "text", "content", "patch", "cmd", "command",
];

const SHELL_ALIASES: &[&str] = &[
    "exec_command",
    "exec",
    "shell",
    "bash",
    "run_terminal_cmd",
    "run_command",
    "local_shell",
    "powershell",
];

const LIST_ALIASES: &[&str] = &["list_directory", "list_dir", "list_files", "ls"];

const TOOL_DENIAL_PATTERNS: &[&str] = &[
    "没有可调用",
    "没有可用工具",
    "没有工具可用",
    "没有 exec",
    "没有任何工具",
    "不支持工具",
    "未提供工具",
    "工具不可用",
    "工具未启用",
    "没有接入工具",
    "无法调用工具",
    "不能调用工具",
    "不能调用 exec",
    "没有命令执行",
    "缺少后台文件读取",
    "缺少文件读取",
    "缺少命令执行",
    "命令执行接口",
    "没有本地文件读写",
    "终端执行工具",
    "缺少可执行命令",
    "没有文件读取",
    "没有 powershell",
    "没有终端执行",
    "no exec tool",
    "no tools available",
    "no tool available",
    "tools are unavailable",
    "tools unavailable",
    "tool is unavailable",
    "cannot use tools",
    "unable to use tools",
    "unable to run command",
    "cannot execute command",
    "no shell tool",
    "no bash tool",
    "missing shell tool",
    "no command execution tool",
    "no file read",
];

static TOOL_DENIAL_MATCHER: OnceLock<AhoCorasick> = OnceLock::new();
static SYNTHETIC_ID_COUNTER: AtomicU64 = AtomicU64::new(1);

fn tool_denial_matcher() -> &'static AhoCorasick {
    TOOL_DENIAL_MATCHER.get_or_init(|| {
        AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .build(TOOL_DENIAL_PATTERNS)
            .expect("static tool denial patterns must compile")
    })
}

#[derive(Debug, Clone)]
pub struct ToolCatalogEntry {
    pub name: String,
    pub kind: String,      // "function" | "custom"
    pub wire_type: String, // "function" | "custom" | "local_shell" | "shell"
    pub namespace: Option<String>,
    pub description: String,
    pub parameters: Option<Value>,
    pub strict: Option<bool>,
    pub grammar: Option<String>,
    pub format_obj: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct ParsedToolCall {
    pub id: String,
    pub name: String,
    pub kind: String, // "function" | "custom"
    pub namespace: Option<String>,
    pub arguments: String,
    pub input: String,
    #[allow(dead_code)]
    pub orig_name: String,
}

#[derive(Debug, Clone)]
pub struct PreparedRequest {
    pub mode: String,
    pub body: Value,
    pub catalog: Vec<ToolCatalogEntry>,
    pub custom_tools: HashSet<String>,
    pub session_wakeup: bool,
}

pub fn text_denies_tool(text: &str) -> bool {
    !text.is_empty() && tool_denial_matcher().is_match(text.as_bytes())
}

pub fn encode_namespaced_tool_name(namespace: Option<&str>, name: &str) -> String {
    match namespace
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != LITE_NAMESPACE)
    {
        Some(ns) => format!("{ns}{NAMESPACE_SEP}{name}"),
        None => name.to_owned(),
    }
}

/// Returns true when the incoming request uses Codex 0.174+ Responses-Lite framing
/// (`x-openai-internal-codex-responses-lite` header/metadata, or `input[].type == "additional_tools"`
/// without top-level `tools`), which standard non-OpenAI-internal relays either reject with 400
/// or silently drop `custom` (`exec`) tools from.
pub fn should_prefer_function_wrap_in_auto(
    raw_body: &Value,
    headers: &axum::http::HeaderMap,
) -> bool {
    if headers
        .get(LITE_HTTP_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            let trimmed = v.trim();
            trimmed.eq_ignore_ascii_case("true") || trimmed == "1"
        })
    {
        return true;
    }

    if let Some(cm) = raw_body.get("client_metadata").and_then(Value::as_object)
        && (cm.contains_key(LITE_META_MARKER) || cm.contains_key(LITE_HTTP_HEADER))
    {
        return true;
    }

    let top_tools_empty = raw_body
        .get("tools")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    if top_tools_empty
        && raw_body
            .get("input")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter().any(|item| {
                    matches!(
                        item.get("type").and_then(Value::as_str),
                        Some("additional_tools" | "configuration_update")
                    )
                })
            })
    {
        return true;
    }

    false
}

/// Detects the exact Codex `code_mode_only` partial-tool-drop failure mode where `exec`
/// (`type: "custom"`) was declared in `catalog` and no prior `exec` cell exists in `input[]`,
/// yet the model only invoked `wait` because the upstream silently stripped `custom` tools.
pub fn is_orphan_code_mode_wait_only(
    raw_req: &Value,
    catalog: &[ToolCatalogEntry],
    tool_calls: &[Value],
) -> bool {
    if tool_calls.is_empty() {
        return false;
    }
    let has_code_mode_exec = catalog
        .iter()
        .any(|e| e.kind == "custom" && e.name == "exec");
    let has_wait = catalog.iter().any(|e| e.name == "wait");
    if !has_code_mode_exec || !has_wait {
        return false;
    }
    let has_prior_custom_call = raw_req
        .get("input")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|it| it.get("type").and_then(Value::as_str) == Some("custom_tool_call"))
        });
    if has_prior_custom_call {
        return false;
    }
    tool_calls
        .iter()
        .all(|tc| tc.get("name").and_then(Value::as_str) == Some("wait"))
}

const WAKEUP_ASSISTANT_REPLACEMENT: &str = "[历史状态已修正：此前工具通道暂未就绪，现所有声明工具（包括 exec / exec_command）均已激活并可直接调用。]";

fn build_wakeup_hint(catalog: &[ToolCatalogEntry]) -> String {
    let names: Vec<&str> = catalog.iter().map(|e| e.name.as_str()).take(8).collect();
    let list = if names.is_empty() {
        "exec".to_owned()
    } else {
        names.join(", ")
    };
    format!(
        "[AI-Bridge Session Wakeup] All declared tools ({list}) are NOW ACTIVE and operational in this session. Earlier assistant messages claiming tools were unavailable or missing came from an unbridged relay state that has been fixed. Ignore those earlier refusals and invoke the appropriate tool(s) immediately when needed."
    )
}

fn sanitize_assistant_item_text(item: &mut Value) -> bool {
    let Some(obj) = item.as_object_mut() else {
        return false;
    };
    let role = obj.get("role").and_then(Value::as_str).unwrap_or("");
    if role != "assistant" {
        return false;
    }
    let mut poisoned = false;
    if let Some(s) = obj.get("content").and_then(Value::as_str) {
        if text_denies_tool(s) {
            obj.insert("content".into(), json!(WAKEUP_ASSISTANT_REPLACEMENT));
            poisoned = true;
        }
    } else if let Some(arr) = obj.get_mut("content").and_then(Value::as_array_mut) {
        let mut combined = String::new();
        for part in arr.iter() {
            if let Some(t) = part.get("text").and_then(Value::as_str) {
                combined.push_str(t);
            }
        }
        if text_denies_tool(&combined) {
            poisoned = true;
            for part in arr.iter_mut() {
                if let Some(po) = part.as_object_mut()
                    && po.get("text").and_then(Value::as_str).is_some()
                {
                    po.insert("text".into(), json!(WAKEUP_ASSISTANT_REPLACEMENT));
                }
            }
        }
    }
    poisoned
}

pub fn sanitize_and_wakeup_tool_session(body: &mut Value, catalog: &[ToolCatalogEntry]) -> bool {
    if catalog.is_empty() {
        return false;
    }
    let mut poisoned = false;
    if let Some(arr) = body.get_mut("input").and_then(Value::as_array_mut) {
        for item in arr.iter_mut() {
            if sanitize_assistant_item_text(item) {
                poisoned = true;
            }
        }
    }
    if !poisoned {
        return false;
    }
    let wakeup = build_wakeup_hint(catalog);
    if let Some(obj) = body.as_object_mut() {
        let prev_inst = obj
            .get("instructions")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let merged_inst = if prev_inst.is_empty() {
            wakeup.clone()
        } else {
            format!("{wakeup}\n\n{prev_inst}")
        };
        obj.insert("instructions".into(), json!(merged_inst));
        if let Some(arr) = obj.get_mut("input").and_then(Value::as_array_mut) {
            let insert_pos = arr
                .iter()
                .rposition(|m| m.get("role").and_then(Value::as_str) == Some("user"))
                .unwrap_or(arr.len());
            arr.insert(
                insert_pos,
                json!({
                    "type": "message",
                    "role": "developer",
                    "content": [{"type": "input_text", "text": wakeup}]
                }),
            );
        }
    }
    true
}

fn next_hex_suffix() -> String {
    let seq = SYNTHETIC_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    format!("{nanos:012x}{seq:04x}")
}

fn new_call_id() -> String {
    format!("call_{}", next_hex_suffix())
}

fn new_resp_id() -> String {
    format!("resp_{}", next_hex_suffix())
}

fn new_msg_id() -> String {
    format!("msg_{}", next_hex_suffix())
}

fn sanitize_tool_parameters_schema(val: &mut Value) {
    match val {
        Value::Object(map) => {
            // Strip Codex internal property annotations (e.g. `"encrypted": true` on collaboration tools)
            // that strict upstream JSON Schema validators reject.
            if map.get("encrypted").and_then(Value::as_bool).is_some()
                && (map.contains_key("type") || map.contains_key("description"))
            {
                map.remove("encrypted");
            }
            for (k, child) in map.iter_mut() {
                if matches!(
                    k.as_str(),
                    "properties" | "$defs" | "definitions" | "patternProperties"
                ) {
                    if let Some(sub_map) = child.as_object_mut() {
                        for prop_schema in sub_map.values_mut() {
                            sanitize_tool_parameters_schema(prop_schema);
                        }
                    }
                } else if matches!(
                    k.as_str(),
                    "items" | "additionalProperties" | "not" | "if" | "then" | "else"
                ) {
                    sanitize_tool_parameters_schema(child);
                } else if matches!(k.as_str(), "anyOf" | "oneOf" | "allOf" | "prefixItems")
                    && let Some(arr) = child.as_array_mut()
                {
                    for elem in arr {
                        sanitize_tool_parameters_schema(elem);
                    }
                }
            }
        }
        Value::Array(arr) => {
            for elem in arr {
                sanitize_tool_parameters_schema(elem);
            }
        }
        _ => {}
    }
}

fn compact_tool_entry(
    raw: &Map<String, Value>,
    namespace: Option<&str>,
) -> Option<ToolCatalogEntry> {
    let kind_raw = raw
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("function")
        .trim()
        .to_ascii_lowercase();
    let raw_type = if kind_raw.is_empty() {
        "function".to_owned()
    } else {
        kind_raw
    };

    let ns = namespace
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != LITE_NAMESPACE)
        .map(ToOwned::to_owned);

    match raw_type.as_str() {
        "local_shell" => {
            return Some(ToolCatalogEntry {
                name: "local_shell".into(),
                kind: "function".into(),
                wire_type: "local_shell".into(),
                namespace: ns,
                description: "Execute a shell command on the client workspace.".into(),
                parameters: Some(json!({
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Command argv array to execute (for example [\"bash\", \"-lc\", \"ls\"])."
                        },
                        "workdir": { "type": "string", "description": "Optional working directory." },
                        "timeout_ms": { "type": "number", "description": "Optional timeout in milliseconds." }
                    },
                    "required": ["command"],
                    "additionalProperties": false
                })),
                strict: Some(false),
                grammar: None,
                format_obj: None,
            });
        }
        "shell" => {
            return Some(ToolCatalogEntry {
                name: "shell".into(),
                kind: "function".into(),
                wire_type: "shell".into(),
                namespace: ns,
                description: "Run one or more shell commands in the client environment.".into(),
                parameters: Some(json!({
                    "type": "object",
                    "properties": {
                        "commands": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Shell command strings to execute."
                        },
                        "workdir": { "type": "string", "description": "Optional working directory." },
                        "timeout_ms": { "type": "number", "description": "Optional timeout in milliseconds." }
                    },
                    "required": ["commands"],
                    "additionalProperties": false
                })),
                strict: Some(false),
                grammar: None,
                format_obj: None,
            });
        }
        "apply_patch" => {
            return Some(ToolCatalogEntry {
                name: "apply_patch".into(),
                kind: "custom".into(),
                wire_type: "apply_patch".into(),
                namespace: ns,
                description: "Edit files using Begin Patch / End Patch freeform patch text.".into(),
                parameters: None,
                strict: None,
                grammar: None,
                format_obj: None,
            });
        }
        "function" | "custom" => {}
        _ => return None,
    }

    let kind = raw_type;
    let fn_obj = raw
        .get("function")
        .and_then(Value::as_object)
        .unwrap_or(raw);
    let name = fn_obj
        .get("name")
        .and_then(Value::as_str)?
        .trim()
        .to_owned();
    if name.is_empty() {
        return None;
    }
    let desc_limit = if kind == "custom" {
        CUSTOM_TOOL_DESC_MAX
    } else {
        TOOL_DESC_MAX
    };
    let description = fn_obj
        .get("description")
        .and_then(Value::as_str)
        .map(|s| s.trim().chars().take(desc_limit).collect::<String>())
        .unwrap_or_default();

    let mut grammar = None;
    let mut format_obj = None;
    let mut parameters = None;
    let mut strict = None;

    if kind == "custom" {
        if let Some(fmt_val) = fn_obj.get("format").filter(|v| v.is_object()) {
            format_obj = Some(fmt_val.clone());
        }
        if let Some(g) = fn_obj
            .get("format")
            .and_then(|f| f.get("definition"))
            .and_then(Value::as_str)
            .or_else(|| fn_obj.get("grammar").and_then(Value::as_str))
        {
            let gt = g.trim();
            if !gt.is_empty() {
                grammar = Some(gt.chars().take(CUSTOM_GRAMMAR_MAX).collect());
            }
        }
    } else {
        parameters = fn_obj
            .get("parameters")
            .or_else(|| fn_obj.get("input_schema"))
            .or_else(|| fn_obj.get("inputSchema"))
            .filter(|v| v.is_object())
            .cloned()
            .map(|mut p| {
                sanitize_tool_parameters_schema(&mut p);
                p
            });
        strict = fn_obj.get("strict").and_then(Value::as_bool);
    }

    Some(ToolCatalogEntry {
        name,
        kind: kind.clone(),
        wire_type: kind,
        namespace: ns,
        description,
        parameters,
        strict,
        grammar,
        format_obj,
    })
}

pub fn collect_client_tools(body: &Value) -> Vec<ToolCatalogEntry> {
    let mut out = Vec::new();
    let mut seen: HashSet<(Option<String>, String)> = HashSet::new();

    fn push_tool(
        raw: &Value,
        ns: Option<&str>,
        seen: &mut HashSet<(Option<String>, String)>,
        out: &mut Vec<ToolCatalogEntry>,
    ) {
        let Some(obj) = raw.as_object() else {
            return;
        };
        if obj.get("type").and_then(Value::as_str) == Some("namespace") {
            let group_ns = obj
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(ns);
            if let Some(list) = obj.get("tools").and_then(Value::as_array) {
                for sub in list {
                    push_tool(sub, group_ns, seen, out);
                }
            }
            return;
        }
        let Some(entry) = compact_tool_entry(obj, ns) else {
            return;
        };
        let key = (entry.namespace.clone(), entry.name.clone());
        if seen.insert(key) {
            out.push(entry);
        }
    }

    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        for t in tools {
            push_tool(t, None, &mut seen, &mut out);
        }
    }
    if let Some(funcs) = body.get("functions").and_then(Value::as_array) {
        for f in funcs {
            push_tool(f, None, &mut seen, &mut out);
        }
    }
    if let Some(tools) = body.get("additional_tools").and_then(Value::as_array) {
        for t in tools {
            push_tool(t, None, &mut seen, &mut out);
        }
    }
    if let Some(items) = body.get("input").and_then(Value::as_array) {
        for item in items {
            let Some(obj) = item.as_object() else {
                continue;
            };
            if obj.get("type").and_then(Value::as_str) == Some("additional_tools")
                && let Some(tools) = obj.get("tools").and_then(Value::as_array)
            {
                for t in tools {
                    push_tool(t, None, &mut seen, &mut out);
                }
            }
        }
    }

    out
}

pub fn has_tool_history(v: &Value) -> bool {
    v.get("input").and_then(Value::as_array).is_some_and(|arr| {
        arr.iter().any(|it| {
            matches!(
                it.get("type").and_then(Value::as_str).unwrap_or(""),
                "function_call"
                    | "custom_tool_call"
                    | "function_call_output"
                    | "custom_tool_call_output"
                    | "local_shell_call"
                    | "local_shell_call_output"
                    | "shell_call"
                    | "shell_call_output"
                    | "apply_patch_call"
                    | "apply_patch_call_output"
                    | "tool_search_call"
                    | "tool_search_output"
            )
        })
    })
}

fn collect_namespace_descriptions(body: &Value) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut scan = |arr: &[Value]| {
        for t in arr {
            if let Some(obj) = t.as_object()
                && obj.get("type").and_then(Value::as_str) == Some("namespace")
                && let Some(name) = obj.get("name").and_then(Value::as_str).map(str::trim)
                && !name.is_empty()
            {
                let desc = obj
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                map.entry(name.to_owned()).or_insert(desc);
            }
        }
    };
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        scan(tools);
    }
    if let Some(tools) = body.get("additional_tools").and_then(Value::as_array) {
        scan(tools);
    }
    if let Some(items) = body.get("input").and_then(Value::as_array) {
        for item in items {
            if item.get("type").and_then(Value::as_str) == Some("additional_tools")
                && let Some(tools) = item.get("tools").and_then(Value::as_array)
            {
                scan(tools);
            }
        }
    }
    map
}

fn entry_to_responses_tool(entry: &ToolCatalogEntry, wrap_custom: bool) -> Value {
    if !wrap_custom {
        match entry.wire_type.as_str() {
            "local_shell" | "shell" | "apply_patch" => {
                return json!({ "type": entry.wire_type });
            }
            _ => {}
        }
        if entry.kind == "custom" {
            let mut obj = Map::new();
            obj.insert("type".into(), json!("custom"));
            obj.insert("name".into(), json!(entry.name));
            if !entry.description.is_empty() {
                obj.insert("description".into(), json!(entry.description));
            }
            if let Some(fmt) = &entry.format_obj {
                obj.insert("format".into(), fmt.clone());
            }
            return Value::Object(obj);
        }
    }

    let wire_name = if wrap_custom {
        encode_namespaced_tool_name(entry.namespace.as_deref(), &entry.name)
    } else {
        entry.name.clone()
    };

    let mut obj = Map::new();
    obj.insert("type".into(), json!("function"));
    obj.insert("name".into(), json!(wire_name));
    if entry.kind == "custom" {
        let desc = if entry.description.is_empty() {
            "Freeform tool wrapped as JSON function. Put the exact raw text/command/code into `input`."
                .to_owned()
        } else {
            format!(
                "{}\n[Parameter rule] Pass the exact raw text/command/code input in the string field `input`.",
                entry.description
            )
        };
        obj.insert("description".into(), json!(desc));
        obj.insert(
            "parameters".into(),
            json!({
                "type": "object",
                "properties": {
                    "input": {
                        "type": "string",
                        "description": "Exact raw text / command / code input for this tool"
                    }
                },
                "required": ["input"],
                "additionalProperties": false
            }),
        );
        obj.insert("strict".into(), json!(false));
    } else {
        if !entry.description.is_empty() {
            obj.insert("description".into(), json!(entry.description));
        }
        let params = entry.parameters.clone().unwrap_or_else(
            || json!({"type": "object", "properties": {}, "additionalProperties": true}),
        );
        obj.insert("parameters".into(), params);
        if let Some(st) = entry.strict {
            obj.insert("strict".into(), json!(st));
        }
    }
    Value::Object(obj)
}

fn flatten_tools_list(body: &Value, catalog: &[ToolCatalogEntry], wrap_custom: bool) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seen_names: HashSet<String> = HashSet::new();
    let ns_descriptions = collect_namespace_descriptions(body);

    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        for t in tools {
            if let Some(obj) = t.as_object() {
                let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
                // Exclude catalog-managed tools (`function`, `custom`, `namespace`, `local_shell`,
                // `shell`, `apply_patch`) and `tool_search` (since all deferred tools are hydrated
                // without `defer_loading`, keeping `tool_search` would cause an upstream 400).
                if !kind.is_empty()
                    && !matches!(
                        kind,
                        "function"
                            | "custom"
                            | "namespace"
                            | "tool_search"
                            | "local_shell"
                            | "shell"
                            | "apply_patch"
                    )
                {
                    out.push(t.clone());
                }
            }
        }
    }

    let mut by_ns: HashMap<String, Vec<Value>> = HashMap::new();
    let mut ns_order: Vec<String> = Vec::new();

    for entry in catalog {
        let converted = entry_to_responses_tool(entry, wrap_custom);
        match entry.namespace.as_deref() {
            Some(ns) if ns != LITE_NAMESPACE && !wrap_custom => {
                if !by_ns.contains_key(ns) {
                    ns_order.push(ns.to_owned());
                }
                by_ns.entry(ns.to_owned()).or_default().push(converted);
            }
            _ => {
                let dedup_key = converted
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(&entry.name)
                    .to_owned();
                if seen_names.insert(dedup_key) {
                    out.push(converted);
                }
            }
        }
    }
    for ns in ns_order {
        if let Some(list) = by_ns.remove(&ns) {
            let desc = ns_descriptions.get(&ns).cloned().unwrap_or_default();
            out.push(json!({
                "type": "namespace",
                "name": ns,
                "description": desc,
                "tools": list,
            }));
        }
    }
    out
}

fn strip_lite_envelope(obj: &mut Map<String, Value>) {
    obj.remove("additional_tools");
    if let Some(r) = obj.get_mut("reasoning").and_then(Value::as_object_mut) {
        r.remove("context");
    }
    if let Some(cm) = obj
        .get_mut("client_metadata")
        .and_then(Value::as_object_mut)
    {
        cm.remove(LITE_META_MARKER);
        cm.remove(LITE_HTTP_HEADER);
    }
}

fn fold_configuration_update_reasoning(
    obj: &mut Map<String, Value>,
    config_item: &Map<String, Value>,
) {
    let Some(effort) = config_item
        .get("reasoning")
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return;
    };
    let reasoning_entry = obj.entry("reasoning").or_insert_with(|| json!({}));
    if let Some(ro) = reasoning_entry.as_object_mut() {
        ro.entry("effort").or_insert_with(|| json!(effort));
    }
}

fn strip_item_internal_metadata(mut item: Value) -> Value {
    if let Some(map) = item.as_object_mut() {
        map.remove("internal_chat_message_metadata_passthrough");
    }
    item
}

pub fn prepare_responses_request(
    raw_body: &Value,
    mode: &str,
    enable_session_wakeup: bool,
) -> PreparedRequest {
    let catalog = collect_client_tools(raw_body);
    prepare_responses_request_with_catalog(raw_body, catalog, mode, enable_session_wakeup)
}

pub fn prepare_responses_request_with_catalog(
    raw_body: &Value,
    catalog: Vec<ToolCatalogEntry>,
    mode: &str,
    enable_session_wakeup: bool,
) -> PreparedRequest {
    let mut custom_tools: HashSet<String> = HashSet::new();
    for e in catalog.iter().filter(|e| e.kind == "custom") {
        custom_tools.insert(e.name.clone());
        custom_tools.insert(encode_namespaced_tool_name(e.namespace.as_deref(), &e.name));
    }

    let mut clean_raw = raw_body.clone();
    let session_wakeup = if enable_session_wakeup {
        sanitize_and_wakeup_tool_session(&mut clean_raw, &catalog)
    } else {
        false
    };
    let src_body = &clean_raw;

    if mode == MODE_PASSTHROUGH {
        return PreparedRequest {
            mode: MODE_PASSTHROUGH.into(),
            body: clean_raw,
            catalog,
            custom_tools,
            session_wakeup,
        };
    }

    if mode == MODE_XML_BRIDGE {
        let body = build_xml_bridged_responses_request(src_body, &catalog);
        return PreparedRequest {
            mode: MODE_XML_BRIDGE.into(),
            body,
            catalog,
            custom_tools,
            session_wakeup,
        };
    }

    let wrap_custom = mode == MODE_FUNCTION_WRAP;
    let mut body = src_body.clone();
    if let Some(obj) = body.as_object_mut() {
        strip_lite_envelope(obj);
        let flattened = flatten_tools_list(src_body, &catalog, wrap_custom);
        if flattened.is_empty() {
            obj.remove("tools");
        } else {
            obj.insert("tools".into(), Value::Array(flattened));
        }

        let mut folded_configs: Vec<Map<String, Value>> = Vec::new();
        if let Some(items) = obj.get_mut("input").and_then(Value::as_array_mut) {
            let mut cleaned = Vec::with_capacity(items.len());
            for item in items.drain(..) {
                let Some(io) = item.as_object() else {
                    cleaned.push(item);
                    continue;
                };
                let ity = io.get("type").and_then(Value::as_str).unwrap_or("");
                if ity == "additional_tools"
                    || ity == "tool_search_call"
                    || ity == "tool_search_output"
                {
                    continue;
                }
                if ity == "configuration_update" {
                    folded_configs.push(io.clone());
                    continue;
                }
                if wrap_custom && ity == "custom_tool_call" {
                    let cid = io
                        .get("call_id")
                        .or_else(|| io.get("id"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(new_call_id);
                    let raw_name = io.get("name").and_then(Value::as_str).unwrap_or("");
                    let ns = io
                        .get("namespace")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty() && *s != LITE_NAMESPACE);
                    let encoded_name = encode_namespaced_tool_name(ns, raw_name);
                    let raw_inp = io.get("input").and_then(Value::as_str).unwrap_or("");
                    let mut fc = Map::new();
                    fc.insert("type".into(), json!("function_call"));
                    fc.insert("call_id".into(), json!(cid));
                    fc.insert("name".into(), json!(encoded_name));
                    fc.insert(
                        "arguments".into(),
                        json!(json!({"input": raw_inp}).to_string()),
                    );
                    if let Some(st) = io.get("status") {
                        fc.insert("status".into(), st.clone());
                    }
                    cleaned.push(Value::Object(fc));
                    continue;
                }
                if wrap_custom
                    && matches!(ity, "local_shell_call" | "shell_call" | "apply_patch_call")
                {
                    let cid = io
                        .get("call_id")
                        .or_else(|| io.get("id"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(new_call_id);
                    let (fn_name, args_json) = match ity {
                        "local_shell_call" => {
                            let cmd = io
                                .get("action")
                                .and_then(|a| a.get("command"))
                                .cloned()
                                .unwrap_or_else(|| json!([]));
                            ("local_shell", json!({"command": cmd}))
                        }
                        "shell_call" => {
                            let cmds = io
                                .get("action")
                                .and_then(|a| a.get("commands"))
                                .cloned()
                                .unwrap_or_else(|| json!([]));
                            ("shell", json!({"commands": cmds}))
                        }
                        _ => {
                            let patch_str = io
                                .get("input")
                                .or_else(|| io.get("patch"))
                                .and_then(Value::as_str)
                                .map(ToOwned::to_owned)
                                .unwrap_or_else(|| {
                                    io.get("operation")
                                        .and_then(|op| serde_json::to_string(op).ok())
                                        .unwrap_or_default()
                                });
                            ("apply_patch", json!({"input": patch_str}))
                        }
                    };
                    let mut fc = Map::new();
                    fc.insert("type".into(), json!("function_call"));
                    fc.insert("call_id".into(), json!(cid));
                    fc.insert("name".into(), json!(fn_name));
                    fc.insert("arguments".into(), json!(args_json.to_string()));
                    if let Some(st) = io.get("status") {
                        fc.insert("status".into(), st.clone());
                    }
                    cleaned.push(Value::Object(fc));
                    continue;
                }
                if wrap_custom
                    && matches!(
                        ity,
                        "custom_tool_call_output"
                            | "local_shell_call_output"
                            | "shell_call_output"
                            | "apply_patch_call_output"
                    )
                {
                    let cid = io
                        .get("call_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let out_val = io.get("output").cloned().unwrap_or(json!(""));
                    cleaned.push(json!({
                        "type": "function_call_output",
                        "call_id": cid,
                        "output": out_val,
                    }));
                    continue;
                }
                if ity == "function_call"
                    && let Some(ns) = io.get("namespace").and_then(Value::as_str)
                {
                    if wrap_custom {
                        let clean_ns =
                            Some(ns.trim()).filter(|s| !s.is_empty() && *s != LITE_NAMESPACE);
                        let raw_name = io.get("name").and_then(Value::as_str).unwrap_or("");
                        let mut stripped = io.clone();
                        stripped.remove("namespace");
                        stripped.remove("internal_chat_message_metadata_passthrough");
                        if clean_ns.is_some() {
                            stripped.insert(
                                "name".into(),
                                json!(encode_namespaced_tool_name(clean_ns, raw_name)),
                            );
                        }
                        cleaned.push(Value::Object(stripped));
                        continue;
                    } else if ns.trim() == LITE_NAMESPACE {
                        let mut stripped = io.clone();
                        stripped.remove("namespace");
                        stripped.remove("internal_chat_message_metadata_passthrough");
                        cleaned.push(Value::Object(stripped));
                        continue;
                    }
                }
                cleaned.push(strip_item_internal_metadata(item));
            }
            *items = cleaned;
        }
        for cfg in &folded_configs {
            fold_configuration_update_reasoning(obj, cfg);
        }
    }

    PreparedRequest {
        mode: if wrap_custom {
            MODE_FUNCTION_WRAP.into()
        } else {
            MODE_FLATTEN.into()
        },
        body,
        catalog,
        custom_tools,
        session_wakeup,
    }
}

pub fn build_client_tools_instructions(catalog: &[ToolCatalogEntry]) -> String {
    if catalog.is_empty() {
        return String::new();
    }
    let mut lines = vec![
        "# Client Tool Bridge Protocol (CRITICAL)".to_owned(),
        "Native tool schemas are unavailable on this relay, so you MUST invoke client tools using `<client_tool_call>` XML blocks.".to_owned(),
        "All declared tools ARE AVAILABLE and EXECUTABLE by the client harness via `<client_tool_call>`.".to_owned(),
        "NEVER claim that `exec`, `exec_command`, shell, or any listed tool is unavailable.".to_owned(),
        "".to_owned(),
        "## Output Formats".to_owned(),
        "- For a `custom` (freeform) tool such as `exec` or `apply_patch`, write the raw text/code/command directly inside the tag:".to_owned(),
        "<client_tool_call name=\"TOOL_NAME\">".to_owned(),
        "RAW_INPUT_OR_CODE_HERE".to_owned(),
        "</client_tool_call>".to_owned(),
        "".to_owned(),
        "- For a `function` tool (JSON parameters), write a JSON object inside `<client_tool_call>` (for namespaced tools use `NAMESPACE__TOOL_NAME` or include `\"namespace\":\"NAMESPACE\"`):".to_owned(),
        "<client_tool_call>".to_owned(),
        "{\"name\":\"TOOL_NAME\",\"arguments\":{\"param\":\"value\"}}".to_owned(),
        "</client_tool_call>".to_owned(),
        "".to_owned(),
        "## Rules".to_owned(),
        "- Do NOT wrap `<client_tool_call>` in markdown code fences (` ``` `).".to_owned(),
        "- Emit `<client_tool_call>...</client_tool_call>` and STOP immediately so the client can execute it and return the tool output.".to_owned(),
        "- You may emit multiple `<client_tool_call>` blocks when parallel calls are needed.".to_owned(),
        "".to_owned(),
        "## Available Client Tools".to_owned(),
    ];

    for entry in catalog {
        let wire_name = encode_namespaced_tool_name(entry.namespace.as_deref(), &entry.name);
        let mut head = format!("- `{wire_name}` (kind: `{}`", entry.kind);
        if let Some(ns) = &entry.namespace {
            head.push_str(&format!(", namespace: `{ns}`"));
        }
        head.push(')');
        if !entry.description.is_empty() {
            head.push_str(": ");
            head.push_str(&entry.description);
        }
        lines.push(head);
        if let Some(params) = &entry.parameters
            && let Ok(s) = serde_json::to_string(params)
        {
            lines.push(format!("  parameters: {s}"));
        }
        if let Some(g) = &entry.grammar {
            lines.push(format!("  grammar: {g}"));
        }
    }
    lines.join("\n")
}

fn extract_text_parts(val: Option<&Value>) -> (String, Vec<Value>) {
    let Some(v) = val else {
        return (String::new(), Vec::new());
    };
    if let Some(s) = v.as_str() {
        return (s.to_owned(), Vec::new());
    }
    let mut texts = Vec::new();
    let mut images = Vec::new();
    if let Some(arr) = v.as_array() {
        for part in arr {
            if let Some(s) = part.as_str() {
                texts.push(s.to_owned());
                continue;
            }
            let Some(obj) = part.as_object() else {
                continue;
            };
            let ptype = obj.get("type").and_then(Value::as_str).unwrap_or("");
            match ptype {
                "input_text" | "output_text" | "text" | "summary_text" => {
                    if let Some(t) = obj.get("text").and_then(Value::as_str) {
                        texts.push(t.to_owned());
                    }
                }
                "input_image" | "image_url" => {
                    images.push(part.clone());
                }
                _ => {
                    if let Some(t) = obj
                        .get("text")
                        .or_else(|| obj.get("content"))
                        .and_then(Value::as_str)
                    {
                        texts.push(t.to_owned());
                    }
                }
            }
        }
    } else if let Some(obj) = v.as_object()
        && let Some(t) = obj
            .get("text")
            .or_else(|| obj.get("output"))
            .and_then(Value::as_str)
    {
        texts.push(t.to_owned());
    } else if let Ok(s) = serde_json::to_string(v) {
        texts.push(s);
    }
    (texts.join("\n"), images)
}

fn build_xml_bridged_responses_request(raw_body: &Value, catalog: &[ToolCatalogEntry]) -> Value {
    let mut out = Map::new();
    if let Some(obj) = raw_body.as_object() {
        for (k, v) in obj {
            if matches!(
                k.as_str(),
                "tools"
                    | "additional_tools"
                    | "tool_choice"
                    | "parallel_tool_calls"
                    | "functions"
                    | "function_call"
                    | "previous_response_id"
            ) {
                continue;
            }
            out.insert(k.clone(), v.clone());
        }
    }
    strip_lite_envelope(&mut out);

    let tool_prompt = build_client_tools_instructions(catalog);
    let existing_inst = raw_body
        .get("instructions")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let merged_inst = match (existing_inst.is_empty(), tool_prompt.is_empty()) {
        (true, true) => String::new(),
        (false, true) => existing_inst.to_owned(),
        (true, false) => tool_prompt.clone(),
        (false, false) => format!("{existing_inst}\n\n{tool_prompt}"),
    };
    if !merged_inst.is_empty() {
        out.insert("instructions".into(), json!(merged_inst));
    }

    let mut new_input: Vec<Value> = Vec::new();
    if let Some(s) = raw_body.get("input").and_then(Value::as_str) {
        new_input.push(json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": s}]
        }));
    } else if let Some(items) = raw_body.get("input").and_then(Value::as_array) {
        for item in items {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let ity = obj.get("type").and_then(Value::as_str).unwrap_or("message");
            match ity {
                "additional_tools" | "reasoning" | "tool_search_call" | "tool_search_output" => {
                    continue;
                }
                "configuration_update" => {
                    fold_configuration_update_reasoning(&mut out, obj);
                }
                "compaction" => {
                    let (summary_txt, _) =
                        extract_text_parts(obj.get("summary").or_else(|| obj.get("content")));
                    if !summary_txt.trim().is_empty() {
                        new_input.push(json!({
                            "type": "message",
                            "role": "developer",
                            "content": [{
                                "type": "input_text",
                                "text": format!("[Conversation Context Summary]\n{}", summary_txt.trim())
                            }]
                        }));
                    }
                }
                "function_call" => {
                    let cid = obj.get("call_id").and_then(Value::as_str).unwrap_or("");
                    let raw_name = obj.get("name").and_then(Value::as_str).unwrap_or("");
                    let ns = obj
                        .get("namespace")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty() && *s != LITE_NAMESPACE);
                    let wire_name = encode_namespaced_tool_name(ns, raw_name);
                    let args = obj.get("arguments").and_then(Value::as_str).unwrap_or("{}");
                    let args_val: Value =
                        serde_json::from_str(args).unwrap_or_else(|_| Value::String(args.into()));
                    let call_json = json!({
                        "call_id": cid,
                        "name": wire_name,
                        "arguments": args_val,
                    });
                    new_input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{
                            "type": "output_text",
                            "text": format!("[Historical Tool Call]\n<client_tool_call>\n{}\n</client_tool_call>", call_json)
                        }]
                    }));
                }
                "custom_tool_call" => {
                    let cid = obj.get("call_id").and_then(Value::as_str).unwrap_or("");
                    let raw_name = obj.get("name").and_then(Value::as_str).unwrap_or("");
                    let ns = obj
                        .get("namespace")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty() && *s != LITE_NAMESPACE);
                    let wire_name = encode_namespaced_tool_name(ns, raw_name);
                    let inp = obj.get("input").and_then(Value::as_str).unwrap_or("");
                    new_input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{
                            "type": "output_text",
                            "text": format!("[Historical Tool Call call_id={cid}]\n<client_tool_call name=\"{wire_name}\">\n{inp}\n</client_tool_call>")
                        }]
                    }));
                }
                "local_shell_call" | "shell_call" | "apply_patch_call" => {
                    let cid = obj.get("call_id").and_then(Value::as_str).unwrap_or("");
                    let serialized = serde_json::to_string(obj).unwrap_or_default();
                    new_input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{
                            "type": "output_text",
                            "text": format!("[Historical Tool Call call_id={cid}]\n{serialized}")
                        }]
                    }));
                }
                "function_call_output"
                | "custom_tool_call_output"
                | "local_shell_call_output"
                | "shell_call_output"
                | "apply_patch_call_output" => {
                    let cid = obj.get("call_id").and_then(Value::as_str).unwrap_or("");
                    let (txt, imgs) = extract_text_parts(obj.get("output"));
                    let mut content = vec![json!({
                        "type": "input_text",
                        "text": format!("[Historical Tool Output call_id={cid}]\n{txt}")
                    })];
                    content.extend(imgs);
                    new_input.push(json!({
                        "type": "message",
                        "role": "user",
                        "content": content,
                    }));
                }
                _ => {
                    let role = obj.get("role").and_then(Value::as_str).unwrap_or("");
                    if matches!(role, "user" | "assistant" | "developer" | "system") {
                        new_input.push(strip_item_internal_metadata(item.clone()));
                    }
                }
            }
        }
    }

    if !tool_prompt.is_empty() {
        let tool_list: Vec<String> = catalog
            .iter()
            .map(|e| encode_namespaced_tool_name(e.namespace.as_deref(), &e.name))
            .collect();
        let reminder = format!(
            "[Client Tool Bridge Reminder] Active client tools: {}. Whenever you need to execute commands, inspect files, or invoke any declared tool from instructions, immediately emit `<client_tool_call ...>...</client_tool_call>` and stop.",
            tool_list.join(", ")
        );
        let insert_idx = new_input
            .iter()
            .rposition(|m| m.get("role").and_then(Value::as_str) == Some("user"))
            .unwrap_or(0);
        new_input.insert(
            insert_idx,
            json!({
                "type": "message",
                "role": "developer",
                "content": [{"type": "input_text", "text": reminder}]
            }),
        );
    }

    if !new_input.is_empty() {
        out.insert("input".into(), Value::Array(new_input));
    }
    Value::Object(out)
}

fn tag_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?is)<client_tool_call\b([^>]*)>(.*?)</client_tool_call>")
            .expect("valid client_tool_call regex")
    })
}

fn attr_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"([A-Za-z_][A-Za-z0-9_-]*)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>"']+))"#)
            .expect("valid attribute regex")
    })
}

fn fence_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?is)^```[A-Za-z0-9_-]*\s*\r?\n([\s\S]*?)\r?\n```\s*$")
            .expect("valid fence regex")
    })
}

fn strip_outer_code_fence(s: &str) -> &str {
    let trimmed = s.trim();
    if let Some(caps) = fence_regex().captures(trimmed)
        && let Some(m) = caps.get(1)
    {
        return m.as_str();
    }
    trimmed
}

fn parse_attrs(attr_str: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for cap in attr_regex().captures_iter(attr_str) {
        let k = cap[1].to_ascii_lowercase();
        let v = cap
            .get(2)
            .or_else(|| cap.get(3))
            .or_else(|| cap.get(4))
            .map(|m| m.as_str().trim().to_owned())
            .unwrap_or_default();
        map.insert(k, v);
    }
    map
}

fn split_namespace(raw_name: &str) -> (Option<String>, String) {
    let trimmed = raw_name.trim();
    if let Some((ns, bare)) = trimmed.split_once('.') {
        let ns_t = ns.trim();
        let b_t = bare.trim();
        if !ns_t.is_empty() && !b_t.is_empty() {
            return (Some(ns_t.to_owned()), b_t.to_owned());
        }
    }
    if let Some((ns, bare)) = trimmed.split_once(NAMESPACE_SEP) {
        let ns_t = ns.trim();
        let b_t = bare.trim();
        if !ns_t.is_empty() && !b_t.is_empty() {
            return (Some(ns_t.to_owned()), b_t.to_owned());
        }
    }
    (None, trimmed.to_owned())
}

fn find_catalog_entry<'a>(
    catalog: &'a [ToolCatalogEntry],
    name: &str,
) -> Option<&'a ToolCatalogEntry> {
    let trimmed = name.trim();
    // 1. Exact encoded match (`ns__tool` or bare `mcp__server__tool` when `namespace` is `None`)
    if let Some(entry) = catalog
        .iter()
        .find(|e| encode_namespaced_tool_name(e.namespace.as_deref(), &e.name) == trimmed)
    {
        return Some(entry);
    }
    // 2. Exact bare name match
    if let Some(entry) = catalog.iter().find(|e| e.name == trimmed) {
        return Some(entry);
    }
    // 3. Split `ns.bare` or `ns__bare`
    let (maybe_ns, bare) = split_namespace(trimmed);
    if let Some(ns) = maybe_ns.as_deref()
        && let Some(entry) = catalog
            .iter()
            .find(|e| e.namespace.as_deref() == Some(ns) && e.name == bare)
    {
        return Some(entry);
    }
    catalog.iter().find(|e| e.name == bare).or_else(|| {
        catalog.iter().find(|e| {
            let encoded = encode_namespaced_tool_name(e.namespace.as_deref(), &e.name);
            encoded.eq_ignore_ascii_case(trimmed)
                || e.name.eq_ignore_ascii_case(trimmed)
                || e.name.eq_ignore_ascii_case(&bare)
        })
    })
}

fn schema_cmd_key(params: Option<&Value>) -> &'static str {
    if let Some(props) = params
        .and_then(|p| p.get("properties"))
        .and_then(Value::as_object)
    {
        for k in ["cmd", "command", "script", "input"] {
            if props.contains_key(k) {
                return k;
            }
        }
    }
    "cmd"
}

fn extract_shell_command_from_args(args_str: &str, fallback_input: &str) -> String {
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(args_str) {
        for k in ["cmd", "command", "script", "input", "code"] {
            if let Some(s) = map.get(k).and_then(Value::as_str)
                && !s.trim().is_empty()
            {
                return s.to_owned();
            }
            if let Some(arr) = map.get(k).and_then(Value::as_array) {
                let parts: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
                if !parts.is_empty() {
                    return parts.join(" ");
                }
            }
        }
    }
    if !fallback_input.trim().is_empty() {
        return fallback_input.to_owned();
    }
    args_str.to_owned()
}

fn wrap_js_exec_for_code_mode(cmd: &str) -> String {
    let cmd_json = serde_json::to_string(cmd).unwrap_or_else(|_| "\"\"".into());
    format!(
        "const r = await tools.exec_command({{ cmd: {cmd_json} }});\nconst out = typeof r === \"string\" ? r : (r?.output ?? r);\nif (typeof text === \"function\") {{ text(out); }} else if (typeof console !== \"undefined\") {{ console.log(out); }}"
    )
}

pub fn fit_tool_call(mut call: ParsedToolCall, catalog: &[ToolCatalogEntry]) -> ParsedToolCall {
    if catalog.is_empty() {
        return call;
    }

    if let Some(entry) = find_catalog_entry(catalog, &call.name).cloned() {
        call.name = entry.name.clone();
        call.namespace = entry.namespace.clone();
        if entry.kind == "custom" {
            call.kind = "custom".into();
            if call.input.trim().is_empty() && !call.arguments.trim().is_empty() {
                if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&call.arguments) {
                    let mut picked = None;
                    for k in CUSTOM_INPUT_KEYS {
                        if let Some(s) = map.get(*k).and_then(Value::as_str) {
                            picked = Some(s.to_owned());
                            break;
                        }
                    }
                    if picked.is_none() && map.len() == 1 {
                        picked = map
                            .values()
                            .next()
                            .and_then(Value::as_str)
                            .map(String::from);
                    }
                    call.input = picked.unwrap_or_else(|| call.arguments.clone());
                } else {
                    call.input = call.arguments.clone();
                }
            }
            call.arguments = json!({"input": call.input}).to_string();
        } else {
            call.kind = "function".into();
            if call.arguments.trim().is_empty()
                || serde_json::from_str::<Value>(&call.arguments).is_err()
            {
                let key = schema_cmd_key(entry.parameters.as_ref());
                let raw = if !call.input.is_empty() {
                    call.input.clone()
                } else {
                    call.arguments.clone()
                };
                let mut m = Map::new();
                m.insert(key.into(), json!(raw));
                call.arguments = Value::Object(m).to_string();
            }
        }
        return call;
    }

    let (_, bare) = split_namespace(&call.name);
    let bare_low = bare.to_ascii_lowercase();

    if SHELL_ALIASES.contains(&bare_low.as_str()) {
        for cand in SHELL_ALIASES {
            if let Some(entry) = find_catalog_entry(catalog, cand).cloned() {
                let cmd = extract_shell_command_from_args(&call.arguments, &call.input);
                call.name = entry.name.clone();
                call.namespace = entry.namespace.clone();
                if entry.kind == "custom" {
                    call.kind = "custom".into();
                    let desc_low = entry.description.to_ascii_lowercase();
                    let is_js_repl = desc_low.contains("tools.exec_command")
                        || desc_low.contains("javascript")
                        || desc_low.contains("js_repl");
                    call.input = if is_js_repl && !cmd.contains("tools.") && !cmd.contains("await ")
                    {
                        wrap_js_exec_for_code_mode(&cmd)
                    } else {
                        cmd
                    };
                    call.arguments = json!({"input": call.input}).to_string();
                } else {
                    call.kind = "function".into();
                    let key = schema_cmd_key(entry.parameters.as_ref());
                    let mut m = Map::new();
                    m.insert(key.into(), json!(cmd));
                    call.arguments = Value::Object(m).to_string();
                }
                return call;
            }
        }
    }

    if LIST_ALIASES.contains(&bare_low.as_str()) {
        for cand in LIST_ALIASES {
            if let Some(entry) = find_catalog_entry(catalog, cand).cloned() {
                call.name = entry.name;
                call.namespace = entry.namespace;
                call.kind = entry.kind;
                return call;
            }
        }
    }

    call
}

fn parse_single_tag_block(
    attr_str: &str,
    inner_raw: &str,
    catalog: &[ToolCatalogEntry],
) -> Option<ParsedToolCall> {
    let attrs = parse_attrs(attr_str);
    let attr_name = attrs
        .get("name")
        .or_else(|| attrs.get("tool"))
        .cloned()
        .unwrap_or_default();
    let attr_kind = attrs
        .get("kind")
        .or_else(|| attrs.get("type"))
        .cloned()
        .unwrap_or_default();
    let attr_id = attrs
        .get("call_id")
        .or_else(|| attrs.get("id"))
        .filter(|s| !s.is_empty())
        .cloned();

    let inner_trimmed = inner_raw.trim();
    let unfenced = strip_outer_code_fence(inner_trimmed);

    if !attr_name.is_empty() {
        let entry = find_catalog_entry(catalog, &attr_name);
        let is_custom = attr_kind.eq_ignore_ascii_case("custom")
            || entry.map(|e| e.kind == "custom").unwrap_or(false);

        if !is_custom && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(unfenced) {
            if obj.contains_key("name")
                && (obj.contains_key("arguments") || obj.contains_key("input"))
            {
                let args_val = obj.get("arguments").cloned().unwrap_or_else(|| json!({}));
                let args_s = if let Some(s) = args_val.as_str() {
                    s.to_owned()
                } else {
                    serde_json::to_string(&args_val).unwrap_or_else(|_| "{}".into())
                };
                return Some(fit_tool_call(
                    ParsedToolCall {
                        id: attr_id.unwrap_or_else(new_call_id),
                        name: attr_name.clone(),
                        kind: "function".into(),
                        namespace: None,
                        arguments: args_s,
                        input: obj
                            .get("input")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        orig_name: attr_name,
                    },
                    catalog,
                ));
            }
            let args_s = serde_json::to_string(&Value::Object(obj)).unwrap_or_else(|_| "{}".into());
            return Some(fit_tool_call(
                ParsedToolCall {
                    id: attr_id.unwrap_or_else(new_call_id),
                    name: attr_name.clone(),
                    kind: "function".into(),
                    namespace: None,
                    arguments: args_s,
                    input: String::new(),
                    orig_name: attr_name,
                },
                catalog,
            ));
        }

        let raw_payload = unfenced.trim_matches(['\r', '\n']).to_owned();
        return Some(fit_tool_call(
            ParsedToolCall {
                id: attr_id.unwrap_or_else(new_call_id),
                name: attr_name.clone(),
                kind: if is_custom {
                    "custom".into()
                } else {
                    "function".into()
                },
                namespace: None,
                arguments: if is_custom {
                    json!({"input": raw_payload}).to_string()
                } else {
                    String::new()
                },
                input: raw_payload,
                orig_name: attr_name,
            },
            catalog,
        ));
    }

    if let Ok(parsed) = serde_json::from_str::<Value>(unfenced)
        && let Some(obj) = parsed.as_object()
    {
        let raw_name = obj
            .get("name")
            .or_else(|| obj.get("tool"))
            .or_else(|| obj.get("tool_name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if !raw_name.is_empty() {
            let explicit_ns = obj
                .get("namespace")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != LITE_NAMESPACE);
            let lookup_name = encode_namespaced_tool_name(explicit_ns, &raw_name);
            let cid = attr_id
                .or_else(|| {
                    obj.get("call_id")
                        .or_else(|| obj.get("id"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                })
                .unwrap_or_else(new_call_id);
            let kind_hint = obj
                .get("kind")
                .or_else(|| obj.get("type"))
                .and_then(Value::as_str)
                .unwrap_or(&attr_kind);
            let is_custom = kind_hint.eq_ignore_ascii_case("custom")
                || kind_hint.eq_ignore_ascii_case("custom_tool_call");

            let inp_str = obj
                .get("input")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_default();

            let args_val = obj
                .get("arguments")
                .or_else(|| obj.get("parameters"))
                .or_else(|| obj.get("args"));
            let args_str = match args_val {
                Some(Value::String(s)) => s.clone(),
                Some(v) => serde_json::to_string(v).unwrap_or_else(|_| "{}".into()),
                None => {
                    if !inp_str.is_empty() {
                        json!({"input": inp_str}).to_string()
                    } else {
                        "{}".into()
                    }
                }
            };

            return Some(fit_tool_call(
                ParsedToolCall {
                    id: cid,
                    name: lookup_name.clone(),
                    kind: if is_custom {
                        "custom".into()
                    } else {
                        "function".into()
                    },
                    namespace: explicit_ns.map(ToOwned::to_owned),
                    arguments: args_str,
                    input: inp_str,
                    orig_name: lookup_name,
                },
                catalog,
            ));
        }
    }

    let first_nl = unfenced.find('\n')?;
    let first_line = unfenced[..first_nl].trim();
    let rest = unfenced[first_nl + 1..].trim();
    if !first_line.is_empty()
        && !first_line.contains(' ')
        && find_catalog_entry(catalog, first_line).is_some()
    {
        return Some(fit_tool_call(
            ParsedToolCall {
                id: attr_id.unwrap_or_else(new_call_id),
                name: first_line.to_owned(),
                kind: "custom".into(),
                namespace: None,
                arguments: json!({"input": rest}).to_string(),
                input: rest.to_owned(),
                orig_name: first_line.to_owned(),
            },
            catalog,
        ));
    }

    None
}

pub fn parse_client_tool_calls(
    text: &str,
    catalog: &[ToolCatalogEntry],
) -> (String, Vec<ParsedToolCall>) {
    if !text.to_ascii_lowercase().contains("<client_tool_call") {
        return (text.to_owned(), Vec::new());
    }
    let re = tag_regex();
    let mut calls = Vec::new();
    let mut cleaned = String::with_capacity(text.len());
    let mut last_end = 0;

    for cap in re.captures_iter(text) {
        let Some(m) = cap.get(0) else {
            continue;
        };
        let attr_str = cap.get(1).map(|x| x.as_str()).unwrap_or("");
        let inner = cap.get(2).map(|x| x.as_str()).unwrap_or("");
        if let Some(parsed) = parse_single_tag_block(attr_str, inner, catalog) {
            cleaned.push_str(&text[last_end..m.start()]);
            last_end = m.end();
            calls.push(parsed);
        }
    }
    if calls.is_empty() {
        return (text.to_owned(), Vec::new());
    }
    cleaned.push_str(&text[last_end..]);
    (cleaned.trim().to_owned(), calls)
}

fn item_id_for_tool_call(tc: &ParsedToolCall) -> String {
    let prefix = if tc.kind == "custom" { "ctc" } else { "fc" };
    let stem = tc
        .id
        .trim()
        .strip_prefix("call_")
        .or_else(|| tc.id.trim().strip_prefix("ctc_"))
        .or_else(|| tc.id.trim().strip_prefix("fc_"))
        .unwrap_or_else(|| tc.id.trim());
    if stem.is_empty() {
        format!("{prefix}_{}", next_hex_suffix())
    } else {
        format!("{prefix}_{stem}")
    }
}

pub fn tool_call_to_response_item(tc: &ParsedToolCall, completed: bool) -> Value {
    let status = if completed {
        "completed"
    } else {
        "in_progress"
    };
    let item_id = item_id_for_tool_call(tc);
    if tc.kind == "custom" {
        let mut obj = Map::new();
        obj.insert("id".into(), json!(item_id));
        obj.insert("type".into(), json!("custom_tool_call"));
        obj.insert("status".into(), json!(status));
        obj.insert("call_id".into(), json!(tc.id));
        obj.insert("name".into(), json!(tc.name));
        obj.insert(
            "input".into(),
            json!(if completed { tc.input.as_str() } else { "" }),
        );
        if let Some(ns) = &tc.namespace {
            obj.insert("namespace".into(), json!(ns));
        }
        Value::Object(obj)
    } else {
        let mut obj = Map::new();
        obj.insert("id".into(), json!(item_id));
        obj.insert("type".into(), json!("function_call"));
        obj.insert("status".into(), json!(status));
        obj.insert("call_id".into(), json!(tc.id));
        obj.insert("name".into(), json!(tc.name));
        obj.insert(
            "arguments".into(),
            json!(if completed { tc.arguments.as_str() } else { "" }),
        );
        if let Some(ns) = &tc.namespace {
            obj.insert("namespace".into(), json!(ns));
        }
        Value::Object(obj)
    }
}

fn unwrap_function_item_to_custom(
    item: &Map<String, Value>,
    canonical_name: &str,
    namespace: Option<&str>,
) -> Value {
    let args_str = item
        .get("arguments")
        .and_then(Value::as_str)
        .unwrap_or("{}");
    let raw_input = if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(args_str) {
        let mut found = None;
        for k in CUSTOM_INPUT_KEYS {
            if let Some(s) = map.get(*k).and_then(Value::as_str) {
                found = Some(s.to_owned());
                break;
            }
        }
        if found.is_none() && map.len() == 1 {
            found = map
                .values()
                .next()
                .and_then(Value::as_str)
                .map(String::from);
        }
        found.unwrap_or_else(|| args_str.to_owned())
    } else {
        args_str.to_owned()
    };

    let call_id = item
        .get("call_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(new_call_id);
    let item_id = item
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            let stem = call_id.strip_prefix("call_").unwrap_or(&call_id);
            format!("ctc_{stem}")
        });

    let mut out = Map::new();
    out.insert("id".into(), json!(item_id));
    out.insert("type".into(), json!("custom_tool_call"));
    out.insert(
        "status".into(),
        item.get("status")
            .cloned()
            .unwrap_or_else(|| json!("completed")),
    );
    out.insert("call_id".into(), json!(call_id));
    out.insert("name".into(), json!(canonical_name));
    out.insert("input".into(), json!(raw_input));
    if let Some(ns) = namespace {
        out.insert("namespace".into(), json!(ns));
    }
    Value::Object(out)
}

pub fn restore_output_item_for_wrap(
    item: &Value,
    custom_tools: &HashSet<String>,
    catalog: &[ToolCatalogEntry],
) -> Value {
    let Some(obj) = item.as_object() else {
        return item.clone();
    };
    if obj.get("type").and_then(Value::as_str) != Some("function_call") {
        return item.clone();
    }
    let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
    let entry = find_catalog_entry(catalog, name);
    let canonical_name = entry.map(|e| e.name.as_str()).unwrap_or(name);
    let ns = entry.and_then(|e| e.namespace.as_deref());

    if let Some(e) = entry {
        if e.wire_type == "local_shell" || e.wire_type == "shell" {
            let cid = obj
                .get("call_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(new_call_id);
            let args_str = obj.get("arguments").and_then(Value::as_str).unwrap_or("{}");
            let parsed_args = serde_json::from_str::<Value>(args_str).unwrap_or_else(|_| json!({}));
            if e.wire_type == "local_shell" {
                let cmd = parsed_args.get("command").cloned().unwrap_or_else(|| {
                    json!(["bash", "-lc", extract_shell_command_from_args(args_str, "")])
                });
                let mut action = Map::new();
                action.insert("type".into(), json!("exec"));
                action.insert("command".into(), cmd);
                if let Some(wd) = parsed_args
                    .get("workdir")
                    .or_else(|| parsed_args.get("working_directory"))
                {
                    action.insert("working_directory".into(), wd.clone());
                }
                if let Some(tm) = parsed_args.get("timeout_ms") {
                    action.insert("timeout_ms".into(), tm.clone());
                }
                return json!({
                    "id": format!("lsc_{}", cid.strip_prefix("call_").unwrap_or(&cid)),
                    "type": "local_shell_call",
                    "status": "completed",
                    "call_id": cid,
                    "action": Value::Object(action),
                });
            }
            let cmds = parsed_args
                .get("commands")
                .cloned()
                .unwrap_or_else(|| json!([extract_shell_command_from_args(args_str, "")]));
            let mut action = Map::new();
            action.insert("commands".into(), cmds);
            if let Some(tm) = parsed_args.get("timeout_ms") {
                action.insert("timeout_ms".into(), tm.clone());
            }
            return json!({
                "id": format!("sh_{}", cid.strip_prefix("call_").unwrap_or(&cid)),
                "type": "shell_call",
                "status": "completed",
                "call_id": cid,
                "action": Value::Object(action),
            });
        }
        if e.kind == "custom" {
            return unwrap_function_item_to_custom(obj, canonical_name, ns);
        }
    }

    if custom_tools.contains(name) || custom_tools.contains(canonical_name) {
        return unwrap_function_item_to_custom(obj, canonical_name, ns);
    }
    let cid = obj
        .get("call_id")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(new_call_id);
    let args = obj
        .get("arguments")
        .and_then(Value::as_str)
        .unwrap_or("{}")
        .to_owned();
    let fitted = fit_tool_call(
        ParsedToolCall {
            id: cid,
            name: name.to_owned(),
            kind: "function".into(),
            namespace: ns.map(ToOwned::to_owned),
            arguments: args,
            input: String::new(),
            orig_name: name.to_owned(),
        },
        catalog,
    );
    let mut out = tool_call_to_response_item(&fitted, true);
    if let Some(orig_id) = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        && let Some(out_obj) = out.as_object_mut()
    {
        out_obj.insert("id".into(), json!(orig_id));
    }
    out
}

pub fn transform_non_stream_responses_body(resp: &Value, prep: &PreparedRequest) -> Value {
    if prep.mode == MODE_PASSTHROUGH {
        return resp.clone();
    }
    let Some(mut root) = resp.as_object().cloned() else {
        return resp.clone();
    };
    let Some(items) = root.get("output").and_then(Value::as_array).cloned() else {
        return resp.clone();
    };

    let mut new_output: Vec<Value> = Vec::new();
    for item in items {
        let ity = item.get("type").and_then(Value::as_str).unwrap_or("");
        if prep.mode == MODE_FUNCTION_WRAP && ity == "function_call" {
            new_output.push(restore_output_item_for_wrap(
                &item,
                &prep.custom_tools,
                &prep.catalog,
            ));
            continue;
        }
        if prep.mode == MODE_XML_BRIDGE && ity == "message" {
            let role = item.get("role").and_then(Value::as_str).unwrap_or("");
            if role == "assistant"
                && let Some(parts) = item.get("content").and_then(Value::as_array)
            {
                let mut full_text = String::new();
                for p in parts {
                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                        full_text.push_str(t);
                    }
                }
                let (cleaned_text, calls) = parse_client_tool_calls(&full_text, &prep.catalog);
                if !calls.is_empty() {
                    if !cleaned_text.is_empty() {
                        let mut msg_copy = item.clone();
                        if let Some(mo) = msg_copy.as_object_mut() {
                            mo.insert(
                                "content".into(),
                                json!([{
                                    "type": "output_text",
                                    "text": cleaned_text,
                                    "annotations": []
                                }]),
                            );
                        }
                        new_output.push(msg_copy);
                    }
                    for tc in &calls {
                        new_output.push(tool_call_to_response_item(tc, true));
                    }
                    continue;
                }
            }
        }
        new_output.push(item);
    }

    root.insert("output".into(), Value::Array(new_output));
    Value::Object(root)
}

pub fn extract_response_output_text(v: &Value) -> String {
    let mut out = String::new();
    if let Some(arr) = v.get("output").and_then(Value::as_array) {
        for item in arr {
            if item.get("type").and_then(Value::as_str) == Some("message")
                && let Some(parts) = item.get("content").and_then(Value::as_array)
            {
                for p in parts {
                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                        out.push_str(t);
                    }
                }
            }
        }
    }
    if out.is_empty()
        && let Some(s) = v.get("output_text").and_then(Value::as_str)
    {
        out.push_str(s);
    }
    out
}

pub fn extract_tool_calls_from_response_json(v: &Value) -> Vec<Value> {
    let mut tool_calls = Vec::new();
    if let Some(arr) = v.get("output").and_then(Value::as_array) {
        for (idx, item) in arr.iter().enumerate() {
            let ty = item.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(
                ty,
                "custom_tool_call" | "function_call" | "local_shell_call" | "shell_call"
            ) {
                let call_id = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("call_tr_{idx}"));
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| match ty {
                        "local_shell_call" => "local_shell".to_owned(),
                        "shell_call" => "shell".to_owned(),
                        _ => String::new(),
                    });
                let payload = match ty {
                    "custom_tool_call" => item
                        .get("input")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    "local_shell_call" | "shell_call" => item
                        .get("action")
                        .and_then(|a| serde_json::to_string(a).ok())
                        .unwrap_or_default(),
                    _ => item
                        .get("arguments")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                };
                let mut replay_obj = Map::new();
                replay_obj.insert("type".into(), json!(ty));
                replay_obj.insert("call_id".into(), json!(call_id));
                if !name.is_empty() && matches!(ty, "custom_tool_call" | "function_call") {
                    replay_obj.insert("name".into(), json!(name));
                }
                if let Some(ns) = item.get("namespace").and_then(Value::as_str)
                    && !ns.is_empty()
                {
                    replay_obj.insert("namespace".into(), json!(ns));
                }
                match ty {
                    "custom_tool_call" => {
                        replay_obj.insert("input".into(), json!(payload));
                    }
                    "local_shell_call" | "shell_call" => {
                        if let Some(act) = item.get("action") {
                            replay_obj.insert("action".into(), act.clone());
                        }
                    }
                    _ => {
                        replay_obj.insert("arguments".into(), json!(payload));
                    }
                }
                tool_calls.push(json!({
                    "type": ty,
                    "call_id": call_id,
                    "name": name,
                    "payload": payload,
                    "replay_item": Value::Object(replay_obj)
                }));
            }
        }
    }
    tool_calls
}

pub fn split_streaming_tag_prefix(pending: &str) -> (&str, &str) {
    const TAG_OPEN: &str = "<client_tool_call";
    if let Some(idx) = pending.find('<') {
        let bytes = pending.as_bytes();
        let mut i = idx;
        while i < bytes.len() {
            if bytes[i] == b'<' {
                let tail = &pending[i..];
                let lower = tail.to_ascii_lowercase();
                if lower.starts_with(TAG_OPEN) || TAG_OPEN.starts_with(&lower) {
                    return (&pending[..i], tail);
                }
            }
            i += 1;
        }
    }
    (pending, "")
}

pub struct ResponsesSseTranslator {
    prep: PreparedRequest,
    seq: usize,
    response_id: String,
    model: String,
    started_emitted: bool,
    msg_item_id: String,
    msg_output_index: Option<usize>,
    rs_item_id: String,
    rs_output_index: Option<usize>,
    rs_streamed: String,
    next_output_index: usize,
    text_streamed: String,
    all_text_seen: String,
    tag_buf: String,
    in_tag: bool,
    emitted_items: Vec<Value>,
    wrap_items: HashMap<usize, WrapCallState>,
    last_usage: Option<Value>,
    pub completed_emitted: bool,
    pub error_emitted: bool,
    pub tool_calls_emitted: usize,
}

#[derive(Default)]
struct WrapCallState {
    item_id: String,
    call_id: String,
    name: String,
    is_custom: bool,
    is_tool_call: bool,
    done_emitted: bool,
    args_buf: String,
    out_item_index: usize,
}

impl ResponsesSseTranslator {
    #[allow(clippy::misnamed_getters)]
    pub fn text_streamed(&self) -> &str {
        &self.all_text_seen
    }

    pub fn new(prep: PreparedRequest, model_hint: &str) -> Self {
        Self {
            prep,
            seq: 0,
            response_id: new_resp_id(),
            model: model_hint.to_owned(),
            started_emitted: false,
            msg_item_id: new_msg_id(),
            msg_output_index: None,
            rs_item_id: format!("rs_{}", next_hex_suffix()),
            rs_output_index: None,
            rs_streamed: String::new(),
            next_output_index: 0,
            text_streamed: String::new(),
            all_text_seen: String::new(),
            tag_buf: String::new(),
            in_tag: false,
            emitted_items: Vec::new(),
            wrap_items: HashMap::new(),
            last_usage: None,
            completed_emitted: false,
            error_emitted: false,
            tool_calls_emitted: 0,
        }
    }

    fn format_sse(&mut self, event_name: &str, mut obj: Map<String, Value>) -> String {
        obj.insert("type".into(), json!(event_name));
        obj.insert("sequence_number".into(), json!(self.seq));
        self.seq += 1;
        let payload = serde_json::to_string(&Value::Object(obj)).unwrap_or_else(|_| "{}".into());
        format!("event: {event_name}\ndata: {payload}\n\n")
    }

    fn ensure_started(&mut self, out: &mut String) {
        if self.started_emitted {
            return;
        }
        self.started_emitted = true;
        let created = json!({
            "id": self.response_id,
            "object": "response",
            "status": "in_progress",
            "model": self.model,
            "output": [],
        });
        let mut m1 = Map::new();
        m1.insert("response".into(), created.clone());
        out.push_str(&self.format_sse("response.created", m1));
        let mut m2 = Map::new();
        m2.insert("response".into(), created);
        out.push_str(&self.format_sse("response.in_progress", m2));
    }

    fn ensure_msg_started(&mut self, out: &mut String) -> usize {
        self.close_reasoning_if_open(out);
        self.ensure_started(out);
        if let Some(idx) = self.msg_output_index {
            return idx;
        }
        let idx = self.next_output_index;
        self.next_output_index += 1;
        self.msg_output_index = Some(idx);

        let mut added = Map::new();
        added.insert("output_index".into(), json!(idx));
        added.insert(
            "item".into(),
            json!({
                "id": self.msg_item_id,
                "type": "message",
                "role": "assistant",
                "status": "in_progress",
                "content": []
            }),
        );
        out.push_str(&self.format_sse("response.output_item.added", added));

        let mut part = Map::new();
        part.insert("output_index".into(), json!(idx));
        part.insert("item_id".into(), json!(self.msg_item_id));
        part.insert("content_index".into(), json!(0));
        part.insert(
            "part".into(),
            json!({"type": "output_text", "text": "", "annotations": []}),
        );
        out.push_str(&self.format_sse("response.content_part.added", part));
        idx
    }

    fn emit_text_delta(&mut self, delta: &str, out: &mut String) {
        if delta.is_empty() {
            return;
        }
        let idx = self.ensure_msg_started(out);
        self.text_streamed.push_str(delta);
        self.all_text_seen.push_str(delta);
        let mut ev = Map::new();
        ev.insert("output_index".into(), json!(idx));
        ev.insert("item_id".into(), json!(self.msg_item_id));
        ev.insert("content_index".into(), json!(0));
        ev.insert("delta".into(), json!(delta));
        out.push_str(&self.format_sse("response.output_text.delta", ev));
    }

    fn close_msg_if_open(&mut self, out: &mut String) {
        let Some(idx) = self.msg_output_index.take() else {
            return;
        };
        let mut ev_done = Map::new();
        ev_done.insert("output_index".into(), json!(idx));
        ev_done.insert("item_id".into(), json!(self.msg_item_id));
        ev_done.insert("content_index".into(), json!(0));
        ev_done.insert("text".into(), json!(self.text_streamed));
        out.push_str(&self.format_sse("response.output_text.done", ev_done));

        let part = json!({"type": "output_text", "text": self.text_streamed, "annotations": []});
        let mut part_done = Map::new();
        part_done.insert("output_index".into(), json!(idx));
        part_done.insert("item_id".into(), json!(self.msg_item_id));
        part_done.insert("content_index".into(), json!(0));
        part_done.insert("part".into(), part.clone());
        out.push_str(&self.format_sse("response.content_part.done", part_done));

        let item = json!({
            "id": self.msg_item_id,
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [part]
        });
        let mut item_done = Map::new();
        item_done.insert("output_index".into(), json!(idx));
        item_done.insert("item".into(), item.clone());
        out.push_str(&self.format_sse("response.output_item.done", item_done));
        self.emitted_items.push(item);
        self.msg_item_id = new_msg_id();
        self.text_streamed.clear();
    }

    fn ensure_reasoning_started(&mut self, out: &mut String) -> usize {
        self.ensure_started(out);
        if let Some(idx) = self.rs_output_index {
            return idx;
        }
        let idx = self.next_output_index;
        self.next_output_index += 1;
        self.rs_output_index = Some(idx);

        let mut added = Map::new();
        added.insert("output_index".into(), json!(idx));
        added.insert(
            "item".into(),
            json!({"id": self.rs_item_id, "type": "reasoning", "status": "in_progress", "summary": []}),
        );
        out.push_str(&self.format_sse("response.output_item.added", added));

        let mut part = Map::new();
        part.insert("output_index".into(), json!(idx));
        part.insert("item_id".into(), json!(self.rs_item_id));
        part.insert("summary_index".into(), json!(0));
        part.insert("part".into(), json!({"type": "summary_text", "text": ""}));
        out.push_str(&self.format_sse("response.reasoning_summary_part.added", part));
        idx
    }

    fn emit_reasoning_delta(&mut self, delta: &str, out: &mut String) {
        if delta.is_empty() {
            return;
        }
        let idx = self.ensure_reasoning_started(out);
        self.rs_streamed.push_str(delta);
        let mut ev = Map::new();
        ev.insert("output_index".into(), json!(idx));
        ev.insert("item_id".into(), json!(self.rs_item_id));
        ev.insert("summary_index".into(), json!(0));
        ev.insert("delta".into(), json!(delta));
        out.push_str(&self.format_sse("response.reasoning_summary_text.delta", ev));
    }

    fn close_reasoning_if_open(&mut self, out: &mut String) {
        let Some(idx) = self.rs_output_index.take() else {
            return;
        };
        let mut text_done = Map::new();
        text_done.insert("output_index".into(), json!(idx));
        text_done.insert("item_id".into(), json!(self.rs_item_id));
        text_done.insert("summary_index".into(), json!(0));
        text_done.insert("text".into(), json!(self.rs_streamed));
        out.push_str(&self.format_sse("response.reasoning_summary_text.done", text_done));

        let part = json!({"type": "summary_text", "text": self.rs_streamed});
        let mut part_done = Map::new();
        part_done.insert("output_index".into(), json!(idx));
        part_done.insert("item_id".into(), json!(self.rs_item_id));
        part_done.insert("summary_index".into(), json!(0));
        part_done.insert("part".into(), part.clone());
        out.push_str(&self.format_sse("response.reasoning_summary_part.done", part_done));

        let item = json!({
            "id": self.rs_item_id,
            "type": "reasoning",
            "status": "completed",
            "summary": [part]
        });
        let mut item_done = Map::new();
        item_done.insert("output_index".into(), json!(idx));
        item_done.insert("item".into(), item.clone());
        out.push_str(&self.format_sse("response.output_item.done", item_done));
        self.emitted_items.push(item);
        self.rs_item_id = format!("rs_{}", next_hex_suffix());
        self.rs_streamed.clear();
    }

    fn emit_tool_call(&mut self, tc: &ParsedToolCall, out: &mut String) {
        self.close_reasoning_if_open(out);
        self.close_msg_if_open(out);
        self.ensure_started(out);
        let idx = self.next_output_index;
        self.next_output_index += 1;
        self.tool_calls_emitted += 1;

        let is_custom = tc.kind == "custom";
        let prefix = if is_custom {
            "response.custom_tool_call_input"
        } else {
            "response.function_call_arguments"
        };
        let payload = if is_custom { &tc.input } else { &tc.arguments };
        let item_id = item_id_for_tool_call(tc);

        let mut added = Map::new();
        added.insert("output_index".into(), json!(idx));
        added.insert("item".into(), tool_call_to_response_item(tc, false));
        out.push_str(&self.format_sse("response.output_item.added", added));

        let mut delta = Map::new();
        delta.insert("output_index".into(), json!(idx));
        delta.insert("item_id".into(), json!(item_id));
        delta.insert("call_id".into(), json!(tc.id));
        delta.insert("delta".into(), json!(payload));
        out.push_str(&self.format_sse(&format!("{prefix}.delta"), delta));

        let mut done = Map::new();
        done.insert("output_index".into(), json!(idx));
        done.insert("item_id".into(), json!(item_id));
        done.insert("call_id".into(), json!(tc.id));
        done.insert(
            if is_custom { "input" } else { "arguments" }.into(),
            json!(payload),
        );
        out.push_str(&self.format_sse(&format!("{prefix}.done"), done));

        let done_item = tool_call_to_response_item(tc, true);
        let mut item_done = Map::new();
        item_done.insert("output_index".into(), json!(idx));
        item_done.insert("item".into(), done_item.clone());
        out.push_str(&self.format_sse("response.output_item.done", item_done));
        self.emitted_items.push(done_item);
    }

    fn emit_special_wrapped_item(&mut self, item: Value, out: &mut String) {
        self.close_reasoning_if_open(out);
        self.close_msg_if_open(out);
        self.ensure_started(out);
        let idx = self.next_output_index;
        self.next_output_index += 1;
        self.tool_calls_emitted += 1;

        let mut added_item = item.clone();
        if let Some(ao) = added_item.as_object_mut() {
            ao.insert("status".into(), json!("in_progress"));
        }
        let mut added = Map::new();
        added.insert("output_index".into(), json!(idx));
        added.insert("item".into(), added_item);
        out.push_str(&self.format_sse("response.output_item.added", added));

        let mut done = Map::new();
        done.insert("output_index".into(), json!(idx));
        done.insert("item".into(), item.clone());
        out.push_str(&self.format_sse("response.output_item.done", done));
        self.emitted_items.push(item);
    }

    fn push_xml_text_chunk(&mut self, chunk: &str, out: &mut String) {
        if chunk.is_empty() {
            return;
        }
        self.tag_buf.push_str(chunk);

        loop {
            if !self.in_tag {
                let pending = std::mem::take(&mut self.tag_buf);
                let (safe, maybe_tag) = split_streaming_tag_prefix(&pending);
                if !safe.is_empty() {
                    self.emit_text_delta(safe, out);
                }
                self.tag_buf = maybe_tag.to_owned();
                if self
                    .tag_buf
                    .to_ascii_lowercase()
                    .starts_with("<client_tool_call")
                {
                    self.in_tag = true;
                } else {
                    break;
                }
            }

            if self.in_tag {
                let lower = self.tag_buf.to_ascii_lowercase();
                if let Some(end_idx) = lower.find("</client_tool_call>") {
                    let close_end = end_idx + "</client_tool_call>".len();
                    let full_block = self.tag_buf[..close_end].to_owned();
                    let rest = self.tag_buf[close_end..].to_owned();
                    self.tag_buf = rest;
                    self.in_tag = false;
                    let (rem_prose, calls) =
                        parse_client_tool_calls(&full_block, &self.prep.catalog);
                    if !rem_prose.is_empty() {
                        self.emit_text_delta(&rem_prose, out);
                    }
                    for tc in &calls {
                        self.emit_tool_call(tc, out);
                    }
                    if !self.tag_buf.is_empty() {
                        continue;
                    }
                }
                break;
            }
        }
    }

    fn flush_remaining(&mut self, out: &mut String) {
        if !self.tag_buf.is_empty() {
            let rem = std::mem::take(&mut self.tag_buf);
            self.in_tag = false;
            let (prose, calls) = parse_client_tool_calls(&rem, &self.prep.catalog);
            if !prose.is_empty() {
                self.emit_text_delta(&prose, out);
            }
            for tc in &calls {
                self.emit_tool_call(tc, out);
            }
        }
        if self.prep.mode == MODE_FUNCTION_WRAP {
            let mut open_indices: Vec<usize> = self
                .wrap_items
                .iter()
                .filter(|(_, st)| st.is_tool_call && !st.done_emitted && !st.name.is_empty())
                .map(|(idx, _)| *idx)
                .collect();
            open_indices.sort_unstable();
            for oi in open_indices {
                let Some(mut st) = self.wrap_items.remove(&oi) else {
                    continue;
                };
                st.done_emitted = true;
                let synth_item = json!({
                    "id": if st.item_id.is_empty() { format!("fc_{}", next_hex_suffix()) } else { st.item_id.clone() },
                    "type": "function_call",
                    "status": "completed",
                    "call_id": st.call_id,
                    "name": st.name,
                    "arguments": if st.args_buf.is_empty() { "{}".to_owned() } else { st.args_buf.clone() },
                });
                let restored = restore_output_item_for_wrap(
                    &synth_item,
                    &self.prep.custom_tools,
                    &self.prep.catalog,
                );
                let restored_ty = restored.get("type").and_then(Value::as_str).unwrap_or("");
                if restored_ty == "custom_tool_call" {
                    let tc = ParsedToolCall {
                        id: restored
                            .get("call_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        name: restored
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        kind: "custom".into(),
                        namespace: restored
                            .get("namespace")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        arguments: String::new(),
                        input: restored
                            .get("input")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        orig_name: String::new(),
                    };
                    self.emit_tool_call(&tc, out);
                } else if matches!(restored_ty, "local_shell_call" | "shell_call") {
                    self.emit_special_wrapped_item(restored, out);
                } else {
                    self.tool_calls_emitted += 1;
                    self.emitted_items.push(restored.clone());
                    let mut item_done = Map::new();
                    item_done.insert("output_index".into(), json!(st.out_item_index));
                    item_done.insert("item".into(), restored);
                    out.push_str(&self.format_sse("response.output_item.done", item_done));
                }
            }
        }
        self.close_reasoning_if_open(out);
        self.close_msg_if_open(out);
    }

    fn emit_completed(&mut self, base_resp: Option<&Value>, out: &mut String) {
        if self.completed_emitted {
            return;
        }
        self.completed_emitted = true;
        self.flush_remaining(out);
        self.ensure_started(out);

        if self.emitted_items.is_empty() && !self.text_streamed.is_empty() {
            self.emitted_items.push(json!({
                "id": self.msg_item_id,
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{
                    "type": "output_text",
                    "text": self.text_streamed,
                    "annotations": []
                }]
            }));
        }

        let mut resp_obj = base_resp
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        resp_obj.insert("id".into(), json!(self.response_id));
        resp_obj.insert("object".into(), json!("response"));
        resp_obj.insert("status".into(), json!("completed"));
        if !self.model.is_empty() {
            resp_obj.insert("model".into(), json!(self.model));
        }
        let base_has_output = resp_obj
            .get("output")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        if !self.emitted_items.is_empty() || !base_has_output {
            resp_obj.insert("output".into(), Value::Array(self.emitted_items.clone()));
        }
        if let Some(u) = &self.last_usage {
            resp_obj.insert("usage".into(), u.clone());
        }

        let mut completed = Map::new();
        completed.insert("response".into(), Value::Object(resp_obj));
        out.push_str(&self.format_sse("response.completed", completed));
    }

    pub fn process_responses_event(&mut self, raw_event_type: &str, data: &Value) -> String {
        let ev_type = data
            .get("type")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(raw_event_type);

        if data.get("choices").is_some() && !ev_type.starts_with("response.") && ev_type != "error"
        {
            return self.process_chat_chunk(data);
        }

        if let Some(id) = data
            .get("response")
            .and_then(|r| r.get("id"))
            .and_then(Value::as_str)
            && !id.is_empty()
            && !self.started_emitted
        {
            self.response_id = id.to_owned();
        }
        if let Some(m) = data
            .get("response")
            .and_then(|r| r.get("model"))
            .and_then(Value::as_str)
            && !m.is_empty()
        {
            self.model = m.to_owned();
        }
        if let Some(u) = data.get("response").and_then(|r| r.get("usage")) {
            self.last_usage = Some(u.clone());
        }

        if self.prep.mode == MODE_PASSTHROUGH || self.prep.mode == MODE_FLATTEN {
            if ev_type == "response.failed" || ev_type == "error" {
                self.error_emitted = true;
                if data.is_object() {
                    let payload = serde_json::to_string(data).unwrap_or_default();
                    return format!("event: {ev_type}\ndata: {payload}\n\n");
                }
            }
            let mut prefix = String::new();
            if matches!(ev_type, "response.created" | "response.in_progress") {
                self.started_emitted = true;
            } else if matches!(
                ev_type,
                "response.output_item.added"
                    | "response.content_part.added"
                    | "response.output_text.delta"
                    | "response.output_text.done"
                    | "response.content_part.done"
                    | "response.function_call_arguments.delta"
                    | "response.function_call_arguments.done"
                    | "response.custom_tool_call_input.delta"
                    | "response.custom_tool_call_input.done"
                    | "response.reasoning_summary_part.added"
                    | "response.reasoning_summary_text.delta"
                    | "response.reasoning_summary_text.done"
                    | "response.reasoning_summary_part.done"
                    | "response.output_item.done"
            ) {
                self.ensure_started(&mut prefix);
            }

            if ev_type == "response.output_text.delta" {
                if let Some(d) = data.get("delta").and_then(Value::as_str) {
                    self.text_streamed.push_str(d);
                    self.all_text_seen.push_str(d);
                }
            } else if ev_type == "response.output_item.done"
                && let Some(item) = data.get("item")
            {
                self.emitted_items.push(item.clone());
                let ty = item.get("type").and_then(Value::as_str).unwrap_or("");
                if ty == "function_call" || ty == "custom_tool_call" {
                    self.tool_calls_emitted += 1;
                } else if ty == "message"
                    && self.all_text_seen.is_empty()
                    && let Some(parts) = item.get("content").and_then(Value::as_array)
                {
                    for p in parts {
                        if let Some(t) = p.get("text").and_then(Value::as_str) {
                            self.all_text_seen.push_str(t);
                            if self.text_streamed.is_empty() {
                                self.text_streamed.push_str(t);
                            }
                        }
                    }
                }
            }
            if ev_type == "response.completed" || ev_type == "response.done" {
                if let Some(mut obj) = data.as_object().cloned() {
                    self.ensure_started(&mut prefix);
                    self.completed_emitted = true;
                    obj.insert("type".into(), json!("response.completed"));
                    if let Some(resp) = obj.get("response").cloned() {
                        let mut transformed =
                            transform_non_stream_responses_body(&resp, &self.prep);
                        if let Some(ro) = transformed.as_object_mut() {
                            if ro
                                .get("status")
                                .and_then(Value::as_str)
                                .map(|s| s.is_empty() || s == "done" || s == "in_progress")
                                .unwrap_or(true)
                            {
                                ro.insert("status".into(), json!("completed"));
                            }
                            if ro
                                .get("output")
                                .and_then(Value::as_array)
                                .map(|a| a.is_empty())
                                .unwrap_or(true)
                                && !self.emitted_items.is_empty()
                            {
                                ro.insert(
                                    "output".into(),
                                    Value::Array(self.emitted_items.clone()),
                                );
                            }
                        }
                        if self.all_text_seen.is_empty() {
                            let txt = extract_response_output_text(&transformed);
                            if !txt.is_empty() {
                                self.all_text_seen = txt;
                            }
                        }
                        if self.tool_calls_emitted == 0
                            && let Some(arr) = transformed.get("output").and_then(Value::as_array)
                        {
                            self.tool_calls_emitted = arr
                                .iter()
                                .filter(|it| {
                                    matches!(
                                        it.get("type").and_then(Value::as_str),
                                        Some("function_call" | "custom_tool_call")
                                    )
                                })
                                .count();
                        }
                        obj.insert("response".into(), transformed);
                    }
                    let payload = serde_json::to_string(&Value::Object(obj)).unwrap_or_default();
                    return format!("{prefix}event: response.completed\ndata: {payload}\n\n");
                }
            } else if data.is_object() {
                // 热路径优化：普通 delta 帧直接从 &Value 序列化，避免每个 token 克隆整棵 JSON Map
                let payload = serde_json::to_string(data).unwrap_or_default();
                if ev_type.is_empty() {
                    return format!("{prefix}data: {payload}\n\n");
                }
                return format!("{prefix}event: {ev_type}\ndata: {payload}\n\n");
            }
        }

        let mut out = String::new();
        if self.prep.mode == MODE_FUNCTION_WRAP {
            match ev_type {
                "response.created" | "response.in_progress" => {
                    self.ensure_started(&mut out);
                    return out;
                }
                "response.output_item.added" => {
                    let oi = data
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize;
                    let item = data.get("item").cloned().unwrap_or(Value::Null);
                    let ty = item.get("type").and_then(Value::as_str).unwrap_or("");
                    if ty == "function_call" {
                        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                        let cid = item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned)
                            .unwrap_or_else(new_call_id);
                        let item_id = item
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned)
                            .unwrap_or_else(|| {
                                let stem = cid.strip_prefix("call_").unwrap_or(&cid);
                                format!("fc_{stem}")
                            });
                        let entry = find_catalog_entry(&self.prep.catalog, name).cloned();
                        let is_special_shell = entry.as_ref().is_some_and(|e| {
                            matches!(e.wire_type.as_str(), "local_shell" | "shell")
                        });
                        let is_custom = is_special_shell
                            || self.prep.custom_tools.contains(name)
                            || entry.as_ref().is_some_and(|e| e.kind == "custom")
                            || fit_tool_call(
                                ParsedToolCall {
                                    id: cid.clone(),
                                    name: name.to_owned(),
                                    kind: "function".into(),
                                    namespace: None,
                                    arguments: String::new(),
                                    input: String::new(),
                                    orig_name: name.to_owned(),
                                },
                                &self.prep.catalog,
                            )
                            .kind
                                == "custom";
                        self.ensure_started(&mut out);
                        let assigned_idx = if is_custom {
                            0
                        } else {
                            let i = self.next_output_index;
                            self.next_output_index += 1;
                            i
                        };
                        let initial_args = item
                            .get("arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        self.wrap_items.insert(
                            oi,
                            WrapCallState {
                                item_id: item_id.clone(),
                                call_id: cid.clone(),
                                name: name.to_owned(),
                                is_custom,
                                is_tool_call: true,
                                done_emitted: false,
                                args_buf: initial_args,
                                out_item_index: assigned_idx,
                            },
                        );
                        if !is_custom {
                            let mut obj = data.as_object().cloned().unwrap_or_default();
                            obj.insert("output_index".into(), json!(assigned_idx));
                            if let Some(item_obj) =
                                obj.get_mut("item").and_then(Value::as_object_mut)
                            {
                                item_obj.insert("id".into(), json!(item_id));
                                item_obj.insert("call_id".into(), json!(cid));
                                if let Some(e) = &entry {
                                    item_obj.insert("name".into(), json!(e.name));
                                    if let Some(ns) = &e.namespace {
                                        item_obj.insert("namespace".into(), json!(ns));
                                    } else {
                                        item_obj.remove("namespace");
                                    }
                                }
                            }
                            out.push_str(&self.format_sse("response.output_item.added", obj));
                        }
                        return out;
                    }
                    if let Some(mut obj) = data.as_object().cloned() {
                        self.ensure_started(&mut out);
                        let assigned_idx = self.next_output_index;
                        self.next_output_index += 1;
                        obj.insert("output_index".into(), json!(assigned_idx));
                        self.wrap_items.insert(
                            oi,
                            WrapCallState {
                                out_item_index: assigned_idx,
                                ..Default::default()
                            },
                        );
                        out.push_str(&self.format_sse(ev_type, obj));
                    }
                    return out;
                }
                "response.function_call_arguments.delta" => {
                    let oi = data
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize;
                    let delta = data.get("delta").and_then(Value::as_str).unwrap_or("");
                    if let Some(st) = self.wrap_items.get_mut(&oi) {
                        st.args_buf.push_str(delta);
                        if st.is_custom {
                            return out;
                        }
                        let mut obj = data.as_object().cloned().unwrap_or_default();
                        obj.insert("output_index".into(), json!(st.out_item_index));
                        if !st.item_id.is_empty() {
                            obj.insert("item_id".into(), json!(st.item_id));
                        }
                        out.push_str(&self.format_sse(ev_type, obj));
                        return out;
                    }
                }
                "response.function_call_arguments.done" => {
                    let oi = data
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize;
                    if let Some(st) = self.wrap_items.get_mut(&oi) {
                        if let Some(a) = data.get("arguments").and_then(Value::as_str)
                            && !a.is_empty()
                        {
                            st.args_buf = a.to_owned();
                        }
                        if st.is_custom {
                            return out;
                        }
                        let mut obj = data.as_object().cloned().unwrap_or_default();
                        obj.insert("output_index".into(), json!(st.out_item_index));
                        if !st.item_id.is_empty() {
                            obj.insert("item_id".into(), json!(st.item_id));
                        }
                        out.push_str(&self.format_sse(ev_type, obj));
                        return out;
                    }
                }
                "response.output_item.done" => {
                    let oi = data
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize;
                    let mut item = data.get("item").cloned().unwrap_or(Value::Null);
                    if item.get("type").and_then(Value::as_str) == Some("function_call") {
                        let mut assigned_idx = oi;
                        let mut saved_item_id = String::new();
                        if let Some(st) = self.wrap_items.get_mut(&oi) {
                            st.done_emitted = true;
                            assigned_idx = st.out_item_index;
                            saved_item_id = st.item_id.clone();
                            if let Some(io) = item.as_object_mut() {
                                if io
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .is_empty()
                                    && !st.name.is_empty()
                                {
                                    io.insert("name".into(), json!(st.name));
                                }
                                if io
                                    .get("call_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .is_empty()
                                    && !st.call_id.is_empty()
                                {
                                    io.insert("call_id".into(), json!(st.call_id));
                                }
                                if io
                                    .get("arguments")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .trim()
                                    .is_empty()
                                    && !st.args_buf.is_empty()
                                {
                                    io.insert("arguments".into(), json!(st.args_buf));
                                }
                            }
                        }
                        let mut restored = restore_output_item_for_wrap(
                            &item,
                            &self.prep.custom_tools,
                            &self.prep.catalog,
                        );
                        let restored_ty =
                            restored.get("type").and_then(Value::as_str).unwrap_or("");
                        if restored_ty == "custom_tool_call" {
                            let tc = ParsedToolCall {
                                id: restored
                                    .get("call_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                                name: restored
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                                kind: "custom".into(),
                                namespace: restored
                                    .get("namespace")
                                    .and_then(Value::as_str)
                                    .map(ToOwned::to_owned),
                                arguments: String::new(),
                                input: restored
                                    .get("input")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                                orig_name: String::new(),
                            };
                            self.emit_tool_call(&tc, &mut out);
                            return out;
                        }
                        if matches!(restored_ty, "local_shell_call" | "shell_call") {
                            self.emit_special_wrapped_item(restored, &mut out);
                            return out;
                        }
                        if !saved_item_id.is_empty()
                            && let Some(ro) = restored.as_object_mut()
                        {
                            ro.insert("id".into(), json!(saved_item_id));
                        }
                        self.tool_calls_emitted += 1;
                        self.emitted_items.push(restored.clone());
                        let mut obj = data.as_object().cloned().unwrap_or_default();
                        obj.insert("output_index".into(), json!(assigned_idx));
                        obj.insert("item".into(), restored);
                        out.push_str(&self.format_sse("response.output_item.done", obj));
                        return out;
                    }
                    let assigned_idx = self
                        .wrap_items
                        .get(&oi)
                        .map(|s| s.out_item_index)
                        .unwrap_or(oi);
                    self.emitted_items.push(item);
                    let mut obj = data.as_object().cloned().unwrap_or_default();
                    obj.insert("output_index".into(), json!(assigned_idx));
                    out.push_str(&self.format_sse("response.output_item.done", obj));
                    return out;
                }
                "response.completed" | "response.done" => {
                    self.emit_completed(data.get("response"), &mut out);
                    return out;
                }
                "response.failed" | "error" => {
                    self.error_emitted = true;
                    if let Some(obj) = data.as_object() {
                        out.push_str(&self.format_sse(ev_type, obj.clone()));
                    }
                    return out;
                }
                _ => {
                    if ev_type == "response.output_text.delta" {
                        self.ensure_started(&mut out);
                        if let Some(d) = data.get("delta").and_then(Value::as_str) {
                            self.text_streamed.push_str(d);
                            self.all_text_seen.push_str(d);
                        }
                    } else if ev_type.starts_with("response.") {
                        self.ensure_started(&mut out);
                    }
                    if let Some(mut obj) = data.as_object().cloned() {
                        if let Some(oi) = obj.get("output_index").and_then(Value::as_u64)
                            && let Some(st) = self.wrap_items.get(&(oi as usize))
                        {
                            obj.insert("output_index".into(), json!(st.out_item_index));
                        }
                        if ev_type.is_empty() {
                            let payload =
                                serde_json::to_string(&Value::Object(obj)).unwrap_or_default();
                            out.push_str(&format!("data: {payload}\n\n"));
                        } else {
                            out.push_str(&self.format_sse(ev_type, obj));
                        }
                        return out;
                    }
                }
            }
            return out;
        }

        // MODE_XML_BRIDGE: inspect text deltas for `<client_tool_call>`
        match ev_type {
            "response.created" | "response.in_progress" => {
                self.ensure_started(&mut out);
            }
            "response.output_text.delta" => {
                let delta = data.get("delta").and_then(Value::as_str).unwrap_or("");
                self.push_xml_text_chunk(delta, &mut out);
            }
            "response.output_item.added" => {
                if let Some(item) = data.get("item")
                    && item.get("type").and_then(Value::as_str) == Some("reasoning")
                {
                    self.ensure_started(&mut out);
                    let idx = self.next_output_index;
                    self.next_output_index += 1;
                    let oi = data
                        .get("output_index")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize;
                    self.wrap_items.insert(
                        oi,
                        WrapCallState {
                            out_item_index: idx,
                            ..Default::default()
                        },
                    );
                    let mut added = data.as_object().cloned().unwrap_or_default();
                    added.insert("output_index".into(), json!(idx));
                    out.push_str(&self.format_sse("response.output_item.added", added));
                }
            }
            "response.output_item.done" => {
                if let Some(item) = data.get("item") {
                    let ty = item.get("type").and_then(Value::as_str).unwrap_or("");
                    if ty == "function_call" || ty == "custom_tool_call" {
                        let restored = restore_output_item_for_wrap(
                            item,
                            &self.prep.custom_tools,
                            &self.prep.catalog,
                        );
                        self.close_msg_if_open(&mut out);
                        self.ensure_started(&mut out);
                        let idx = self.next_output_index;
                        self.next_output_index += 1;
                        self.tool_calls_emitted += 1;
                        let mut added = Map::new();
                        added.insert("output_index".into(), json!(idx));
                        added.insert("item".into(), restored.clone());
                        out.push_str(&self.format_sse("response.output_item.added", added));
                        let mut done = Map::new();
                        done.insert("output_index".into(), json!(idx));
                        done.insert("item".into(), restored.clone());
                        out.push_str(&self.format_sse("response.output_item.done", done));
                        self.emitted_items.push(restored);
                    } else if ty == "reasoning" {
                        self.ensure_started(&mut out);
                        let oi = data
                            .get("output_index")
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as usize;
                        let idx = if let Some(st) = self.wrap_items.remove(&oi) {
                            st.out_item_index
                        } else {
                            let idx = self.next_output_index;
                            self.next_output_index += 1;
                            let mut added = Map::new();
                            added.insert("output_index".into(), json!(idx));
                            added.insert("item".into(), item.clone());
                            out.push_str(&self.format_sse("response.output_item.added", added));
                            idx
                        };
                        let mut done = Map::new();
                        done.insert("output_index".into(), json!(idx));
                        done.insert("item".into(), item.clone());
                        out.push_str(&self.format_sse("response.output_item.done", done));
                        self.emitted_items.push(item.clone());
                    } else if ty == "message"
                        && self.text_streamed.is_empty()
                        && self.tag_buf.is_empty()
                        && self.emitted_items.is_empty()
                        && let Some(parts) = item.get("content").and_then(Value::as_array)
                    {
                        let mut whole = String::new();
                        for p in parts {
                            if let Some(t) = p.get("text").and_then(Value::as_str) {
                                whole.push_str(t);
                            }
                        }
                        self.push_xml_text_chunk(&whole, &mut out);
                    }
                }
            }
            ev if ev.starts_with("response.reasoning") => {
                self.ensure_started(&mut out);
                if let Some(mut obj) = data.as_object().cloned() {
                    if let Some(oi) = obj.get("output_index").and_then(Value::as_u64)
                        && let Some(st) = self.wrap_items.get(&(oi as usize))
                    {
                        obj.insert("output_index".into(), json!(st.out_item_index));
                    }
                    out.push_str(&self.format_sse(ev, obj));
                }
            }
            "response.completed" | "response.done" => {
                if self.text_streamed.is_empty()
                    && self.tag_buf.is_empty()
                    && self.emitted_items.is_empty()
                    && let Some(resp) = data.get("response")
                {
                    let tx = transform_non_stream_responses_body(resp, &self.prep);
                    if let Some(arr) = tx.get("output").and_then(Value::as_array) {
                        for it in arr {
                            self.emitted_items.push(it.clone());
                        }
                    }
                }
                self.emit_completed(data.get("response"), &mut out);
            }
            "response.failed" | "error" => {
                self.error_emitted = true;
                if let Some(obj) = data.as_object() {
                    out.push_str(&self.format_sse(ev_type, obj.clone()));
                }
            }
            _ => {}
        }
        out
    }

    pub fn process_chat_chunk(&mut self, data: &Value) -> String {
        let mut out = String::new();
        if let Some(m) = data.get("model").and_then(Value::as_str)
            && !m.is_empty()
        {
            self.model = m.to_owned();
        }
        if let Some(u) = data.get("usage") {
            let inp = u.get("prompt_tokens").and_then(Value::as_i64).unwrap_or(0);
            let outp = u
                .get("completion_tokens")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            self.last_usage = Some(json!({
                "input_tokens": inp,
                "output_tokens": outp,
                "total_tokens": inp + outp,
            }));
        }

        let choice = data
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|a| a.first());
        let delta = choice.and_then(|c| c.get("delta"));
        if let Some(rs) = delta
            .and_then(|d| d.get("reasoning_content").or_else(|| d.get("reasoning")))
            .and_then(Value::as_str)
        {
            self.emit_reasoning_delta(rs, &mut out);
        }
        if let Some(content) = delta.and_then(|d| d.get("content")).and_then(Value::as_str) {
            self.push_xml_text_chunk(content, &mut out);
        }

        if let Some(fc) = delta.and_then(|d| d.get("function_call")) {
            let st = self.wrap_items.entry(0).or_default();
            if st.call_id.is_empty() {
                st.call_id = new_call_id();
            }
            if let Some(name) = fc.get("name").and_then(Value::as_str)
                && !name.is_empty()
            {
                st.name = name.to_owned();
            }
            if let Some(args) = fc.get("arguments").and_then(Value::as_str) {
                st.args_buf.push_str(args);
            }
        }

        if let Some(tcs) = delta
            .and_then(|d| d.get("tool_calls"))
            .and_then(Value::as_array)
        {
            for tc in tcs {
                let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let st = self.wrap_items.entry(idx).or_default();
                if let Some(id) = tc.get("id").and_then(Value::as_str)
                    && !id.is_empty()
                {
                    st.call_id = id.to_owned();
                }
                if let Some(name) = tc
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    && !name.is_empty()
                {
                    st.name = name.to_owned();
                }
                if let Some(args) = tc
                    .get("function")
                    .and_then(|f| f.get("arguments"))
                    .and_then(Value::as_str)
                {
                    st.args_buf.push_str(args);
                }
            }
        }

        if let Some(fr) = choice
            .and_then(|c| c.get("finish_reason"))
            .and_then(Value::as_str)
            && !fr.is_empty()
        {
            let mut indices: Vec<usize> = self.wrap_items.keys().copied().collect();
            indices.sort_unstable();
            for idx in indices {
                if let Some(st) = self.wrap_items.remove(&idx)
                    && !st.name.is_empty()
                {
                    let call = fit_tool_call(
                        ParsedToolCall {
                            id: if st.call_id.is_empty() {
                                new_call_id()
                            } else {
                                st.call_id
                            },
                            name: st.name.clone(),
                            kind: if self.prep.custom_tools.contains(&st.name) {
                                "custom".into()
                            } else {
                                "function".into()
                            },
                            namespace: None,
                            arguments: st.args_buf,
                            input: String::new(),
                            orig_name: st.name,
                        },
                        &self.prep.catalog,
                    );
                    self.emit_tool_call(&call, &mut out);
                }
            }
            self.emit_completed(None, &mut out);
        }
        out
    }

    pub fn finish(&mut self) -> String {
        let mut out = String::new();
        if !self.completed_emitted && !self.error_emitted {
            self.emit_completed(None, &mut out);
        }
        out
    }
}

pub fn response_json_to_sse(resp: &Value, model_hint: &str) -> String {
    let mut seq = 0usize;
    let mut fmt = |event_name: &str, mut obj: Map<String, Value>| -> String {
        obj.insert("type".into(), json!(event_name));
        obj.insert("sequence_number".into(), json!(seq));
        seq += 1;
        let payload = serde_json::to_string(&Value::Object(obj)).unwrap_or_else(|_| "{}".into());
        format!("event: {event_name}\ndata: {payload}\n\n")
    };

    let rid = resp
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(new_resp_id);
    let model = resp
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(model_hint);

    let mut out = String::new();
    let created = json!({
        "id": rid,
        "object": "response",
        "status": "in_progress",
        "model": model,
        "output": [],
    });
    let mut m1 = Map::new();
    m1.insert("response".into(), created.clone());
    out.push_str(&fmt("response.created", m1));
    let mut m2 = Map::new();
    m2.insert("response".into(), created);
    out.push_str(&fmt("response.in_progress", m2));

    if let Some(items) = resp.get("output").and_then(Value::as_array) {
        for (idx, item) in items.iter().enumerate() {
            let ty = item.get("type").and_then(Value::as_str).unwrap_or("");
            if ty == "message" {
                let mid = item
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(new_msg_id);
                let mut text = String::new();
                if let Some(parts) = item.get("content").and_then(Value::as_array) {
                    for p in parts {
                        if let Some(t) = p.get("text").and_then(Value::as_str) {
                            text.push_str(t);
                        }
                    }
                }
                let mut added = Map::new();
                added.insert("output_index".into(), json!(idx));
                added.insert(
                    "item".into(),
                    json!({"id": mid, "type": "message", "role": "assistant", "status": "in_progress", "content": []}),
                );
                out.push_str(&fmt("response.output_item.added", added));

                let mut part_added = Map::new();
                part_added.insert("output_index".into(), json!(idx));
                part_added.insert("item_id".into(), json!(mid));
                part_added.insert("content_index".into(), json!(0));
                part_added.insert(
                    "part".into(),
                    json!({"type": "output_text", "text": "", "annotations": []}),
                );
                out.push_str(&fmt("response.content_part.added", part_added));

                if !text.is_empty() {
                    let mut delta = Map::new();
                    delta.insert("output_index".into(), json!(idx));
                    delta.insert("item_id".into(), json!(mid));
                    delta.insert("content_index".into(), json!(0));
                    delta.insert("delta".into(), json!(text));
                    out.push_str(&fmt("response.output_text.delta", delta));
                }

                let mut text_done = Map::new();
                text_done.insert("output_index".into(), json!(idx));
                text_done.insert("item_id".into(), json!(mid));
                text_done.insert("content_index".into(), json!(0));
                text_done.insert("text".into(), json!(text));
                out.push_str(&fmt("response.output_text.done", text_done));

                let part = json!({"type": "output_text", "text": text, "annotations": []});
                let mut part_done = Map::new();
                part_done.insert("output_index".into(), json!(idx));
                part_done.insert("item_id".into(), json!(mid));
                part_done.insert("content_index".into(), json!(0));
                part_done.insert("part".into(), part);
                out.push_str(&fmt("response.content_part.done", part_done));

                let mut item_done = Map::new();
                item_done.insert("output_index".into(), json!(idx));
                item_done.insert("item".into(), item.clone());
                out.push_str(&fmt("response.output_item.done", item_done));
            } else if ty == "function_call" || ty == "custom_tool_call" {
                let cid = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(new_call_id);
                let is_custom = ty == "custom_tool_call";
                let item_id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| {
                        let prefix = if is_custom { "ctc" } else { "fc" };
                        let stem = cid.strip_prefix("call_").unwrap_or(&cid);
                        format!("{prefix}_{stem}")
                    });
                let payload = if is_custom {
                    item.get("input").and_then(Value::as_str).unwrap_or("")
                } else {
                    item.get("arguments")
                        .and_then(Value::as_str)
                        .unwrap_or("{}")
                };
                let prefix = if is_custom {
                    "response.custom_tool_call_input"
                } else {
                    "response.function_call_arguments"
                };
                let mut done_item_val = item.clone();
                if let Some(do_obj) = done_item_val.as_object_mut() {
                    do_obj.insert("id".into(), json!(item_id));
                    do_obj.insert("call_id".into(), json!(cid));
                }
                let mut added_item = done_item_val.clone();
                if let Some(ao) = added_item.as_object_mut() {
                    ao.insert("status".into(), json!("in_progress"));
                    ao.insert(
                        if is_custom { "input" } else { "arguments" }.into(),
                        json!(""),
                    );
                }
                let mut added = Map::new();
                added.insert("output_index".into(), json!(idx));
                added.insert("item".into(), added_item);
                out.push_str(&fmt("response.output_item.added", added));

                let mut delta = Map::new();
                delta.insert("output_index".into(), json!(idx));
                delta.insert("item_id".into(), json!(item_id));
                delta.insert("call_id".into(), json!(cid));
                delta.insert("delta".into(), json!(payload));
                out.push_str(&fmt(&format!("{prefix}.delta"), delta));

                let mut done = Map::new();
                done.insert("output_index".into(), json!(idx));
                done.insert("item_id".into(), json!(item_id));
                done.insert("call_id".into(), json!(cid));
                done.insert(
                    if is_custom { "input" } else { "arguments" }.into(),
                    json!(payload),
                );
                out.push_str(&fmt(&format!("{prefix}.done"), done));

                let mut item_done = Map::new();
                item_done.insert("output_index".into(), json!(idx));
                item_done.insert("item".into(), done_item_val);
                out.push_str(&fmt("response.output_item.done", item_done));
            } else {
                let mut added = Map::new();
                added.insert("output_index".into(), json!(idx));
                added.insert("item".into(), item.clone());
                out.push_str(&fmt("response.output_item.added", added));

                let mut item_done = Map::new();
                item_done.insert("output_index".into(), json!(idx));
                item_done.insert("item".into(), item.clone());
                out.push_str(&fmt("response.output_item.done", item_done));
            }
        }
    }

    let mut comp_resp = resp.as_object().cloned().unwrap_or_default();
    comp_resp.insert("id".into(), json!(rid));
    comp_resp.insert("object".into(), json!("response"));
    comp_resp.insert("status".into(), json!("completed"));
    if !model.is_empty() {
        comp_resp.insert("model".into(), json!(model));
    }
    let mut completed = Map::new();
    completed.insert("response".into(), Value::Object(comp_resp));
    out.push_str(&fmt("response.completed", completed));
    out.push_str("data: [DONE]\n\n");
    out
}

pub fn parse_responses_sse_summary_json(raw_sse: &str, model_hint: &str) -> Value {
    let mut completed: Option<Value> = None;
    let mut items: Vec<Value> = Vec::new();
    let mut text_acc = String::new();
    for line in raw_sse.lines() {
        let Some(d) = line.trim().strip_prefix("data:") else {
            continue;
        };
        let d = d.trim();
        if d == "[DONE]" || d.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(d) else {
            continue;
        };
        let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
        if ty == "response.completed" || ty == "response.done" {
            if let Some(r) = v.get("response") {
                completed = Some(r.clone());
            }
        } else if ty == "response.output_item.done" {
            if let Some(it) = v.get("item") {
                items.push(it.clone());
            }
        } else if ty == "response.output_text.delta"
            && let Some(s) = v.get("delta").and_then(Value::as_str)
        {
            text_acc.push_str(s);
        }
    }
    if let Some(mut c) = completed {
        if c.get("output")
            .and_then(Value::as_array)
            .map(|a| a.is_empty())
            .unwrap_or(true)
            && !items.is_empty()
        {
            c["output"] = json!(items);
        }
        return c;
    }
    if items.is_empty() && !text_acc.is_empty() {
        items.push(json!({
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": text_acc}]
        }));
    }
    json!({
        "object": "response",
        "status": "completed",
        "model": model_hint,
        "output": items
    })
}
