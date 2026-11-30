//! `stream/mod.rs` 流式 SSE 翻译状态机的单元测试。

use super::*;

/// 收集所有 SSE 事件的 type。
fn event_types(sse: &str) -> Vec<String> {
    sse.lines()
        .filter_map(|l| l.strip_prefix("event: "))
        .map(|s| s.to_string())
        .collect()
}

fn last_event_json(sse: &str, wanted: &str) -> Value {
    let mut found = json!(null);
    let mut current_event = String::new();
    let mut current_data = String::new();
    for line in sse.lines() {
        if let Some(ev) = line.strip_prefix("event: ") {
            current_event = ev.to_string();
            current_data.clear();
        } else if let Some(data) = line.strip_prefix("data: ") {
            current_data.push_str(data);
            if current_event == wanted {
                if let Ok(v) = serde_json::from_str::<Value>(&current_data) {
                    found = v;
                }
            }
        }
    }
    found
}

#[test]
fn plain_text_stream_emits_expected_events() {
    let mut sse = ResponsesSse::with_echo("test-model", &json!({}));
    let mut collected = String::new();
    collected.push_str(&sse.feed(&json!({
            "choices": [{ "index": 0, "delta": { "role": "assistant", "content": "" }, "finish_reason": null }]
        })));
    collected.push_str(&sse.feed(&json!({
        "choices": [{ "index": 0, "delta": { "content": "Hel" }, "finish_reason": null }]
    })));
    collected.push_str(&sse.feed(&json!({
        "choices": [{ "index": 0, "delta": { "content": "lo" }, "finish_reason": null }]
    })));
    collected.push_str(&sse.feed(&json!({
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
    })));
    let (finish_sse, (resp_id, history, _response)) = sse.finish();
    collected.push_str(&finish_sse);

    let types = event_types(&collected);
    assert!(types.contains(&"response.created".to_string()));
    assert!(types.contains(&"response.output_item.added".to_string()));
    assert!(types.contains(&"response.content_part.added".to_string()));
    assert_eq!(
        types
            .iter()
            .filter(|t| t.as_str() == "response.output_text.delta")
            .count(),
        2
    );
    assert!(types.contains(&"response.output_text.done".to_string()));
    assert!(types.contains(&"response.content_part.done".to_string()));
    assert!(types.contains(&"response.output_item.done".to_string()));
    assert!(types.contains(&"response.completed".to_string()));

    let completed = last_event_json(&collected, "response.completed");
    assert_eq!(completed["response"]["status"], "completed");
    let msg = &completed["response"]["output"][0];
    assert_eq!(msg["type"], "message");
    assert_eq!(msg["content"][0]["text"], "Hello");
    assert_eq!(completed["response"]["output_text"], "Hello");
    assert_eq!(completed["response"]["usage"]["input_tokens"], 0);

    assert!(!resp_id.is_empty());
    assert_eq!(history[0]["role"], "assistant");
    assert_eq!(history[0]["content"], "Hello");
}

#[test]
fn reasoning_and_tool_call_stream() {
    let mut sse = ResponsesSse::with_echo("test-model", &json!({}));
    let mut collected = String::new();
    // 推理内容 + 工具调用首帧（带 id/name）
    collected.push_str(&sse.feed(&json!({
            "choices": [{ "index": 0, "delta": { "role": "assistant", "reasoning_content": "think" }, "finish_reason": null }]
        })));
    collected.push_str(&sse.feed(&json!({
        "choices": [{ "index": 0, "delta": { "reasoning_content": "ing" }, "finish_reason": null }]
    })));
    collected.push_str(&sse.feed(&json!({
            "choices": [{ "index": 0, "delta": {
                "tool_calls": [{ "index": 0, "id": "call_1", "type": "function", "function": { "name": "f", "arguments": "{\"a\":" } }]
            }, "finish_reason": null }]
        })));
    collected.push_str(&sse.feed(&json!({
        "choices": [{ "index": 0, "delta": {
            "tool_calls": [{ "index": 0, "function": { "arguments": "1}" } }]
        }, "finish_reason": null }]
    })));
    collected.push_str(&sse.feed(&json!({
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
    })));
    let (finish_sse, (_, history, _response)) = sse.finish();
    collected.push_str(&finish_sse);

    let types = event_types(&collected);
    assert!(types.contains(&"response.reasoning_summary_part.added".to_string()));
    assert!(types.contains(&"response.reasoning_summary_text.delta".to_string()));
    assert!(types.contains(&"response.function_call_arguments.delta".to_string()));
    assert!(types.contains(&"response.function_call_arguments.done".to_string()));
    assert!(types.contains(&"response.reasoning.done".to_string()));

    let completed = last_event_json(&collected, "response.completed");
    let output = completed["response"]["output"].as_array().unwrap();
    let types_out: Vec<&str> = output.iter().filter_map(|o| o["type"].as_str()).collect();
    assert_eq!(types_out, vec!["reasoning", "function_call"]);
    assert_eq!(output[0]["summary"][0]["text"], "thinking");
    assert_eq!(output[1]["call_id"], "call_1");
    assert_eq!(output[1]["arguments"], "{\"a\":1}");

    // previous_response_id 历史：assistant 消息带 tool_calls
    assert_eq!(history.len(), 1);
    assert_eq!(
        history[0]["tool_calls"][0]["function"]["arguments"],
        "{\"a\":1}"
    );
}

