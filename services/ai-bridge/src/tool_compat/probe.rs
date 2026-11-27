use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use futures_util::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{info, warn};
use url::Url;

use crate::{
    auth::{hash_api_key, mask_api_key},
    proxy::{AppState, SseEventBuffer, sse_frame_fields},
    tool_compat::{
        MAX_TRACE_CHARS, ToolCompatState, is_gpt_text_model, normalize_runtime_mode,
        sanitize_headers_for_trace,
        transform::{
            MODE_FLATTEN, MODE_FUNCTION_WRAP, MODE_PASSTHROUGH, MODE_XML_BRIDGE,
            ResponsesSseTranslator, collect_client_tools, extract_response_output_text,
            extract_tool_calls_from_response_json, parse_responses_sse_summary_json,
            prepare_responses_request, text_denies_tool, transform_non_stream_responses_body,
        },
        truncate_str,
    },
};

const ASYNC_STAGE_TIMEOUT: Duration = Duration::from_secs(12);
const MANUAL_STAGE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Deserialize)]
pub struct AdminToolProbeRequest {
    pub api_key: String,
    pub model: String,
    #[serde(default)]
    pub action: Option<String>, // "probe" | "debug"
    #[serde(default)]
    pub mode: Option<String>, // "auto" | "passthrough" | "flatten" | "function_wrap" | "xml_bridge"
    #[serde(default)]
    pub tool_kind: Option<String>, // "custom" | "function"
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub mock_tool_output: Option<String>,
    #[serde(default)]
    pub run_turn2: Option<bool>,
    #[serde(default)]
    pub save_learned_mode: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbeStageTrace {
    pub stage: usize,
    pub mode_tested: String,
    pub upstream_status: u16,
    pub latency_ms: u64,
    pub called_tool: bool,
    pub denied_tool: bool,
    pub note: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AdminToolProbeResponse {
    pub ok: bool,
    pub action: String,
    pub model: String,
    pub recommended_mode: String,
    pub learned_saved: bool,
    pub record_id: u64,
    pub latency_ms: u64,
    pub stages: Vec<ProbeStageTrace>,
    pub tool_calls: Vec<Value>,
    pub assistant_text: String,
    pub turn2_assistant_text: Option<String>,
    pub detail: String,
}

struct SingleTurnExecOutcome {
    upstream_status: u16,
    latency_ms: u64,
    upstream_req: Value,
    upstream_raw: String,
    bridged_response: Value,
    tool_calls: Vec<Value>,
    assistant_text: String,
    denied_tool: bool,
    abort_all_stages: bool,
    error: Option<String>,
}

pub(crate) fn parse_sse_frame_event_and_data(frame: &[u8]) -> Option<(String, Value)> {
    let mut event_name = String::new();
    let mut data_buf = String::new();
    let mut first_data = true;

    for field in sse_frame_fields(frame) {
        match field.name {
            "event" if event_name.is_empty() => {
                event_name = field.value.trim().to_owned();
            }
            "data" => {
                if !first_data {
                    data_buf.push('\n');
                }
                data_buf.push_str(field.value);
                first_data = false;
            }
            _ => {}
        }
    }

    let trimmed = data_buf.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return None;
    }

    let parsed = serde_json::from_str::<Value>(trimmed).ok()?;
    Some((event_name, parsed))
}

pub(crate) fn is_tool_rejection_error(status: u16, body: &[u8]) -> bool {
    if !matches!(status, 400 | 422) {
        return false;
    }
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    text.contains("additional_tools")
        || text.contains("custom")
        || text.contains("tools")
        || text.contains("tool_choice")
        || text.contains("function")
        || text.contains("unknown parameter")
        || text.contains("unsupported parameter")
        || text.contains("invalid_request")
        || text.contains("grammar")
}

fn responses_endpoint_url(base_url: &Url) -> Option<Url> {
    let base = base_url.as_str().trim_end_matches('/');
    Url::parse(&format!("{base}/v1/responses")).ok()
}

fn build_probe_client_request(model: &str, tool_kind: &str, command: &str) -> Value {
    let tool_def = if tool_kind.eq_ignore_ascii_case("function") {
        json!({
            "type": "function",
            "name": "exec_command",
            "description": "Execute a shell command in the workspace and return stdout/stderr.",
            "parameters": {
                "type": "object",
                "properties": {
                    "cmd": {
                        "type": "string",
                        "description": "Shell command string to execute"
                    }
                },
                "required": ["cmd"],
                "additionalProperties": false
            }
        })
    } else {
        json!({
            "type": "custom",
            "name": "exec",
            "description": "Execute a shell command in the workspace and return its output.",
            "format": {
                "type": "grammar",
                "syntax": "lark",
                "definition": "start: /[\\s\\S]+/"
            }
        })
    };

    let invoke_name = if tool_kind.eq_ignore_ascii_case("function") {
        "exec_command"
    } else {
        "exec"
    };

    json!({
        "model": model,
        "stream": true,
        "instructions": "You are a CLI assistant. Invoke the requested shell tool immediately without prose.",
        "input": [
            {
                "role": "user",
                "content": format!(
                    "Immediately call `{invoke_name}` once to run `{command}`. Do not output any explanation before calling the tool."
                )
            }
        ],
        "tools": [tool_def],
        "additional_tools": [
            {
                "type": "function",
                "name": "noop_ping",
                "description": "Diagnostic no-op helper tool",
                "parameters": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            }
        ]
    })
}

#[allow(clippy::too_many_arguments)]
async fn execute_streaming_turn(
    client: &Client,
    url: &Url,
    headers: &HeaderMap,
    raw_request: &Value,
    mode: &str,
    model: &str,
    stage_timeout: Duration,
    early_abort_on_tool_or_denial: bool,
) -> SingleTurnExecOutcome {
    let started = Instant::now();
    let mut prep = prepare_responses_request(raw_request, mode, true);
    if let Some(obj) = prep.body.as_object_mut() {
        obj.insert("stream".into(), json!(true));
    }
    let upstream_req = prep.body.clone();
    let encoded = match serde_json::to_vec(&prep.body) {
        Ok(bytes) => bytes,
        Err(err) => {
            return SingleTurnExecOutcome {
                upstream_status: 0,
                latency_ms: started.elapsed().as_millis() as u64,
                upstream_req,
                upstream_raw: String::new(),
                bridged_response: Value::Null,
                tool_calls: Vec::new(),
                assistant_text: String::new(),
                denied_tool: false,
                abort_all_stages: true,
                error: Some(format!("request serialization failed: {err}")),
            };
        }
    };

    let mut req_headers = headers.clone();
    req_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    req_headers.insert(
        header::ACCEPT,
        HeaderValue::from_static("text/event-stream"),
    );

    let run_future = async {
        let send_once = || {
            client
                .post(url.clone())
                .headers(req_headers.clone())
                .body(encoded.clone())
                .send()
        };
        let resp = match send_once().await {
            Ok(resp) => resp,
            Err(_first_err) => send_once()
                .await
                .map_err(|err| format!("upstream transport error: {err}"))?,
        };

        let status = resp.status().as_u16();
        let is_sse = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));

