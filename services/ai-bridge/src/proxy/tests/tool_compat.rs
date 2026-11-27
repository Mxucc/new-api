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

    assert!(!is_gpt_text_model("claude-sonnet-4-5"));
    assert!(!is_gpt_text_model("gemini-2.5-pro"));
    assert!(!is_gpt_text_model("deepseek-r1"));
    assert!(!is_gpt_text_model("o3-mini"));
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
async fn async_background_scan_learns_mode_without_blocking_normal_greeting() {
    let greeting_resp = Bytes::from(
        serde_json::to_vec(&json!({
            "id": "resp_hi",
            "object": "response",
            "status": "completed",
            "model": "gpt-5.4",
            "output": [
                {
                    "id": "msg_hi",
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "你好！请问有什么可以帮您？"}]
                }
            ]
        }))
        .unwrap(),
    );
    // Async probe Stage 1 (passthrough): denies tools
    let probe_s1_denial = Bytes::from(
        serde_json::to_vec(&json!({
            "id": "resp_p1",
            "object": "response",
            "status": "completed",
            "model": "gpt-5.4",
            "output": [
                {
                    "id": "msg_p1",
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "当前没有可用工具。"}]
                }
            ]
        }))
        .unwrap(),
    );
    // Async probe Stage 3 (function_wrap, since Stage 2 flatten is skipped on HTTP 200!): calls exec
    let probe_s3_ok = Bytes::from(
        serde_json::to_vec(&json!({
            "id": "resp_p3",
            "object": "response",
            "status": "completed",
            "model": "gpt-5.4",
            "output": [
                {
                    "id": "call_p3",
                    "call_id": "call_p3",
                    "type": "function_call",
                    "name": "exec",
                    "arguments": "{\"input\":\"echo AIBRIDGE_ASYNC_PROBE\"}",
                    "status": "completed"
                }
            ]
        }))
        .unwrap(),
    );

    let (upstream_base_url, captured_rx, server) = {
        let _bind_guard = TEST_TCP_BIND_LOCK.lock().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let seq = vec![greeting_resp, probe_s1_denial, probe_s3_ok];
        let handle = std::thread::spawn(move || {
            for body in seq {
                let (mut stream, _) = listener.accept().unwrap();
                tx.send(read_captured_request(&mut stream)).unwrap();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                use std::io::Write as _;
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(&body).unwrap();
                stream.flush().unwrap();
            }
        });
        (Url::parse(&format!("http://{addr}")).unwrap(), rx, handle)
    };

    let mut config = retry_test_config();
    config.upstream_base_url = upstream_base_url;
    config.max_body_bytes = 64 * 1024;
    config.responses_tool_compat_async_scan = true;
    let state = Arc::new(AppState::new(config.clone()).unwrap());
    let peer_addr: SocketAddr = "127.0.0.1:12345".parse().unwrap();

    let client_req = json!({
        "model": "gpt-5.4",
        "stream": false,
        "input": [{"role": "user", "content": "你好"}],
        "tools": [
            {
                "type": "custom",
                "name": "exec",
                "format": {"type": "grammar", "syntax": "lark", "definition": "start: /[\\s\\S]+/"}
            }
        ]
    });
    let request = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .header(header::AUTHORIZATION, "Bearer sk-async-scan-8888")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&client_req).unwrap()))
        .unwrap();

    let response = handle_protocol(State(state.clone()), ConnectInfo(peer_addr), request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let resp_bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let resp_val: Value = serde_json::from_slice(&resp_bytes).unwrap();
    assert_eq!(
        resp_val["output"][0]["content"][0]["text"],
        "你好！请问有什么可以帮您？"
    );

    // Wait asynchronously so the current-thread tokio runtime schedules the spawned background scan
    let mut captured_all = Vec::new();
    for _ in 0..200 {
        while let Ok(req) = captured_rx.try_recv() {
            captured_all.push(req);
        }
        if captured_all.len() >= 3
            && !state
                .tool_compat
                .admin_snapshot(&config, 10)
                .learned_modes
                .is_empty()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(captured_all.len(), 3);
    server.join().unwrap();

    let snap = state.tool_compat.admin_snapshot(&config, 10);
    assert_eq!(snap.async_scans, 1);
    assert_eq!(snap.learned_modes.len(), 1);
    assert_eq!(snap.learned_modes[0].mode, "function_wrap");
    assert_eq!(snap.learned_modes[0].source, "async_scan");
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
        // Serve up to 6 requests dynamically based on path
        for _ in 0..6 {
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
