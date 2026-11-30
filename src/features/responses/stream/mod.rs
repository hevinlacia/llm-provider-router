//! Responses API 流式代理：按供应商配置决定透传或翻译。
//!
//! - **透传**（供应商配置了 `responses_base_url`，原生支持 Responses）：上游 SSE 原样转发，
//!   但带零输出守卫——首个内容事件前只缓冲，遇零输出可重试终止
//!   （如 Ark 容量异常时的 `incomplete/network_error`）则换 key/target 静默重试
//!   （见 `passthrough.rs`）。
//! - **翻译**（供应商只有 `base_url`）：把上游 chat completions SSE 翻译成 Responses API SSE 事件。
//!
//! 翻译事件序列（对照 openai SDK `ResponseStreamEvent`）：
//!   response.created
//!   -> response.output_item.added（message / reasoning / function_call 项）
//!   -> response.content_part.added / response.reasoning_summary_part.added
//!   -> response.output_text.delta / response.reasoning_summary_text.delta
//!      / response.function_call_arguments.delta
//!   -> 结束时 response.output_text.done / response.content_part.done
//!      / response.reasoning_summary_text.done / response.reasoning_summary_part.done
//!      / response.reasoning.done / response.function_call_arguments.done
//!      / response.output_item.done（每项）
//!   -> response.completed（带完整 output 与 usage）-> data: [DONE]
//!
//! 选 key / 重试 / 冻结 / 用量记录与 chat 流式主链路一致（复用 select 辅助）。