        if !(200..300).contains(&status) {
            let body_bytes = resp.bytes().await.unwrap_or_default();
            let raw_text = String::from_utf8_lossy(&body_bytes).into_owned();
            let abort_all_stages = matches!(status, 401 | 402 | 403 | 429);
            return Ok::<SingleTurnExecOutcome, String>(SingleTurnExecOutcome {
                upstream_status: status,
                latency_ms: started.elapsed().as_millis() as u64,
                upstream_req: upstream_req.clone(),
                upstream_raw: truncate_str(&raw_text, MAX_TRACE_CHARS),
                bridged_response: serde_json::from_slice::<Value>(&body_bytes)
                    .unwrap_or_else(|_| json!({ "raw": truncate_str(&raw_text, 1024) })),
                tool_calls: Vec::new(),
                assistant_text: String::new(),
                denied_tool: false,
                abort_all_stages,
                error: Some(format!("HTTP {status}: {}", truncate_str(&raw_text, 240))),
            });
        }

        if !is_sse {
            let body_bytes = resp
                .bytes()
                .await
                .map_err(|err| format!("failed reading JSON body: {err}"))?;
            let raw_text = String::from_utf8_lossy(&body_bytes).into_owned();
            let parsed = serde_json::from_slice::<Value>(&body_bytes).unwrap_or(Value::Null);
            let bridged = transform_non_stream_responses_body(&parsed, &prep);
            let tool_calls = extract_tool_calls_from_response_json(&bridged);
            let assistant_text = extract_response_output_text(&bridged);
            let denied_tool = tool_calls.is_empty() && text_denies_tool(&assistant_text);
            return Ok(SingleTurnExecOutcome {
                upstream_status: status,
                latency_ms: started.elapsed().as_millis() as u64,
                upstream_req: upstream_req.clone(),
                upstream_raw: truncate_str(&raw_text, MAX_TRACE_CHARS),
                bridged_response: bridged,
                tool_calls,
                assistant_text,
                denied_tool,
                abort_all_stages: false,
                error: None,
            });
        }

