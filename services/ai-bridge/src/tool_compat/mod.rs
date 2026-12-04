pub mod probe;
pub mod runtime;
pub mod transform;

use std::{
    borrow::Cow,
    collections::VecDeque,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use aho_corasick::AhoCorasick;
use axum::http::{HeaderMap, Method};
use bytes::Bytes;
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::ToolCompatModeConfig;

pub const MAX_LEARNED_MODES: usize = 2_048;
pub const MAX_RECENT_RECORDS: usize = 60;
pub const MAX_TRACE_CHARS: usize = 24_576;
pub const WILDCARD_KEY_SCOPE: &str = "*";
/// Auto-downgraded `xml_bridge` entries expire after 30 minutes so transient upstream
/// errors or prose false-positives cannot permanently lock a `(key, model)` pair.
pub const AUTO_XML_BRIDGE_TTL_MS: u64 = 30 * 60 * 1_000;

const MODEL_MARKER_COUNT: usize = 4;
static BODY_GATE_MATCHER: OnceLock<AhoCorasick> = OnceLock::new();

fn body_gate_matcher() -> &'static AhoCorasick {
    BODY_GATE_MATCHER.get_or_init(|| {
        AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .build([
                // 0..MODEL_MARKER_COUNT: OpenAI / Codex Responses model family markers
                "gpt-",
                "codex-",
                "\"o3",
                "\"o4",
                // MODEL_MARKER_COUNT..: tool declaration & tool history markers
                "\"tools\"",
                "\"additional_tools\"",
                "\"functions\"",
                "\"function_call\"",
                "\"custom_tool_call\"",
                "\"local_shell_call\"",
                "\"shell_call\"",
                "\"apply_patch_call\"",
                "\"tool_search_call\"",
            ])
            .expect("static tool_compat body gate patterns must compile")
    })
}

/// Returns true for OpenAI / Codex text & reasoning models on `/v1/responses`
/// (`gpt-*`, `codex-*`, `o3*`, `o4*`), excluding image, audio, realtime, tts,
/// transcription, embedding, moderation, search-preview, and legacy instruct models.
pub fn is_gpt_text_model(model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    let is_supported_family = (m.starts_with("gpt-") && m.len() > 4)
        || (m.starts_with("codex-") && m.len() > 6)
        || m == "o3"
        || m.starts_with("o3-")
        || m == "o4"
        || m.starts_with("o4-");
    if !is_supported_family {
        return false;
    }
    const NON_TEXT_TOKENS: &[&str] = &[
        "image",
        "dall-e",
        "audio",
        "realtime",
        "transcribe",
        "whisper",
        "tts",
        "embedding",
        "moderation",
        "-search",
        "search-preview",
        "instruct",
    ];
    !NON_TEXT_TOKENS.iter().any(|bad| m.contains(bad))
}

pub fn is_responses_endpoint(method: &Method, path: &str) -> bool {
    method == Method::POST && path.trim_end_matches('/') == "/v1/responses"
}

#[derive(Deserialize)]
struct MinimalResponsesModel<'a> {
    #[serde(borrow, default)]
    model: Option<Cow<'a, str>>,
}