use crate::app::AppState;
use crate::config::{KeyRef, ModelAlias};
use crate::features::chat::payload::{log_upstream_failure, prepare_upstream_payload};
use crate::features::chat::select::{
    clear_unsupported_if_ok, extract_usage_from_stream, record_usage, select_key_locked,
    upstream_key_value_locked, usage_key_name,
};
use crate::features::responses::store;
use crate::features::responses::translate;
use crate::features::router::util::should_retry_upstream_send;
use crate::features::router::{
    apply_embedded_failure, circuit_breaker_on_exhaustion, extract_stream_error_event,
    handle_connect_failure, handle_embedded_failure, handle_response_failure, note_stream_break,
    note_success_differential, note_zero_output_incomplete, scan_error_event_text, FailureAction,
};
use crate::routes::resp::internal_error;
use axum::body::{Body, Bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::HashSet;

mod passthrough;
use passthrough::{FeedAction, PassthroughGuard};

/// chat SSE 流的跨 chunk 行解析器。
///
/// 上游（尤其 Cloudflare 类聚合缓冲网关）会把 SSE 行从 TCP chunk 中间截断；
/// 按 chunk 直接 `lines()` 分行会把半行 delta 双向丢弃（前半行 JSON 解析失败、
/// 后半行无 `data:` 前缀），表现为 tool-call arguments 随机缺块
/// （2026-11-12 deepseek v4.1 flash 故障根因；与透传守卫 PassthroughGuard、
/// anthropic 翻译 SseTranslator 的 line_buf 同一模式）。
struct ChatSseLineParser {
    line_buf: Vec<u8>,
}

impl ChatSseLineParser {
    fn new() -> Self {
        Self {
            line_buf: Vec::new(),
        }
    }

    /// 喂入一个上游 chunk，返回其中完整行解析出的 SSE data JSON。
    /// 尾部不完整行留在缓冲，等下一个 chunk 拼齐。
    fn feed(&mut self, chunk: &[u8]) -> Vec<Value> {
        self.line_buf.extend_from_slice(chunk);
        let mut events = Vec::new();
        let mut consumed = 0usize;
        while let Some(rel) = self.line_buf[consumed..].iter().position(|&b| b == b'\n') {
            let end = consumed + rel;
            let text = String::from_utf8_lossy(&self.line_buf[consumed..end]).into_owned();
            consumed = end + 1;
            if let Some(value) = Self::parse_data_line(&text) {
                events.push(value);
            }
        }
        self.line_buf.drain(..consumed);
        events
    }

    /// 单行 → SSE data JSON；非 data 行 / [DONE] / 无法解析的载荷 → None。
    fn parse_data_line(line: &str) -> Option<Value> {
        let trimmed = line.trim();
        let data = trimmed.strip_prefix("data:")?;
        let body = data.trim();
        if body == "[DONE]" {
            return None;
        }
        serde_json::from_str::<Value>(body).ok()
    }

    /// 流尾兜底：上游最后一帧可能没有结尾换行，残留半行仍需解析
    ///（否则 finish_reason 所在帧会丢，正常结束被误判成 interrupted）。
    ///（REQ-323 2026-11-19 补充；feed 只消费到 `\n`，残尾留在这里收。）
    fn finish(&mut self) -> Vec<Value> {
        if self.line_buf.is_empty() {
            return Vec::new();
        }
        let rest = std::mem::take(&mut self.line_buf);
        let text = String::from_utf8_lossy(&rest).into_owned();
        Self::parse_data_line(&text).into_iter().collect()
    }
}

pub(crate) async fn stream_responses_route(
    app: AppState,
    aliases: Vec<ModelAlias>,
    session_id: Option<String>,
    original_payload: Value,
    chat_payload: Option<Value>,
) -> Response {
    // 流式响应头取首选候选的保守窗口提示（与 chat 流式一致）
    let stream_headers: Option<(String, String, String, Option<u32>, Option<u32>)> =
        aliases.first().map(|first| {
            (
                first.alias.clone(),
                first.provider(),
                first.upstream_model(),
                first.context_window,
                first.max_output_tokens,
            )
        });

    let stream = async_stream::stream! {
        let mut last_error: Option<String> = None;
        let mut total_tried: usize = 0;
        let mut failed_alias: String = aliases.first().map(|a| a.alias.clone()).unwrap_or_else(|| "router".to_string());
        for base_alias in aliases {
            let alias = base_alias.clone();
            let is_passthrough = alias.passthrough_responses();
            // 空地址防护：所选模式对应的供应商地址未配置时给出明确错误，而不是发向坏 URL
            let endpoint_missing = if is_passthrough {
                alias
                    .responses_base_url
                    .as_deref()
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true)
            } else {
                alias.base_url.trim().is_empty()
            };
            if endpoint_missing {
                yield Ok::<Bytes, std::convert::Infallible>(Bytes::from(sse_responses_failed_event(
                    "configuration_error",
                    if is_passthrough {
                        "provider responses_base_url is empty; cannot pass through /v1/responses"
                    } else {
                        "provider has no chat completions base_url configured; cannot translate /v1/responses"
                    },
                    false,
                )));
                return;
            }
            let (endpoint, upstream_payload) = if is_passthrough {
                // 透传：只改写 model 名，原样发到供应商 Responses 端点
                let responses_base = alias
                    .responses_base_url
                    .clone()
                    .unwrap_or_default();
                (
                    format!("{}/responses", responses_base.trim_end_matches('/')),
                    translate::prepare_passthrough_payload(
                        &original_payload,
                        &alias,
                        session_id.as_deref(),
                        app.settings.inject_prompt_cache_key,
                    ),
                )
            } else {
                // 翻译：Responses 请求已转成 chat 载荷，发到 chat 端点
                let chat = chat_payload
                    .as_ref()
                    .expect("translate-mode stream requires chat_payload")
                    .clone();
                (
                    format!("{}/chat/completions", alias.base_url.trim_end_matches('/')),
                    prepare_upstream_payload(&chat, &alias),
                )
            };
            let upstream_model = alias.upstream_model();
            let mut tried = HashSet::new();
            // transient 失败但未冻结的 key：同请求内同行 key 成功时差分冻结。
            let mut ambiguous: Vec<KeyRef> = Vec::new();
            // 末次失败是否 transient（全池耗尽时决定是否触发熔断）。
            let mut last_failure_transient = false;
            // 同 key 重试状态（RetrySame 时绕过 select 直接复用该 key）。
            let mut retry_key: Option<KeyRef> = None;
            let mut same_key_attempt: usize = 0;

            loop {
                let key = match retry_key.take() {
                    Some(key) => {
                        same_key_attempt += 1;
                        key
                    }
                    None => {
                        same_key_attempt = 0;
                        let selected_key = match select_key_locked(
                            &app,
                            &alias,
                            session_id.as_deref(),
                            &tried,
                        ) {
                            Ok(result) => result,
                            Err(message) => {
                                yield Ok(Bytes::from(sse_responses_failed_event(
                                    "upstream_exhausted",
                                    &message,
                                    true,
                                )));
                                return;
                            }
                        };
                        match selected_key {
                            Ok(key) => {
                                tried.insert(key.name.clone());
                                total_tried += 1;
                                failed_alias = alias.alias.clone();
                                key
                            }
                            Err(exc) => {
                                // key 全冻结/不可用：transient 耗尽时全池短熔断后
                                // fallback 下一个 target；若所有 target 都无可用 key
                                // （如 zp 冻结后仅剩单目标），流尾必须下发明确错误
                                // （含 retry-after 提示）而非空流（客户端会当成传输截断反复重试）。
                                if last_failure_transient {
                                    circuit_breaker_on_exhaustion(&app, &alias);
                                }
                                last_error.get_or_insert(exc.to_string());
                                break;
                            }
                        }
                    }
                };
                let key_value = match upstream_key_value_locked(&app, &key) {
                    Ok(value) => value,
                    Err(message) => {
                        yield Ok(Bytes::from(sse_responses_failed_event(
                            "configuration_error",
                            &message,
                            false,
                        )));
                        return;
                    }
                };
                let Some(key_value) = key_value else {
                    record_usage(&app.state, &alias.alias, &usage_key_name(&key), 599, None, session_id.as_deref());
                    // 本地配置问题，不影响熔断判定。
                    last_failure_transient = false;
                    last_error = Some(format!(
                        "missing key value for {} ({})",
                        usage_key_name(&key),
                        key.value_source_hint()
                    ));
                    continue;
                };

                // opencode-go 上游必须携带 x-opencode-session（见 opencode_session_header）
                let oc_session = crate::routes::session_fingerprint::opencode_session_header(
                    &alias,
                    session_id.as_deref(),
                );
                let mut response: Option<reqwest::Response> = None;
                let mut last_exc: Option<String> = None;
                for attempt in 0..2 {
                    let mut request = app
                        .client
                        .post(&endpoint)
                        .bearer_auth(key_value.clone())
                        .header(CONTENT_TYPE, "application/json");
                    if let Some((name, value)) = &oc_session {
                        request = request.header(*name, value.clone());
                    }
                    match request.json(&upstream_payload).send().await
                    {
                        Ok(resp) => {
                            response = Some(resp);
                            break;
                        }
                        Err(exc) => {
                            // 连接/请求层失败一律重试一次（2026-11-05 全池瘫痪事故）：本机
                            // 流量经 OpenClash 透明代理出网，节点抖动/连接被 RST 是常态；一次
                            // 瞬时失败就冻结唯一 key 会让所有会话同时不可用。重试会新建连接，
                            // 真死主机两次都失败再冻结，代价仅多一次建连。
                            last_exc = Some(exc.to_string());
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
                        let exc_text =
                            last_exc.unwrap_or_else(|| "upstream connect error".to_string());
                        if let FailureAction::NextKeyTransient(message) =
                            handle_connect_failure(&app, &alias, &key, &exc_text, session_id.as_deref())
                        {
                            ambiguous.push(key.clone());
                            last_failure_transient = true;
                            last_error = Some(message);
                        }
                        continue;
                    }
                };

                let status = response.status().as_u16();
                if status >= 400 {
                    // 统一走分类动作（失效/限流冻结换 key；模型不支持直接报错；其他类重试后切 key）。
                    let headers = response.headers().clone();
                    let body_text = response.text().await.unwrap_or_default();
                    let usage = extract_usage_from_stream(&body_text)
                        .or_else(|| serde_json::from_str::<Value>(&body_text).ok().and_then(|v| v.get("usage").filter(|u| u.is_object()).cloned()));
                    match handle_response_failure(
                        &app,
                        &alias,
                        &key,
                        status,
                        &headers,
                        &body_text,
                        usage.as_ref(),
                        session_id.as_deref(),
                        same_key_attempt,
                    ) {
                        FailureAction::NextKey(message) => {
                            // 记录失败：若本 alias 所有 key 都失败且没有后备 target，
                            // 流尾必须 yield 一个带状态的 SSE error 事件，而不是以
                            // 200 空流静默结束（客户端会当成传输截断反复重试）。
                            last_failure_transient = false;
                            last_error = Some(message);
                            continue;
                        }
                        FailureAction::NextKeyTransient(message) => {
                            ambiguous.push(key.clone());
                            last_failure_transient = true;
                            last_error = Some(message);
                            continue;
                        }
                        FailureAction::RetrySame(delay_ms, message) => {
                            last_error = Some(message);
                            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                            retry_key = Some(key);
                            continue;
                        }
                        FailureAction::Abort { message, .. } => {
                            // 转成 Responses response.failed 事件（pi 可识别、可自动重试）
                            yield Ok(Bytes::from(sse_responses_failed_event(
                                "upstream_error",
                                &message,
                                true,
                            )));
                            return;
                        }
                    }
                }

                // 正常流：按模式处理（透传原样转发 / 翻译成 Responses 事件）
                let mut bytes_stream = response.bytes_stream();
                let mut body_text = Vec::new();
                if is_passthrough {
                    // 透传 + 零输出守卫：首个内容事件前只缓冲不转发；
                    // 遇到零输出可重试终止（如 Ark 容量异常时的
                    // incomplete/network_error，实测 ~180s 零产出后中止）时，
                    // 客户端尚无任何字节，按 transient 失败换 key/target 静默重试，
                    // 并对该 key 做短差分冻结避免后续请求继续踩同一坏 key。
                    let mut guard = PassthroughGuard::new();
                    let mut retry_zero_output: Option<String> = None;
                    while let Some(item) = bytes_stream.next().await {
                        match item {
                            Ok(chunk) => {
                                body_text.extend_from_slice(&chunk);
                                match guard.feed(&chunk) {
                                    FeedAction::Forward { prefix } => {
                                        if !prefix.is_empty() {
                                            yield Ok(Bytes::from(prefix));
                                        }
                                        yield Ok(chunk);
                                    }
                                    FeedAction::Buffered => {}
                                    FeedAction::RetryZeroOutput(reason) => {
                                        retry_zero_output = Some(reason);
                                        break;
                                    }
                                }
                            }
                            Err(exc) => {
                                // 中流断开：补观测（usage/598 + errors 页 + journal/diag，可定位坏上游），
                                // 并解除粘性绑定，下次请求重新选 key。
                                note_stream_break(
                                    &app,
                                    &alias,
                                    &key,
                                    &exc.to_string(),
                                    exc.is_timeout(),
                                    body_text.len(),
                                    session_id.as_deref(),
                                );
                                yield Ok(Bytes::from(sse_stream_break_event(
                                    &alias.alias,
                                    &alias.provider(),
                                    &key.name,
                                    body_text.len(),
                                    &exc.to_string(),
                                    exc.is_timeout(),
                                )));
                                return;
                            }
                        }
                    }
                    if let Some(reason) = retry_zero_output {
                        // 缓冲期识别的两类可重试终止（客户端均零字节，换 key 静默重试）：
                        // a) 上游错误事件（智谱 HTTP 200 流内限流/网络错误等）→ 走
                        //    分类动作（限流/invalid 分类冻结 + 解绑会话粘性），
                        //    REQ-367 新增；
                        // b) incomplete/network_error → 原零输出差分冻结。
                        let buffered_text = String::from_utf8_lossy(&body_text);
                        if let Some((code, message)) = scan_error_event_text(&buffered_text) {
                            apply_embedded_failure(
                                &app,
                                &alias,
                                &key,
                                &code,
                                &message,
                                session_id.as_deref(),
                            );
                        } else {
                            note_zero_output_incomplete(
                                &app,
                                &alias,
                                &key,
                                &reason,
                                session_id.as_deref(),
                            );
                        }
                        last_failure_transient = true;
                        last_error = Some(format!(
                            "zero-output incomplete from {}/{}: {}",
                            alias.alias,
                            key.name,
                            reason
                        ));
                        // 本次尝试未向客户端发出任何字节：不记 usage、不做成功差分，
                        // 直接进入下一 key/target。
                        continue;
                    }
                } else {
                    // 翻译：chat SSE -> Responses 事件
                    let echo = translate::response_echo_fields(&original_payload);
                    let mut sse = ResponsesSse::with_echo(&upstream_model, &echo);
                    // 跨 chunk 行重组（ChatSseLineParser）：上游 SSE 行可能被 TCP 分片
                    // 切成两半，逐 chunk `lines()` 会把半行当成坏行丢弃（内容/工具调用
                    // delta 以及 finish_reason 一起丢，收尾降级 incomplete/interrupted）。
                    let mut line_parser = ChatSseLineParser::new();
                    while let Some(item) = bytes_stream.next().await {
                        match item {
                            Ok(chunk) => {
                                body_text.extend_from_slice(&chunk);
                                for value in line_parser.feed(&chunk) {
                                    // 流内错误事件（chat 错误体如 zp 5 小时限额）：冻结坏 key + 解绑会话，
                                    // 并向客户端下发 Responses 错误事件后终止流；
                                    // 本请求已开始无法换 key，冻结保证下次请求自动故障切换。
                                    if let Some(found) = extract_stream_error_event(&value) {
                                        let (code, message) = found;
                                        apply_embedded_failure(
                                            &app,
                                            &alias,
                                            &key,
                                            &code,
                                            &message,
                                            session_id.as_deref(),
                                        );
                                        yield Ok(Bytes::from(sse_responses_failed_event(
                                            &code,
                                            &message,
                                            true,
                                        )));
                                        return;
                                    }
                                    let events = sse.feed(&value);
                                    if !events.is_empty() {
                                        yield Ok(Bytes::from(events));
                                    }
                                }
                            }
                            Err(exc) => {
                                // 中流断开：补观测（usage/598 + errors 页 + journal/diag，可定位坏上游），
                                // 并解除粘性绑定，下次请求重新选 key。
                                note_stream_break(
                                    &app,
                                    &alias,
                                    &key,
                                    &exc.to_string(),
                                    exc.is_timeout(),
                                    body_text.len(),
                                    session_id.as_deref(),
                                );
                                yield Ok(Bytes::from(sse_stream_break_event(
                                    &alias.alias,
                                    &alias.provider(),
                                    &key.name,
                                    body_text.len(),
                                    &exc.to_string(),
                                    exc.is_timeout(),
                                )));
                                return;
                            }
                        }
                    }
                    // 流尾兜底：解析无结尾换行的残留半行（REQ-323 补充）。
                    for value in line_parser.finish() {
                        let events = sse.feed(&value);
                        if !events.is_empty() {
                            yield Ok(Bytes::from(events));
                        }
                    }
                    let (events, (resp_id, history, response)) = sse.finish();
                    if !events.is_empty() {
                        yield Ok(Bytes::from(events));
                    }
                    let input_items = translate::extract_input_items(&original_payload);
                    store::put_full(&resp_id, history, response, input_items);
                }
                let body_text = String::from_utf8_lossy(&body_text).to_string();
                // 流内/嵌入错误（HTTP 200 但流里携带 error / response.failed）：
                // 识别并冻结坏 key；流已提交无法对本请求换 key 重试，
                // 冻结 + 解绑保证下一次请求自动故障切换到健康 target。
                // （翻译分支检测到错误时已提前返回，此处主要覆盖透传分支。）
                let embedded = scan_error_event_text(&body_text);
                let stream_failed =
                    handle_embedded_failure(&app, &alias, &key, &body_text, session_id.as_deref());
                if let Some((code, message)) = embedded {
                    // 流已提交（可能已转发部分/全部上游字节）：补发 pi 可识别的
                    // response.failed 终态事件，替代此前无声 EOF —— 否则 pi 端
                    // 报 "stream ended before a terminal response event"
                    // （REQ-367：智谱 HTTP 200 流内限流/网络错误的现场症状）。
                    yield Ok(Bytes::from(sse_responses_failed_event(&code, &message, true)));
                }
                if !stream_failed {
                    // 请求内差分冻结：本请求先 transient 失败过的 key 在此被同行成功反向冻结。
                    // 流实际失败时不做差分冻结（同行成功的前提不成立）。
                    note_success_differential(&app, &ambiguous);
                }
                let usage = extract_usage_from_stream(&body_text)
                    .or_else(|| extract_responses_usage_from_stream(&body_text));
                record_usage(&app.state, &alias.alias, &usage_key_name(&key), status, usage.as_ref(), session_id.as_deref());
                log_upstream_failure(&alias, status, &body_text);
                if !stream_failed {
                    clear_unsupported_if_ok(&app, &key, &alias, status);
                }
                return;
            }
        }
        if let Some(error) = last_error {
            let shown = if total_tried > 0 { total_tried } else { 1 };
            let alias = if total_tried > 0 { failed_alias } else { "router".to_string() };
            yield Ok(Bytes::from(sse_responses_failed_event(
                "upstream_exhausted",
                &format!("all {shown} upstream keys failed for {alias}: {error}"),
                true,
            )));
        }
    };

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/event-stream");
    if let Some((alias, provider, upstream, context_window, max_output)) = stream_headers {
        if let Ok(hv) = HeaderValue::from_str(&alias) {
            builder = builder.header("x-llm-router-model", hv);
        }
        if let Ok(hv) = HeaderValue::from_str(&provider) {
            builder = builder.header("x-llm-router-provider", hv);
        }
        if let Ok(hv) = HeaderValue::from_str(&upstream) {
            builder = builder.header("x-llm-router-upstream-model", hv);
        }
        if let Some(v) = context_window {
            if let Ok(hv) = HeaderValue::from_str(&v.to_string()) {
                builder = builder.header("x-llm-router-context-window", hv);
            }
        }
        if let Some(v) = max_output {
            if let Ok(hv) = HeaderValue::from_str(&v.to_string()) {
                builder = builder.header("x-llm-router-max-output", hv);
            }
        }
    }
    builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| internal_error("failed to create streaming response"))
}