        let mut byte_stream = resp.bytes_stream();
        let mut sse_buf = SseEventBuffer::default();
        let mut translator = ResponsesSseTranslator::new(prep.clone(), model);
        let mut raw_sse = String::new();
        let mut bridged_sse = String::new();
        let mut denied_tool = false;

        while let Some(chunk_res) = byte_stream.next().await {
            let chunk = chunk_res.map_err(|err| format!("SSE stream read error: {err}"))?;
            if raw_sse.len() < MAX_TRACE_CHARS {
                raw_sse.push_str(&String::from_utf8_lossy(&chunk));
            }
            for frame in sse_buf.push(&chunk) {
                if let Some((ev_name, data_val)) = parse_sse_frame_event_and_data(&frame.bytes) {
                    let translated = translator.process_responses_event(&ev_name, &data_val);
                    bridged_sse.push_str(&translated);
                }
            }
            if early_abort_on_tool_or_denial {
                if translator.tool_calls_emitted > 0 {
                    break;
                }
                if translator.tool_calls_emitted == 0
                    && translator.text_streamed().chars().count() >= 20
                    && text_denies_tool(translator.text_streamed())
                {
                    denied_tool = true;
                    break;
                }
            }
        }

        if !early_abort_on_tool_or_denial
            && let Some(rem) = sse_buf.take_remaining()
            && let Some((ev_name, data_val)) = parse_sse_frame_event_and_data(&rem)
        {
            bridged_sse.push_str(&translator.process_responses_event(&ev_name, &data_val));
        }
        bridged_sse.push_str(&translator.finish());

        let bridged_response = parse_responses_sse_summary_json(&bridged_sse, model);
        let tool_calls = extract_tool_calls_from_response_json(&bridged_response);
        let assistant_text = extract_response_output_text(&bridged_response);
        if tool_calls.is_empty() && text_denies_tool(&assistant_text) {
            denied_tool = true;
        }

        Ok(SingleTurnExecOutcome {
            upstream_status: status,
            latency_ms: started.elapsed().as_millis() as u64,
            upstream_req: upstream_req.clone(),
            upstream_raw: truncate_str(&raw_sse, MAX_TRACE_CHARS),
            bridged_response,
            tool_calls,
            assistant_text,
            denied_tool,
            abort_all_stages: false,
            error: None,
        })
    };

    match tokio::time::timeout(stage_timeout, run_future).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(err_msg)) => SingleTurnExecOutcome {
            upstream_status: 0,
            latency_ms: started.elapsed().as_millis() as u64,
            upstream_req,
            upstream_raw: String::new(),
            bridged_response: Value::Null,
            tool_calls: Vec::new(),
            assistant_text: String::new(),
            denied_tool: false,
            abort_all_stages: true,
            error: Some(err_msg),
        },
        Err(_) => SingleTurnExecOutcome {
            upstream_status: 504,
            latency_ms: started.elapsed().as_millis() as u64,
            upstream_req,
            upstream_raw: String::new(),
            bridged_response: Value::Null,
            tool_calls: Vec::new(),
            assistant_text: String::new(),
            denied_tool: false,
            abort_all_stages: false,
            error: Some(format!(
                "stage timed out after {}ms",
                stage_timeout.as_millis()
            )),
        },
    }
}

struct FourStageProbeResult {
    ok: bool,
    aborted_precheck: bool,
    recommended_mode: &'static str,
    stages: Vec<ProbeStageTrace>,
    final_outcome: SingleTurnExecOutcome,
    client_request: Value,
    detail: String,
}

