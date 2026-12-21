//! Responses API 入口 handler：`POST /v1/responses`（透传 / 翻译混合代理）。
//!
//! 与 `/v1/messages` 共享同一套模型别名解析 / 选 key / 重试 / 冻结 / 用量链路。
//! 对每个路由目标按供应商配置的三类地址决定模式：
//! - 配置了 `responses_base_url`（供应商原生支持 Responses API）-> **透传**：只改写 model 名，
//!   请求原样发到 `{responses_base_url}/responses`，响应原样返回；
//! - 未配置（仅 `base_url`，供应商只支持 Chat Completions）-> **翻译**：
//!   请求翻译成 chat completions 走 `{base_url}/chat/completions`，响应翻译回 Responses 格式。

use crate::app::AppState;
use crate::config::{KeyRef, ModelAlias};
use crate::features::chat::payload::prepare_upstream_payload;
use crate::features::chat::select::{
    clear_unsupported_if_ok, extract_usage, record_usage, select_key_locked,
    upstream_key_value_locked, usage_key_name,
};
use crate::features::responses::{delta, store, translate};
use crate::features::router::util::should_retry_upstream_send;
use crate::features::router::{
    circuit_breaker_on_exhaustion, handle_connect_failure, handle_embedded_failure,
    handle_response_failure, note_success_differential, FailureAction, NoAvailableKeyError,
};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;

use super::resp::{inject_router_headers, validate_auth, CallError};
use super::resp::{internal_error, json_status, status_code};
use super::session_fingerprint::{extract_session_id, opencode_session_header};
use super::traffic_layer::{self, TrafficSession};

/// input_items 端点 query 参数。
#[derive(Debug, Deserialize)]
pub(crate) struct InputItemsQuery {
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    order: Option<String>,
}

