use super::*;
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{ConnectInfo, State},
    http::{Method, Request, StatusCode, header},
};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::time::Duration;

fn make_dashboard_jwt(exp_offset_secs: i64) -> String {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    let exp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        + exp_offset_secs;
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let payload = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&json!({
            "exp": exp,
            "iss": "new-api",
            "aud": "new-api-dashboard",
            "token_use": "access"
        }))
        .unwrap(),
    );
    format!("{header}.{payload}.sig")
}

fn make_csrf(cookie_val: &str, secret: &str) -> String {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(b"ai-bridge-admin-csrf\0");
    mac.update(cookie_val.as_bytes());
    URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

#[test]
fn scope_guard_only_matches_responses_gpt_text_models_with_tools() {
    use crate::tool_compat::{is_gpt_text_model, match_eligible_gpt_responses_model};

    assert!(is_gpt_text_model("gpt-5.4"));
    assert!(is_gpt_text_model("gpt-5.3-codex"));
    assert!(is_gpt_text_model("GPT-4o-mini"));
    assert!(is_gpt_text_model("gpt-6-astra"));
    assert!(is_gpt_text_model("gpt-6.2-sol"));
    assert!(is_gpt_text_model("codex-auto-review"));
    assert!(is_gpt_text_model("o3-mini"));
    assert!(is_gpt_text_model("o4-mini"));

    assert!(!is_gpt_text_model("claude-sonnet-4-5"));
    assert!(!is_gpt_text_model("gemini-2.5-pro"));
    assert!(!is_gpt_text_model("deepseek-r1"));
    assert!(!is_gpt_text_model("gpt-image-1"));
    assert!(!is_gpt_text_model("gpt-image-2"));
    assert!(!is_gpt_text_model("gpt-4o-audio-preview"));
    assert!(!is_gpt_text_model("gpt-4o-realtime-preview"));
    assert!(!is_gpt_text_model("gpt-4o-mini-tts"));
    assert!(!is_gpt_text_model("gpt-4o-transcribe"));
    assert!(!is_gpt_text_model("gpt-3.5-turbo-instruct"));
    assert!(!is_gpt_text_model("gpt-4o-search-preview"));
    assert!(!is_gpt_text_model("gpt-"));

    let gpt_with_tools = Bytes::from_static(
        br#"{"model":"gpt-5.4","input":"hi","tools":[{"type":"custom","name":"exec"}]}"#,
    );
    assert_eq!(
        match_eligible_gpt_responses_model(&Method::POST, "/v1/responses", &gpt_with_tools, false)
            .as_deref(),
        Some("gpt-5.4")
    );

    // Wrong endpoint
    assert!(
        match_eligible_gpt_responses_model(
            &Method::POST,
            "/v1/chat/completions",
            &gpt_with_tools,
            false
        )
        .is_none()
    );
    // Wrong method
    assert!(
        match_eligible_gpt_responses_model(&Method::GET, "/v1/responses", &gpt_with_tools, false)
            .is_none()
    );
    // Image generation flag
    assert!(
        match_eligible_gpt_responses_model(&Method::POST, "/v1/responses", &gpt_with_tools, true)
            .is_none()
    );
    // No tools or tool history
    let gpt_plain = Bytes::from_static(br#"{"model":"gpt-5.4","input":"hello"}"#);
    assert!(
        match_eligible_gpt_responses_model(&Method::POST, "/v1/responses", &gpt_plain, false)
            .is_none()
    );
    // Non-GPT model on /v1/responses with tools
    let claude_with_tools = Bytes::from_static(
        br#"{"model":"claude-sonnet-4-5","input":"hi","tools":[{"type":"function","name":"ls"}]}"#,
    );
    assert!(
        match_eligible_gpt_responses_model(
            &Method::POST,
            "/v1/responses",
            &claude_with_tools,
            false
        )
        .is_none()
    );
}

#[tokio::test]
async fn non_gpt_or_chat_completions_with_tools_never_triggers_tool_compat() {
    let chat_body = Bytes::from_static(
        br#"{"model":"gpt-5.4","messages":[{"role":"user","content":"hi"}],"tools":[{"type":"function","function":{"name":"ls"}}]}"#,
    );
    let claude_resp_body = Bytes::from_static(
        br#"{"model":"claude-sonnet-4-5","input":"hi","tools":[{"type":"custom","name":"exec"}]}"#,
    );
    let upstream_ok = Bytes::from_static(br#"{"id":"ok","output":[]}"#);

    let (upstream_base_url, captured_rx, server) = spawn_response_sequence_server(vec![
        TestUpstreamResponse::new(
            StatusCode::OK,
            "application/json; charset=utf-8",
            upstream_ok.clone(),
        ),
        TestUpstreamResponse::new(
            StatusCode::OK,
            "application/json; charset=utf-8",
            upstream_ok.clone(),
        ),
    ]);

    let mut config = retry_test_config();
    config.upstream_base_url = upstream_base_url;
    config.max_body_bytes = 64 * 1024;
    let state = Arc::new(AppState::new(config.clone()).unwrap());
    let peer_addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();

    let req1 = Request::builder()
        .method(Method::POST)
        .uri("/v1/chat/completions")
        .header(header::AUTHORIZATION, "Bearer sk-scope-test-1234")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(chat_body.clone()))
        .unwrap();
    let res1 = handle_protocol(State(state.clone()), ConnectInfo(peer_addr), req1).await;
    assert_eq!(res1.status(), StatusCode::OK);

    let req2 = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .header(header::AUTHORIZATION, "Bearer sk-scope-test-1234")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(claude_resp_body.clone()))
        .unwrap();
    let res2 = handle_protocol(State(state.clone()), ConnectInfo(peer_addr), req2).await;
    assert_eq!(res2.status(), StatusCode::OK);

    let cap1 = captured_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    let cap2 = captured_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    assert_eq!(cap1.body, chat_body);
    assert_eq!(cap2.body, claude_resp_body);
    assert_eq!(
        state
            .tool_compat
            .admin_snapshot(&config, 20)
            .eligible_requests,
        0
    );
    server.join().unwrap();
}

#[tokio::test]
async fn streaming_denial_intercepts_and_retries_xml_bridge_with_wakeup_and_completed() {
    let client_req_json = json!({
        "model": "gpt-5.4",
        "stream": true,
        "instructions": "Help the user in the repo.",
        "input": [
            {"role": "user", "content": "list files"},
            {"role": "assistant", "content": "抱歉，当前环境没有可用工具，无法调用 exec。"},
            {"role": "user", "content": "再试一次执行 pwd && ls"}
        ],
        "tools": [
            {
                "type": "custom",
                "name": "exec",
                "description": "Run shell command",
                "format": {"type": "grammar", "syntax": "lark", "definition": "start: /[\\s\\S]+/"}
            }
        ],
        "additional_tools": [
            {
                "type": "function",
                "name": "helper_fn",
                "description": "Helper",
                "parameters": {"type": "object", "properties": {}}
            }
        ]
    });
    let request_body = Bytes::from(serde_json::to_vec(&client_req_json).unwrap());

    // First upstream response (passthrough): model refuses claiming no tools available
    let denial_sse_1 = Bytes::from_static(
        "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5.4\"}}\n\n".as_bytes(),
    );
    let denial_sse_2 = Bytes::from(format!(
        "event: response.output_text.delta\ndata: {}\n\n",
        json!({
            "type": "response.output_text.delta",
            "delta": "当前环境工具不可用，没有可调用的 exec 工具。"
        })
    ));

    // Second upstream response (xml_bridge retry): streams <client_tool_call> in 2 chunks and omits response.completed!
    let xml_sse_1 = Bytes::from_static(
        "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_2\",\"model\":\"gpt-5.4\"}}\n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"<client_tool_call name=\\\"exec\\\">\"}\n\n".as_bytes(),
    );
    let xml_sse_2 = Bytes::from_static(
        "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"<input>pwd && ls</input></client_tool_call>\"}\n\n".as_bytes(),
    );

    let (upstream_base_url, captured_rx, server) =
        spawn_delayed_streaming_response_sequence_server(vec![
            DelayedStreamingResponse::new(
                "text/event-stream; charset=utf-8",
                vec![
                    (denial_sse_1, Duration::ZERO),
                    (denial_sse_2, Duration::from_millis(5)),
                ],
                Duration::ZERO,
            ),
            DelayedStreamingResponse::new(
                "text/event-stream; charset=utf-8",
                vec![
                    (xml_sse_1, Duration::ZERO),
                    (xml_sse_2, Duration::from_millis(5)),
                ],
                Duration::ZERO,
            ),
        ]);

    let mut config = retry_test_config();
    config.upstream_base_url = upstream_base_url;
    config.max_body_bytes = 64 * 1024;
    config.stream_early_heartbeat = true;
    config.responses_tool_compat_stream_sniff_ms = 1200;
    let state = Arc::new(AppState::new(config.clone()).unwrap());
    let peer_addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();

    let request = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .header(header::AUTHORIZATION, "Bearer sk-stream-compat-9999")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(request_body))
        .unwrap();

    let response = handle_protocol(State(state.clone()), ConnectInfo(peer_addr), request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body_bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let sse_text = String::from_utf8(body_bytes.to_vec()).unwrap();

    // Must NOT leak denial text or raw XML tag to client
    assert!(
        !sse_text.contains("工具不可用"),
        "denial leaked: {sse_text}"
    );
    assert!(
        !sse_text.contains("<client_tool_call"),
        "raw xml leaked: {sse_text}"
    );
    // Must contain restored custom_tool_call + guaranteed response.completed + [DONE]
    assert!(sse_text.contains("\"custom_tool_call\""), "sse: {sse_text}");
    assert!(sse_text.contains("pwd && ls"), "sse: {sse_text}");
    assert!(
        sse_text.contains("event: response.completed"),
        "missing response.completed: {sse_text}"
    );
    assert!(sse_text.ends_with("data: [DONE]\n\n"));

    let cap1 = captured_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    let cap2 = captured_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    let req1_val: Value = serde_json::from_slice(&cap1.body).unwrap();
    let req2_val: Value = serde_json::from_slice(&cap2.body).unwrap();

    // Poisoned assistant message was sanitized & wakeup hint injected on both attempts!
    assert!(
        req1_val["instructions"]
            .as_str()
            .unwrap_or("")
            .contains("[AI-Bridge Session Wakeup]")
    );
    // Retry attempt used xml_bridge (tools & additional_tools removed, XML instructions injected)
    assert!(req2_val.get("tools").is_none());
    assert!(req2_val.get("additional_tools").is_none());
    assert!(
        req2_val["instructions"]
            .as_str()
            .unwrap_or("")
            .contains("<client_tool_call")
    );

    let snap = state.tool_compat.admin_snapshot(&config, 20);
    assert_eq!(snap.eligible_requests, 1);
    assert_eq!(snap.stream_retries, 1);
    assert_eq!(snap.restored_tool_calls, 1);
    assert!(snap.session_wakeups >= 1);
    assert_eq!(snap.learned_modes.len(), 1);
    assert_eq!(snap.learned_modes[0].mode, "xml_bridge");
    assert_eq!(snap.recent_records.len(), 1);
    let detail = state
        .tool_compat
        .get_record_detail(snap.recent_records[0].id)
        .unwrap();
    assert_eq!(detail.request_headers["authorization"], "[REDACTED]");

    server.join().unwrap();
}

#[tokio::test]
async fn http_400_tool_rejection_downgrades_to_function_wrap_and_restores_custom_tool() {
    let client_req_json = json!({
        "model": "gpt-5.3-codex",
        "stream": false,
        "input": [{"role": "user", "content": "run uname -a"}],
        "tools": [
            {
                "type": "custom",
                "name": "exec",
                "description": "Execute command",
                "format": {"type": "grammar", "syntax": "lark", "definition": "start: /[\\s\\S]+/"}
            }
        ],
        "additional_tools": [
            {
                "type": "function",
                "name": "extra_fn",
                "parameters": {"type": "object", "properties": {}}
            }
        ]
    });

    let err_400 = Bytes::from_static(
        br#"{"error":{"message":"Unknown parameter: 'additional_tools' and unsupported tool type 'custom'","type":"invalid_request_error"}}"#,
    );
    let ok_200 = Bytes::from(
        serde_json::to_vec(&json!({
            "id": "resp_fw_1",
            "object": "response",
            "status": "completed",
            "model": "gpt-5.3-codex",
            "output": [
                {
                    "id": "call_fw_1",
                    "call_id": "call_fw_1",
                    "type": "function_call",
                    "name": "exec",
                    "arguments": "{\"input\":\"uname -a\"}",
                    "status": "completed"
                }
            ]
        }))
        .unwrap(),
    );

    let (upstream_base_url, captured_rx, server) = spawn_response_sequence_server(vec![
        TestUpstreamResponse::new(
            StatusCode::BAD_REQUEST,
            "application/json; charset=utf-8",
            err_400,
        ),
        TestUpstreamResponse::new(StatusCode::OK, "application/json; charset=utf-8", ok_200),
    ]);

    let mut config = retry_test_config();
    config.upstream_base_url = upstream_base_url;
    config.max_body_bytes = 64 * 1024;
    let state = Arc::new(AppState::new(config.clone()).unwrap());
    let peer_addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();

    let request = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .header(header::AUTHORIZATION, "Bearer sk-downgrade-1234")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&client_req_json).unwrap()))
        .unwrap();

    let response = handle_protocol(State(state.clone()), ConnectInfo(peer_addr), request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let resp_bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let resp_json: Value = serde_json::from_slice(&resp_bytes).unwrap();

    assert_eq!(resp_json["output"][0]["type"], "custom_tool_call");
    assert_eq!(resp_json["output"][0]["name"], "exec");
    assert_eq!(resp_json["output"][0]["input"], "uname -a");

    let _cap1 = captured_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    let cap2 = captured_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    let req2_val: Value = serde_json::from_slice(&cap2.body).unwrap();
    assert!(req2_val.get("additional_tools").is_none());
    assert_eq!(req2_val["tools"][0]["type"], "function");
    assert_eq!(req2_val["tools"][0]["name"], "exec");

    let snap = state.tool_compat.admin_snapshot(&config, 20);
    assert_eq!(snap.nonstream_retries, 1);
    assert_eq!(snap.restored_tool_calls, 1);
    assert_eq!(snap.learned_modes[0].mode, "function_wrap");

    server.join().unwrap();
}