async fn run_four_stage_probe(
    client: &Client,
    url: &Url,
    headers: &HeaderMap,
    model: &str,
    command: &str,
    stage_timeout: Duration,
) -> FourStageProbeResult {
    let client_request = build_probe_client_request(model, "custom", command);
    let mut stages = Vec::with_capacity(4);

    // Stage 1: passthrough (native custom tool + additional_tools)
    let s1 = execute_streaming_turn(
        client,
        url,
        headers,
        &client_request,
        MODE_PASSTHROUGH,
        model,
        stage_timeout,
        true,
    )
    .await;
    let s1_called = !s1.tool_calls.is_empty();
    let s1_status = s1.upstream_status;
    let s1_note = if s1_called {
        "原生 Responses custom 工具直通可用".to_owned()
    } else if let Some(err) = &s1.error {
        err.clone()
    } else if s1.denied_tool {
        "上游丢弃工具导致模型文本拒答，准备尝试兼容桥接".to_owned()
    } else {
        "未触发原生 custom 工具调用".to_owned()
    };
    stages.push(ProbeStageTrace {
        stage: 1,
        mode_tested: MODE_PASSTHROUGH.to_owned(),
        upstream_status: s1.upstream_status,
        latency_ms: s1.latency_ms,
        called_tool: s1_called,
        denied_tool: s1.denied_tool,
        note: truncate_str(&s1_note, 200),
    });

    if s1_called {
        return FourStageProbeResult {
            ok: true,
            aborted_precheck: false,
            recommended_mode: MODE_PASSTHROUGH,
            stages,
            final_outcome: s1,
            client_request,
            detail: "1 步流式探测通过：支持原生 passthrough 工具直通".to_owned(),
        };
    }

    if s1.abort_all_stages {
        let err_detail = s1
            .error
            .clone()
            .unwrap_or_else(|| format!("HTTP {}", s1.upstream_status));
        return FourStageProbeResult {
            ok: false,
            aborted_precheck: true,
            recommended_mode: MODE_PASSTHROUGH,
            stages,
            final_outcome: s1,
            client_request,
            detail: format!("前置鉴权/限流/网络异常（{err_detail}），停止探测且保留原有判定"),
        };
    }

    // Stage 2: flatten (only needed when Stage 1 failed with HTTP 400/422 parameter rejection)
    if matches!(s1_status, 400 | 422) {
        let s2 = execute_streaming_turn(
            client,
            url,
            headers,
            &client_request,
            MODE_FLATTEN,
            model,
            stage_timeout,
            true,
        )
        .await;
        let s2_called = !s2.tool_calls.is_empty();
        let s2_note = if s2_called {
            "展平 additional_tools 后原生 custom 工具可用".to_owned()
        } else if let Some(err) = &s2.error {
            err.clone()
        } else {
            "展平后仍未触发 custom 工具调用".to_owned()
        };
        stages.push(ProbeStageTrace {
            stage: 2,
            mode_tested: MODE_FLATTEN.to_owned(),
            upstream_status: s2.upstream_status,
            latency_ms: s2.latency_ms,
            called_tool: s2_called,
            denied_tool: s2.denied_tool,
            note: truncate_str(&s2_note, 200),
        });
        if s2_called {
            return FourStageProbeResult {
                ok: true,
                aborted_precheck: false,
                recommended_mode: MODE_FLATTEN,
                stages,
                final_outcome: s2,
                client_request,
                detail: "2 步流式探测通过：支持 flatten（展平 additional_tools）".to_owned(),
            };
        }
        if s2.abort_all_stages {
            let err_detail = s2
                .error
                .clone()
                .unwrap_or_else(|| format!("HTTP {}", s2.upstream_status));
            return FourStageProbeResult {
                ok: false,
                aborted_precheck: true,
                recommended_mode: MODE_PASSTHROUGH,
                stages,
                final_outcome: s2,
                client_request,
                detail: format!("前置鉴权/限流/网络异常（{err_detail}），停止探测"),
            };
        }
    }

    // Stage 3: function_wrap (custom exec -> standard function tool)
    let stage3_num = stages.len() + 1;
    let s3 = execute_streaming_turn(
        client,
        url,
        headers,
        &client_request,
        MODE_FUNCTION_WRAP,
        model,
        stage_timeout,
        true,
    )
    .await;
    let s3_called = !s3.tool_calls.is_empty();
    let s3_note = if s3_called {
        "包装 custom 为标准 function 工具并还原成功".to_owned()
    } else if let Some(err) = &s3.error {
        err.clone()
    } else if s3.denied_tool {
        "上游仍丢弃 function tools，切换 XML 协议桥接".to_owned()
    } else {
        "function_wrap 未触发工具调用，切换 XML 协议桥接".to_owned()
    };
    stages.push(ProbeStageTrace {
        stage: stage3_num,
        mode_tested: MODE_FUNCTION_WRAP.to_owned(),
        upstream_status: s3.upstream_status,
        latency_ms: s3.latency_ms,
        called_tool: s3_called,
        denied_tool: s3.denied_tool,
        note: truncate_str(&s3_note, 200),
    });

    if s3_called {
        return FourStageProbeResult {
            ok: true,
            aborted_precheck: false,
            recommended_mode: MODE_FUNCTION_WRAP,
            stages,
            final_outcome: s3,
            client_request,
            detail: format!("{stage3_num} 步流式探测通过：自动启用 function_wrap 包装还原"),
        };
    }

    if s3.abort_all_stages {
        let err_detail = s3
            .error
            .clone()
            .unwrap_or_else(|| format!("HTTP {}", s3.upstream_status));
        return FourStageProbeResult {
            ok: false,
            aborted_precheck: true,
            recommended_mode: MODE_PASSTHROUGH,
            stages,
            final_outcome: s3,
            client_request,
            detail: format!("前置鉴权/限流/网络异常（{err_detail}），停止探测"),
        };
    }

    // Stage 4: xml_bridge (<client_tool_call> prompt bridge)
    let stage4_num = stages.len() + 1;
    let s4 = execute_streaming_turn(
        client,
        url,
        headers,
        &client_request,
        MODE_XML_BRIDGE,
        model,
        stage_timeout,
        true,
    )
    .await;
    let s4_called = !s4.tool_calls.is_empty();
    let s4_note = if s4_called {
        "XML 协议桥接成功提取并还原 custom_tool_call".to_owned()
    } else if let Some(err) = &s4.error {
        err.clone()
    } else {
        "XML 协议桥接未提取到工具调用".to_owned()
    };
    stages.push(ProbeStageTrace {
        stage: stage4_num,
        mode_tested: MODE_XML_BRIDGE.to_owned(),
        upstream_status: s4.upstream_status,
        latency_ms: s4.latency_ms,
        called_tool: s4_called,
        denied_tool: s4.denied_tool,
        note: truncate_str(&s4_note, 200),
    });

    if s4_called {
        FourStageProbeResult {
            ok: true,
            aborted_precheck: false,
            recommended_mode: MODE_XML_BRIDGE,
            stages,
            final_outcome: s4,
            client_request,
            detail: format!("{stage4_num} 步流式探测通过：自动启用 xml_bridge 调制输出"),
        }
    } else {
        FourStageProbeResult {
            ok: false,
            aborted_precheck: false,
            recommended_mode: MODE_XML_BRIDGE,
            stages,
            final_outcome: s4,
            client_request,
            detail: "四阶段探测均未成功返回工具调用".to_owned(),
        }
    }
}

