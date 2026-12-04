use std::{sync::Arc, time::Duration};

use async_stream::try_stream;
use axum::{
    body::Body,
    http::{HeaderValue, Response, StatusCode, header},
};
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::time::MissedTickBehavior;
use tracing::{error, info};

use crate::{
    logger,
    proxy::{
        AppState, BadGatewayRetryLog, BufferedUpstreamResponse, CyberPolicyAction,
        CyberPolicyJsonInspector, ProxyRequest, SseEventBuffer, StreamUpstreamResponse,
        UpstreamRetryDecision, block_cyber_policy_key, body_chunks_to_bytes,
        body_has_cyber_policy_error, buffered_upstream_response_has_cyber_policy_error,
        classify_upstream_response_for_retry, cyber_policy_sse_error_event, done_bytes,
        execute_upstream, execute_upstream_retrying_with_permit, filtered_response_headers,
        final_upstream_error_should_passthrough, forward_stream_with_permit_or_retry_sse,
        forward_with_permit, heartbeat_bytes, io_error, is_event_stream_headers,
        json_error_response, log_bad_gateway_final_request, log_bad_gateway_retry_request,
        log_proxy_request, record_retry_cooldown, record_upstream_auth_failure,
        response_from_upstream, retry_plan_for_upstream_request_error,
        spawn_cyber_policy_background_check, sse_event_bytes, sse_frame_has_cyber_policy_error,
        sse_response, status_from_u16, stream_response_with_optional_permit, upstream_error_event,
        upstream_response_error_event,
    },
    rate_limit::RateLimitPermit,
    tool_compat::{
        MAX_TRACE_CHARS,
        probe::{is_tool_rejection_error, parse_sse_frame_event_and_data},
        sanitize_headers_for_trace,
        transform::{
            MODE_FLATTEN, MODE_FUNCTION_WRAP, MODE_PASSTHROUGH, MODE_XML_BRIDGE, PreparedRequest,
            ResponsesSseTranslator, ToolCatalogEntry, collect_client_tools,
            extract_response_output_text, extract_tool_calls_from_response_json, has_tool_history,
            is_orphan_code_mode_wait_only, parse_responses_sse_summary_json,
            prepare_responses_request_with_catalog, response_json_to_sse,
            should_prefer_function_wrap_in_auto, text_denies_tool,
            transform_non_stream_responses_body,
        },
        truncate_str,
    },
};

const STREAM_PREFLIGHT_SAFE_TEXT_CHARS: usize = 160;

fn next_downgrade_mode(current: &str) -> Option<&'static str> {
    match current {
        MODE_PASSTHROUGH | MODE_FLATTEN => Some(MODE_FUNCTION_WRAP),
        MODE_FUNCTION_WRAP => Some(MODE_XML_BRIDGE),
        _ => None,
    }
}

fn prepare_mode_request(
    raw_bytes: Option<&Bytes>,
    raw_json: &Value,
    catalog: Vec<ToolCatalogEntry>,
    mode: &str,
    session_wakeup_enabled: bool,
    force_stream: Option<bool>,
) -> Option<(PreparedRequest, Bytes)> {
    let mut prep =
        prepare_responses_request_with_catalog(raw_json, catalog, mode, session_wakeup_enabled);
    let stream_already_matches = match force_stream {
        None => true,
        Some(expected) => raw_json.get("stream").and_then(Value::as_bool) == Some(expected),
    };
    if mode == MODE_PASSTHROUGH
        && !prep.session_wakeup
        && stream_already_matches
        && let Some(bytes) = raw_bytes
    {
        return Some((prep, bytes.clone()));
    }
    if let Some(stream_val) = force_stream
        && let Some(obj) = prep.body.as_object_mut()
    {
        obj.insert("stream".into(), json!(stream_val));
    }
    let encoded = serde_json::to_vec(&prep.body).ok()?;
    Some((prep, Bytes::from(encoded)))
}

fn frame_contains_early_tool_item(data: &Value) -> bool {
    data.get("item")
        .and_then(|it| it.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|ty| {
            matches!(
                ty,
                "function_call" | "custom_tool_call" | "local_shell_call" | "shell_call"
            )
        })
}

fn frame_is_wait_function_call(data: &Value) -> bool {
    data.get("item").is_some_and(|it| {
        it.get("type").and_then(Value::as_str) == Some("function_call")
            && it.get("name").and_then(Value::as_str) == Some("wait")
    })
}

fn can_trigger_orphan_wait_trap(raw_req: &Value, catalog: &[ToolCatalogEntry]) -> bool {
    let has_code_mode_exec = catalog
        .iter()
        .any(|e| e.kind == "custom" && e.name == "exec");
    let has_wait = catalog.iter().any(|e| e.name == "wait");
    if !has_code_mode_exec || !has_wait {
        return false;
    }
    !raw_req
        .get("input")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|it| it.get("type").and_then(Value::as_str) == Some("custom_tool_call"))
        })
}