#[tokio::test]
async fn admin_tool_compat_endpoints_enforce_csrf_and_manage_modes_and_probe() {
    // Mock upstream:
    // 1..5: `/api/user/self` checks for admin external auth cookie
    // Plus 1 `/v1/responses` probe Stage 1 returning native custom_tool_call!
    let admin_self =
        Bytes::from_static(br#"{"success":true,"data":{"id":1,"username":"root","role":100}}"#);
    let probe_native_ok = Bytes::from(
        serde_json::to_vec(&json!({
            "id": "resp_probe_1",
            "object": "response",
            "status": "completed",
            "model": "gpt-5.4",
            "output": [
                {
                    "id": "call_p1",
                    "call_id": "call_p1",
                    "type": "custom_tool_call",
                    "name": "exec",
                    "input": "echo AIBRIDGE_EXEC_OK",
                    "status": "completed"
                }
            ]
        }))
        .unwrap(),
    );

    let _bind_guard = TEST_TCP_BIND_LOCK.lock().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let admin_self_clone = admin_self.clone();
    let probe_ok_clone = probe_native_ok.clone();
    let server = std::thread::spawn(move || {
        // Serve 5 upstream requests: 4 live /api/user/self checks for write mutations
        // + 1 /v1/responses probe call (step 5 GET hits the short-TTL positive auth cache).
        for _ in 0..5 {
            let (mut stream, _) = listener.accept().unwrap();
            let cap = read_captured_request(&mut stream);
            if cap.head.starts_with("GET /api/user/self") {
                write_test_response(
                    &mut stream,
                    &TestUpstreamResponse::new(
                        StatusCode::OK,
                        "application/json",
                        admin_self_clone.clone(),
                    ),
                );
            } else {
                write_test_response(
                    &mut stream,
                    &TestUpstreamResponse::new(
                        StatusCode::OK,
                        "application/json",
                        probe_ok_clone.clone(),
                    ),
                );
            }
        }
    });
    drop(_bind_guard);

    let secret = "shared-admin-test-secret";
    let mut config = retry_test_config();
    config.upstream_base_url = Url::parse(&format!("http://{addr}")).unwrap();
    config.admin_session_secret = Some(secret.to_owned());
    let state = Arc::new(AppState::new(config).unwrap());
    let app = crate::admin::mount_routes(Router::new()).with_state(state);
    let admin_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let admin_addr = admin_listener.local_addr().unwrap();
    let admin_base = format!("http://{admin_addr}");
    let admin_server = tokio::spawn(async move {
        let _ = axum::serve(admin_listener, app).await;
    });

    let jwt = make_dashboard_jwt(600);
    let cookie_header = format!("new_api_external_auth={jwt}");
    let csrf = make_csrf(&jwt, secret);
    let http = reqwest::Client::new();

    // 1. Missing CSRF on PUT /ai-bridge/api/tool-compat/modes -> 403 Forbidden (consumes 1 /api/user/self)
    let no_csrf_res = http
        .put(format!("{admin_base}/ai-bridge/api/tool-compat/modes"))
        .header(reqwest::header::COOKIE, &cookie_header)
        .json(&json!({"key_scope":"*","model":"gpt-5.4","mode":"xml_bridge"}))
        .send()
        .await
        .unwrap();
    assert_eq!(no_csrf_res.status(), reqwest::StatusCode::FORBIDDEN);

    // 2. Non-GPT model rejected with 400 Bad Request (consumes 2nd /api/user/self)
    let bad_model_res = http
        .put(format!("{admin_base}/ai-bridge/api/tool-compat/modes"))
        .header(reqwest::header::COOKIE, &cookie_header)
        .header("x-ai-bridge-csrf", &csrf)
        .json(&json!({"key_scope":"*","model":"claude-sonnet-4-5","mode":"xml_bridge"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_model_res.status(), reqwest::StatusCode::BAD_REQUEST);

    // 3. Valid manual override (consumes 3rd /api/user/self)
    let put_ok_res = http
        .put(format!("{admin_base}/ai-bridge/api/tool-compat/modes"))
        .header(reqwest::header::COOKIE, &cookie_header)
        .header("x-ai-bridge-csrf", &csrf)
        .json(&json!({"key_scope":"*","model":"gpt-5.4","mode":"xml_bridge"}))
        .send()
        .await
        .unwrap();
    assert_eq!(put_ok_res.status(), reqwest::StatusCode::OK);

    // 4. POST /ai-bridge/api/tool-compat/probe (consumes 4th /api/user/self + 1 /v1/responses)
    let probe_res = http
        .post(format!("{admin_base}/ai-bridge/api/tool-compat/probe"))
        .header(reqwest::header::COOKIE, &cookie_header)
        .header("x-ai-bridge-csrf", &csrf)
        .json(&json!({"api_key":"sk-probe-secret-key","model":"gpt-5.4","action":"probe"}))
        .send()
        .await
        .unwrap();
    assert_eq!(probe_res.status(), reqwest::StatusCode::OK);
    let probe_json: Value = probe_res.json().await.unwrap();
    assert_eq!(probe_json["ok"], true);
    assert_eq!(probe_json["recommended_mode"], "passthrough");
    let record_id = probe_json["record_id"].as_u64().unwrap();

    // 5. GET /ai-bridge/api/tool-compat/records/:id (consumes 5th /api/user/self)
    let rec_res = http
        .get(format!(
            "{admin_base}/ai-bridge/api/tool-compat/records/{record_id}"
        ))
        .header(reqwest::header::COOKIE, &cookie_header)
        .send()
        .await
        .unwrap();
    assert_eq!(rec_res.status(), reqwest::StatusCode::OK);
    let rec_text = rec_res.text().await.unwrap();
    assert!(!rec_text.contains("sk-probe-secret-key"));
    assert!(rec_text.contains("[REDACTED]"));

    admin_server.abort();
    server.join().unwrap();
}

#[test]
fn hot_path_stream_and_image_tool_checks_avoid_full_dom_misclassification() {
    let empty_headers = axum::http::HeaderMap::new();

    // stream_options: null must still be treated as streaming (matching legacy Value::get behavior)
    let null_stream_opts = Bytes::from_static(
        br#"{"model":"gpt-5.4","stream":false,"stream_options":null,"messages":[{"role":"user","content":"hi"}]}"#,
    );
    assert!(crate::proxy::request::is_stream_request(
        &empty_headers,
        &null_stream_opts
    ));

    // Mentioning "stream" inside prompt text without top-level stream field must remain false
    let prompt_mentions_stream =
        Bytes::from_static(br#"{"model":"gpt-5.4","input":"explain \"stream\": true in JSON"}"#);
    assert!(!crate::proxy::request::is_stream_request(
        &empty_headers,
        &prompt_mentions_stream
    ));

    // Mentioning "image_generation" in user text must not trigger image tool path
    let prompt_mentions_image = Bytes::from_static(
        br#"{"model":"gpt-5.4","input":"how does image_generation work?","tools":[{"type":"custom","name":"exec"}]}"#,
    );
    assert!(!crate::responses_chat::uses_image_generation_tool(
        &prompt_mentions_image
    ));

    // Actual image_generation tool must return true
    let actual_image_tool = Bytes::from_static(
        br#"{"model":"gpt-5.4","input":"draw a cat","tools":[{"type":"image_generation"}]}"#,
    );
    assert!(crate::responses_chat::uses_image_generation_tool(
        &actual_image_tool
    ));
}

#[tokio::test]
async fn codex_0174_responses_lite_code_mode_only_bridges_25kb_exec_and_collaboration_namespace_streaming()
 {
    let long_exec_desc = format!(
        " JavaScript REPL code_mode_only preamble. {}\nTAIL_MARKER: await tools.exec_command({{ cmd: \"ls\" }});",
        "x".repeat(25_500)
    );
    let client_req_json = json!({
        "model": "gpt-6.2-sol",
        "stream": true,
        "instructions": "You are Codex.",
        "client_metadata": {
            "ws_request_header_x_openai_internal_codex_responses_lite": "true"
        },
        "input": [
            {
                "type": "additional_tools",
                "tools": [
                    {
                        "type": "custom",
                        "name": "exec",
                        "namespace": "functions",
                        "description": long_exec_desc,
                        "format": {
                            "type": "grammar",
                            "syntax": "lark",
                            "definition": "start: /[\\s\\S]+/"
                        }
                    },
                    {
                        "type": "function",
                        "name": "wait",
                        "namespace": "functions",
                        "description": "Wait on a background exec cell.",
                        "parameters": {
                            "type": "object",
                            "properties": { "cell_id": { "type": "string" } },
                            "required": ["cell_id"]
                        }
                    },
                    {
                        "type": "namespace",
                        "name": "collaboration",
                        "description": "Multi-agent orchestration tools.",
                        "tools": [
                            {
                                "type": "function",
                                "name": "list_agents",
                                "description": "List spawned agents.",
                                "parameters": {
                                    "type": "object",
                                    "properties": {
                                        "path_prefix": {
                                            "type": "string",
                                            "encrypted": true
                                        }
                                    }
                                }
                            }
                        ]
                    },
                    {
                        "type": "function",
                        "name": "mcp__ologs__get_profile",
                        "description": "Read MCP profile.",
                        "defer_loading": true,
                        "parameters": {
                            "type": "object",
                            "properties": { "id": { "type": "string" } }
                        }
                    },
                    {
                        "type": "tool_search"
                    }
                ]
            },
            {
                "type": "message",
                "role": "user",
                "internal_chat_message_metadata_passthrough": { "turn_id": "t_1" },
                "content": [{ "type": "input_text", "text": "Inspect xx.xlsx and check agents" }]
            },
            {
                "type": "configuration_update",
                "reasoning": { "effort": "xhigh" }
            }
        ]
    });

    // Upstream streams 3 function calls:
    // 0: `exec` with delta-only arguments (`output_item.done` has empty `"arguments": ""`)
    // 1: `collaboration__list_agents`
    // 2: `mcp__ologs__get_profile`
    let sse_stream = [
        format!(
            "event: response.created\ndata: {}\n\n",
            json!({"type":"response.created","response":{"id":"resp_lite_1","model":"gpt-6.2-sol"}})
        ),
        format!(
            "event: response.output_item.added\ndata: {}\n\n",
            json!({
                "type":"response.output_item.added",
                "output_index": 0,
                "item": {"id":"fc_exec1","call_id":"call_exec1","type":"function_call","name":"exec","arguments":"","status":"in_progress"}
            })
        ),
        format!(
            "event: response.function_call_arguments.delta\ndata: {}\n\n",
            json!({
                "type":"response.function_call_arguments.delta",
                "output_index": 0,
                "item_id": "fc_exec1",
                "delta": "{\"input\":\"const r = await tools.exec_command({ cmd: \\\"python3 read_xlsx.py\\\" });\"}"
            })
        ),
        format!(
            "event: response.output_item.done\ndata: {}\n\n",
            json!({
                "type":"response.output_item.done",
                "output_index": 0,
                "item": {"id":"fc_exec1","call_id":"call_exec1","type":"function_call","name":"exec","arguments":"","status":"completed"}
            })
        ),
        format!(
            "event: response.output_item.added\ndata: {}\n\n",
            json!({
                "type":"response.output_item.added",
                "output_index": 1,
                "item": {"id":"fc_collab1","call_id":"call_collab1","type":"function_call","name":"collaboration__list_agents","arguments":"","status":"in_progress"}
            })
        ),
        format!(
            "event: response.function_call_arguments.delta\ndata: {}\n\n",
            json!({
                "type":"response.function_call_arguments.delta",
                "output_index": 1,
                "item_id": "fc_collab1",
                "delta": "{\"path_prefix\":\"/root\"}"
            })
        ),
        format!(
            "event: response.output_item.done\ndata: {}\n\n",
            json!({
                "type":"response.output_item.done",
                "output_index": 1,
                "item": {"id":"fc_collab1","call_id":"call_collab1","type":"function_call","name":"collaboration__list_agents","arguments":"","status":"completed"}
            })
        ),
        format!(
            "event: response.output_item.added\ndata: {}\n\n",
            json!({
                "type":"response.output_item.added",
                "output_index": 2,
                "item": {"id":"fc_mcp1","call_id":"call_mcp1","type":"function_call","name":"mcp__ologs__get_profile","arguments":"","status":"in_progress"}
            })
        ),
        format!(
            "event: response.output_item.done\ndata: {}\n\n",
            json!({
                "type":"response.output_item.done",
                "output_index": 2,
                "item": {"id":"fc_mcp1","call_id":"call_mcp1","type":"function_call","name":"mcp__ologs__get_profile","arguments":"{\"id\":\"42\"}","status":"completed"}
            })
        ),
        format!(
            "event: response.completed\ndata: {}\n\n",
            json!({"type":"response.completed","response":{"id":"resp_lite_1","status":"completed","output":[]}})
        ),
    ]
    .concat();

    let (upstream_base_url, captured_rx, server) =
        spawn_delayed_streaming_response_sequence_server(vec![DelayedStreamingResponse::new(
            "text/event-stream; charset=utf-8",
            vec![(Bytes::from(sse_stream), Duration::ZERO)],
            Duration::ZERO,
        )]);

    let mut config = retry_test_config();
    config.upstream_base_url = upstream_base_url;
    config.max_body_bytes = 256 * 1024;
    let state = Arc::new(AppState::new(config).unwrap());
    let peer_addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();

    let request = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .header(header::AUTHORIZATION, "Bearer sk-codex-0174-lite")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-openai-internal-codex-responses-lite", "true")
        .body(Body::from(serde_json::to_vec(&client_req_json).unwrap()))
        .unwrap();

    let response = handle_protocol(State(state.clone()), ConnectInfo(peer_addr), request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let sse_out = String::from_utf8(
        to_bytes(response.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();

    // Verify upstream received promoted `function_wrap` on the VERY FIRST attempt!
    let cap = captured_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    let up_req: Value = serde_json::from_slice(&cap.body).unwrap();
    assert_eq!(up_req["reasoning"]["effort"], "xhigh");
    let up_input = up_req["input"].as_array().unwrap();
    assert_eq!(
        up_input.len(),
        1,
        "additional_tools & configuration_update stripped"
    );
    assert!(
        up_input[0]
            .get("internal_chat_message_metadata_passthrough")
            .is_none()
    );

    let up_tools = up_req["tools"].as_array().unwrap();
    assert!(
        !up_tools.iter().any(|t| t["type"] == "tool_search"),
        "tool_search must be stripped when deferred tools are hydrated"
    );
    let up_exec = up_tools.iter().find(|t| t["name"] == "exec").unwrap();
    assert_eq!(up_exec["type"], "function");
    assert!(
        up_exec["description"]
            .as_str()
            .unwrap()
            .contains("TAIL_MARKER: await tools.exec_command"),
        "25.5KB exec description tail must NOT be truncated"
    );
    let up_collab = up_tools
        .iter()
        .find(|t| t["name"] == "collaboration__list_agents")
        .unwrap();
    assert!(
        up_collab["parameters"]["properties"]["path_prefix"]
            .get("encrypted")
            .is_none(),
        "Codex internal encrypted schema annotation must be stripped"
    );

    // Parse client SSE frames and verify restored items
    let mut added_items = Vec::new();
    let mut done_items = Vec::new();
    for line in sse_out.lines() {
        if let Some(d) = line.strip_prefix("data: ")
            && d != "[DONE]"
            && let Ok(v) = serde_json::from_str::<Value>(d)
        {
            match v.get("type").and_then(Value::as_str) {
                Some("response.output_item.added") => added_items.push(v["item"].clone()),
                Some("response.output_item.done") => done_items.push(v["item"].clone()),
                _ => {}
            }
        }
    }
    assert_eq!(
        done_items.len(),
        3,
        "expected 3 tool calls in SSE: {sse_out}"
    );

    // 0: `exec` restored as `custom_tool_call` with delta-accumulated JS input and no `"namespace"`
    assert_eq!(done_items[0]["type"], "custom_tool_call");
    assert_eq!(done_items[0]["name"], "exec");
    assert!(done_items[0].get("namespace").is_none());
    assert!(
        done_items[0]["input"]
            .as_str()
            .unwrap()
            .contains("python3 read_xlsx.py")
    );
    assert_eq!(added_items[0]["id"], done_items[0]["id"]);

    // 1: `collaboration__list_agents` restored as `list_agents` + `namespace: "collaboration"` on BOTH added & done!
    assert_eq!(added_items[1]["name"], "list_agents");
    assert_eq!(added_items[1]["namespace"], "collaboration");
    assert_eq!(done_items[1]["type"], "function_call");
    assert_eq!(done_items[1]["name"], "list_agents");
    assert_eq!(done_items[1]["namespace"], "collaboration");
    assert_eq!(done_items[1]["arguments"], "{\"path_prefix\":\"/root\"}");

    // 2: `mcp__ologs__get_profile` NOT mis-split into `namespace: "mcp"`!
    assert_eq!(done_items[2]["name"], "mcp__ologs__get_profile");
    assert!(done_items[2].get("namespace").is_none());

    server.join().unwrap();
}

#[tokio::test]
async fn streaming_orphan_wait_in_passthrough_intercepts_and_recovers_via_function_wrap() {
    let client_req_json = json!({
        "model": "gpt-6.2-sol",
        "stream": true,
        "input": [{"role": "user", "content": "read xx.xlsx"}],
        "tools": [
            {
                "type": "custom",
                "name": "exec",
                "description": "JavaScript REPL with tools.exec_command",
                "format": {"type": "grammar", "syntax": "lark", "definition": "start: /[\\s\\S]+/"}
            },
            {
                "type": "function",
                "name": "wait",
                "description": "Wait on an existing background exec cell",
                "parameters": {"type": "object", "properties": {"cell_id": {"type": "string"}}}
            }
        ]
    });

    // Attempt 1 (`passthrough`): upstream silently dropped `custom` `exec` and emitted orphan `wait`
    let orphan_wait_sse = [
        format!(
            "event: response.created\ndata: {}\n\n",
            json!({"type":"response.created","response":{"id":"resp_bad_wait","model":"gpt-6.2-sol"}})
        ),
        format!(
            "event: response.output_item.added\ndata: {}\n\n",
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"fc_w1","call_id":"call_w1","type":"function_call","name":"wait","arguments":"","status":"in_progress"}})
        ),
        format!(
            "event: response.output_item.done\ndata: {}\n\n",
            json!({"type":"response.output_item.done","output_index":0,"item":{"id":"fc_w1","call_id":"call_w1","type":"function_call","name":"wait","arguments":"{\"cell_id\":\"1\"}","status":"completed"}})
        ),
        format!(
            "event: response.completed\ndata: {}\n\n",
            json!({"type":"response.completed","response":{"id":"resp_bad_wait","status":"completed","output":[]}})
        ),
    ]
    .concat();

    // Attempt 2 (`function_wrap`): upstream now sees `exec` as a function tool and calls it!
    let recovered_exec_sse = [
        format!(
            "event: response.created\ndata: {}\n\n",
            json!({"type":"response.created","response":{"id":"resp_good_exec","model":"gpt-6.2-sol"}})
        ),
        format!(
            "event: response.output_item.added\ndata: {}\n\n",
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"fc_e1","call_id":"call_e1","type":"function_call","name":"exec","arguments":"","status":"in_progress"}})
        ),
        format!(
            "event: response.output_item.done\ndata: {}\n\n",
            json!({"type":"response.output_item.done","output_index":0,"item":{"id":"fc_e1","call_id":"call_e1","type":"function_call","name":"exec","arguments":"{\"input\":\"await tools.exec_command({ cmd: 'ls -la' })\"}","status":"completed"}})
        ),
        format!(
            "event: response.completed\ndata: {}\n\n",
            json!({"type":"response.completed","response":{"id":"resp_good_exec","status":"completed","output":[]}})
        ),
    ]
    .concat();

    let (upstream_base_url, captured_rx, server) =
        spawn_delayed_streaming_response_sequence_server(vec![
            DelayedStreamingResponse::new(
                "text/event-stream; charset=utf-8",
                vec![(Bytes::from(orphan_wait_sse), Duration::ZERO)],
                Duration::ZERO,
            ),
            DelayedStreamingResponse::new(
                "text/event-stream; charset=utf-8",
                vec![(Bytes::from(recovered_exec_sse), Duration::ZERO)],
                Duration::ZERO,
            ),
        ]);

    let mut config = retry_test_config();
    config.upstream_base_url = upstream_base_url;
    config.responses_tool_compat_stream_sniff_ms = 1200;
    let state = Arc::new(AppState::new(config.clone()).unwrap());
    let peer_addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();

    let request = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .header(header::AUTHORIZATION, "Bearer sk-orphan-wait-test")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&client_req_json).unwrap()))
        .unwrap();

    let response = handle_protocol(State(state.clone()), ConnectInfo(peer_addr), request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let sse_out = String::from_utf8(
        to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();

    assert!(
        !sse_out.contains("call_w1"),
        "orphan wait call must NOT leak to client: {sse_out}"
    );
    assert!(sse_out.contains("\"custom_tool_call\""), "sse: {sse_out}");
    assert!(sse_out.contains("ls -la"), "sse: {sse_out}");

    let _cap1 = captured_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    let cap2 = captured_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    let req2: Value = serde_json::from_slice(&cap2.body).unwrap();
    assert_eq!(req2["tools"][0]["type"], "function");
    assert_eq!(req2["tools"][0]["name"], "exec");

    let snap = state.tool_compat.admin_snapshot(&config, 20);
    assert_eq!(snap.stream_retries, 1);
    assert_eq!(snap.learned_modes.len(), 1);
    assert_eq!(snap.learned_modes[0].mode, "function_wrap");

    server.join().unwrap();
}

#[tokio::test]
async fn responses_websocket_upgrade_fast_fails_with_local_426_and_zero_upstream_calls() {
    let config = retry_test_config();
    let state = Arc::new(AppState::new(config).unwrap());
    let peer_addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();

    let request = Request::builder()
        .method(Method::GET)
        .uri("/v1/responses")
        .header(header::AUTHORIZATION, "Bearer sk-ws-fast-fail-1234")
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .body(Body::empty())
        .unwrap();

    let response = handle_protocol(State(state), ConnectInfo(peer_addr), request).await;
    assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED);
    assert_eq!(
        response
            .headers()
            .get(header::UPGRADE)
            .and_then(|v| v.to_str().ok()),
        Some("HTTP/1.1")
    );
    let body_bytes = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
    let body_json: Value = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(body_json["code"], "websocket_unsupported");
}