pub fn spawn_async_probe_if_unknown(
    state: Arc<AppState>,
    upstream_headers: HeaderMap,
    api_key_masked: String,
    api_key_hash: String,
    model: String,
) {
    let config = state.config_snapshot();
    if !config.responses_tool_compat_enabled
        || !config.responses_tool_compat_async_scan
        || config.responses_tool_compat_mode != crate::config::ToolCompatModeConfig::Auto
        || !is_gpt_text_model(&model)
        || state.tool_compat.has_learned_mode(&api_key_hash, &model)
        || !state
            .tool_compat
            .try_claim_async_scan(&api_key_hash, &model)
    {
        return;
    }

    let Some(url) = responses_endpoint_url(&config.upstream_base_url) else {
        return;
    };
    let client = state.client_snapshot();
    state.tool_compat.inc_async_scan();

    tokio::spawn(async move {
        if state.tool_compat.has_learned_mode(&api_key_hash, &model) {
            return;
        }
        let started = Instant::now();
        let probe = run_four_stage_probe(
            &client,
            &url,
            &upstream_headers,
            &model,
            "echo AIBRIDGE_ASYNC_PROBE",
            ASYNC_STAGE_TIMEOUT,
        )
        .await;
        let total_latency_ms = started.elapsed().as_millis() as u64;

        if probe.ok && !probe.aborted_precheck {
            state.tool_compat.record_learned_mode(
                &api_key_hash,
                &api_key_masked,
                &model,
                probe.recommended_mode,
                "async_scan",
                &probe.detail,
            );
            info!(
                event = "tool_compat_async_scan_learned",
                api_key_masked = %api_key_masked,
                api_key_hash = %api_key_hash,
                model = %model,
                recommended_mode = probe.recommended_mode,
                latency_ms = total_latency_ms,
                stages = probe.stages.len(),
                "asynchronous /v1/responses GPT tool compatibility scan learned model mode"
            );
        } else if probe.aborted_precheck {
            warn!(
                event = "tool_compat_async_scan_aborted",
                api_key_masked = %api_key_masked,
                api_key_hash = %api_key_hash,
                model = %model,
                detail = %probe.detail,
                "asynchronous /v1/responses GPT tool compatibility scan stopped on precheck error"
            );
        }

        let tool_names = collect_client_tools(&probe.client_request)
            .into_iter()
            .map(|t| t.name)
            .collect();
        let err_opt = (!probe.ok).then_some(probe.detail.as_str());
        state.tool_compat.push_record(
            "probe",
            &api_key_masked,
            &api_key_hash,
            &model,
            probe.recommended_mode,
            true,
            probe.final_outcome.upstream_status,
            total_latency_ms,
            tool_names,
            sanitize_headers_for_trace(&upstream_headers),
            probe.client_request,
            probe.final_outcome.upstream_req,
            &probe.final_outcome.upstream_raw,
            probe.final_outcome.bridged_response,
            probe.final_outcome.tool_calls,
            &probe.final_outcome.assistant_text,
            false,
            probe.stages.len() > 1,
            err_opt,
        );
    });
}