#[test]
fn finish_without_any_chunk_still_emits_created() {
    let sse = ResponsesSse::with_echo("m", &json!({}));
    let (out, (_resp_id, history, _response)) = sse.finish();
    assert!(out.contains("response.created"));
    assert!(out.contains("response.incomplete"));
    assert!(!out.contains("response.completed"));
    assert!(history.is_empty());
}

/// 上游流中途结束（从未给出 finish_reason）时，收尾必须下发
/// response.incomplete（reason=interrupted）而不是 response.completed，
/// 让客户端感知输出不完整，而不是把半截输出当成正常 stop。
#[test]
fn stream_without_finish_reason_emits_incomplete_interrupted() {
    let mut sse = ResponsesSse::with_echo("m", &json!({}));
    let mut collected = String::new();
    // 只吐出部分推理内容，然后流直接 EOF（无 finish_reason）
    collected.push_str(&sse.feed(&json!({
            "choices": [{ "index": 0, "delta": { "role": "assistant", "reasoning_content": "half" }, "finish_reason": null }]
        })));
    collected.push_str(&sse.feed(&json!({
            "choices": [{ "index": 0, "delta": { "reasoning_content": "-thought" }, "finish_reason": null }]
        })));
    let (finish_sse, (_, _, response)) = sse.finish();
    collected.push_str(&finish_sse);

    assert!(!collected.contains("response.completed"));
    let incomplete = last_event_json(&collected, "response.incomplete");
    assert_eq!(incomplete["response"]["status"], "incomplete");
    assert_eq!(
        incomplete["response"]["incomplete_details"]["reason"],
        "interrupted"
    );
    // 半截推理内容仍应保留（客户端据此可重试或提示）
    let output = incomplete["response"]["output"].as_array().unwrap();
    assert_eq!(output[0]["type"], "reasoning");
    assert_eq!(output[0]["summary"][0]["text"], "half-thought");
    assert_eq!(response["status"], "incomplete");
}

/// 上游显式以 finish_reason=length 截断时，标记为 incomplete/max_output_tokens
/// （对应真实 Responses API 的 max_output_tokens 截断语义）。
#[test]
fn stream_with_length_finish_emits_incomplete_max_output_tokens() {
    let mut sse = ResponsesSse::with_echo("m", &json!({}));
    let mut collected = String::new();
    collected.push_str(&sse.feed(&json!({
            "choices": [{ "index": 0, "delta": { "role": "assistant", "content": "partial" }, "finish_reason": null }]
        })));
    collected.push_str(&sse.feed(&json!({
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "length" }]
    })));
    let (finish_sse, (_, _, _response)) = sse.finish();
    collected.push_str(&finish_sse);

    assert!(!collected.contains("response.completed"));
    let incomplete = last_event_json(&collected, "response.incomplete");
    assert_eq!(incomplete["response"]["status"], "incomplete");
    assert_eq!(
        incomplete["response"]["incomplete_details"]["reason"],
        "max_output_tokens"
    );
    assert_eq!(incomplete["response"]["output_text"], "partial");
}