/// Fast zero-allocation pre-gate + lightweight `model` check for `/v1/responses`.
/// Returns `Some(model)` only when:
/// 1) `method == POST && path == "/v1/responses"`,
/// 2) body contains a supported model family marker AND at least one tool/history marker,
/// 3) `model` passes `is_gpt_text_model`.
pub fn match_eligible_gpt_responses_model(
    method: &Method,
    path: &str,
    body: &Bytes,
    is_image_generation: bool,
) -> Option<String> {
    if is_image_generation || body.is_empty() || !is_responses_endpoint(method, path) {
        return None;
    }

    let mut has_model_marker = false;
    let mut has_tool_marker = false;
    for mat in body_gate_matcher().find_iter(body) {
        if mat.pattern().as_usize() < MODEL_MARKER_COUNT {
            has_model_marker = true;
        } else {
            has_tool_marker = true;
        }
        if has_model_marker && has_tool_marker {
            break;
        }
    }
    if !has_model_marker || !has_tool_marker {
        return None;
    }

    let parsed = serde_json::from_slice::<MinimalResponsesModel<'_>>(body).ok()?;
    let model = parsed.model?.trim().to_owned();
    is_gpt_text_model(&model).then_some(model)
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LearnedToolModeEntry {
    pub id: String,
    pub key_scope: String,
    pub key_masked: String,
    pub model: String,
    pub mode: String,
    pub source: String,
    pub detail: String,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolCallPreview {
    #[serde(rename = "type")]
    pub call_type: String,
    pub name: String,
    pub call_id: String,
    pub payload_preview: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolCompatRecordSummary {
    pub id: u64,
    pub kind: String, // "proxy" | "probe" | "debug"
    pub timestamp_ms: u64,
    pub key_masked: String,
    pub key_fingerprint: String,
    pub model: String,
    pub mode_used: String,
    pub stream: bool,
    pub upstream_status: u16,
    pub latency_ms: u64,
    pub tool_names: Vec<String>,
    pub tool_calls_count: usize,
    pub tool_calls_preview: Vec<ToolCallPreview>,
    pub assistant_preview: String,
    pub session_wakeup: bool,
    pub stream_retry: bool,
    pub ok: bool,
    pub error: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolCompatRecordDetail {
    pub summary: ToolCompatRecordSummary,
    pub request_headers: Value,
    pub client_request: Value,
    pub upstream_request: Value,
    pub upstream_raw: String,
    pub bridged_response: Value,
    pub tool_calls: Vec<Value>,
    pub assistant_text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdminToolCompatSnapshot {
    pub enabled: bool,
    pub configured_mode: &'static str,
    pub session_wakeup_enabled: bool,
    pub stream_sniff_ms: u64,
    pub eligible_requests: u64,
    pub bridged_requests: u64,
    pub restored_tool_calls: u64,
    pub stream_retries: u64,
    pub nonstream_retries: u64,
    pub session_wakeups: u64,
    pub learned_modes_total: usize,
    pub learned_modes: Vec<LearnedToolModeEntry>,
    pub recent_records: Vec<ToolCompatRecordSummary>,
}

#[derive(Debug)]
pub struct ToolCompatState {
    next_record_id: AtomicU64,
    eligible_requests: AtomicU64,
    bridged_requests: AtomicU64,
    restored_tool_calls: AtomicU64,
    stream_retries: AtomicU64,
    nonstream_retries: AtomicU64,
    session_wakeups: AtomicU64,
    learned_modes: DashMap<String, LearnedToolModeEntry>,
    records: Mutex<VecDeque<ToolCompatRecordDetail>>,
}

impl Default for ToolCompatState {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolCompatState {
    pub fn new() -> Self {
        Self {
            next_record_id: AtomicU64::new(1),
            eligible_requests: AtomicU64::new(0),
            bridged_requests: AtomicU64::new(0),
            restored_tool_calls: AtomicU64::new(0),
            stream_retries: AtomicU64::new(0),
            nonstream_retries: AtomicU64::new(0),
            session_wakeups: AtomicU64::new(0),
            learned_modes: DashMap::new(),
            records: Mutex::new(VecDeque::with_capacity(MAX_RECENT_RECORDS)),
        }
    }

    pub fn entry_key(key_scope: &str, model: &str) -> String {
        format!(
            "{}::{}",
            key_scope.trim().to_ascii_lowercase(),
            model.trim().to_ascii_lowercase()
        )
    }

    fn lookup_valid_entry(&self, id: &str, now_ms: u64) -> Option<LearnedToolModeEntry> {
        let entry = self.learned_modes.get(id)?.clone();
        if entry.source != "manual"
            && entry.mode == transform::MODE_XML_BRIDGE
            && now_ms.saturating_sub(entry.updated_at_ms) > AUTO_XML_BRIDGE_TTL_MS
        {
            drop(self.learned_modes.remove(id));
            return None;
        }
        Some(entry)
    }

    /// Resolves `(effective_mode, is_auto_mode)` for a `(key_fingerprint, model)` request.
    pub fn resolve_mode(
        &self,
        configured: ToolCompatModeConfig,
        key_fingerprint: &str,
        model: &str,
    ) -> (&'static str, bool) {
        self.resolve_mode_for_request(configured, key_fingerprint, model, false)
    }

    /// Resolves `(effective_mode, is_auto_mode)` while promoting Codex 0.174+ Responses-Lite
    /// payloads (`input[].type == "additional_tools"` without top-level `tools`) directly to
    /// `function_wrap` in `auto` mode unless an administrator explicitly pinned a mode.
    pub fn resolve_mode_for_request(
        &self,
        configured: ToolCompatModeConfig,
        key_fingerprint: &str,
        model: &str,
        prefer_function_wrap: bool,
    ) -> (&'static str, bool) {
        if configured != ToolCompatModeConfig::Auto {
            return (configured.to_runtime_mode(), false);
        }

        let now_ms = unix_time_millis();
        let specific_id = Self::entry_key(key_fingerprint, model);
        if let Some(entry) = self.lookup_valid_entry(&specific_id, now_ms) {
            let is_manual = entry.source == "manual";
            let resolved = normalize_runtime_mode(&entry.mode);
            if !is_manual && prefer_function_wrap && resolved == transform::MODE_PASSTHROUGH {
                return (transform::MODE_FUNCTION_WRAP, true);
            }
            return (resolved, !is_manual);
        }

        let wildcard_id = Self::entry_key(WILDCARD_KEY_SCOPE, model);
        if let Some(entry) = self.lookup_valid_entry(&wildcard_id, now_ms) {
            let is_manual = entry.source == "manual";
            let resolved = normalize_runtime_mode(&entry.mode);
            if !is_manual && prefer_function_wrap && resolved == transform::MODE_PASSTHROUGH {
                return (transform::MODE_FUNCTION_WRAP, true);
            }
            return (resolved, !is_manual);
        }

        if prefer_function_wrap {
            (transform::MODE_FUNCTION_WRAP, true)
        } else {
            (transform::MODE_PASSTHROUGH, true)
        }
    }

    pub fn record_learned_mode(
        &self,
        key_scope: &str,
        key_masked: &str,
        model: &str,
        mode: &str,
        source: &str,
        detail: &str,
    ) {
        let id = Self::entry_key(key_scope, model);
        if source != "manual"
            && let Some(existing) = self.learned_modes.get(&id)
            && existing.source == "manual"
        {
            // Never overwrite an explicit administrator override with runtime auto-learning.
            return;
        }
        if self.learned_modes.len() >= MAX_LEARNED_MODES && !self.learned_modes.contains_key(&id) {
            // Evict oldest non-manual entry when full.
            if let Some(oldest_key) = self
                .learned_modes
                .iter()
                .filter(|item| item.value().source != "manual")
                .min_by_key(|item| item.value().updated_at_ms)
                .map(|item| item.key().clone())
            {
                self.learned_modes.remove(&oldest_key);
            } else {
                return;
            }
        }
        let now = unix_time_millis();
        let entry = LearnedToolModeEntry {
            id: id.clone(),
            key_scope: key_scope.trim().to_ascii_lowercase(),
            key_masked: key_masked.to_owned(),
            model: model.trim().to_owned(),
            mode: normalize_runtime_mode(mode).to_owned(),
            source: source.to_owned(),
            detail: truncate_str(detail, 240),
            updated_at_ms: now,
        };
        self.learned_modes.insert(id, entry);
    }

    pub fn clear_mode(&self, id: Option<&str>) -> usize {
        if let Some(target_id) = id.map(str::trim).filter(|s| !s.is_empty()) {
            usize::from(self.learned_modes.remove(target_id).is_some())
        } else {
            let n = self.learned_modes.len();
            self.learned_modes.clear();
            n
        }
    }

    pub fn inc_eligible(&self) {
        self.eligible_requests.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_bridged(&self) {
        self.bridged_requests.fetch_add(1, Ordering::Relaxed);
    }

    pub fn add_restored_tool_calls(&self, count: usize) {
        if count > 0 {
            self.restored_tool_calls
                .fetch_add(count as u64, Ordering::Relaxed);
        }
    }

    pub fn inc_stream_retry(&self) {
        self.stream_retries.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_nonstream_retry(&self) {
        self.nonstream_retries.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_session_wakeup(&self) {
        self.session_wakeups.fetch_add(1, Ordering::Relaxed);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_record(
        &self,
        kind: &str,
        key_masked: &str,
        key_fingerprint: &str,
        model: &str,
        mode_used: &str,
        stream: bool,
        upstream_status: u16,
        latency_ms: u64,
        tool_names: Vec<String>,
        request_headers: Value,
        client_request: Value,
        upstream_request: Value,
        upstream_raw: &str,
        bridged_response: Value,
        tool_calls: Vec<Value>,
        assistant_text: &str,
        session_wakeup: bool,
        stream_retry: bool,
        error: Option<&str>,
    ) -> u64 {
        let id = self.next_record_id.fetch_add(1, Ordering::Relaxed);
        let timestamp_ms = unix_time_millis();
        let err_str = error.unwrap_or("").trim();
        let ok = (200..=299).contains(&upstream_status) && err_str.is_empty();
        let tool_calls_preview = tool_calls
            .iter()
            .take(5)
            .map(|tc| ToolCallPreview {
                call_type: tc
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                name: tc
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                call_id: tc
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                payload_preview: truncate_str(
                    tc.get("payload").and_then(Value::as_str).unwrap_or(""),
                    120,
                ),
            })
            .collect();

        let summary = ToolCompatRecordSummary {
            id,
            kind: kind.to_owned(),
            timestamp_ms,
            key_masked: key_masked.to_owned(),
            key_fingerprint: key_fingerprint.to_owned(),
            model: model.to_owned(),
            mode_used: mode_used.to_owned(),
            stream,
            upstream_status,
            latency_ms,
            tool_names,
            tool_calls_count: tool_calls.len(),
            tool_calls_preview,
            assistant_preview: truncate_str(assistant_text, 160),
            session_wakeup,
            stream_retry,
            ok,
            error: truncate_str(err_str, 240),
        };
        let detail = ToolCompatRecordDetail {
            summary,
            request_headers,
            client_request: bound_json_value(client_request),
            upstream_request: bound_json_value(upstream_request),
            upstream_raw: truncate_str(upstream_raw, MAX_TRACE_CHARS),
            bridged_response: bound_json_value(bridged_response),
            tool_calls,
            assistant_text: truncate_str(assistant_text, MAX_TRACE_CHARS),
        };

        let mut guard = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.len() >= MAX_RECENT_RECORDS {
            guard.pop_front();
        }
        guard.push_back(detail);
        id
    }

    pub fn get_record_detail(&self, id: u64) -> Option<ToolCompatRecordDetail> {
        let guard = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.iter().find(|r| r.summary.id == id).cloned()
    }

    pub fn admin_snapshot(
        &self,
        config: &crate::config::Config,
        entry_limit: usize,
    ) -> AdminToolCompatSnapshot {
        let mut learned: Vec<LearnedToolModeEntry> = self
            .learned_modes
            .iter()
            .map(|item| item.value().clone())
            .collect();
        learned.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms));
        let learned_modes_total = learned.len();
        learned.truncate(entry_limit.min(200));

        let recent_records: Vec<ToolCompatRecordSummary> = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .rev()
            .take(30)
            .map(|r| r.summary.clone())
            .collect();

        AdminToolCompatSnapshot {
            enabled: config.responses_tool_compat_enabled,
            configured_mode: config.responses_tool_compat_mode.as_str(),
            session_wakeup_enabled: config.responses_tool_compat_session_wakeup,
            stream_sniff_ms: config.responses_tool_compat_stream_sniff_ms,
            eligible_requests: self.eligible_requests.load(Ordering::Relaxed),
            bridged_requests: self.bridged_requests.load(Ordering::Relaxed),
            restored_tool_calls: self.restored_tool_calls.load(Ordering::Relaxed),
            stream_retries: self.stream_retries.load(Ordering::Relaxed),
            nonstream_retries: self.nonstream_retries.load(Ordering::Relaxed),
            session_wakeups: self.session_wakeups.load(Ordering::Relaxed),
            learned_modes_total,
            learned_modes: learned,
            recent_records,
        }
    }
}

pub fn normalize_runtime_mode(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "passthrough" | "native" => transform::MODE_PASSTHROUGH,
        "flatten" => transform::MODE_FLATTEN,
        "function_wrap" => transform::MODE_FUNCTION_WRAP,
        "xml_bridge" => transform::MODE_XML_BRIDGE,
        _ => transform::MODE_PASSTHROUGH,
    }
}

pub fn sanitize_headers_for_trace(headers: &HeaderMap) -> Value {
    let mut out = serde_json::Map::new();
    for (k, v) in headers.iter() {
        let name = k.as_str().to_ascii_lowercase();
        if matches!(
            name.as_str(),
            "host" | "content-length" | "connection" | "cookie"
        ) {
            continue;
        }
        let val_str = v.to_str().unwrap_or("");
        if matches!(
            name.as_str(),
            "authorization" | "x-api-key" | "api-key" | "proxy-authorization"
        ) {
            out.insert(k.as_str().to_owned(), json!("[REDACTED]"));
        } else {
            out.insert(k.as_str().to_owned(), json!(truncate_str(val_str, 256)));
        }
    }
    Value::Object(out)
}

pub fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…[truncated]")
    } else {
        head
    }
}

fn bound_json_value(v: Value) -> Value {
    let Ok(serialized) = serde_json::to_string(&v) else {
        return Value::Null;
    };
    if serialized.len() <= MAX_TRACE_CHARS * 2 {
        v
    } else {
        json!({
            "_truncated": true,
            "preview": truncate_str(&serialized, MAX_TRACE_CHARS),
        })
    }
}

pub fn unix_time_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}