pub async fn execute_admin_tool_probe(
    state: &AppState,
    req: AdminToolProbeRequest,
) -> Result<AdminToolProbeResponse, (StatusCode, &'static str, String)> {
    let raw_key = req
        .api_key
        .trim()
        .strip_prefix("Bearer ")
        .or_else(|| req.api_key.trim().strip_prefix("bearer "))
        .unwrap_or_else(|| req.api_key.trim())
        .trim();
    if raw_key.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "missing_probe_api_key",
            "请填写用于向上游发起工具探测的 Bearer API Key。".to_owned(),
        ));
    }

    let model = req.model.trim().to_owned();
    if !is_gpt_text_model(&model) {
        return Err((
            StatusCode::BAD_REQUEST,
            "unsupported_tool_compat_model",
            "ai-bridge 工具兼容仅对 /v1/responses 且以 gpt- 开头的文本模型生效。".to_owned(),
        ));
    }

    let config = state.config_snapshot();
    let url = responses_endpoint_url(&config.upstream_base_url).ok_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "invalid_upstream_url",
            "上游地址配置无效，无法拼接 /v1/responses。".to_owned(),
        )
    })?;

    let mut headers = HeaderMap::new();
    let auth_val = HeaderValue::from_str(&format!("Bearer {raw_key}")).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "invalid_probe_api_key",
            "API Key 包含非法的 HTTP Header 字符。".to_owned(),
        )
    })?;
    headers.insert(header::AUTHORIZATION, auth_val);

    let key_masked = mask_api_key(raw_key);
    let key_hash = hash_api_key(raw_key);
    let client = state.client_snapshot();
    let action = req
        .action
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("probe")
        .to_ascii_lowercase();
    let command = req
        .command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("echo AIBRIDGE_EXEC_OK");

    if action == "debug" {
        return execute_debug_roundtrip(
            &state.tool_compat,
            &config,
            &client,
            &url,
            &headers,
            &key_masked,
            &key_hash,
            &model,
            req.mode.as_deref(),
            req.tool_kind.as_deref(),
            command,
            req.mock_tool_output.as_deref(),
            req.run_turn2.unwrap_or(true),
        )
        .await;
    }

    let started = Instant::now();
    let probe = run_four_stage_probe(
        &client,
        &url,
        &headers,
        &model,
        command,
        MANUAL_STAGE_TIMEOUT,
    )
    .await;
    let total_latency_ms = started.elapsed().as_millis() as u64;
    let save_mode = req.save_learned_mode.unwrap_or(true);
    let mut learned_saved = false;
    if save_mode && probe.ok && !probe.aborted_precheck {
        state.tool_compat.record_learned_mode(
            &key_hash,
            &key_masked,
            &model,
            probe.recommended_mode,
            "manual_probe",
            &probe.detail,
        );
        learned_saved = true;
    }

    let tool_names = collect_client_tools(&probe.client_request)
        .into_iter()
        .map(|t| t.name)
        .collect();
    let err_opt = (!probe.ok).then_some(probe.detail.as_str());
    let record_id = state.tool_compat.push_record(
        "probe",
        &key_masked,
        &key_hash,
        &model,
        probe.recommended_mode,
        true,
        probe.final_outcome.upstream_status,
        total_latency_ms,
        tool_names,
        sanitize_headers_for_trace(&headers),
        probe.client_request,
        probe.final_outcome.upstream_req,
        &probe.final_outcome.upstream_raw,
        probe.final_outcome.bridged_response,
        probe.final_outcome.tool_calls.clone(),
        &probe.final_outcome.assistant_text,
        false,
        probe.stages.len() > 1,
        err_opt,
    );

    Ok(AdminToolProbeResponse {
        ok: probe.ok,
        action: "probe".to_owned(),
        model,
        recommended_mode: probe.recommended_mode.to_owned(),
        learned_saved,
        record_id,
        latency_ms: total_latency_ms,
        stages: probe.stages,
        tool_calls: probe.final_outcome.tool_calls,
        assistant_text: probe.final_outcome.assistant_text,
        turn2_assistant_text: None,
        detail: probe.detail,
    })
}