pub async fn forward_gpt_responses_nonstream(
    state: Arc<AppState>,
    ctx: ProxyRequest,
    permit: RateLimitPermit,
    queued: bool,
    model: String,
) -> Response<Body> {
    let ctx = state.bind_runtime_snapshot(ctx);
    let Ok(raw_json) = serde_json::from_slice::<Value>(&ctx.body) else {
        return forward_with_permit(state, ctx, permit, queued).await;
    };

    let client_tools = collect_client_tools(&raw_json);
    if client_tools.is_empty() && !has_tool_history(&raw_json) {
        return forward_with_permit(state, ctx, permit, queued).await;
    }

    state.tool_compat.inc_eligible();
    let tool_names: Vec<String> = client_tools.iter().map(|t| t.name.clone()).collect();
    let prefer_wrap = should_prefer_function_wrap_in_auto(&raw_json, &ctx.headers);
    let (mut current_mode, is_auto) = state.tool_compat.resolve_mode_for_request(
        ctx.config.responses_tool_compat_mode,
        ctx.api_key.hash(),
        &model,
        prefer_wrap,
    );

    let Some((mut prep, initial_body)) = prepare_mode_request(
        Some(&ctx.body),
        &raw_json,
        client_tools,
        current_mode,
        ctx.config.responses_tool_compat_session_wakeup,
        None,
    ) else {
        return forward_with_permit(state, ctx, permit, queued).await;
    };
    if prep.session_wakeup {
        state.tool_compat.inc_session_wakeup();
    }

    let mut attempt_ctx = ctx.clone();
    attempt_ctx.body = initial_body;
    let mut retried = false;

    let (mut upstream, mut permit) =
        match execute_upstream_retrying_with_permit(&state, &attempt_ctx, permit).await {
            Ok(pair) => pair,
            Err(error) => {
                error!(error = %error, path = %attempt_ctx.path, "upstream request failed");
                log_bad_gateway_final_request(
                    &attempt_ctx.config,
                    &attempt_ctx,
                    "upstream_request_error_final",
                    Some(StatusCode::BAD_GATEWAY.as_u16()),
                    None,
                    None,
                    Some(&logger::error_chain(&error)),
                );
                log_proxy_request(&attempt_ctx, StatusCode::BAD_GATEWAY.as_u16(), queued, None);
                return json_error_response(
                    StatusCode::BAD_GATEWAY,
                    "upstream request failed",
                    "bad_gateway",
                );
            }
        };

    // Auto-downgrade on HTTP 400/422 tool schema rejection
    while is_auto && is_tool_rejection_error(upstream.upstream_status, &upstream.body) {
        let Some(next_mode) = next_downgrade_mode(current_mode) else {
            break;
        };
        let Some((next_prep, next_body)) = prepare_mode_request(
            None,
            &raw_json,
            prep.catalog.clone(),
            next_mode,
            ctx.config.responses_tool_compat_session_wakeup,
            None,
        ) else {
            break;
        };
        state.tool_compat.inc_nonstream_retry();
        retried = true;
        current_mode = next_mode;
        prep = next_prep;
        attempt_ctx.body = next_body;

        match execute_upstream_retrying_with_permit(&state, &attempt_ctx, permit).await {
            Ok(pair) => {
                upstream = pair.0;
                permit = pair.1;
            }
            Err(error) => {
                error!(error = %error, path = %attempt_ctx.path, "upstream tool-downgrade retry failed");
                log_bad_gateway_final_request(
                    &attempt_ctx.config,
                    &attempt_ctx,
                    "upstream_request_error_final",
                    Some(StatusCode::BAD_GATEWAY.as_u16()),
                    None,
                    None,
                    Some(&logger::error_chain(&error)),
                );
                log_proxy_request(&attempt_ctx, StatusCode::BAD_GATEWAY.as_u16(), queued, None);
                return json_error_response(
                    StatusCode::BAD_GATEWAY,
                    "upstream request failed",
                    "bad_gateway",
                );
            }
        }
    }

    if !(200..300).contains(&upstream.upstream_status)
        || buffered_upstream_response_has_cyber_policy_error(&upstream)
    {
        let raw_preview = String::from_utf8_lossy(&upstream.body);
        let err_msg = format!(
            "HTTP {}: {}",
            upstream.upstream_status,
            truncate_str(&raw_preview, 180)
        );
        state.tool_compat.push_record(
            "proxy",
            ctx.api_key.masked(),
            ctx.api_key.hash(),
            &model,
            current_mode,
            false,
            upstream.upstream_status,
            ctx.started_at.elapsed().as_millis() as u64,
            tool_names,
            sanitize_headers_for_trace(&ctx.headers),
            raw_json,
            prep.body,
            &raw_preview,
            Value::Null,
            Vec::new(),
            "",
            prep.session_wakeup,
            retried,
            Some(&err_msg),
        );
        let config = attempt_ctx.config.clone();
        return response_from_upstream(&state, &config, attempt_ctx, upstream, permit, queued)
            .await;
    }

    let mut raw_upstream_text = String::from_utf8_lossy(&upstream.body).into_owned();
    let parsed_upstream = if is_event_stream_headers(&upstream.headers) {
        parse_responses_sse_summary_json(&raw_upstream_text, &model)
    } else {
        let Ok(val) = serde_json::from_slice::<Value>(&upstream.body) else {
            let config = attempt_ctx.config.clone();
            return response_from_upstream(&state, &config, attempt_ctx, upstream, permit, queued)
                .await;
        };
        val
    };

    let mut bridged = transform_non_stream_responses_body(&parsed_upstream, &prep);
    let mut tool_calls = extract_tool_calls_from_response_json(&bridged);
    let mut assistant_text = extract_response_output_text(&bridged);

    // Auto-retry with `function_wrap` if `passthrough` hit the Codex `code_mode_only` orphan-`wait`
    // trap (upstream silently stripped `type: "custom"` `exec` while keeping `function` `wait`).
    if is_auto
        && current_mode == MODE_PASSTHROUGH
        && is_orphan_code_mode_wait_only(&raw_json, &prep.catalog, &tool_calls)
        && let Some((wrap_prep, wrap_body)) = prepare_mode_request(
            None,
            &raw_json,
            prep.catalog.clone(),
            MODE_FUNCTION_WRAP,
            ctx.config.responses_tool_compat_session_wakeup,
            None,
        )
    {
        state.tool_compat.inc_nonstream_retry();
        retried = true;
        attempt_ctx.body = wrap_body;
        if let Ok((retry_up, retry_permit)) =
            execute_upstream_retrying_with_permit(&state, &attempt_ctx, permit).await
        {
            permit = retry_permit;
            if (200..300).contains(&retry_up.upstream_status)
                && !buffered_upstream_response_has_cyber_policy_error(&retry_up)
            {
                let next_raw = String::from_utf8_lossy(&retry_up.body).into_owned();
                let retry_parsed = if is_event_stream_headers(&retry_up.headers) {
                    parse_responses_sse_summary_json(&next_raw, &model)
                } else {
                    serde_json::from_slice::<Value>(&retry_up.body).unwrap_or(Value::Null)
                };
                if !retry_parsed.is_null() {
                    current_mode = MODE_FUNCTION_WRAP;
                    raw_upstream_text = next_raw;
                    prep = wrap_prep;
                    upstream = retry_up;
                    bridged = transform_non_stream_responses_body(&retry_parsed, &prep);
                    tool_calls = extract_tool_calls_from_response_json(&bridged);
                    assistant_text = extract_response_output_text(&bridged);
                }
            } else {
                let config = attempt_ctx.config.clone();
                return response_from_upstream(
                    &state,
                    &config,
                    attempt_ctx,
                    retry_up,
                    permit,
                    queued,
                )
                .await;
            }
        } else {
            log_proxy_request(&attempt_ctx, StatusCode::BAD_GATEWAY.as_u16(), queued, None);
            return json_error_response(
                StatusCode::BAD_GATEWAY,
                "upstream request failed",
                "bad_gateway",
            );
        }
    }

    // Auto-retry with xml_bridge if 2xx response explicitly denied tool availability
    if is_auto
        && !prep.catalog.is_empty()
        && current_mode != MODE_XML_BRIDGE
        && tool_calls.is_empty()
        && text_denies_tool(&assistant_text)
        && let Some((xml_prep, xml_body)) = prepare_mode_request(
            None,
            &raw_json,
            prep.catalog.clone(),
            MODE_XML_BRIDGE,
            ctx.config.responses_tool_compat_session_wakeup,
            None,
        )
    {
        state.tool_compat.inc_nonstream_retry();
        retried = true;
        attempt_ctx.body = xml_body;
        if let Ok((retry_up, retry_permit)) =
            execute_upstream_retrying_with_permit(&state, &attempt_ctx, permit).await
        {
            permit = retry_permit;
            if (200..300).contains(&retry_up.upstream_status)
                && !buffered_upstream_response_has_cyber_policy_error(&retry_up)
            {
                raw_upstream_text = String::from_utf8_lossy(&retry_up.body).into_owned();
                let retry_parsed = if is_event_stream_headers(&retry_up.headers) {
                    parse_responses_sse_summary_json(&raw_upstream_text, &model)
                } else {
                    serde_json::from_slice::<Value>(&retry_up.body).unwrap_or(Value::Null)
                };
                if !retry_parsed.is_null() {
                    current_mode = MODE_XML_BRIDGE;
                    state.tool_compat.record_learned_mode(
                        ctx.api_key.hash(),
                        ctx.api_key.masked(),
                        &model,
                        MODE_XML_BRIDGE,
                        "live_denial_retry",
                        "非流式响应检测到工具不可用拒答，自动切换 xml_bridge 重试",
                    );
                    prep = xml_prep;
                    upstream = retry_up;
                    bridged = transform_non_stream_responses_body(&retry_parsed, &prep);
                    tool_calls = extract_tool_calls_from_response_json(&bridged);
                    assistant_text = extract_response_output_text(&bridged);
                }
            } else {
                let config = attempt_ctx.config.clone();
                return response_from_upstream(
                    &state,
                    &config,
                    attempt_ctx,
                    retry_up,
                    permit,
                    queued,
                )
                .await;
            }
        } else {
            log_proxy_request(&attempt_ctx, StatusCode::BAD_GATEWAY.as_u16(), queued, None);
            return json_error_response(
                StatusCode::BAD_GATEWAY,
                "upstream request failed",
                "bad_gateway",
            );
        }
    }

    record_upstream_auth_failure(
        &state,
        &attempt_ctx,
        upstream.upstream_status,
        &upstream.headers,
        &upstream.body,
    );

    let orphan_wait_unrecovered = current_mode == MODE_PASSTHROUGH
        && is_orphan_code_mode_wait_only(&raw_json, &prep.catalog, &tool_calls);
    if !tool_calls.is_empty() && !orphan_wait_unrecovered {
        if current_mode != MODE_PASSTHROUGH {
            state.tool_compat.inc_bridged();
            state.tool_compat.add_restored_tool_calls(tool_calls.len());
        }
        if is_auto {
            state.tool_compat.record_learned_mode(
                ctx.api_key.hash(),
                ctx.api_key.masked(),
                &model,
                current_mode,
                if retried {
                    "live_recovery"
                } else {
                    "live_verified"
                },
                "在线请求已验证工具调用成功",
            );
        }
    }
    let response_bytes = match serde_json::to_vec(&bridged) {
        Ok(vec) => Bytes::from(vec),
        Err(_) => upstream.body.clone(),
    };

    state.tool_compat.push_record(
        "proxy",
        ctx.api_key.masked(),
        ctx.api_key.hash(),
        &model,
        current_mode,
        false,
        upstream.upstream_status,
        ctx.started_at.elapsed().as_millis() as u64,
        tool_names,
        sanitize_headers_for_trace(&ctx.headers),
        raw_json,
        prep.body,
        &raw_upstream_text,
        bridged,
        tool_calls,
        &assistant_text,
        prep.session_wakeup,
        retried,
        None,
    );

    let status = status_from_u16(upstream.upstream_status);
    let mut headers = filtered_response_headers(&upstream.headers);
    headers.remove(header::CONTENT_LENGTH);
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    log_proxy_request(
        &attempt_ctx,
        status.as_u16(),
        queued,
        Some(upstream.upstream_status),
    );
    drop(permit);

    let mut response = Response::new(Body::from(response_bytes));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

pub async fn forward_gpt_responses_stream(
    state: Arc<AppState>,
    ctx: ProxyRequest,
    initial_permit: Option<RateLimitPermit>,
    model: String,
) -> Response<Body> {
    let ctx = state.bind_runtime_snapshot(ctx);
    let Ok(raw_json) = serde_json::from_slice::<Value>(&ctx.body) else {
        if let Some(permit) = initial_permit {
            return forward_stream_with_permit_or_retry_sse(state, ctx, permit).await;
        }
        return stream_response_with_optional_permit(state, ctx, None, None);
    };

    let client_tools = collect_client_tools(&raw_json);
    if client_tools.is_empty() && !has_tool_history(&raw_json) {
        if let Some(permit) = initial_permit {
            return forward_stream_with_permit_or_retry_sse(state, ctx, permit).await;
        }
        return stream_response_with_optional_permit(state, ctx, None, None);
    }

    state.tool_compat.inc_eligible();
    let tool_names: Vec<String> = client_tools.iter().map(|t| t.name.clone()).collect();
    let prefer_wrap = should_prefer_function_wrap_in_auto(&raw_json, &ctx.headers);
    let (initial_mode, is_auto) = state.tool_compat.resolve_mode_for_request(
        ctx.config.responses_tool_compat_mode,
        ctx.api_key.hash(),
        &model,
        prefer_wrap,
    );

    let Some((initial_prep, initial_body)) = prepare_mode_request(
        Some(&ctx.body),
        &raw_json,
        client_tools,
        initial_mode,
        ctx.config.responses_tool_compat_session_wakeup,
        Some(true),
    ) else {
        if let Some(permit) = initial_permit {
            return forward_stream_with_permit_or_retry_sse(state, ctx, permit).await;
        }
        return stream_response_with_optional_permit(state, ctx, None, None);
    };
    if initial_prep.session_wakeup {
        state.tool_compat.inc_session_wakeup();
    }

    // When `stream_early_heartbeat` is disabled and we already hold a permit, preserve direct
    // HTTP error status codes (e.g. 401/403/429/502) if upstream fails with non-SSE before commit.
    if !ctx.config.stream_early_heartbeat
        && let Some(permit) = initial_permit
    {
        return forward_gpt_responses_stream_uncommitted_head(
            state,
            ctx,
            permit,
            model,
            raw_json,
            tool_names,
            initial_mode,
            is_auto,
            initial_prep,
            initial_body,
        )
        .await;
    }

    build_gpt_responses_sse_response(
        state,
        ctx,
        initial_permit,
        None,
        model,
        raw_json,
        tool_names,
        initial_mode,
        is_auto,
        initial_prep,
        initial_body,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
async fn forward_gpt_responses_stream_uncommitted_head(
    state: Arc<AppState>,
    ctx: ProxyRequest,
    permit: RateLimitPermit,
    model: String,
    raw_json: Value,
    tool_names: Vec<String>,
    mut current_mode: &'static str,
    is_auto: bool,
    mut prep: PreparedRequest,
    initial_body: Bytes,
) -> Response<Body> {
    let mut attempt_ctx = ctx.clone();
    attempt_ctx.body = initial_body;
    let mut retried = false;

    loop {
        match execute_upstream(&attempt_ctx).await {
            Ok(upstream) => {
                let decision = match classify_upstream_response_for_retry(&attempt_ctx, upstream, 0)
                    .await
                {
                    Ok(d) => d,
                    Err(error) => {
                        drop(permit);
                        error!(error = %error, path = %attempt_ctx.path, "stream upstream body read failed before retry decision");
                        log_bad_gateway_final_request(
                            &attempt_ctx.config,
                            &attempt_ctx,
                            "stream_upstream_body_error_final",
                            Some(StatusCode::BAD_GATEWAY.as_u16()),
                            None,
                            None,
                            Some(&logger::error_chain(&error)),
                        );
                        log_proxy_request(
                            &attempt_ctx,
                            StatusCode::BAD_GATEWAY.as_u16(),
                            false,
                            None,
                        );
                        return json_error_response(
                            StatusCode::BAD_GATEWAY,
                            "upstream request failed",
                            "bad_gateway",
                        );
                    }
                };

                match decision {
                    UpstreamRetryDecision::Forward(resp) => {
                        let status = resp.status().as_u16();
                        let is_sse = is_event_stream_headers(resp.headers());
                        if !is_sse && !(200..300).contains(&status) {
                            let Ok(buffered) = BufferedUpstreamResponse::from_response(resp).await
                            else {
                                drop(permit);
                                log_proxy_request(
                                    &attempt_ctx,
                                    StatusCode::BAD_GATEWAY.as_u16(),
                                    false,
                                    None,
                                );
                                return json_error_response(
                                    StatusCode::BAD_GATEWAY,
                                    "upstream request failed",
                                    "bad_gateway",
                                );
                            };

                            if is_auto
                                && is_tool_rejection_error(buffered.upstream_status, &buffered.body)
                                && let Some(next_mode) = next_downgrade_mode(current_mode)
                                && let Some((next_prep, next_body)) = prepare_mode_request(
                                    None,
                                    &raw_json,
                                    prep.catalog.clone(),
                                    next_mode,
                                    ctx.config.responses_tool_compat_session_wakeup,
                                    Some(true),
                                )
                            {
                                state.tool_compat.inc_stream_retry();
                                retried = true;
                                current_mode = next_mode;
                                prep = next_prep;
                                attempt_ctx.body = next_body;
                                continue;
                            }

                            let raw_preview = String::from_utf8_lossy(&buffered.body);
                            let err_msg = format!(
                                "HTTP {}: {}",
                                buffered.upstream_status,
                                truncate_str(&raw_preview, 180)
                            );
                            state.tool_compat.push_record(
                                "proxy",
                                ctx.api_key.masked(),
                                ctx.api_key.hash(),
                                &model,
                                current_mode,
                                true,
                                buffered.upstream_status,
                                ctx.started_at.elapsed().as_millis() as u64,
                                tool_names,
                                sanitize_headers_for_trace(&ctx.headers),
                                raw_json,
                                prep.body,
                                &raw_preview,
                                Value::Null,
                                Vec::new(),
                                "",
                                prep.session_wakeup,
                                retried,
                                Some(&err_msg),
                            );
                            let config = attempt_ctx.config.clone();
                            return response_from_upstream(
                                &state,
                                &config,
                                attempt_ctx,
                                buffered,
                                permit,
                                false,
                            )
                            .await;
                        }

                        return build_gpt_responses_sse_response(
                            state,
                            attempt_ctx,
                            Some(permit),
                            Some(StreamUpstreamResponse::Response(resp)),
                            model,
                            raw_json,
                            tool_names,
                            current_mode,
                            is_auto,
                            prep,
                            Bytes::new(),
                            retried,
                        );
                    }
                    UpstreamRetryDecision::ForwardBuffered(buffered) => {
                        let config = attempt_ctx.config.clone();
                        return response_from_upstream(
                            &state,
                            &config,
                            attempt_ctx,
                            buffered,
                            permit,
                            false,
                        )
                        .await;
                    }
                    UpstreamRetryDecision::Retry {
                        retry_plan,
                        upstream_headers,
                        upstream_body,
                    } => {
                        record_retry_cooldown(&state, &attempt_ctx, &retry_plan);
                        log_bad_gateway_retry_request(
                            &attempt_ctx.config,
                            &attempt_ctx,
                            &retry_plan,
                            1,
                            BadGatewayRetryLog {
                                condition: "stream_upstream_http_502_retry",
                                upstream_headers: Some(&upstream_headers),
                                upstream_body: upstream_body.as_deref(),
                                upstream_error: None,
                            },
                        );
                        let body_for_retry = attempt_ctx.body.clone();
                        return build_gpt_responses_sse_response_with_initial_retry(
                            state,
                            attempt_ctx,
                            Some(permit),
                            Some((1, retry_plan)),
                            None,
                            model,
                            raw_json,
                            tool_names,
                            current_mode,
                            is_auto,
                            prep,
                            body_for_retry,
                            retried,
                        );
                    }
                }
            }
            Err(error) => {
                if let Some(retry_plan) = retry_plan_for_upstream_request_error(&attempt_ctx, 0) {
                    record_retry_cooldown(&state, &attempt_ctx, &retry_plan);
                    log_bad_gateway_retry_request(
                        &attempt_ctx.config,
                        &attempt_ctx,
                        &retry_plan,
                        1,
                        BadGatewayRetryLog {
                            condition: "stream_upstream_request_error_retry",
                            upstream_headers: None,
                            upstream_body: None,
                            upstream_error: Some(&logger::error_chain(&error)),
                        },
                    );
                    let body_for_retry = attempt_ctx.body.clone();
                    return build_gpt_responses_sse_response_with_initial_retry(
                        state,
                        attempt_ctx,
                        Some(permit),
                        Some((1, retry_plan)),
                        None,
                        model,
                        raw_json,
                        tool_names,
                        current_mode,
                        is_auto,
                        prep,
                        body_for_retry,
                        retried,
                    );
                }

                drop(permit);
                error!(error = %error, path = %attempt_ctx.path, "upstream streaming request failed");
                log_bad_gateway_final_request(
                    &attempt_ctx.config,
                    &attempt_ctx,
                    "stream_upstream_request_error_final",
                    Some(StatusCode::BAD_GATEWAY.as_u16()),
                    None,
                    None,
                    Some(&logger::error_chain(&error)),
                );
                log_proxy_request(&attempt_ctx, StatusCode::BAD_GATEWAY.as_u16(), false, None);
                return json_error_response(
                    StatusCode::BAD_GATEWAY,
                    "upstream request failed",
                    "bad_gateway",
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_gpt_responses_sse_response(
    state: Arc<AppState>,
    ctx: ProxyRequest,
    initial_permit: Option<RateLimitPermit>,
    preconnected: Option<StreamUpstreamResponse>,
    model: String,
    raw_json: Value,
    tool_names: Vec<String>,
    initial_mode: &'static str,
    is_auto: bool,
    initial_prep: PreparedRequest,
    initial_body: Bytes,
    already_retried: bool,
) -> Response<Body> {
    build_gpt_responses_sse_response_with_initial_retry(
        state,
        ctx,
        initial_permit,
        None,
        preconnected,
        model,
        raw_json,
        tool_names,
        initial_mode,
        is_auto,
        initial_prep,
        initial_body,
        already_retried,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_gpt_responses_sse_response_with_initial_retry(
    state: Arc<AppState>,
    ctx: ProxyRequest,
    initial_permit: Option<RateLimitPermit>,
    initial_retry: Option<(usize, crate::proxy::RetryPlan)>,
    preconnected: Option<StreamUpstreamResponse>,
    model: String,
    raw_json: Value,
    tool_names: Vec<String>,
    initial_mode: &'static str,
    is_auto: bool,
    initial_prep: PreparedRequest,
    initial_body: Bytes,
    already_retried: bool,
) -> Response<Body> {
    let stream = try_stream! {
        let mut ctx = ctx;
        if !initial_body.is_empty() {
            ctx.body = initial_body;
        }
        let mut current_mode = initial_mode;
        let mut prep = initial_prep;
        let mut stream_retried = already_retried;

        if ctx.config.stream_early_heartbeat {
            logger::log_debug_operation(
                &ctx.config,
                &ctx.api_key,
                ctx.method_str(),
                &ctx.path,
                "stream_early_heartbeat",
                "emitted=true",
            );
            yield heartbeat_bytes();
        }

        let mut interval = tokio::time::interval(ctx.config.heartbeat_interval);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

        let queued = initial_permit.is_none();
        let permit = match initial_permit {
            Some(permit) => permit,
            None => {
                ctx.start_queue_wait();
                let key = ctx.api_key.identity().to_owned();
                let acquire = state.rate_limiter.acquire(&key);
                tokio::pin!(acquire);
                loop {
                    tokio::select! {
                        permit = &mut acquire => break permit,
                        _ = interval.tick() => yield heartbeat_bytes(),
                    }
                }
            }
        };
        ctx.finish_queue_wait();
        let _permit = permit;

        let upstream_res: reqwest::Result<StreamUpstreamResponse> = if let Some(ready) = preconnected {
            Ok(ready)
        } else {
            let mut retry_count = 0_usize;
            if let Some((attempt, retry_plan)) = initial_retry {
                retry_count = attempt;
                logger::log_upstream_retry(logger::UpstreamRetryLog {
                    api_key: &ctx.api_key,
                    method: ctx.method_str(),
                    path: &ctx.path,
                    attempt: retry_count,
                    upstream_status: retry_plan.upstream_status,
                    retry_reason: retry_plan.reason,
                    delay: retry_plan.delay,
                    retry_after: retry_plan.retry_after,
                });
                let retry_wait = state
                    .rate_limiter
                    .wait_for_retry_delay(ctx.api_key.identity(), retry_plan.delay);
                tokio::pin!(retry_wait);
                loop {
                    tokio::select! {
                        () = &mut retry_wait => break,
                        _ = interval.tick() => yield heartbeat_bytes(),
                    }
                }
            }

            loop {
                let upstream = {
                    let upstream_future = execute_upstream(&ctx);
                    tokio::pin!(upstream_future);
                    loop {
                        tokio::select! {
                            result = &mut upstream_future => break result,
                            _ = interval.tick() => yield heartbeat_bytes(),
                        }
                    }
                };

                match upstream {
                    Ok(upstream) => {
                        let decision = match classify_upstream_response_for_retry(&ctx, upstream, retry_count).await {
                            Ok(d) => d,
                            Err(err) => break Err(err),
                        };
                        match decision {
                            UpstreamRetryDecision::Forward(resp) => {
                                let status = resp.status().as_u16();
                                if is_auto
                                    && matches!(status, 400 | 422)
                                    && !is_event_stream_headers(resp.headers())
                                {
                                    let buffered = match BufferedUpstreamResponse::from_response(resp).await {
                                        Ok(b) => b,
                                        Err(err) => break Err(err),
                                    };
                                    if is_tool_rejection_error(buffered.upstream_status, &buffered.body)
                                        && let Some(next_mode) = next_downgrade_mode(current_mode)
                                        && let Some((next_prep, next_body)) = prepare_mode_request(
                                            None,
                                            &raw_json,
                                            prep.catalog.clone(),
                                            next_mode,
                                            ctx.config.responses_tool_compat_session_wakeup,
                                            Some(true),
                                        )
                                    {
                                        state.tool_compat.inc_stream_retry();
                                        stream_retried = true;
                                        current_mode = next_mode;
                                        prep = next_prep;
                                        ctx.body = next_body;
                                        continue;
                                    }
                                    break Ok(StreamUpstreamResponse::Buffered(buffered));
                                }
                                break Ok(StreamUpstreamResponse::Response(resp));
                            }
                            UpstreamRetryDecision::ForwardBuffered(buffered) => {
                                break Ok(StreamUpstreamResponse::Buffered(buffered));
                            }
                            UpstreamRetryDecision::Retry {
                                retry_plan,
                                upstream_headers,
                                upstream_body,
                            } => {
                                record_retry_cooldown(&state, &ctx, &retry_plan);
                                retry_count += 1;
                                log_bad_gateway_retry_request(
                                    &ctx.config,
                                    &ctx,
                                    &retry_plan,
                                    retry_count,
                                    BadGatewayRetryLog {
                                        condition: "stream_upstream_http_502_retry",
                                        upstream_headers: Some(&upstream_headers),
                                        upstream_body: upstream_body.as_deref(),
                                        upstream_error: None,
                                    },
                                );
                                logger::log_upstream_retry(logger::UpstreamRetryLog {
                                    api_key: &ctx.api_key,
                                    method: ctx.method_str(),
                                    path: &ctx.path,
                                    attempt: retry_count,
                                    upstream_status: retry_plan.upstream_status,
                                    retry_reason: retry_plan.reason,
                                    delay: retry_plan.delay,
                                    retry_after: retry_plan.retry_after,
                                });
                                let retry_wait = state
                                    .rate_limiter
                                    .wait_for_retry_delay(ctx.api_key.identity(), retry_plan.delay);
                                tokio::pin!(retry_wait);
                                loop {
                                    tokio::select! {
                                        () = &mut retry_wait => break,
                                        _ = interval.tick() => yield heartbeat_bytes(),
                                    }
                                }
                            }
                        }
                    }
                    Err(error) => {
                        let Some(retry_plan) = retry_plan_for_upstream_request_error(&ctx, retry_count) else {
                            break Err(error);
                        };
                        record_retry_cooldown(&state, &ctx, &retry_plan);
                        retry_count += 1;
                        log_bad_gateway_retry_request(
                            &ctx.config,
                            &ctx,
                            &retry_plan,
                            retry_count,
                            BadGatewayRetryLog {
                                condition: "stream_upstream_request_error_retry",
                                upstream_headers: None,
                                upstream_body: None,
                                upstream_error: Some(&logger::error_chain(&error)),
                            },
                        );
                        logger::log_upstream_retry(logger::UpstreamRetryLog {
                            api_key: &ctx.api_key,
                            method: ctx.method_str(),
                            path: &ctx.path,
                            attempt: retry_count,
                            upstream_status: retry_plan.upstream_status,
                            retry_reason: retry_plan.reason,
                            delay: retry_plan.delay,
                            retry_after: retry_plan.retry_after,
                        });
                        let retry_wait = state
                            .rate_limiter
                            .wait_for_retry_delay(ctx.api_key.identity(), retry_plan.delay);
                        tokio::pin!(retry_wait);
                        loop {
                            tokio::select! {
                                () = &mut retry_wait => break,
                                _ = interval.tick() => yield heartbeat_bytes(),
                            }
                        }
                    }
                }
            }
        };

        match upstream_res {
            Ok(StreamUpstreamResponse::Response(mut upstream)) => {
                let mut upstream_status = upstream.status().as_u16();
                let mut upstream_headers = upstream.headers().clone();
                let mut is_sse = is_event_stream_headers(&upstream_headers);

                if is_sse && (200..300).contains(&upstream_status) {
                    let mut byte_stream = Box::pin(upstream.bytes_stream());
                    let mut sse_buf = SseEventBuffer::default();
                    let mut translator = ResponsesSseTranslator::new(prep.clone(), &model);
                    let mut buffered_emitted: Vec<Bytes> = Vec::new();
                    let mut raw_sse_trace = String::new();
                    let mut bridged_sse_trace = String::new();
                    let mut cyber_detected = false;
                    let mut stream_eof = false;

                    // Bounded preflight sniffing in `auto` mode when not yet in `xml_bridge`
                    let sniff_ms = ctx.config.responses_tool_compat_stream_sniff_ms;
                    if is_auto
                        && !prep.catalog.is_empty()
                        && current_mode != MODE_XML_BRIDGE
                        && sniff_ms > 0
                    {
                        let deadline = tokio::time::Instant::now() + Duration::from_millis(sniff_ms);
                        let mut intercept_retry_mode: Option<&'static str> = None;
                        let mut saw_early_tool = false;
                        let mut saw_wait_tool = false;
                        let mut saw_non_wait_tool = false;
                        let check_orphan_wait = current_mode == MODE_PASSTHROUGH
                            && can_trigger_orphan_wait_trap(&raw_json, &prep.catalog);

                        loop {
                            let step = tokio::time::timeout_at(deadline, byte_stream.next()).await;
                            let Ok(maybe_chunk) = step else {
                                // Sniff window elapsed without denial -> flush buffered chunks immediately!
                                break;
                            };
                            match maybe_chunk {
                                Some(Ok(chunk)) => {
                                    if raw_sse_trace.len() < MAX_TRACE_CHARS {
                                        raw_sse_trace.push_str(&String::from_utf8_lossy(&chunk));
                                    }
                                    for frame in sse_buf.push(&chunk) {
                                        if sse_frame_has_cyber_policy_error(&frame.bytes) {
                                            cyber_detected = true;
                                        }
                                        if let Some((ev_name, data_val)) =
                                            parse_sse_frame_event_and_data(&frame.bytes)
                                        {
                                            if frame_contains_early_tool_item(&data_val) {
                                                if check_orphan_wait
                                                    && frame_is_wait_function_call(&data_val)
                                                    && !saw_non_wait_tool
                                                {
                                                    saw_wait_tool = true;
                                                } else {
                                                    saw_non_wait_tool = true;
                                                    saw_early_tool = true;
                                                }
                                            }
                                            let out = translator
                                                .process_responses_event(&ev_name, &data_val);
                                            if !out.is_empty() {
                                                if bridged_sse_trace.len() < MAX_TRACE_CHARS {
                                                    bridged_sse_trace.push_str(&out);
                                                }
                                                buffered_emitted.push(Bytes::from(out));
                                            }
                                        }
                                    }

                                    // 0ms hold as soon as any non-suspect tool call item starts!
                                    if saw_early_tool
                                        || (translator.tool_calls_emitted > 0
                                            && (!check_orphan_wait || saw_non_wait_tool))
                                    {
                                        break;
                                    }
                                    if translator.tool_calls_emitted == 0
                                        && text_denies_tool(translator.text_streamed())
                                    {
                                        intercept_retry_mode = Some(MODE_XML_BRIDGE);
                                        break;
                                    }
                                    if (translator.text_streamed().chars().count()
                                        >= STREAM_PREFLIGHT_SAFE_TEXT_CHARS
                                        && !saw_wait_tool)
                                        || translator.completed_emitted
                                        || translator.error_emitted
                                    {
                                        break;
                                    }
                                }
                                Some(Err(err)) => {
                                    Err(io_error(err))?;
                                }
                                None => {
                                    stream_eof = true;
                                    if translator.tool_calls_emitted == 0
                                        && text_denies_tool(translator.text_streamed())
                                    {
                                        intercept_retry_mode = Some(MODE_XML_BRIDGE);
                                    }
                                    break;
                                }
                            }
                        }

                        if intercept_retry_mode.is_none()
                            && check_orphan_wait
                            && saw_wait_tool
                            && !saw_non_wait_tool
                        {
                            let prelim_summary =
                                parse_responses_sse_summary_json(&bridged_sse_trace, &model);
                            let prelim_calls =
                                extract_tool_calls_from_response_json(&prelim_summary);
                            if is_orphan_code_mode_wait_only(&raw_json, &prep.catalog, &prelim_calls)
                            {
                                intercept_retry_mode = Some(MODE_FUNCTION_WRAP);
                            }
                        }

                        if let Some(target_mode) = intercept_retry_mode
                            && let Some((retry_prep, retry_body)) = prepare_mode_request(
                                None,
                                &raw_json,
                                prep.catalog.clone(),
                                target_mode,
                                ctx.config.responses_tool_compat_session_wakeup,
                                Some(true),
                            )
                        {
                            // Drop poisoned upstream stream & transparently retry with `target_mode`!
                            drop(byte_stream);
                            state.tool_compat.inc_stream_retry();
                            stream_retried = true;
                            info!(
                                event = "tool_compat_stream_preflight_recovered",
                                api_key_masked = ctx.api_key.masked(),
                                api_key_hash = ctx.api_key.hash(),
                                model = %model,
                                target_mode = target_mode,
                                "intercepted broken tool response in SSE preflight buffer; retrying transparently"
                            );

                            prep = retry_prep;
                            ctx.body = retry_body;
                            let retry_future = execute_upstream(&ctx);
                            tokio::pin!(retry_future);
                            let retry_resp = loop {
                                tokio::select! {
                                    res = &mut retry_future => break res,
                                    _ = interval.tick() => yield heartbeat_bytes(),
                                }
                            };

                            match retry_resp {
                                Ok(new_up) => {
                                    upstream_status = new_up.status().as_u16();
                                    upstream_headers = new_up.headers().clone();
                                    is_sse = is_event_stream_headers(&upstream_headers);
                                    current_mode = target_mode;
                                    if (200..300).contains(&upstream_status)
                                        && target_mode == MODE_XML_BRIDGE
                                    {
                                        state.tool_compat.record_learned_mode(
                                            ctx.api_key.hash(),
                                            ctx.api_key.masked(),
                                            &model,
                                            MODE_XML_BRIDGE,
                                            "stream_denial_retry",
                                            "流式前瞻拦截到工具不可用拒答，自动切换 xml_bridge 透明重连",
                                        );
                                    }
                                    upstream = new_up;
                                    buffered_emitted.clear();
                                    raw_sse_trace.clear();
                                    bridged_sse_trace.clear();
                                    sse_buf = SseEventBuffer::default();
                                    translator = ResponsesSseTranslator::new(prep.clone(), &model);
                                    stream_eof = false;
                                    byte_stream = Box::pin(upstream.bytes_stream());
                                }
                                Err(err) => {
                                    log_proxy_request(&ctx, StatusCode::BAD_GATEWAY.as_u16(), queued, None);
                                    yield upstream_error_event(&err.to_string());
                                    yield done_bytes();
                                    return;
                                }
                            }
                        }

                        // If the xml_bridge retry came back as JSON (non-SSE), fall through to JSON handler below
                        if is_sse && (200..300).contains(&upstream_status) {
                            log_proxy_request(&ctx, StatusCode::OK.as_u16(), queued, Some(upstream_status));
                            for frame in buffered_emitted.drain(..) {
                                yield frame;
                            }
                            if !stream_eof {
                                while let Some(chunk_res) = byte_stream.next().await {
                                    let chunk = chunk_res.map_err(io_error)?;
                                    if raw_sse_trace.len() < MAX_TRACE_CHARS {
                                        raw_sse_trace.push_str(&String::from_utf8_lossy(&chunk));
                                    }
                                    for frame in sse_buf.push(&chunk) {
                                        if sse_frame_has_cyber_policy_error(&frame.bytes) {
                                            cyber_detected = true;
                                        }
                                        if let Some((ev_name, data_val)) =
                                            parse_sse_frame_event_and_data(&frame.bytes)
                                        {
                                            let out = translator
                                                .process_responses_event(&ev_name, &data_val);
                                            if !out.is_empty() {
                                                if bridged_sse_trace.len() < MAX_TRACE_CHARS {
                                                    bridged_sse_trace.push_str(&out);
                                                }
                                                yield Bytes::from(out);
                                            }
                                        }
                                    }
                                }
                            }
                            if let Some(rem) = sse_buf.take_remaining() {
                                if sse_frame_has_cyber_policy_error(&rem) {
                                    cyber_detected = true;
                                }
                                if let Some((ev_name, data_val)) = parse_sse_frame_event_and_data(&rem) {
                                    let out = translator.process_responses_event(&ev_name, &data_val);
                                    if !out.is_empty() {
                                        if bridged_sse_trace.len() < MAX_TRACE_CHARS {
                                            bridged_sse_trace.push_str(&out);
                                        }
                                        yield Bytes::from(out);
                                    }
                                }
                            }
                            let tail = translator.finish();
                            if !tail.is_empty() {
                                if bridged_sse_trace.len() < MAX_TRACE_CHARS {
                                    bridged_sse_trace.push_str(&tail);
                                }
                                yield Bytes::from(tail);
                            }
                            yield done_bytes();

                            if cyber_detected {
                                spawn_cyber_policy_background_check(&ctx);
                            }

                            finalize_stream_observability(
                                &state,
                                &ctx,
                                &model,
                                current_mode,
                                is_auto,
                                upstream_status,
                                tool_names,
                                raw_json,
                                &prep,
                                &raw_sse_trace,
                                &bridged_sse_trace,
                                stream_retried,
                            );
                            return;
                        } else {
                            // `byte_stream` took ownership of `upstream`; collect remaining body from `byte_stream`
                            let mut chunks = Vec::new();
                            while let Some(c) = byte_stream.next().await {
                                chunks.push(c.map_err(io_error)?);
                            }
                            let body = body_chunks_to_bytes(chunks);
                            record_upstream_auth_failure(&state, &ctx, upstream_status, &upstream_headers, &body);
                            log_proxy_request(&ctx, StatusCode::OK.as_u16(), queued, Some(upstream_status));
                            if (200..300).contains(&upstream_status)
                                && let Ok(parsed) = serde_json::from_slice::<Value>(&body)
                            {
                                let bridged = transform_non_stream_responses_body(&parsed, &prep);
                                let sse_text = response_json_to_sse(&bridged, &model);
                                yield Bytes::from(sse_text.clone());
                                finalize_stream_observability(
                                    &state,
                                    &ctx,
                                    &model,
                                    current_mode,
                                    is_auto,
                                    upstream_status,
                                    tool_names,
                                    raw_json,
                                    &prep,
                                    &String::from_utf8_lossy(&body),
                                    &sse_text,
                                    stream_retried,
                                );
                            } else {
                                yield upstream_response_error_event(upstream_status, &body);
                                yield done_bytes();
                            }
                            return;
                        }
                    }

                    // Direct SSE translation (already in `xml_bridge` or manual mode or `sniff_ms == 0`)
                    log_proxy_request(&ctx, StatusCode::OK.as_u16(), queued, Some(upstream_status));
                    while let Some(chunk_res) = byte_stream.next().await {
                        let chunk = chunk_res.map_err(io_error)?;
                        if raw_sse_trace.len() < MAX_TRACE_CHARS {
                            raw_sse_trace.push_str(&String::from_utf8_lossy(&chunk));
                        }
                        for frame in sse_buf.push(&chunk) {
                            if sse_frame_has_cyber_policy_error(&frame.bytes) {
                                cyber_detected = true;
                            }
                            if let Some((ev_name, data_val)) =
                                parse_sse_frame_event_and_data(&frame.bytes)
                            {
                                let out = translator.process_responses_event(&ev_name, &data_val);
                                if !out.is_empty() {
                                    if bridged_sse_trace.len() < MAX_TRACE_CHARS {
                                        bridged_sse_trace.push_str(&out);
                                    }
                                    yield Bytes::from(out);
                                }
                            }
                        }
                    }
                    if let Some(rem) = sse_buf.take_remaining() {
                        if sse_frame_has_cyber_policy_error(&rem) {
                            cyber_detected = true;
                        }
                        if let Some((ev_name, data_val)) = parse_sse_frame_event_and_data(&rem) {
                            let out = translator.process_responses_event(&ev_name, &data_val);
                            if !out.is_empty() {
                                if bridged_sse_trace.len() < MAX_TRACE_CHARS {
                                    bridged_sse_trace.push_str(&out);
                                }
                                yield Bytes::from(out);
                            }
                        }
                    }
                    let tail = translator.finish();
                    if !tail.is_empty() {
                        if bridged_sse_trace.len() < MAX_TRACE_CHARS {
                            bridged_sse_trace.push_str(&tail);
                        }
                        yield Bytes::from(tail);
                    }
                    yield done_bytes();

                    if cyber_detected {
                        spawn_cyber_policy_background_check(&ctx);
                    }

                    finalize_stream_observability(
                        &state,
                        &ctx,
                        &model,
                        current_mode,
                        is_auto,
                        upstream_status,
                        tool_names,
                        raw_json,
                        &prep,
                        &raw_sse_trace,
                        &bridged_sse_trace,
                        stream_retried,
                    );
                } else {
                    // Non-SSE upstream response (either 2xx JSON returned on stream=true, or >=400 error)
                    let mut inspector = CyberPolicyJsonInspector::default();
                    let mut body_chunks = Vec::new();
                    let mut body_error = None;
                    let mut cyber_policy_action = None;
                    let mut upstream_stream = upstream.bytes_stream();
                    loop {
                        tokio::select! {
                            chunk = upstream_stream.next() => {
                                match chunk {
                                    Some(Ok(chunk)) => {
                                        let detected = cyber_policy_action.is_none() && inspector.push(&chunk);
                                        if !chunk.is_empty() {
                                            body_chunks.push(chunk);
                                        }
                                        if detected {
                                            let action = block_cyber_policy_key(&ctx).await;
                                            let should_stop = matches!(action, CyberPolicyAction::Block);
                                            cyber_policy_action = Some(action);
                                            if should_stop {
                                                break;
                                            }
                                        }
                                    }
                                    Some(Err(err)) => {
                                        body_error = Some(err.to_string());
                                        break;
                                    }
                                    None => break,
                                }
                            }
                            _ = interval.tick() => yield heartbeat_bytes(),
                        }
                    }

                    log_proxy_request(&ctx, StatusCode::OK.as_u16(), queued, Some(upstream_status));
                    if let Some(error_msg) = body_error {
                        yield upstream_error_event(&error_msg);
                        yield done_bytes();
                    } else {
                        let mut body = body_chunks_to_bytes(body_chunks);
                        record_upstream_auth_failure(&state, &ctx, upstream_status, &upstream_headers, &body);
                        let cyber_policy_action = match cyber_policy_action {
                            Some(action) => Some(action),
                            None if inspector.finish() || body_has_cyber_policy_error(&body) => {
                                Some(block_cyber_policy_key(&ctx).await)
                            }
                            None => None,
                        };

                        if let Some(action) = cyber_policy_action {
                            match action {
                                CyberPolicyAction::WhitelistLog | CyberPolicyAction::PassThrough => {
                                    let payload = json!({
                                        "upstream_status": upstream_status,
                                        "body": String::from_utf8_lossy(&body),
                                    }).to_string();
                                    yield sse_event_bytes("upstream_response", payload.as_bytes());
                                }
                                CyberPolicyAction::Block => {
                                    yield cyber_policy_sse_error_event();
                                }
                            }
                            yield done_bytes();
                        } else if (200..300).contains(&upstream_status)
                            && let Ok(parsed_val) = serde_json::from_slice::<Value>(&body)
                        {
                            let mut bridged = transform_non_stream_responses_body(&parsed_val, &prep);
                            let prelim_calls = extract_tool_calls_from_response_json(&bridged);
                            let retry_target_mode = if is_auto
                                && current_mode == MODE_PASSTHROUGH
                                && is_orphan_code_mode_wait_only(&raw_json, &prep.catalog, &prelim_calls)
                            {
                                Some(MODE_FUNCTION_WRAP)
                            } else if is_auto
                                && !prep.catalog.is_empty()
                                && current_mode != MODE_XML_BRIDGE
                                && prelim_calls.is_empty()
                                && text_denies_tool(&extract_response_output_text(&bridged))
                            {
                                Some(MODE_XML_BRIDGE)
                            } else {
                                None
                            };
                            if let Some(target_mode) = retry_target_mode
                                && let Some((retry_prep, retry_body)) = prepare_mode_request(
                                    None,
                                    &raw_json,
                                    prep.catalog.clone(),
                                    target_mode,
                                    ctx.config.responses_tool_compat_session_wakeup,
                                    Some(true),
                                )
                            {
                                state.tool_compat.inc_stream_retry();
                                stream_retried = true;
                                ctx.body = retry_body;
                                if let Ok(retry_resp) = execute_upstream(&ctx).await
                                    && retry_resp.status().is_success()
                                    && let Ok(retry_bytes) = retry_resp.bytes().await
                                {
                                    current_mode = target_mode;
                                    prep = retry_prep;
                                    let retry_raw = String::from_utf8_lossy(&retry_bytes);
                                    let retry_val = serde_json::from_slice::<Value>(&retry_bytes)
                                        .unwrap_or_else(|_| parse_responses_sse_summary_json(&retry_raw, &model));
                                    body = retry_bytes;
                                    bridged = transform_non_stream_responses_body(&retry_val, &prep);
                                }
                            }
                            let sse_text = response_json_to_sse(&bridged, &model);
                            yield Bytes::from(sse_text.clone());
                            finalize_stream_observability(
                                &state,
                                &ctx,
                                &model,
                                current_mode,
                                is_auto,
                                upstream_status,
                                tool_names,
                                raw_json,
                                &prep,
                                &String::from_utf8_lossy(&body),
                                &sse_text,
                                stream_retried,
                            );
                        } else if final_upstream_error_should_passthrough(upstream_status, &body) {
                            yield upstream_response_error_event(upstream_status, &body);
                            yield done_bytes();
                        } else {
                            let payload = json!({
                                "upstream_status": upstream_status,
                                "body": String::from_utf8_lossy(&body),
                            }).to_string();
                            yield sse_event_bytes("upstream_response", payload.as_bytes());
                            yield done_bytes();
                        }
                    }
                }
            }
            Ok(StreamUpstreamResponse::Buffered(buffered)) => {
                let upstream_status = buffered.upstream_status;
                record_upstream_auth_failure(
                    &state,
                    &ctx,
                    upstream_status,
                    &buffered.headers,
                    &buffered.body,
                );
                log_proxy_request(&ctx, StatusCode::OK.as_u16(), queued, Some(upstream_status));
                let raw_preview = String::from_utf8_lossy(&buffered.body);
                let err_msg = format!("HTTP {upstream_status}: {}", truncate_str(&raw_preview, 180));
                state.tool_compat.push_record(
                    "proxy",
                    ctx.api_key.masked(),
                    ctx.api_key.hash(),
                    &model,
                    current_mode,
                    true,
                    upstream_status,
                    ctx.started_at.elapsed().as_millis() as u64,
                    tool_names,
                    sanitize_headers_for_trace(&ctx.headers),
                    raw_json,
                    prep.body,
                    &raw_preview,
                    Value::Null,
                    Vec::new(),
                    "",
                    prep.session_wakeup,
                    stream_retried,
                    Some(&err_msg),
                );
                if body_has_cyber_policy_error(&buffered.body) {
                    match block_cyber_policy_key(&ctx).await {
                        CyberPolicyAction::WhitelistLog | CyberPolicyAction::PassThrough => {
                            let payload = json!({
                                "upstream_status": upstream_status,
                                "body": String::from_utf8_lossy(&buffered.body),
                            }).to_string();
                            yield sse_event_bytes("upstream_response", payload.as_bytes());
                        }
                        CyberPolicyAction::Block => {
                            yield cyber_policy_sse_error_event();
                        }
                    }
                } else if final_upstream_error_should_passthrough(upstream_status, &buffered.body) {
                    yield upstream_response_error_event(upstream_status, &buffered.body);
                } else {
                    let payload = json!({
                        "upstream_status": upstream_status,
                        "body": String::from_utf8_lossy(&buffered.body),
                    }).to_string();
                    yield sse_event_bytes("upstream_response", payload.as_bytes());
                }
                yield done_bytes();
            }
            Err(error) => {
                error!(error = %error, path = %ctx.path, "queued streaming upstream request failed");
                log_bad_gateway_final_request(
                    &ctx.config,
                    &ctx,
                    "queued_stream_upstream_request_error_final",
                    Some(StatusCode::BAD_GATEWAY.as_u16()),
                    None,
                    None,
                    Some(&logger::error_chain(&error)),
                );
                log_proxy_request(&ctx, StatusCode::BAD_GATEWAY.as_u16(), queued, None);
                yield upstream_error_event(&error.to_string());
                yield done_bytes();
            }
        }
    };

    sse_response(stream)
}

#[allow(clippy::too_many_arguments)]
fn finalize_stream_observability(
    state: &Arc<AppState>,
    ctx: &ProxyRequest,
    model: &str,
    mode_used: &'static str,
    is_auto: bool,
    upstream_status: u16,
    tool_names: Vec<String>,
    raw_json: Value,
    prep: &PreparedRequest,
    raw_upstream_trace: &str,
    bridged_sse_trace: &str,
    stream_retried: bool,
) {
    let summary_json = parse_responses_sse_summary_json(bridged_sse_trace, model);
    let tool_calls = extract_tool_calls_from_response_json(&summary_json);
    let assistant_text = extract_response_output_text(&summary_json);

    let orphan_wait_unrecovered = mode_used == MODE_PASSTHROUGH
        && is_orphan_code_mode_wait_only(&raw_json, &prep.catalog, &tool_calls);
    if !tool_calls.is_empty() && !orphan_wait_unrecovered {
        if mode_used != MODE_PASSTHROUGH {
            state.tool_compat.inc_bridged();
            state.tool_compat.add_restored_tool_calls(tool_calls.len());
        }
        if is_auto {
            state.tool_compat.record_learned_mode(
                ctx.api_key.hash(),
                ctx.api_key.masked(),
                model,
                mode_used,
                if stream_retried {
                    "stream_recovery"
                } else {
                    "live_verified"
                },
                "流式请求已验证工具调用成功",
            );
        }
    }

    state.tool_compat.push_record(
        "proxy",
        ctx.api_key.masked(),
        ctx.api_key.hash(),
        model,
        mode_used,
        true,
        upstream_status,
        ctx.started_at.elapsed().as_millis() as u64,
        tool_names,
        sanitize_headers_for_trace(&ctx.headers),
        raw_json,
        prep.body.clone(),
        raw_upstream_trace,
        summary_json,
        tool_calls,
        &assistant_text,
        prep.session_wakeup,
        stream_retried,
        None,
    );
}