pub(crate) async fn responses(
    State(app): State<AppState>,
    headers: HeaderMap,
    Json(mut payload): Json<Value>,
) -> Response {
    if crate::diag::diag_enabled(&app.settings) {
        crate::diag::append(
            &app.settings,
            "request.responses",
            serde_json::json!({
                "model": payload.get("model").and_then(Value::as_str).unwrap_or(""),
                "summary": crate::diag::payload_summary(&payload),
            }),
        );
    }
    if let Some(response) = validate_auth(&app.settings, &headers) {
        return response;
    }

    // ---- Delta 上下文增量传输分流（auth 之后、管线之前；管线只处理完整 payload）----
    // 协议与正确性闭环见 features/responses/delta.rs 模块文档：
    // - 全量 + `X-Delta-Capable` 头 → 注册缓存，响应头下发 ready/token/base_hash；
    // - body 带 `x_delta` → 校验后重组完整 payload 再走管线；成功后 advance + 新 hash；
    // - 任何 miss → 429 + miss 头，客户端回全量（pi 对 429 自动重试，重试即全量）。
    // - 开关（/api/config/delta-cache）关闭时：不注册、不重组，请求按全量照常处理。
    let mut delta_headers: Vec<(&'static str, HeaderValue)> = Vec::new();
    if delta::is_delta_request(&payload) {
        match delta::apply_delta(&mut payload, &app.settings) {
            Ok(advance) => {
                delta_headers.push(("x-delta-cache", HeaderValue::from_static("advance")));
                if let Ok(v) = HeaderValue::from_str(&advance.new_hash) {
                    delta_headers.push(("x-delta-base-hash", v));
                }
            }
            Err(miss) => {
                if crate::diag::diag_enabled(&app.settings) {
                    let reason = match &miss {
                        delta::DeltaMiss::Rejected(r) => r,
                        delta::DeltaMiss::Token => "token",
                        delta::DeltaMiss::Hash => "hash",
                    };
                    crate::diag::append(
                        &app.settings,
                        "request.delta_miss",
                        serde_json::json!({ "reason": reason }),
                    );
                }
                return delta::miss_response();
            }
        }
    } else if headers.contains_key("x-delta-capable") {
        if let Some((token, hash)) = delta::register_full(&payload, &app.settings) {
            delta_headers.push(("x-delta-cache", HeaderValue::from_static("ready")));
            if let Ok(v) = HeaderValue::from_str(&token) {
                delta_headers.push(("x-delta-token", v));
            }
            if let Ok(v) = HeaderValue::from_str(&hash) {
                delta_headers.push(("x-delta-base-hash", v));
            }
        }
    }

    // ---- 客户端流量统计（上行）---- delta 分流之后提取 session（此时才是完整
    // payload）；Content-Length 即真实 wire 字节（delta 请求 = 增量包大小）。
    // 下行字节由 traffic_down_middleware 按响应 extensions 里的归属计。
    let session_id = extract_session_id(&payload, &headers);
    app.traffic.record_up(
        session_id.as_deref(),
        traffic_layer::request_up_bytes(&headers, &payload),
    );

    let mut response = responses_inner(&app, &headers, payload, session_id.clone()).await;
    {
        let response_headers = response.headers_mut();
        for (name, value) in delta_headers {
            response_headers.insert(name, value);
        }
    }
    if session_id.is_some() {
        response.extensions_mut().insert(TrafficSession(session_id));
    }
    response
}

/// `/v1/responses` 主管线（delta 解包之后）：模型路由 / 透传 / 翻译 / 流式分发。
/// 参数为引用以便外层统一注入 delta 响应头；流式分发需要 owned AppState，内部 clone。
/// session_id 由外层提取后传入（同一 payload 只算一次指纹，也供流量统计复用）。
async fn responses_inner(
    app: &AppState,
    _headers: &HeaderMap,
    payload: Value,
    session_id: Option<String>,
) -> Response {
    let Some(model_name) = payload.get("model").and_then(Value::as_str) else {
        return error_response(
            "model must be a string",
            "invalid_request_error",
            StatusCode::BAD_REQUEST,
        );
    };
    // 视觉感知选路：请求带图时只在 supports_image 候选里选；全员非 vision 时显式 4xx
    //（delta 重组发生在 handler 入口，这里拿到的已是完整 payload，含图检测天然正确）。
    let has_image = crate::routes::resp::payload_has_image(&payload);
    let routed = match app.state.lock() {
        Ok(mut state) => {
            state.route_aliases_vision_aware(model_name, session_id.as_deref(), has_image)
        }
        Err(_) => return internal_error("router state lock poisoned"),
    };
    if routed.vision_filtered_empty {
        return error_response(
            &format!(
                "model {model_name} has no vision-capable candidate (request contains images)"
            ),
            "no_vision_model",
            StatusCode::BAD_REQUEST,
        );
    }
    let route_aliases = routed.items;
    if route_aliases.is_empty() {
        return error_response(
            &format!("unsupported model alias: {model_name}"),
            "unsupported_model",
            StatusCode::NOT_FOUND,
        );
    }
    let stream = payload
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // 翻译模式下才会用到 chat payload；存在任一非透传目标时先翻译（懒计算，避免透传路径无谓翻译）。
    let chat_payload = if stream {
        if route_aliases.iter().any(|a| !a.passthrough_responses()) {
            match translate_request(&payload) {
                Ok(chat) => Some(chat),
                Err(message) => {
                    return error_response(
                        &message,
                        "invalid_request_error",
                        StatusCode::BAD_REQUEST,
                    );
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    if stream {
        crate::features::responses::stream::stream_responses_route(
            app.clone(),
            route_aliases,
            session_id,
            payload,
            chat_payload,
        )
        .await
    } else {
        let mut last_frozen: Option<NoAvailableKeyError> = None;
        for base_alias in route_aliases {
            let alias = base_alias.clone();
            let result = responses_alias_dispatch(
                app,
                alias,
                session_id.clone(),
                &payload,
                chat_payload.as_ref(),
            )
            .await;
            match result {
                Ok(response) => return response,
                Err(CallError::NoAvailable(exc)) => last_frozen = Some(exc),
            }
        }
        if let Some(exc) = last_frozen {
            frozen_response(exc)
        } else {
            error_response(
                &format!("unsupported model alias: {model_name}"),
                "unsupported_model",
                StatusCode::NOT_FOUND,
            )
        }
    }
}

/// 单个 route alias 的 Responses 请求分发：透传（供应商原生 Responses）或翻译成 chat。
/// 返回 `Ok(Response)`（含错误响应体）或 `Err(NoAvailable)`（key 耗尽，由调用方 fallback 下一 alias）。
/// `/v1/responses` 与 Anthropic `/v1/messages`（翻译模式）共用。
pub(crate) async fn responses_alias_dispatch(
    app: &AppState,
    alias: ModelAlias,
    session_id: Option<String>,
    payload: &Value,
    chat_payload: Option<&Value>,
) -> Result<Response, CallError> {
    if alias.passthrough_responses() {
        // 透传：只改写 model 名，发到供应商 Responses 端点
        let upstream_payload = translate::prepare_passthrough_payload(
            payload,
            &alias,
            session_id.as_deref(),
            app.settings.inject_prompt_cache_key,
        );
        call_responses_passthrough(app, alias, session_id, upstream_payload, "/responses").await
    } else {
        // 翻译：请求转 chat，响应再翻译回 Responses
        let chat = match chat_payload {
            Some(chat) => chat.clone(),
            None => match translate_request(payload) {
                Ok(chat) => chat,
                Err(message) => {
                    return Ok(error_response(
                        &message,
                        "invalid_request_error",
                        StatusCode::BAD_REQUEST,
                    ))
                }
            },
        };
        let upstream_payload = prepare_upstream_payload(&chat, &alias);
        call_upstream_responses(app, alias, session_id, upstream_payload, payload).await
    }
}

/// Responses 请求翻译成 chat completions 请求，并处理 previous_response_id 多轮历史。
pub(crate) fn translate_request(payload: &Value) -> Result<Value, String> {
    let mut chat = translate::responses_to_chat(payload)?;
    if let Some(prev_id) = payload.get("previous_response_id").and_then(Value::as_str) {
        match store::get(prev_id) {
            Some(history) => {
                if let Some(messages) = chat.get_mut("messages").and_then(Value::as_array_mut) {
                    let mut merged = history;
                    merged.extend(messages.drain(..));
                    *messages = merged;
                }
            }
            None => return Err(format!("unknown previous_response_id: {prev_id}")),
        }
    }
    Ok(chat)
}

/// 非流式上游调用主链路（Responses 透传版）：选 key / 重试 / 冻结 / 用量，
/// 与翻译版 `call_upstream_responses` 行为一致，仅端点不同且响应原样透传。
/// `endpoint_path` 为端点路径（`/responses` 或 `/responses/compact`）。
async fn call_responses_passthrough(
    app: &AppState,
    alias: ModelAlias,
    session_id: Option<String>,
    payload: Value,
    endpoint_path: &str,
) -> Result<Response, CallError> {
    let responses_base = alias.responses_base_url.as_deref().unwrap_or("");
    if responses_base.trim().is_empty() {
        return Ok(json_status(
            StatusCode::BAD_GATEWAY,
            translate::responses_error(
                "provider responses_base_url is empty; cannot pass through /v1/responses",
                "upstream_error",
            ),
        ));
    }
    let retry_policy = alias.retry_policy.clone();
    let _ = &retry_policy; // retry_on_status 已退役：分类由 error-rules 决定
    let mut tried = HashSet::new();
    // transient 失败但未冻结的 key：同请求内同行 key 成功时差分冻结。
    let mut ambiguous: Vec<KeyRef> = Vec::new();
    // 末次失败是否 transient（全池耗尽时决定是否触发熔断）。
    let mut last_failure_transient = false;
    // 同 key 重试状态（RetrySame 时绕过 select 直接复用该 key）。
    let mut retry_key: Option<KeyRef> = None;
    let mut same_key_attempt: usize = 0;
    let endpoint = format!("{}{}", responses_base.trim_end_matches('/'), endpoint_path);

    loop {
        let key = match retry_key.take() {
            Some(key) => {
                same_key_attempt += 1;
                key
            }
            None => {
                same_key_attempt = 0;
                let selected_key =
                    match select_key_locked(app, &alias, session_id.as_deref(), &tried) {
                        Ok(result) => result,
                        Err(message) => return Ok(internal_error(&message)),
                    };
                match selected_key {
                    Ok(key) => {
                        tried.insert(key.name.clone());
                        key
                    }
                    Err(exc) => {
                        if last_failure_transient {
                            circuit_breaker_on_exhaustion(app, &alias);
                        }
                        return Err(CallError::NoAvailable(exc));
                    }
                }
            }
        };

        let key_value = match upstream_key_value_locked(app, &key) {
            Ok(value) => value,
            Err(message) => return Ok(internal_error(&message)),
        };
        let Some(key_value) = key_value else {
            record_usage(
                &app.state,
                &alias.alias,
                &usage_key_name(&key),
                599,
                None,
                session_id.as_deref(),
            );
            // 本地配置问题，不影响熔断判定。
            last_failure_transient = false;
            continue;
        };

        // opencode-go 上游必须携带 x-opencode-session（见 opencode_session_header）
        let oc_session = opencode_session_header(&alias, session_id.as_deref());
        let mut response: Option<reqwest::Response> = None;
        for attempt in 0..2 {
            let mut request = app
                .client
                .post(&endpoint)
                .bearer_auth(key_value.clone())
                .header("content-type", "application/json");
            if let Some((name, value)) = &oc_session {
                request = request.header(*name, value.clone());
            }
            match request.json(&payload).send().await {
                Ok(resp) => {
                    response = Some(resp);
                    break;
                }
                Err(exc) => {
                    // 连接/请求层失败一律重试一次（2026-11-05 全池瘫痪事故）：本机流量经
                    // OpenClash 透明代理出网，节点抖动/连接被 RST 是常态；一次瞬时失败就
                    // 冻结唯一 key 会让所有会话同时不可用。重试会新建连接，真死主机两次
                    // 都失败再冻结，代价仅多一次建连。
                    if should_retry_upstream_send(attempt, exc.is_connect(), exc.is_timeout()) {
                        continue;
                    }
                    break;
                }
            }
        }
        let response = match response {
            Some(r) => r,
            None => {
                let exc_text = "upstream connect error";
                if let FailureAction::NextKeyTransient(message) =
                    handle_connect_failure(app, &alias, &key, exc_text, session_id.as_deref())
                {
                    ambiguous.push(key.clone());
                    last_failure_transient = true;
                    let _ = message;
                }
                continue;
            }
        };
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body_text = response.text().await.unwrap_or_default();
        let content = serde_json::from_str::<Value>(&body_text).unwrap_or_else(
            |_| json!({ "error": { "message": body_text, "type": "upstream_error" } }),
        );

        if status >= 400 {
            // 统一走分类动作（失效/限流冻结换 key；模型不支持直接报错；其他类重试后切 key）。
            let usage = extract_usage(&content).cloned();
            match handle_response_failure(
                app,
                &alias,
                &key,
                status,
                &headers,
                &body_text,
                usage.as_ref(),
                session_id.as_deref(),
                same_key_attempt,
            ) {
                FailureAction::NextKey(_) => {
                    last_failure_transient = false;
                    continue;
                }
                FailureAction::NextKeyTransient(_) => {
                    ambiguous.push(key.clone());
                    last_failure_transient = true;
                    continue;
                }
                FailureAction::RetrySame(delay_ms, _) => {
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    retry_key = Some(key);
                    continue;
                }
                FailureAction::Abort {
                    status, content, ..
                } => {
                    // 响应原样透传（上游已是 Responses 格式；4xx/5xx 也是 OpenAI/Responses 错误体）
                    let mut resp = json_status(status_code(status), content);
                    inject_router_headers(resp.headers_mut(), &alias);
                    return Ok(resp);
                }
            }
        }

        // 成功：差分冻结 + 清除 key×模型“不支持”记录。
        // HTTP 200 但响应体本身是错误对象（如 zp 限额 200 错误体）时按嵌入失败处理：
        // 冻结坏 key + 解绑会话，响应仍原样透传给客户端。
        let stream_failed =
            handle_embedded_failure(app, &alias, &key, &body_text, session_id.as_deref());
        if !stream_failed {
            note_success_differential(app, &ambiguous);
            clear_unsupported_if_ok(app, &key, &alias, status);
        }

        // 响应原样透传（上游已是 Responses 格式；4xx/5xx 也是 OpenAI/Responses 错误体）
        let mut resp = json_status(status_code(status), content);
        inject_router_headers(resp.headers_mut(), &alias);
        return Ok(resp);
    }
}

/// 非流式上游调用主链路（Responses 翻译版）：选 key / 重试 / 冻结 / 用量，
/// 与 chat 的 `call_upstream` 行为一致，仅在返回端把 body 翻译成 Responses 响应对象。
async fn call_upstream_responses(
    app: &AppState,
    alias: ModelAlias,
    session_id: Option<String>,
    payload: Value,
    original: &Value,
) -> Result<Response, CallError> {
    if alias.base_url.trim().is_empty() {
        return Ok(json_status(
            StatusCode::BAD_GATEWAY,
            translate::responses_error(
                "provider has no chat completions base_url configured (base_url empty); cannot translate /v1/responses",
                "upstream_error",
            ),
        ));
    }
    let retry_policy = alias.retry_policy.clone();
    let _ = &retry_policy; // retry_on_status 已退役：分类由 error-rules 决定
    let mut tried = HashSet::new();
    // transient 失败但未冻结的 key：同请求内同行 key 成功时差分冻结。
    let mut ambiguous: Vec<KeyRef> = Vec::new();
    // 末次失败是否 transient（全池耗尽时决定是否触发熔断）。
    let mut last_failure_transient = false;
    // 同 key 重试状态（RetrySame 时绕过 select 直接复用该 key）。
    let mut retry_key: Option<KeyRef> = None;
    let mut same_key_attempt: usize = 0;
    let upstream_model = alias.upstream_model();

    loop {
        let key = match retry_key.take() {
            Some(key) => {
                same_key_attempt += 1;
                key
            }
            None => {
                same_key_attempt = 0;
                let selected_key =
                    match select_key_locked(app, &alias, session_id.as_deref(), &tried) {
                        Ok(result) => result,
                        Err(message) => return Ok(internal_error(&message)),
                    };
                match selected_key {
                    Ok(key) => {
                        tried.insert(key.name.clone());
                        key
                    }
                    Err(exc) => {
                        if last_failure_transient {
                            circuit_breaker_on_exhaustion(app, &alias);
                        }
                        return Err(CallError::NoAvailable(exc));
                    }
                }
            }
        };

        let key_value = match upstream_key_value_locked(app, &key) {
            Ok(value) => value,
            Err(message) => return Ok(internal_error(&message)),
        };
        let Some(key_value) = key_value else {
            record_usage(
                &app.state,
                &alias.alias,
                &usage_key_name(&key),
                599,
                None,
                session_id.as_deref(),
            );
            // 本地配置问题，不影响熔断判定。
            last_failure_transient = false;
            continue;
        };

        // opencode-go 上游必须携带 x-opencode-session（见 opencode_session_header）
        let oc_session = opencode_session_header(&alias, session_id.as_deref());
        let mut response: Option<reqwest::Response> = None;
        for attempt in 0..2 {
            let mut request = app.client.post(format!(
                "{}/chat/completions",
                alias.base_url.trim_end_matches('/')
            ));
            request = request
                .bearer_auth(key_value.clone())
                .header("content-type", "application/json");
            if let Some((name, value)) = &oc_session {
                request = request.header(*name, value.clone());
            }
            match request.json(&payload).send().await {
                Ok(resp) => {
                    response = Some(resp);
                    break;
                }
                Err(exc) => {
                    // 连接/请求层失败一律重试一次（2026-11-05 全池瘫痪事故）：本机流量经
                    // OpenClash 透明代理出网，节点抖动/连接被 RST 是常态；一次瞬时失败就
                    // 冻结唯一 key 会让所有会话同时不可用。重试会新建连接，真死主机两次
                    // 都失败再冻结，代价仅多一次建连。
                    if should_retry_upstream_send(attempt, exc.is_connect(), exc.is_timeout()) {
                        continue;
                    }
                    break;
                }
            }
        }
        let response = match response {
            Some(r) => r,
            None => {
                let exc_text = "upstream connect error";
                if let FailureAction::NextKeyTransient(message) =
                    handle_connect_failure(app, &alias, &key, exc_text, session_id.as_deref())
                {
                    ambiguous.push(key.clone());
                    last_failure_transient = true;
                    let _ = message;
                }
                continue;
            }
        };
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body_text = response.text().await.unwrap_or_default();
        let content = serde_json::from_str::<Value>(&body_text).unwrap_or_else(
            |_| json!({ "error": { "message": body_text, "type": "upstream_error" } }),
        );

        if status >= 400 {
            // 统一走分类动作；Abort 时上游错误体翻译成 Responses 错误。
            let usage = extract_usage(&content).cloned();
            match handle_response_failure(
                app,
                &alias,
                &key,
                status,
                &headers,
                &body_text,
                usage.as_ref(),
                session_id.as_deref(),
                same_key_attempt,
            ) {
                FailureAction::NextKey(_) => {
                    last_failure_transient = false;
                    continue;
                }
                FailureAction::NextKeyTransient(_) => {
                    ambiguous.push(key.clone());
                    last_failure_transient = true;
                    continue;
                }
                FailureAction::RetrySame(delay_ms, _) => {
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    retry_key = Some(key);
                    continue;
                }
                FailureAction::Abort { status, .. } => {
                    return Ok(json_status(
                        status_code(status),
                        translate::upstream_error_to_responses(&body_text),
                    ));
                }
            }
        }

        // 成功：差分冻结 + 清除 key×模型“不支持”记录。
        note_success_differential(app, &ambiguous);
        clear_unsupported_if_ok(app, &key, &alias, status);

        // 成功：翻译成 Responses 响应对象 + 记录 previous_response_id 历史与完整响应
        let response_id = translate::next_id("resp");
        let echo = translate::response_echo_fields(original);
        let body = translate::chat_to_responses(&content, &response_id, &upstream_model, &echo);
        let input_items = translate::extract_input_items(original);
        store::put_full(
            &response_id,
            translate::assistant_chat_messages(&content),
            body.clone(),
            input_items,
        );
        let mut resp = json_status(status_code(status), body);
        inject_router_headers(resp.headers_mut(), &alias);
        return Ok(resp);
    }
}

pub(crate) fn error_response(message: &str, code: &str, status: StatusCode) -> Response {
    json_status(status, translate::responses_error(message, code))
}

pub(crate) fn frozen_response(exc: NoAvailableKeyError) -> Response {
    let mut resp = json_status(
        StatusCode::TOO_MANY_REQUESTS,
        translate::responses_error(&exc.to_string(), "all_keys_frozen"),
    );
    if let Ok(value) = HeaderValue::from_str(&exc.retry_after.to_string()) {
        resp.headers_mut().insert("retry-after", value);
    }
    resp
}

// ---------------------------------------------------------------------------
// 响应生命周期端点：Get / Delete / Cancel / Compact / input_items / input_tokens
//
// 这些端点无 model 字段，无法走 alias 路由；一律基于本进程 store（翻译模式的响应）。
// 透传模式的响应不登记 store，get/delete/cancel 返回 not_found；compact 返回不支持。
// ---------------------------------------------------------------------------

/// `GET /v1/responses/{response_id}`：取完整 Response 对象（仅翻译模式登记过）。
pub(crate) async fn get_response(
    State(app): State<AppState>,
    headers: HeaderMap,
    Path(response_id): Path<String>,
) -> Response {
    if let Some(response) = validate_auth(&app.settings, &headers) {
        return response;
    }
    match store::get_response(&response_id) {
        Some(response) => json_status(StatusCode::OK, response),
        None => error_response(
            &format!("response not found: {response_id}"),
            "not_found",
            StatusCode::NOT_FOUND,
        ),
    }
}

/// `DELETE /v1/responses/{response_id}`：删除响应。
pub(crate) async fn delete_response(
    State(app): State<AppState>,
    headers: HeaderMap,
    Path(response_id): Path<String>,
) -> Response {
    if let Some(response) = validate_auth(&app.settings, &headers) {
        return response;
    }
    if store::delete(&response_id) {
        json_status(
            StatusCode::OK,
            json!({ "id": response_id, "object": "response", "deleted": true }),
        )
    } else {
        json_status(
            StatusCode::OK,
            json!({ "id": response_id, "object": "response", "deleted": false }),
        )
    }
}

/// `POST /v1/responses/{response_id}/cancel`：取消响应（翻译模式 store 里改 status）。
pub(crate) async fn cancel_response(
    State(app): State<AppState>,
    headers: HeaderMap,
    Path(response_id): Path<String>,
) -> Response {
    if let Some(response) = validate_auth(&app.settings, &headers) {
        return response;
    }
    match store::cancel(&response_id) {
        Some(response) => json_status(StatusCode::OK, response),
        None => error_response(
            &format!("response not found: {response_id}"),
            "not_found",
            StatusCode::NOT_FOUND,
        ),
    }
}

/// `POST /v1/responses/compact`：上下文压缩。
///
/// Router 自身无压缩能力；透传模式（alias 配置了 `responses_base_url` 且未关闭
/// responses_passthrough）把请求原样转发给上游 `{responses_base_url}/responses/compact`，
/// 是否支持由上游决定（上游不实现则原样返回其 404/501 错误）。
/// 纯翻译模式（仅 chat completions base_url，或透传被关闭）无压缩能力，返回 501。
pub(crate) async fn compact_response(
    State(app): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    if let Some(response) = validate_auth(&app.settings, &headers) {
        return response;
    }
    let Some(model_name) = payload.get("model").and_then(Value::as_str) else {
        return error_response(
            "compact requires a model parameter",
            "invalid_request_error",
            StatusCode::BAD_REQUEST,
        );
    };
    let session_id = extract_session_id(&payload, &headers);
    // compact 会把会话上下文发给模型做摘要，上下文可能含图——同样走视觉感知选路。
    let has_image = crate::routes::resp::payload_has_image(&payload);
    let routed = match app.state.lock() {
        Ok(mut state) => {
            state.route_aliases_vision_aware(model_name, session_id.as_deref(), has_image)
        }
        Err(_) => return internal_error("router state lock poisoned"),
    };
    if routed.vision_filtered_empty {
        return error_response(
            &format!(
                "model {model_name} has no vision-capable candidate (request contains images)"
            ),
            "no_vision_model",
            StatusCode::BAD_REQUEST,
        );
    }
    let route_aliases = routed.items;
    if route_aliases.is_empty() {
        return error_response(
            &format!("unsupported model alias: {model_name}"),
            "unsupported_model",
            StatusCode::NOT_FOUND,
        );
    }
    let mut last_frozen: Option<NoAvailableKeyError> = None;
    for base_alias in route_aliases {
        if !base_alias.passthrough_responses() {
            continue;
        }
        let alias = base_alias.clone();
        let upstream_payload = translate::prepare_passthrough_payload(
            &payload,
            &alias,
            session_id.as_deref(),
            app.settings.inject_prompt_cache_key,
        );
        match call_responses_passthrough(
            &app,
            alias,
            session_id.clone(),
            upstream_payload,
            "/responses/compact",
        )
        .await
        {
            Ok(response) => return response,
            Err(CallError::NoAvailable(exc)) => last_frozen = Some(exc),
        }
    }
    if let Some(exc) = last_frozen {
        return frozen_response(exc);
    }
    json_status(
        StatusCode::NOT_IMPLEMENTED,
        translate::responses_error(
            "compact is not supported by the router (no responses-native upstream available; add a provider with responses_base_url)",
            "unsupported_feature",
        ),
    )
}

/// `GET /v1/responses/{response_id}/input_items`：列出该响应的输入 items。
/// 支持 limit / order query 参数（OpenAI 标准：limit 1-100 默认 20，order asc/desc 默认 desc）。
pub(crate) async fn response_input_items(
    State(app): State<AppState>,
    headers: HeaderMap,
    Path(response_id): Path<String>,
    Query(query): Query<InputItemsQuery>,
) -> Response {
    if let Some(response) = validate_auth(&app.settings, &headers) {
        return response;
    }
    let items = match store::get_input_items(&response_id) {
        Some(items) => items,
        None => {
            return error_response(
                &format!("response not found: {response_id}"),
                "not_found",
                StatusCode::NOT_FOUND,
            );
        }
    };
    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let mut items = items;
    if query.order.as_deref().unwrap_or("desc") == "desc" {
        items.reverse();
    }
    items.truncate(limit);
    let (first_id, last_id) = match (items.first(), items.last()) {
        (Some(f), Some(l)) => (
            f.get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            l.get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
        _ => (String::new(), String::new()),
    };
    json_status(
        StatusCode::OK,
        json!({
            "object": "list",
            "data": Value::Array(items),
            "first_id": first_id,
            "last_id": last_id,
            "has_more": false,
        }),
    )
}

/// `POST /v1/responses/input_tokens`：估算输入 token 数（近似值，非精确计价）。
pub(crate) async fn response_input_tokens(
    State(app): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Response {
    if let Some(response) = validate_auth(&app.settings, &headers) {
        return response;
    }
    let tokens = translate::estimate_input_tokens(&payload);
    json_status(
        StatusCode::OK,
        json!({ "object": "response.input_tokens", "input_tokens": tokens }),
    )
}