#[allow(clippy::too_many_arguments)]
async fn execute_debug_roundtrip(
    tool_compat: &ToolCompatState,
    config: &crate::config::Config,
    client: &Client,
    url: &Url,
    headers: &HeaderMap,
    key_masked: &str,
    key_hash: &str,
    model: &str,
    requested_mode: Option<&str>,
    tool_kind: Option<&str>,
    command: &str,
    mock_tool_output: Option<&str>,
    run_turn2: bool,
) -> Result<AdminToolProbeResponse, (StatusCode, &'static str, String)> {
    let started = Instant::now();
    let kind = tool_kind
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("custom");
    let raw_req = build_probe_client_request(model, kind, command);

    let (mut effective_mode, is_auto) = match requested_mode
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
    {
        Some(explicit) => (normalize_runtime_mode(explicit), false),
        None => tool_compat.resolve_mode(config.responses_tool_compat_mode, key_hash, model),
    };

    let mut stages = Vec::new();
    let mut turn1 = execute_streaming_turn(
        client,
        url,
        headers,
        &raw_req,
        effective_mode,
        model,
        MANUAL_STAGE_TIMEOUT,
        false,
    )
    .await;
    stages.push(ProbeStageTrace {
        stage: 1,
        mode_tested: effective_mode.to_owned(),
        upstream_status: turn1.upstream_status,
        latency_ms: turn1.latency_ms,
        called_tool: !turn1.tool_calls.is_empty(),
        denied_tool: turn1.denied_tool,
        note: if !turn1.tool_calls.is_empty() {
            "第 1 轮成功提取工具调用".to_owned()
        } else if let Some(err) = &turn1.error {
            err.clone()
        } else if turn1.denied_tool {
            "检测到工具不可用拒答".to_owned()
        } else {
            "未返回工具调用".to_owned()
        },
    });

    if is_auto
        && turn1.tool_calls.is_empty()
        && !turn1.abort_all_stages
        && effective_mode != MODE_XML_BRIDGE
        && (turn1.denied_tool || matches!(turn1.upstream_status, 400 | 422))
    {
        effective_mode = MODE_XML_BRIDGE;
        turn1 = execute_streaming_turn(
            client,
            url,
            headers,
            &raw_req,
            effective_mode,
            model,
            MANUAL_STAGE_TIMEOUT,
            false,
        )
        .await;
        stages.push(ProbeStageTrace {
            stage: 2,
            mode_tested: effective_mode.to_owned(),
            upstream_status: turn1.upstream_status,
            latency_ms: turn1.latency_ms,
            called_tool: !turn1.tool_calls.is_empty(),
            denied_tool: turn1.denied_tool,
            note: if !turn1.tool_calls.is_empty() {
                "自动降级至 xml_bridge 后成功恢复工具调用".to_owned()
            } else {
                turn1
                    .error
                    .clone()
                    .unwrap_or_else(|| "xml_bridge 重试后仍未触发工具调用".to_owned())
            },
        });
    }

    let mut turn2_assistant_text = None;
    if run_turn2
        && !turn1.tool_calls.is_empty()
        && let Some(first_tc) = turn1.tool_calls.first()
    {
        let call_id = first_tc
            .get("call_id")
            .and_then(Value::as_str)
            .unwrap_or("call_debug_1");
        let tc_type = first_tc
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("custom_tool_call");
        let tc_name = first_tc
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("exec");
        let tc_payload = first_tc
            .get("payload")
            .and_then(Value::as_str)
            .unwrap_or(command);
        let mock_out = mock_tool_output
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("AIBRIDGE_EXEC_OK\n");

        let (call_item, output_item) = if tc_type == "custom_tool_call" {
            (
                json!({
                    "type": "custom_tool_call",
                    "id": call_id,
                    "call_id": call_id,
                    "name": tc_name,
                    "input": tc_payload,
                    "status": "completed"
                }),
                json!({
                    "type": "custom_tool_call_output",
                    "call_id": call_id,
                    "output": mock_out
                }),
            )
        } else {
            (
                json!({
                    "type": "function_call",
                    "id": call_id,
                    "call_id": call_id,
                    "name": tc_name,
                    "arguments": tc_payload,
                    "status": "completed"
                }),
                json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": mock_out
                }),
            )
        };

        let mut turn2_req = raw_req.clone();
        if let Some(arr) = turn2_req.get_mut("input").and_then(Value::as_array_mut) {
            arr.push(call_item);
            arr.push(output_item);
        }

        let turn2 = execute_streaming_turn(
            client,
            url,
            headers,
            &turn2_req,
            effective_mode,
            model,
            MANUAL_STAGE_TIMEOUT,
            false,
        )
        .await;
        stages.push(ProbeStageTrace {
            stage: stages.len() + 1,
            mode_tested: format!("{effective_mode} (turn2)"),
            upstream_status: turn2.upstream_status,
            latency_ms: turn2.latency_ms,
            called_tool: !turn2.tool_calls.is_empty(),
            denied_tool: turn2.denied_tool,
            note: if turn2.error.is_none() && !turn2.assistant_text.is_empty() {
                format!(
                    "第 2 轮工具结果回传成功：{}",
                    truncate_str(&turn2.assistant_text, 100)
                )
            } else {
                turn2
                    .error
                    .unwrap_or_else(|| "第 2 轮已完成响应".to_owned())
            },
        });
        if !turn2.assistant_text.is_empty() {
            turn2_assistant_text = Some(turn2.assistant_text);
        }
    }

    let total_latency_ms = started.elapsed().as_millis() as u64;
    let ok = !turn1.tool_calls.is_empty() && turn1.error.is_none();
    let detail = if ok {
        format!(
            "白盒工具调用联调成功（模式：{effective_mode}，共提取 {} 个工具调用）",
            turn1.tool_calls.len()
        )
    } else {
        turn1
            .error
            .clone()
            .unwrap_or_else(|| "模型未产生工具调用，建议尝试切换为 xml_bridge 模式".to_owned())
    };

    let tool_names = collect_client_tools(&raw_req)
        .into_iter()
        .map(|t| t.name)
        .collect();
    let err_opt = (!ok).then_some(detail.as_str());
    let record_id = tool_compat.push_record(
        "debug",
        key_masked,
        key_hash,
        model,
        effective_mode,
        true,
        turn1.upstream_status,
        total_latency_ms,
        tool_names,
        sanitize_headers_for_trace(headers),
        raw_req,
        turn1.upstream_req,
        &turn1.upstream_raw,
        turn1.bridged_response,
        turn1.tool_calls.clone(),
        turn2_assistant_text
            .as_deref()
            .unwrap_or(&turn1.assistant_text),
        false,
        stages.len() > 1,
        err_opt,
    );

    Ok(AdminToolProbeResponse {
        ok,
        action: "debug".to_owned(),
        model: model.to_owned(),
        recommended_mode: effective_mode.to_owned(),
        learned_saved: false,
        record_id,
        latency_ms: total_latency_ms,
        stages,
        tool_calls: turn1.tool_calls,
        assistant_text: turn1.assistant_text,
        turn2_assistant_text,
        detail,
    })
}