/// 回归：alias 内所有 key 都因可重试状态（429）失败时，流尾必须 yield 一个
/// SSE error 事件，而不是以 HTTP 200 空流静默结束——空流会让客户端把限流
/// 误判成传输截断（TRANSPORT）并反复重试。
#[tokio::test]
async fn all_keys_429_ends_with_error_event_not_empty_stream() {
    use crate::app::AppState;
    use crate::config::{KeyRef, ModelAlias, RetryPolicy, Settings};
    use axum::body::to_bytes;
    use axum::routing::post;
    use axum::{Json, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    // 本地 mock 上游：无论收到什么请求都回 429（无 retry-after 头，key 不冻结）。
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_for_server = hits.clone();
    let app = Router::new().route(
            "/chat/completions",
            post(move || {
                let hits = hits_for_server.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (
                        axum::http::StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({
                            "error": {
                                "message": "Requests are too frequent. Please reduce your request frequency.",
                                "code": "rate_limit_exceeded",
                            }
                        })),
                    )
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    // key 值从环境变量读取（upstream_key_value 只读 env）。

    let settings = Settings {
        host: "127.0.0.1".to_string(),
        port: 0,
        session_ttl_seconds: 3600.0,
        inject_prompt_cache_key: true,
        monthly_quota_fallback_seconds: 86400.0,
        five_hour_quota_fallback_seconds: 5400.0,
        read_timeout_seconds: 30.0,
        local_bearer_token: None,
        usage_db_path: ":memory:".to_string(),
        state_db_path: ":memory:".to_string(),
        api_keys_path: ":memory:".to_string(),
        token_price_config_path: ":memory:".to_string(),
        model_alias_config_path: ":memory:".to_string(),
        search_providers_path: ":memory:".to_string(),
        provider_models_path: ":memory:".to_string(),
        error_rules_path: ":memory:/nonexistent/error-rules.json".to_string(),
        dns_config_path: "".into(),
        auth_invalid_freeze_seconds: 86400.0,
        subscription_invalid_freeze_seconds: 86400.0,
        diag_dir: ":memory:".to_string(),
        diag_max_bytes: 10 * 1024 * 1024,
        diag_max_files: 0,
        diag_sample_every: 1,
        delta_cache_enabled: true,
        delta_cache_max_sessions: 256,
        delta_cache_max_total_bytes: 512 * 1024 * 1024,
        delta_cache_session_max_bytes: 16 * 1024 * 1024,
        delta_cache_ttl_seconds: 3 * 3600,
    };
    let app_state = AppState::new(settings).unwrap();
    {
        let mut st = app_state.state.lock().unwrap();
        st.set_test_key_value("test-key", "test-key-value");
    }

    // 单 key、translate 模式（responses_base_url=None）、retry 策略含 429。
    let alias = ModelAlias::new(
        "mock/test-model",
        "openai/mock-test-model",
        &format!("http://{addr}"),
        vec![KeyRef {
            name: "test-key".into(),
            weight: 1,
            provider: "mock-provider".into(),
            billing_type: "subscription".into(),
            daily_token_quota: None,
        }],
        Some(RetryPolicy::new(
            300,
            5.0,
            &[401, 402, 429, 500, 502, 503, 504],
        )),
    );

    let response = stream_responses_route(
        app_state,
        vec![alias],
        None,
        json!({ "model": "mock/test-model", "input": "hi", "stream": true }),
        Some(json!({
            "model": "mock/test-model",
            "messages": [{ "role": "user", "content": "hi" }],
            "stream": true,
        })),
    )
    .await;

    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&body);
    server.abort();

    // 核心断言：不是空流，且带 pi 可识别的 response.failed 终态事件与上游
    // 429 文案（dsh 才能按 RATE_LIMIT 分类；修复前这里 body 是空的；
    // REQ-367：旧 event:error 形状 pi 不识别，仍会报 stream ended before a
    // terminal response event）。
    assert!(!text.is_empty(), "stream must not end empty on all-key 429");
    assert!(
        text.contains("event: response.failed") && text.contains("\"type\":\"response.failed\""),
        "expected pi-recognizable response.failed event, got: {text}"
    );
    assert!(
        text.contains("429") || text.contains("too frequent"),
        "expected rate-limit wording in error, got: {text}"
    );
    assert!(
        text.contains("provider returned an error"),
        "expected retryable wording for pi auto-retry, got: {text}"
    );
    // 只发生了一次真实上游请求（failover 未空转重试同一 key）。
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

/// 上游返回 200 但流中途断开（只发部分 reasoning delta，无 finish_reason）时，
/// 翻译层收尾必须下发 response.incomplete（reason=interrupted）而非
/// response.completed——否则客户端（pi-ai mapStopReason: "completed" -> "stop"）
/// 会把半截输出当成正常结束，用户只看到思考停住且无任何报错。
#[tokio::test]
async fn upstream_truncated_stream_emits_response_incomplete() {
    use crate::app::AppState;
    use crate::config::{KeyRef, ModelAlias, RetryPolicy, Settings};
    use axum::body::to_bytes;
    use axum::routing::post;
    use axum::Router;
    use futures_util::stream::once;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    // 本地 mock 上游：返回 200 + 一段只含部分 reasoning 的 SSE 流，然后正常 EOF
    //（模拟 ark 中途断流：没有 finish_reason、没有 [DONE]）。
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_for_server = hits.clone();
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let hits = hits_for_server.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let sse = concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",",
                    "\"reasoning_content\":\"think\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"ing\"},",
                    "\"finish_reason\":null}]}\n\n",
                );
                (
                    axum::http::StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    axum::body::Body::from_stream(once(async move {
                        Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(sse))
                    })),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let settings = Settings {
        host: "127.0.0.1".to_string(),
        port: 0,
        session_ttl_seconds: 3600.0,
        inject_prompt_cache_key: true,
        monthly_quota_fallback_seconds: 86400.0,
        five_hour_quota_fallback_seconds: 5400.0,
        read_timeout_seconds: 30.0,
        local_bearer_token: None,
        usage_db_path: ":memory:".to_string(),
        state_db_path: ":memory:".to_string(),
        api_keys_path: ":memory:".to_string(),
        token_price_config_path: ":memory:".to_string(),
        model_alias_config_path: ":memory:".to_string(),
        search_providers_path: ":memory:".to_string(),
        provider_models_path: ":memory:".to_string(),
        error_rules_path: ":memory:/nonexistent/error-rules.json".to_string(),
        dns_config_path: "".into(),
        auth_invalid_freeze_seconds: 86400.0,
        subscription_invalid_freeze_seconds: 86400.0,
        diag_dir: ":memory:".to_string(),
        diag_max_bytes: 10 * 1024 * 1024,
        diag_max_files: 0,
        diag_sample_every: 1,
        delta_cache_enabled: true,
        delta_cache_max_sessions: 256,
        delta_cache_max_total_bytes: 512 * 1024 * 1024,
        delta_cache_session_max_bytes: 16 * 1024 * 1024,
        delta_cache_ttl_seconds: 3 * 3600,
    };
    let app_state = AppState::new(settings).unwrap();
    {
        let mut st = app_state.state.lock().unwrap();
        st.set_test_key_value("test-key", "test-key-value");
    }

    // 单 key、translate 模式（responses_base_url=None）。
    let alias = ModelAlias::new(
        "mock/test-model",
        "openai/mock-test-model",
        &format!("http://{addr}"),
        vec![KeyRef {
            name: "test-key".into(),
            weight: 1,
            provider: "mock-provider".into(),
            billing_type: "subscription".into(),
            daily_token_quota: None,
        }],
        Some(RetryPolicy::new(
            300,
            5.0,
            &[401, 402, 429, 500, 502, 503, 504],
        )),
    );

    let response = stream_responses_route(
        app_state,
        vec![alias],
        None,
        json!({ "model": "mock/test-model", "input": "hi", "stream": true }),
        Some(json!({
            "model": "mock/test-model",
            "messages": [{ "role": "user", "content": "hi" }],
            "stream": true,
        })),
    )
    .await;

    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&body);
    server.abort();

    // 核心断言：翻译层把上游断流收尾成 response.incomplete（而非 completed），
    // 且带 reason=interrupted；半截 reasoning 内容保留。
    assert!(
        text.contains("response.incomplete"),
        "expected response.incomplete for truncated upstream, got: {text}"
    );
    assert!(
        !text.contains("response.completed"),
        "must not emit response.completed for truncated upstream, got: {text}"
    );
    assert!(
        text.contains("\"reason\":\"interrupted\"") || text.contains("\"reason\": \"interrupted\""),
        "expected interrupted reason, got: {text}"
    );
    assert!(
        text.contains("thinking"),
        "partial reasoning content should be preserved, got: {text}"
    );
    // 只发生了一次真实上游请求。
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

/// 订阅失效（key 级永久故障，ark 新文案 400）必须是"冻结该 key + 换下一把重试成功"，
/// 而不是以 SSE error 终态失败（2026-10 事故：is_subscription_invalid 匹配不上
/// CodingPlanEnterprise 新文案，400 被当成请求级错误直接终止）。
/// 原测试挂在 chat 流式链路，chat 协议下线后移植到 responses 流（同一失败处理链路）。
#[tokio::test]
async fn subscription_invalid_400_falls_back_to_next_key() {
    use crate::app::AppState;
    use crate::config::{KeyRef, ModelAlias, Settings};
    use axum::body::to_bytes;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    // mock 上游：第一次请求（无论哪把 key）回 400 ark 企业版订阅失效，之后回 200 SSE。
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_for_server = hits.clone();
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let hits = hits_for_server.clone();
            async move {
                if hits.fetch_add(1, Ordering::SeqCst) == 0 {
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        Json(json!({
                            "error": {
                                "code": "SubscriptionNotValid",
                                "message": "Your account (2102405658, 77769405) lacks a valid CodingPlanEnterprise subscription, the plan has expired, or no seat is allocated.",
                            }
                        })),
                    )
                        .into_response();
                }
                (
                    axum::http::StatusCode::OK,
                    [("content-type", "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                )
                    .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let settings = Settings {
        host: "127.0.0.1".to_string(),
        port: 0,
        session_ttl_seconds: 3600.0,
        inject_prompt_cache_key: true,
        monthly_quota_fallback_seconds: 86400.0,
        five_hour_quota_fallback_seconds: 5400.0,
        read_timeout_seconds: 30.0,
        local_bearer_token: None,
        usage_db_path: ":memory:".to_string(),
        state_db_path: ":memory:".to_string(),
        api_keys_path: ":memory:".to_string(),
        token_price_config_path: ":memory:".to_string(),
        model_alias_config_path: ":memory:".to_string(),
        search_providers_path: ":memory:".to_string(),
        provider_models_path: ":memory:".to_string(),
        error_rules_path: ":memory:/nonexistent/error-rules.json".to_string(),
        dns_config_path: "".into(),
        auth_invalid_freeze_seconds: 86400.0,
        subscription_invalid_freeze_seconds: 86400.0,
        diag_dir: ":memory:".to_string(),
        diag_max_bytes: 10 * 1024 * 1024,
        diag_max_files: 0,
        diag_sample_every: 1,
        delta_cache_enabled: true,
        delta_cache_max_sessions: 256,
        delta_cache_max_total_bytes: 512 * 1024 * 1024,
        delta_cache_session_max_bytes: 16 * 1024 * 1024,
        delta_cache_ttl_seconds: 3 * 3600,
    };
    let app_state = AppState::new(settings).unwrap();
    {
        let mut st = app_state.state.lock().unwrap();
        st.set_test_key_value("bad", "bad-key-value");
        st.set_test_key_value("good", "good-key-value");
    }

    // 两把 key、provider=ark（命中 ark 模板的 CodingPlanEnterprise 订阅失效规则）。
    let key = |name: &str| KeyRef {
        name: name.into(),
        weight: 1,
        provider: "ark".into(),
        billing_type: "subscription".into(),
        daily_token_quota: None,
    };
    let alias = ModelAlias::new(
        "ark/sub-fallback",
        "openai/sub-fallback",
        &format!("http://{addr}"),
        vec![key("bad"), key("good")],
        None,
    );

    let response = stream_responses_route(
        app_state.clone(),
        vec![alias],
        None,
        json!({ "model": "ark/sub-fallback", "input": "hi", "stream": true }),
        Some(json!({
            "model": "ark/sub-fallback",
            "messages": [{ "role": "user", "content": "hi" }],
            "stream": true,
        })),
    )
    .await;

    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&body);
    server.abort();

    // 第一把 key 失败后应换第二把成功：流正常收尾，无 error 事件。
    assert!(
        text.contains("response.created"),
        "第二把 key 应成功产出正常事件，got: {text}"
    );
    assert!(
        !text.contains("event: error"),
        "订阅失效应换 key 而非终态失败，got: {text}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2, "应恰好两次上游调用");

    // 撞 400 的那把 key（无会话时加权随机选首选，可能是两把中任一把）
    // 被整把冻结（invalid 分类），另一把继续服务。
    let snapshot = app_state.state.lock().unwrap().snapshot().unwrap();
    let frozen = snapshot["frozen"].as_object().expect("frozen map in state");
    assert_eq!(frozen.len(), 1, "只应冻结订阅失效的那把 key: {frozen:?}");
    let entry = frozen.values().next().unwrap();
    assert!(
        entry["reason"]
            .as_str()
            .unwrap_or_default()
            .starts_with("invalid"),
        "冻结 reason 应为 invalid 分类，实际 {:?}",
        entry["reason"]
    );
}

fn embedded_error_settings() -> crate::config::Settings {
    use crate::config::Settings;
    Settings {
        host: "127.0.0.1".to_string(),
        port: 0,
        session_ttl_seconds: 3600.0,
        inject_prompt_cache_key: true,
        monthly_quota_fallback_seconds: 86400.0,
        five_hour_quota_fallback_seconds: 5400.0,
        read_timeout_seconds: 30.0,
        local_bearer_token: None,
        usage_db_path: ":memory:".to_string(),
        state_db_path: ":memory:".to_string(),
        api_keys_path: ":memory:".to_string(),
        token_price_config_path: ":memory:".to_string(),
        model_alias_config_path: ":memory:".to_string(),
        search_providers_path: ":memory:".to_string(),
        provider_models_path: ":memory:".to_string(),
        error_rules_path: ":memory:/nonexistent/error-rules.json".to_string(),
        dns_config_path: "".into(),
        auth_invalid_freeze_seconds: 86400.0,
        subscription_invalid_freeze_seconds: 86400.0,
        diag_dir: ":memory:".to_string(),
        diag_max_bytes: 10 * 1024 * 1024,
        diag_max_files: 0,
        diag_sample_every: 1,
        delta_cache_enabled: true,
        delta_cache_max_sessions: 256,
        delta_cache_max_total_bytes: 512 * 1024 * 1024,
        delta_cache_session_max_bytes: 16 * 1024 * 1024,
        delta_cache_ttl_seconds: 3 * 3600,
    }
}

/// 2026-10 zp 5 小时限额回归（翻译模式）：上游 HTTP 200 + SSE 流内 chat 错误事件
/// （code=rate_limit_exceeded + 中文限额文案）时：
/// 1) 流尾必须下发 Responses 错误事件（而非静默中断/空流）；
/// 2) key 按 zp 模板归为限流，冻结到「后可继续使用」时刻（reason=five_hour_quota）；
/// 3) 会话粘性绑定被解除——修复前 key 不冻结、会话被钉死在坏 key 上，故障切换失效。
#[tokio::test]
async fn zp_midstream_quota_error_freezes_key_and_unbinds_session() {
    use crate::app::AppState;
    use crate::config::{KeyRef, ModelAlias, Settings};
    use axum::body::to_bytes;
    use axum::routing::post;
    use axum::Router;
    use futures_util::stream::once;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_for_server = hits.clone();
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let hits = hits_for_server.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let sse = concat!(
                    "data: {\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":",
                    "\"已达到 5 小时使用上限，2099-01-01 00:00:00 后可继续使用。",
                    "如需超限额按量付费使用，可联系管理员开启超额按量付费。\"}}\n\n"
                );
                (
                    axum::http::StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    axum::body::Body::from_stream(once(async move {
                        Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(sse))
                    })),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let settings: Settings = embedded_error_settings();
    let app_state = AppState::new(settings).unwrap();
    {
        let mut st = app_state.state.lock().unwrap();
        st.set_test_key_value("jt", "zp-key-value");
    }

    let alias = ModelAlias::new(
        "zp/mid-stream-test",
        "openai/zp-mid-stream-test",
        &format!("http://{addr}"),
        vec![KeyRef {
            name: "jt".into(),
            weight: 1,
            provider: "zp".into(),
            billing_type: "subscription".into(),
            daily_token_quota: None,
        }],
        None,
    );

    // 预绑定会话到该 key（模拟粘性会话撞上限额）
    app_state
        .state
        .lock()
        .unwrap()
        .bind("zp/mid-stream-test", "sess-zp-1", "jt")
        .unwrap();

    let response = crate::features::responses::stream::stream_responses_route(
        app_state.clone(),
        vec![alias],
        Some("sess-zp-1".to_string()),
        json!({ "model": "zp/mid-stream-test", "input": "hi", "stream": true }),
        Some(json!({
            "model": "zp/mid-stream-test",
            "messages": [{ "role": "user", "content": "hi" }],
            "stream": true,
        })),
    )
    .await;

    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&body);
    server.abort();

    assert!(
        text.contains("event: response.failed") && text.contains("\"type\":\"response.failed\""),
        "流尾应下发 pi 可识别的 response.failed 终态而非静默中断: {text}"
    );
    assert!(
        text.contains("5 小时使用上限"),
        "错误事件应携带上游限额文案: {text}"
    );

    let snapshot = app_state.state.lock().unwrap().snapshot().unwrap();
    let frozen = snapshot["frozen"].as_object().expect("frozen map in state");
    let entry = frozen.get("zp/jt").expect("zp/jt 应按流内限流错误被冻结");
    assert_eq!(
        entry["reason"], "five_hour_quota",
        "应按 5 小时限额冻结: {frozen:?}"
    );
    assert_eq!(
        snapshot["bindings"], 0,
        "会话粘性绑定应被解除（避免钉死在坏 key 上）"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

/// 透传模式（zp 配置了 responses_base_url）：上游 HTTP 200 + Responses 原生
/// `response.failed` 流内事件时，事件原样转发给客户端，且 key 按限流冻结。
#[tokio::test]
async fn zp_passthrough_response_failed_event_freezes_key() {
    use crate::app::AppState;
    use crate::config::{KeyRef, ModelAlias, Settings};
    use axum::body::to_bytes;
    use axum::routing::post;
    use axum::Router;
    use futures_util::stream::once;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_for_server = hits.clone();
    let app = Router::new().route(
        "/responses",
        post(move || {
            let hits = hits_for_server.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let sse = concat!(
                    "event: response.failed\n",
                    "data: {\"type\":\"response.failed\",\"sequence_number\":1,",
                    "\"response\":{\"id\":\"resp_1\",\"status\":\"failed\",",
                    "\"error\":{\"code\":\"rate_limit_exceeded\",",
                    "\"message\":\"已达到 5 小时使用上限，2099-01-01 00:00:00 后可继续使用。\"}}}\n\n"
                );
                (
                    axum::http::StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    axum::body::Body::from_stream(once(async move {
                        Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(sse))
                    })),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let settings: Settings = embedded_error_settings();
    let app_state = AppState::new(settings).unwrap();
    {
        let mut st = app_state.state.lock().unwrap();
        st.set_test_key_value("jt2", "zp-key-value-2");
    }

    let alias = ModelAlias::new(
        "zp/passthrough-test",
        "openai/zp-passthrough-test",
        "",
        vec![KeyRef {
            name: "jt2".into(),
            weight: 1,
            provider: "zp".into(),
            billing_type: "subscription".into(),
            daily_token_quota: None,
        }],
        None,
    )
    .with_responses_base_url(Some(format!("http://{addr}")));

    let response = crate::features::responses::stream::stream_responses_route(
        app_state.clone(),
        vec![alias],
        None,
        json!({ "model": "zp/passthrough-test", "input": "hi", "stream": true }),
        None,
    )
    .await;

    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&body);
    server.abort();

    assert!(
        text.contains("response.failed"),
        "透传模式下 response.failed 事件应原样转发: {text}"
    );
    let snapshot = app_state.state.lock().unwrap().snapshot().unwrap();
    let frozen = snapshot["frozen"].as_object().expect("frozen map in state");
    let entry = frozen
        .get("zp/jt2")
        .expect("透传流内 response.failed 也应冻结 key");
    assert_eq!(
        entry["reason"], "five_hour_quota",
        "实际冻结状态: {frozen:?}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

/// SSE 行被 TCP 分片切开（同一 `data:` JSON 落在两个 chunk）时，翻译路径必须
/// 跨 chunk 拼接后再解析。
///
/// 现状（缺陷）：翻译分支对每个 chunk 独立 `text.lines()` 解析，跨 chunk 的半行被
/// 直接丢弃（解析失败静默跳过），于是该 chunk 的内容/工具调用 delta 全部丢失，
/// `finish_reason` 若正好落在被切开的 chunk 里也会丢 → 收尾降级为
/// `response.incomplete(interrupted)`，客户端按"断流"处理。
/// 这正是「工具调用叙述后异常收尾 / 静默停止」的一种成因。
#[tokio::test]
async fn translate_mode_reassembles_sse_lines_split_across_chunks() {
    use crate::app::AppState;
    use crate::config::{KeyRef, ModelAlias, Settings};
    use axum::body::to_bytes;
    use axum::routing::post;
    use axum::Router;
    use futures_util::stream::{self, StreamExt};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_for_server = hits.clone();
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let hits = hits_for_server.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                // 三条完整 SSE 事件，但按「行中间」切开成 7 个上游 chunk，
                // 模拟真实 TCP 分片（JSON 的引号/大括号跨 chunk）。
                let chunks: Vec<&'static str> = vec![
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"现在改 A1：\"},",
                    "\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"bash\",",
                    "\"arguments\":\"{\\\"command\\\":\\\"ls\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{},",
                    "\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n",
                ];
                let stream = stream::iter(chunks.into_iter().enumerate()).map(|(i, c)| {
                    let _ = i;
                    Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(c))
                });
                (
                    axum::http::StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    axum::body::Body::from_stream(stream),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let settings: Settings = embedded_error_settings();
    let app_state = AppState::new(settings).unwrap();
    {
        let mut st = app_state.state.lock().unwrap();
        st.set_test_key_value("jt", "key-value");
    }

    let alias = ModelAlias::new(
        "mock/split-test",
        "openai/split-test",
        &format!("http://{addr}"),
        vec![KeyRef {
            name: "jt".into(),
            weight: 1,
            provider: "mock".into(),
            billing_type: "subscription".into(),
            daily_token_quota: None,
        }],
        None,
    );

    let response = crate::features::responses::stream::stream_responses_route(
        app_state.clone(),
        vec![alias],
        None,
        json!({ "model": "mock/split-test", "input": "hi", "stream": true }),
        Some(json!({
            "model": "mock/split-test",
            "messages": [{ "role": "user", "content": "hi" }],
            "stream": true,
        })),
    )
    .await;

    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&body);
    server.abort();

    assert!(
        text.contains("现在改 A1"),
        "跨 chunk 的正文 delta 不能丢: {text}"
    );
    assert!(
        text.contains("\"name\":\"bash\""),
        "跨 chunk 的 tool_call 不能丢: {text}"
    );
    assert!(
        text.contains("response.completed"),
        "finish_reason=tool_calls 应正常完成，而不是降级 incomplete: {text}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

/// 中文多字节字符被 TCP 分片切在中间时，翻译路径不能产生 U+FFFD 乱码。
///
/// 现状（缺陷）：每个 chunk 独立 `String::from_utf8_lossy`，半个汉字被替换成
/// U+FFFD（�），正文/工具参数因此损坏。按字节缓冲到 `\n` 再解码即无此问题
///（UTF-8 续字节 ≥0x80，不可能与换行 0x0A 混淆，完整行必然是合法边界）。
#[tokio::test]
async fn translate_mode_keeps_multibyte_chars_split_across_chunks() {
    use crate::app::AppState;
    use crate::config::{KeyRef, ModelAlias, Settings};
    use axum::body::to_bytes;
    use axum::routing::post;
    use axum::Router;
    use futures_util::stream;
    use futures_util::StreamExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_for_server = hits.clone();
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let hits = hits_for_server.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let mut full = String::from("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"现在改端点：\"},\"finish_reason\":null}]}\n\n");
                full.push_str("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n");
                full.push_str("data: [DONE]\n\n");
                let bytes = full.into_bytes();
                // 切在第 2 个汉字的 UTF-8 序列中间（汉字 3 字节）。
                let cut = {
                    let needle = "现".as_bytes();
                    let pos = bytes
                        .windows(needle.len())
                        .position(|w| w == needle)
                        .expect("find 现");
                    pos + 2
                };
                let (a, b) = bytes.split_at(cut);
                let pieces = vec![a.to_vec(), b.to_vec()];
                let stream = stream::iter(pieces.into_iter())
                    .map(|p| Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(p)));
                (
                    axum::http::StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    axum::body::Body::from_stream(stream),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let settings: Settings = embedded_error_settings();
    let app_state = AppState::new(settings).unwrap();
    {
        let mut st = app_state.state.lock().unwrap();
        st.set_test_key_value("jt", "key-value");
    }
    let alias = ModelAlias::new(
        "mock/utf8-test",
        "openai/utf8-test",
        &format!("http://{addr}"),
        vec![KeyRef {
            name: "jt".into(),
            weight: 1,
            provider: "mock".into(),
            billing_type: "subscription".into(),
            daily_token_quota: None,
        }],
        None,
    );

    let response = crate::features::responses::stream::stream_responses_route(
        app_state.clone(),
        vec![alias],
        None,
        json!({ "model": "mock/utf8-test", "input": "hi", "stream": true }),
        Some(json!({
            "model": "mock/utf8-test",
            "messages": [{ "role": "user", "content": "hi" }],
            "stream": true,
        })),
    )
    .await;
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&body);
    server.abort();

    assert!(
        text.contains("现在改端点："),
        "跨 chunk 的汉字不能被替换成 U+FFFD: {text}"
    );
    assert!(!text.contains('\u{FFFD}'), "输出不应含 U+FFFD: {text}");
    assert!(text.contains("response.completed"), "应正常完成: {text}");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

/// 2026-11-12 deepseek v4.1 flash tool-call arguments 缺块回归：
/// 上游 chunk 可能把 SSE 行从 JSON 中间截断，翻译路径必须跨 chunk
/// 缓冲到完整行再解析，不能按 chunk 边界 `lines()` 分行。
#[test]
fn chat_sse_line_parser_buffers_lines_split_across_chunks() {
    let mut p = ChatSseLineParser::new();

    // chunk1: event 行 + data 行的前半（JSON 被撕开）
    let out = p.feed(b"event: response.output_text.delta\ndata: {\"type\":\"response.output_te");
    assert!(out.is_empty(), "半行不得产出事件: {out:?}");

    // chunk2: 后半 + 换行 + 下一条完整行
    let out = p.feed(b"xt.delta\",\"delta\":\"he\"}\n\ndata: {\"type\":\"ping\"}\n\n");
    assert_eq!(out.len(), 2, "拼齐后应产出两条事件: {out:?}");
    assert_eq!(out[0]["type"], "response.output_text.delta");
    assert_eq!(out[0]["delta"], "he");
    assert_eq!(out[1]["type"], "ping");
}

#[test]
fn chat_sse_line_parser_skips_done_and_unparseable() {
    let mut p = ChatSseLineParser::new();
    let out = p.feed(b"data: [DONE]\ndata: not-json\n\n");
    assert!(out.is_empty(), "[DONE] 与不可解析载荷不得产出: {out:?}");
}

/// REQ-323 补充：流尾无换行的残留半行由 finish() 兜底解析。
#[test]
fn chat_sse_line_parser_finish_flushes_tail_without_newline() {
    let mut p = ChatSseLineParser::new();
    // 完整行 + 无结尾换行的尾部半行
    let out = p.feed(b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: not-json");
    assert_eq!(out.len(), 1, "完整行应正常产出: {out:?}");
    let out = p.finish();
    assert!(out.is_empty(), "不可解析残尾不得产出: {out:?}");

    let mut p = ChatSseLineParser::new();
    p.feed(b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}");
    let out = p.finish();
    assert_eq!(out.len(), 1, "无换行残尾应被 finish 冲出: {out:?}");
    assert_eq!(out[0]["choices"][0]["finish_reason"], "tool_calls");
}

/// REQ-367 端到端：透传模式下上游 HTTP 200 + 流内限流错误（智谱 chat 风格
/// {code,msg}）应被缓冲期守卫识别，客户端零字节，换第二个 key 静默重试，
/// 客户端最终拿到的是第二个 key 的**正常完整流**（含 response.completed），
/// 而非错误字节原样透传。
#[tokio::test]
async fn passthrough_midstream_error_retries_silently_on_second_key() {
    use crate::app::AppState;
    use crate::config::{KeyRef, ModelAlias, Settings};
    use axum::body::to_bytes;
    use axum::routing::post;
    use axum::Router;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_for_server = hits.clone();
    let app = Router::new().route(
        "/responses",
        post(move || {
            let n = hits_for_server.fetch_add(1, Ordering::SeqCst) + 1;
            async move {
                // 第 1 次（key jt2，坏）：智谱 chat 风格限流错误体；
                // 第 2 次（换 key jt3，好）：正常完整 Responses 流。
                let sse = if n == 1 {
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_bad\"}}\n\n\
                     data: {\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":\"已达到 5 小时使用上限，2099-01-01 00:00:00 后可继续使用。\"}}\n\n".to_string()
                } else {
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_good\"}}\n\n\
                     data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n\
                     data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_good\",\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n\
                     data: [DONE]\n\n".to_string()
                };
                (
                    axum::http::StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    axum::body::Body::from_stream(futures_util::stream::once(async move {
                        Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(sse))
                    })),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let settings: Settings = embedded_error_settings();
    let app_state = AppState::new(settings).unwrap();
    {
        let mut st = app_state.state.lock().unwrap();
        st.set_test_key_value("jt2", "zp-key-value-2");
        st.set_test_key_value("jt3", "zp-key-value-3");
    }

    let alias = ModelAlias::new(
        "zp/passthrough-retry-test",
        "openai/zp-passthrough-retry-test",
        "",
        vec![
            KeyRef {
                name: "jt2".into(),
                weight: 1,
                provider: "zp".into(),
                billing_type: "subscription".into(),
                daily_token_quota: None,
            },
            KeyRef {
                name: "jt3".into(),
                weight: 1,
                provider: "zp".into(),
                billing_type: "subscription".into(),
                daily_token_quota: None,
            },
        ],
        None,
    )
    .with_responses_base_url(Some(format!("http://{addr}")));

    let response = crate::features::responses::stream::stream_responses_route(
        app_state.clone(),
        vec![alias],
        None,
        json!({ "model": "zp/passthrough-retry-test", "input": "hi", "stream": true }),
        None,
    )
    .await;

    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&body);
    server.abort();

    // 客户端最终收到的是第二个 key 的正常流（completed 终态，非 failed）。
    assert!(
        text.contains("\"type\":\"response.completed\""),
        "换 key 重试后应透传正常流, got: {text}"
    );
    assert!(
        !text.contains("response.failed"),
        "客户端不应看到任何错误终态（坏 key 错误应被静默消化）: {text}"
    );
    // 坏 key 的错误字节（5 小时限额错误体）不得泄漏给客户端。
    assert!(
        !text.contains("5 小时使用上限"),
        "上游错误体不应原样透传给客户端: {text}"
    );
    // 两个 key 各命中一次上游。
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "应换 key 重试一次: hits={hits:?}"
    );
    // 坏 key 被流内错误分类冻结。
    let snapshot = app_state.state.lock().unwrap().snapshot().unwrap();
    let frozen = snapshot["frozen"].as_object().expect("frozen map in state");
    // 两个 key weight 相同，select 无会话粘性时首个 key 不确定（可能是 jt2 或 jt3），
    // 因此只断言「恰好一个 key 按五小时限额被冻结」，而非具体 key 名。
    assert_eq!(frozen.len(), 1, "应恰好冻结拿错流的那一个 key: {frozen:?}");
    for entry in frozen.values() {
        assert_eq!(entry["reason"], "five_hour_quota", "冻结原因: {frozen:?}");
    }
}