// ---------------------------------------------------------------------------
// SSE 状态机
// ---------------------------------------------------------------------------

struct MessageState {
    item_id: String,
    text: String,
    output_index: usize,
    content_index: usize,
}

struct ReasoningState {
    item_id: String,
    text: String,
    output_index: usize,
    content_index: usize,
    summary_index: usize,
}

struct ToolState {
    index: usize,
    item_id: String,
    call_id: String,
    name: String,
    arguments: String,
    output_index: usize,
}

pub(crate) struct ResponsesSse {
    response_id: String,
    created_at: i64,
    model: String,
    echo: Value,
    output_index: usize,
    message: Option<MessageState>,
    reasoning: Option<ReasoningState>,
    tool_calls: Vec<ToolState>,
    usage: Option<Value>,
    emitted_created: bool,
    sequence: u64,
    /// 上游给出的 finish_reason 原值（如 stop / length / tool_calls），
    /// 断流时为空；供收尾选择 incomplete_details 语义。
    finish_reason: Option<String>,
}

impl ResponsesSse {
    /// 带请求回显字段构造（echo 来自 translate::response_echo_fields）。
    /// 不传回显时用空对象（等价于历史 `new` 行为）。
    pub(crate) fn with_echo(model: &str, echo: &Value) -> Self {
        Self {
            response_id: translate::next_id("resp"),
            created_at: translate::now_ts(),
            model: model.to_string(),
            echo: if echo.is_null() {
                json!({})
            } else {
                echo.clone()
            },
            output_index: 0,
            message: None,
            reasoning: None,
            tool_calls: Vec::new(),
            usage: None,
            emitted_created: false,
            sequence: 0,
            finish_reason: None,
        }
    }