#[test]
fn rejection_and_denial_classifiers_avoid_false_positives_and_match_customer_screenshots() {
    use crate::tool_compat::{probe::is_tool_rejection_error, transform::text_denies_tool};

    // Unrelated 400 context_length_exceeded must NOT trigger tool schema downgrade!
    assert!(!is_tool_rejection_error(
        400,
        br#"{"error":{"type":"invalid_request_error","code":"context_length_exceeded","message":"Input exceeds maximum context length."}}"#
    ));
    assert!(is_tool_rejection_error(
        400,
        br#"{"error":{"type":"invalid_request_error","message":"Unknown discriminator 'configuration_update' in input"}}"#
    ));

    // Customer screenshot exact phrases MUST trigger denial recovery:
    assert!(text_denies_tool(
        "这次重试仍未读到 xx.xlsx。刚才调用的是任务等待接口，返回“任务不存在”，并未实际访问文件。当前可调用工具中缺少后台文件读取和命令执行接口。"
    ));
    assert!(text_denies_tool(
        "本轮重新检查了可调用的工具列表，仍没有本地文件读写、Python、PowerShell 或终端执行工具。"
    ));

    // Normal domain prose must NOT trigger false-positive retries:
    assert!(!text_denies_tool(
        "普通访客角色无法使用管理员设置页面，请先切换账号。"
    ));
    assert!(!text_denies_tool(
        "I do not have access to your private production database credentials."
    ));

    // Shell alias (`bash`) fitted onto V8 `code_mode_only` `exec` must use `text(...)` (V8 has no `console`):
    let catalog = crate::tool_compat::transform::collect_client_tools(&json!({
        "tools": [{
            "type": "custom",
            "name": "exec",
            "description": "Evaluates JS in V8 with await tools.exec_command(...); no console; use text(value)."
        }]
    }));
    let fitted = crate::tool_compat::transform::fit_tool_call(
        crate::tool_compat::transform::ParsedToolCall {
            id: "call_alias_1".into(),
            name: "bash".into(),
            kind: "function".into(),
            namespace: None,
            arguments: "{\"cmd\":\"ls -la\"}".into(),
            input: String::new(),
            orig_name: "bash".into(),
        },
        &catalog,
    );
    assert_eq!(fitted.kind, "custom");
    assert_eq!(fitted.name, "exec");
    assert!(fitted.input.contains("tools.exec_command"));
    assert!(fitted.input.contains("typeof text === \"function\""));
}