    fn next_seq(&mut self) -> u64 {
        self.sequence += 1;
        self.sequence
    }

    /// 处理一个上游 chat chunk，返回要下发的 Responses SSE 文本（可能为空）。
    pub(crate) fn feed(&mut self, chunk: &Value) -> String {
        let mut out = String::new();
        if !self.emitted_created {
            self.emitted_created = true;
            out.push_str(&sse_event(
                "response.created",
                json!({ "response": self.response_snapshot("in_progress") }),
            ));
        }
        // 上游可能把 usage 放在最终 chunk
        if let Some(usage) = chunk.get("usage").filter(|v| v.is_object()) {
            self.usage = Some(usage.clone());
        }
        let Some(choice) = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
        else {
            return out;
        };
        let delta = choice.get("delta").cloned().unwrap_or_else(|| json!({}));

        // 推理内容（deepseek reasoning_content / 部分网关 delta.reasoning）
        if let Some(rc) = delta.get("reasoning_content").and_then(Value::as_str) {
            if !rc.is_empty() {
                self.push_reasoning_delta(&mut out, rc);
            }
        }
        if let Some(rc) = delta.get("reasoning").and_then(Value::as_str) {
            if !rc.is_empty() {
                self.push_reasoning_delta(&mut out, rc);
            }
        }
        // 正文
        if let Some(text) = delta.get("content").and_then(Value::as_str) {
            if !text.is_empty() {
                self.push_message_delta(&mut out, text);
            }
        }
        // 工具调用
        if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                self.feed_tool_call(tc, &mut out);
            }
        }
        // finish_reason：追踪上游结束信号。标准上游会在流尾的 choice 上带
        // finish_reason（stop / length / tool_calls）；缺失即代表流未正常结束。
        if let Some(fr) = choice.get("finish_reason").and_then(Value::as_str) {
            if !fr.is_empty() {
                self.finish_reason = Some(fr.to_string());
            }
        }

        out
    }

    /// 收尾：下发所有 done 事件 + response.completed + [DONE]。
    /// 返回 (sse 文本, (response_id, 供 previous_response_id 回填的 chat 消息, 完整 Response 对象))。
    pub(crate) fn finish(mut self) -> (String, (String, Vec<Value>, Value)) {
        let mut out = String::new();
        if !self.emitted_created {
            self.emitted_created = true;
            out.push_str(&sse_event(
                "response.created",
                json!({ "response": self.response_snapshot("in_progress") }),
            ));
        }
        let mut items: Vec<(usize, Value)> = Vec::new();

        // reasoning
        if let Some(rs) = self.reasoning.take() {
            self.push_seq(
                &mut out,
                "response.reasoning_summary_text.done",
                json!({
                    "item_id": rs.item_id,
                    "output_index": rs.output_index,
                    "summary_index": rs.summary_index,
                    "text": rs.text,
                }),
            );
            self.push_seq(
                &mut out,
                "response.reasoning_summary_part.done",
                json!({
                    "item_id": rs.item_id,
                    "output_index": rs.output_index,
                    "summary_index": rs.summary_index,
                    "part": { "type": "summary_text", "text": rs.text },
                }),
            );
            self.push_seq(
                &mut out,
                "response.reasoning.done",
                json!({
                    "item_id": rs.item_id,
                    "output_index": rs.output_index,
                    "content_index": rs.content_index,
                    "text": rs.text,
                }),
            );
            let item = json!({
                "id": rs.item_id,
                "type": "reasoning",
                "status": "completed",
                "summary": [{ "type": "summary_text", "text": rs.text }],
            });
            items.push((rs.output_index, item.clone()));
            self.push_seq(
                &mut out,
                "response.output_item.done",
                json!({ "output_index": rs.output_index, "item": item }),
            );
        }

        // message
        if let Some(m) = self.message.take() {
            self.push_seq(
                &mut out,
                "response.output_text.done",
                json!({
                    "item_id": m.item_id,
                    "output_index": m.output_index,
                    "content_index": m.content_index,
                    "text": m.text,
                }),
            );
            self.push_seq(
                &mut out,
                "response.content_part.done",
                json!({
                    "item_id": m.item_id,
                    "output_index": m.output_index,
                    "content_index": m.content_index,
                    "part": { "type": "output_text", "text": m.text, "annotations": [] },
                }),
            );
            let item = json!({
                "id": m.item_id,
                "type": "message",
                "status": "completed",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": m.text, "annotations": [] }],
            });
            items.push((m.output_index, item.clone()));
            self.push_seq(
                &mut out,
                "response.output_item.done",
                json!({ "output_index": m.output_index, "item": item }),
            );
        }

        // tool calls
        let tool_calls: Vec<ToolState> = self.tool_calls.drain(..).collect();
        for tc in tool_calls {
            self.push_seq(
                &mut out,
                "response.function_call_arguments.done",
                json!({
                    "item_id": tc.item_id,
                    "output_index": tc.output_index,
                    "arguments": tc.arguments,
                }),
            );
            let item = json!({
                "id": tc.item_id,
                "type": "function_call",
                "status": "completed",
                "call_id": tc.call_id,
                "name": tc.name,
                "arguments": tc.arguments,
            });
            items.push((tc.output_index, item.clone()));
            self.push_seq(
                &mut out,
                "response.output_item.done",
                json!({ "output_index": tc.output_index, "item": item }),
            );
        }

        items.sort_by_key(|(idx, _)| *idx);
        let output: Vec<Value> = items.into_iter().map(|(_, v)| v).collect();
        let history = self.history_from_output(&output);
        // 收尾状态判定：上游给出正常结束信号（stop/tool_calls）才算 completed；
        // 明确 length 截断标记为 incomplete/max_output_tokens；流中途断（无
        // finish_reason）标记为 incomplete/interrupted。这样客户端（pi-ai
        // mapStopReason: "incomplete" -> "length"）能感知输出不完整，走
        // max-tokens/重试路径，而不是把半截输出当成正常 stop。
        let (status, incomplete_details) = match self.finish_reason.as_deref() {
            Some("stop") | Some("tool_calls") => ("completed", Value::Null),
            Some("length") => ("incomplete", json!({ "reason": "max_output_tokens" })),
            // 无 finish_reason：上游断流/异常 EOF（含完全空流）
            _ => ("incomplete", json!({ "reason": "interrupted" })),
        };
        let mut response = self.response_with(status, output);
        response["incomplete_details"] = incomplete_details;
        let event = if status == "incomplete" {
            "response.incomplete"
        } else {
            "response.completed"
        };
        self.push_seq(&mut out, event, json!({ "response": response }));
        out.push_str("data: [DONE]\n\n");
        (out, (self.response_id.clone(), history, response))
    }

    fn ensure_message(&mut self, out: &mut String) {
        if self.message.is_some() {
            return;
        }
        let item_id = translate::next_id("msg");
        let output_index = self.output_index;
        self.output_index += 1;
        self.message = Some(MessageState {
            item_id: item_id.clone(),
            text: String::new(),
            output_index,
            content_index: 0,
        });
        self.push_seq(
            out,
            "response.output_item.added",
            json!({
                "output_index": output_index,
                "item": {
                    "id": item_id,
                    "type": "message",
                    "role": "assistant",
                    "status": "in_progress",
                    "content": [],
                },
            }),
        );
        self.push_seq(
            out,
            "response.content_part.added",
            json!({
                "item_id": item_id,
                "output_index": output_index,
                "content_index": 0,
                "part": { "type": "output_text", "text": "", "annotations": [] },
            }),
        );
    }

    /// 追加一段正文到当前 message 项并下发 response.output_text.delta。
    fn push_message_delta(&mut self, out: &mut String, delta_text: &str) {
        self.ensure_message(out);
        let meta = if let Some(m) = self.message.as_mut() {
            m.text.push_str(delta_text);
            Some((m.item_id.clone(), m.output_index, m.content_index))
        } else {
            None
        };
        if let Some((item_id, output_index, content_index)) = meta {
            self.push_seq(
                out,
                "response.output_text.delta",
                json!({
                    "item_id": item_id,
                    "output_index": output_index,
                    "content_index": content_index,
                    "delta": delta_text,
                }),
            );
        }
    }

    /// 追加一段推理文本到当前 reasoning 项并下发 response.reasoning_summary_text.delta。
    fn push_reasoning_delta(&mut self, out: &mut String, delta_text: &str) {
        self.ensure_reasoning(out);
        let meta = if let Some(rs) = self.reasoning.as_mut() {
            rs.text.push_str(delta_text);
            Some((rs.item_id.clone(), rs.output_index, rs.summary_index))
        } else {
            None
        };
        if let Some((item_id, output_index, summary_index)) = meta {
            self.push_seq(
                out,
                "response.reasoning_summary_text.delta",
                json!({
                    "item_id": item_id,
                    "output_index": output_index,
                    "summary_index": summary_index,
                    "delta": delta_text,
                }),
            );
        }
    }

    fn ensure_reasoning(&mut self, out: &mut String) {
        if self.reasoning.is_some() {
            return;
        }
        let item_id = translate::next_id("rs");
        let output_index = self.output_index;
        self.output_index += 1;
        self.reasoning = Some(ReasoningState {
            item_id: item_id.clone(),
            text: String::new(),
            output_index,
            content_index: 0,
            summary_index: 0,
        });
        self.push_seq(
            out,
            "response.output_item.added",
            json!({
                "output_index": output_index,
                "item": {
                    "id": item_id,
                    "type": "reasoning",
                    "status": "in_progress",
                    "summary": [],
                },
            }),
        );
        self.push_seq(
            out,
            "response.reasoning_summary_part.added",
            json!({
                "item_id": item_id,
                "output_index": output_index,
                "summary_index": 0,
                "part": { "type": "summary_text", "text": "" },
            }),
        );
    }

    fn feed_tool_call(&mut self, tc: &Value, out: &mut String) {
        let index = tc.get("index").and_then(Value::as_i64).unwrap_or(0) as usize;
        let existing_pos = self.tool_calls.iter().position(|t| t.index == index);
        let arguments = tc
            .pointer("/function/arguments")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match existing_pos {
            // 已有调用：累积 arguments 增量
            Some(p) => {
                if !arguments.is_empty() {
                    let meta = if let Some(t) = self.tool_calls.get_mut(p) {
                        t.arguments.push_str(arguments);
                        Some((t.item_id.clone(), t.output_index))
                    } else {
                        None
                    };
                    if let Some((item_id, output_index)) = meta {
                        self.push_seq(
                            out,
                            "response.function_call_arguments.delta",
                            json!({
                                "item_id": item_id,
                                "output_index": output_index,
                                "delta": arguments,
                            }),
                        );
                    }
                }
            }
            // 新调用：id 可能首帧带，也可能缺省，都先建项
            None => {
                let call_id = tc
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let call_id = if call_id.is_empty() {
                    translate::next_id("call")
                } else {
                    call_id
                };
                let name = tc
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let item_id = translate::next_id("fc");
                let output_index = self.output_index;
                self.output_index += 1;
                self.tool_calls.push(ToolState {
                    index,
                    item_id: item_id.clone(),
                    call_id: call_id.clone(),
                    name: name.clone(),
                    arguments: arguments.to_string(),
                    output_index,
                });
                self.push_seq(
                    out,
                    "response.output_item.added",
                    json!({
                        "output_index": output_index,
                        "item": {
                            "id": item_id,
                            "type": "function_call",
                            "call_id": call_id,
                            "name": name,
                            "arguments": "",
                        },
                    }),
                );
                if !arguments.is_empty() {
                    self.push_seq(
                        out,
                        "response.function_call_arguments.delta",
                        json!({
                            "item_id": item_id,
                            "output_index": output_index,
                            "delta": arguments,
                        }),
                    );
                }
            }
        }
    }

    fn push_seq(&mut self, out: &mut String, event_type: &str, mut data: Value) {
        let seq = self.next_seq();
        if let Some(obj) = data.as_object_mut() {
            obj.insert("type".to_string(), json!(event_type));
            obj.insert("sequence_number".to_string(), json!(seq));
        }
        out.push_str(&sse_event(event_type, data));
    }

    fn response_snapshot(&self, status: &str) -> Value {
        self.response_with(status, Vec::new())
    }

    fn response_with(&self, status: &str, output: Vec<Value>) -> Value {
        // output_text = 所有 message 项 output_text 部分的拼接（与真实 Responses API 语义一致）
        let output_text: String = output
            .iter()
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("message"))
            .filter_map(|item| {
                item.get("content").and_then(Value::as_array).map(|parts| {
                    parts
                        .iter()
                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                        .collect::<String>()
                })
            })
            .collect();
        let echo = &self.echo;
        let instructions = echo.get("instructions").cloned().unwrap_or(Value::Null);
        let metadata = echo.get("metadata").cloned().unwrap_or(Value::Null);
        let temperature = echo.get("temperature").cloned().unwrap_or(Value::Null);
        let top_p = echo.get("top_p").cloned().unwrap_or(Value::Null);
        let max_output_tokens = echo
            .get("max_output_tokens")
            .cloned()
            .unwrap_or(Value::Null);
        let parallel_tool_calls = echo
            .get("parallel_tool_calls")
            .cloned()
            .unwrap_or(json!(true));
        let tool_choice = echo.get("tool_choice").cloned().unwrap_or(json!("auto"));
        let tools = echo.get("tools").cloned().unwrap_or(json!([]));
        let service_tier = echo.get("service_tier").cloned().unwrap_or(Value::Null);
        let truncation = echo.get("truncation").cloned().unwrap_or(Value::Null);
        let reasoning = echo.get("reasoning").cloned().unwrap_or(Value::Null);
        let text = echo.get("text").cloned().unwrap_or(Value::Null);
        let background = echo.get("background").cloned().unwrap_or(Value::Null);
        let conversation = echo.get("conversation").cloned().unwrap_or(Value::Null);
        let max_tool_calls = echo.get("max_tool_calls").cloned().unwrap_or(Value::Null);
        let top_logprobs = echo.get("top_logprobs").cloned().unwrap_or(Value::Null);
        let user = echo.get("user").cloned().unwrap_or(Value::Null);
        let store = echo.get("store").cloned().unwrap_or(json!(true));
        let previous_response_id = echo
            .get("previous_response_id")
            .cloned()
            .unwrap_or(Value::Null);
        json!({
            "id": self.response_id,
            "object": "response",
            "created_at": self.created_at,
            "completed_at": self.created_at,
            "status": status,
            "model": self.model,
            "output": Value::Array(output),
            "output_text": output_text,
            "usage": self.usage.clone().unwrap_or_else(translate::zero_usage),
            "error": Value::Null,
            "incomplete_details": Value::Null,
            "instructions": instructions,
            "metadata": metadata,
            "parallel_tool_calls": parallel_tool_calls,
            "temperature": temperature,
            "tool_choice": tool_choice,
            "tools": tools,
            "top_p": top_p,
            "max_output_tokens": max_output_tokens,
            "max_tool_calls": max_tool_calls,
            "background": background,
            "conversation": conversation,
            "previous_response_id": previous_response_id,
            "store": store,
            "service_tier": service_tier,
            "truncation": truncation,
            "reasoning": reasoning,
            "text": text,
            "user": user,
            "top_logprobs": top_logprobs,
            "prompt": Value::Null,
            "prompt_cache_key": Value::Null,
            "prompt_cache_options": Value::Null,
            "prompt_cache_retention": Value::Null,
            "moderation": Value::Null,
            "safety_identifier": Value::Null
        })
    }

    /// 从完整 output 项生成 assistant chat 消息（previous_response_id 回填用）。
    fn history_from_output(&self, output: &[Value]) -> Vec<Value> {
        let mut text = String::new();
        let mut tool_calls: Vec<Value> = Vec::new();
        for item in output {
            match item.get("type").and_then(Value::as_str) {
                Some("message") => {
                    if let Some(parts) = item.get("content").and_then(Value::as_array) {
                        for p in parts {
                            if p.get("type").and_then(Value::as_str) == Some("output_text") {
                                if let Some(t) = p.get("text").and_then(Value::as_str) {
                                    text.push_str(t);
                                }
                            }
                        }
                    }
                }
                Some("function_call") => {
                    let call_id = item
                        .get("call_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
                    let arguments = item
                        .get("arguments")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    tool_calls.push(json!({
                        "id": call_id,
                        "type": "function",
                        "function": { "name": name, "arguments": arguments }
                    }));
                }
                _ => {}
            }
        }
        if text.is_empty() && tool_calls.is_empty() {
            return Vec::new();
        }
        let mut msg = json!({ "role": "assistant" });
        if !text.is_empty() {
            msg["content"] = json!(text);
        } else {
            msg["content"] = Value::Null;
        }
        if !tool_calls.is_empty() {
            msg["tool_calls"] = Value::Array(tool_calls);
        }
        vec![msg]
    }
}

fn sse_event(event_type: &str, data: Value) -> String {
    format!("event: {event_type}\ndata: {}\n\n", data)
}

/// 客户端可见的错误终态（Responses `response.failed` 事件，pi 可识别）。
///
/// pi 端 SSE 解析按 payload `type` 字段分发：旧 `{"code","message"}` 形状
/// 不设置 sawTerminalResponseEvent，流 EOF 后 pi 报
/// "OpenAI Responses stream ended before a terminal response event"
/// （REQ-367 现场：智谱 HTTP 200 流内限流/网络错误原样透传后无声 EOF）。
/// 改发 `response.failed` 后 pi 抛 `code: message` 并终止于明确错误。
///
/// `retryable=true` 时 message 带可重试特征词（"provider returned an error"
/// 在 pi 的 RETRYABLE pattern 内），pi 层会自动换轮重试；
/// `retryable=false` 用于配置错误类（如 responses_base_url 未配置），
/// 不诱导无意义重试。
fn sse_responses_failed_event(code: &str, message: &str, retryable: bool) -> String {
    let message = if retryable {
        format!("provider returned an error (transient): {message}")
    } else {
        message.to_string()
    };
    let payload = json!({
        "type": "response.failed",
        "response": {
            "id": "resp_router_error",
            "status": "failed",
            "error": { "code": code, "message": message },
        },
    });
    let mut out = String::new();
    out.push_str(&sse_event("response.failed", payload));
    out.push_str("data: [DONE]\n\n");
    out
}

/// 中流断开（HTTP 200 已提交、SSE body 传输中途连接断开）的客户端错误事件。
/// 刻意不复用 "all N upstream keys failed"：那表示 key 耗尽可重试；
/// 这里是流已部分送达后无法换 key 重试，文案需可区分（REQ-189）。
/// 事件形状同样用 response.failed（pi 可识别），文案保留可区分特征。
fn sse_stream_break_event(
    alias: &str,
    provider: &str,
    key: &str,
    bytes: usize,
    exc: &str,
    is_timeout: bool,
) -> String {
    let timeout_hint = if is_timeout {
        " (read idle timeout)"
    } else {
        ""
    };
    let message = format!(
        "upstream stream broke mid-response after {bytes} bytes ({provider}/{key} for {alias}): {exc}{timeout_hint}"
    );
    sse_responses_failed_event("stream_break", &message, true)
}

/// 从 Responses SSE 流中提取 `response.completed` 事件的 usage（透传模式用量记录）。
fn extract_responses_usage_from_stream(body_text: &str) -> Option<Value> {
    let mut usage = None;
    for line in body_text.lines().map(str::trim) {
        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
            continue;
        };
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(data) {
            if let Some(u) = value
                .get("response")
                .and_then(|r| r.get("usage"))
                .filter(|u| u.is_object())
            {
                usage = Some(u.clone());
            }
        }
    }
    usage
}

#[cfg(test)]
mod tests;
