//! Anthropic API Handler 函数

use std::convert::Infallible;

use crate::kiro::model::events::Event;
use crate::kiro::parser::decoder::EventStreamDecoder;
use crate::kiro::parser::error::ParseError;
use crate::token;
use anyhow::Error;
use axum::{
    Json as JsonExtractor,
    body::Body,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Json, Response},
};
use bytes::Bytes;
use futures::{Stream, StreamExt, stream};
use serde_json::json;
use std::time::Duration;
use tokio::time::interval;
use uuid::Uuid;

use super::converter::{conversion_error_parts, convert_request, get_context_window_size};
use super::middleware::AppState;
use super::stream::{SseEvent, StreamContext};
use super::types::{
    CountTokensRequest, CountTokensResponse, ErrorResponse, MessagesRequest, Model, ModelsResponse,
    OutputConfig, Thinking,
};
use super::websearch;

/// 请求的 prompt 规模，用于在上下文超限错误里告诉客户端超出了多少
#[derive(Debug, Clone, Copy)]
struct PromptSize {
    /// 本地估算的 input tokens
    input_tokens: i32,
    /// 模型上下文窗口
    context_window: i32,
}

impl PromptSize {
    fn of(model: &str, input_tokens: i32) -> Self {
        Self {
            input_tokens,
            context_window: get_context_window_size(model),
        }
    }
}

/// 上下文超限错误文案
///
/// Claude Code 以 `prompt is too long` 识别上下文超限并触发 compact，再用
/// `prompt is too long…(\d+) tokens > (\d+)` 取出实际值与上限，按差值决定压缩多少。
/// 我们只有本地估算值，可能偏小：估算值大于窗口时才带上数字（Anthropic 官方格式），
/// 否则只给前缀，避免报出一个过小的差值导致压缩不够、再次超限。
fn prompt_too_long_message(size: Option<PromptSize>, upstream_reason: &str) -> String {
    match size {
        Some(PromptSize {
            input_tokens,
            context_window,
        }) if input_tokens > context_window => {
            format!("prompt is too long: {input_tokens} tokens > {context_window} maximum")
        }
        _ => format!(
            "prompt is too long: {upstream_reason}. Compact or reduce conversation history, system prompt, or tools."
        ),
    }
}

/// 将 KiroProvider 错误映射为 HTTP 响应
///
/// `prompt_size` 为 `None` 时（如纯透传路径）上下文超限错误不带 token 数。
fn map_provider_error(
    err: Error,
    passthrough_retry_after: bool,
    prompt_size: Option<PromptSize>,
) -> Response {
    let err_str = err.to_string();

    // 上下文窗口满了（对话历史累积超出模型上下文窗口限制）/ 单次输入太长
    let too_long_reason = if err_str.contains("CONTENT_LENGTH_EXCEEDS_THRESHOLD") {
        Some("context window is full (upstream CONTENT_LENGTH_EXCEEDS_THRESHOLD)")
    } else if err_str.contains("Input is too long") {
        Some("input exceeds the upstream limit")
    } else {
        None
    };
    if let Some(reason) = too_long_reason {
        let message = prompt_too_long_message(prompt_size, reason);
        tracing::warn!(
            error = %err,
            input_tokens = prompt_size.map(|s| s.input_tokens),
            context_window = prompt_size.map(|s| s.context_window),
            client_message = %message,
            "上游拒绝请求：上下文超限（不应重试）"
        );
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::new("invalid_request_error", message)),
        )
            .into_response();
    }

    // 上游 HTTP 错误：对客户端可正确处理的状态码做透传（429 限流让客户端退避重试、
    // 402 额度耗尽让客户端感知），其余仍按 502 处理，不向客户端暴露凭据/权限细节。
    if let Some(api_err) = err.downcast_ref::<crate::kiro::provider::UpstreamApiError>() {
        match api_err.status {
            429 => {
                tracing::warn!(error = %err, "限流，透传 429 给客户端");
                let mut resp = (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(ErrorResponse::new(
                        "rate_limit_error",
                        "Rate limit reached. Please retry after the indicated delay.",
                    )),
                )
                    .into_response();
                crate::common::provider_error::insert_retry_after_header(
                    &mut resp,
                    api_err.retry_after,
                    passthrough_retry_after,
                );
                return resp;
            }
            402 => {
                tracing::warn!(error = %err, "上游额度耗尽，透传 402 给客户端");
                return (
                    StatusCode::PAYMENT_REQUIRED,
                    Json(ErrorResponse::new(
                        "api_error",
                        "Upstream credential quota exhausted.",
                    )),
                )
                    .into_response();
            }
            _ => {}
        }
    }

    tracing::error!("Kiro API 调用失败: {}", err);
    (
        StatusCode::BAD_GATEWAY,
        Json(ErrorResponse::new(
            "api_error",
            format!("上游 API 调用失败: {}", err),
        )),
    )
        .into_response()
}

/// GET /metrics — Prometheus 文本格式指标（无需认证）
pub async fn metrics(State(state): State<AppState>) -> impl IntoResponse {
    let (available, total) = match &state.kiro_provider {
        Some(p) => (p.available_credentials(), p.total_credentials()),
        None => (0, 0),
    };
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        crate::metrics::METRICS.render_prometheus(available, total),
    )
}

/// GET /healthz — 进程存活探针（无需认证）
pub async fn healthz() -> impl IntoResponse {
    Json(json!({ "status": "ok" }))
}

/// GET /readyz — 就绪探针：至少有一个未禁用的凭据（无需认证）
pub async fn readyz(State(state): State<AppState>) -> impl IntoResponse {
    match &state.kiro_provider {
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "not_ready",
                "reason": "kiro_provider_not_configured"
            })),
        )
            .into_response(),
        Some(provider) => {
            let available = provider.available_credentials();
            let total = provider.total_credentials();
            if available == 0 {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({
                        "status": "not_ready",
                        "reason": "no_available_credentials",
                        "total": total,
                        "available": available
                    })),
                )
                    .into_response()
            } else {
                (
                    StatusCode::OK,
                    Json(json!({
                        "status": "ready",
                        "total": total,
                        "available": available
                    })),
                )
                    .into_response()
            }
        }
    }
}

/// GET /v1/models
///
/// 返回可用的模型列表。
///
/// 列表由模型注册表（配置 `models` 或内置默认表）驱动：每个模型定义自动派生
/// 基础变体与 `-thinking` 变体两条记录。
pub async fn get_models() -> impl IntoResponse {
    tracing::info!("Received GET /v1/models request");

    let mut models = Vec::new();
    for def in super::converter::registered_models().iter() {
        // 基础变体
        models.push(Model {
            id: def.display_id.clone(),
            object: "model".to_string(),
            created: def.created,
            created_at: def.created,
            owned_by: "anthropic".to_string(),
            display_name: def.display_name.clone(),
            model_type: "model".to_string(),
            max_tokens: def.max_tokens,
        });
        // thinking 变体
        models.push(Model {
            id: format!("{}-thinking", def.display_id),
            object: "model".to_string(),
            created: def.created,
            created_at: def.created,
            owned_by: "anthropic".to_string(),
            display_name: format!("{} (Thinking)", def.display_name),
            model_type: "model".to_string(),
            max_tokens: def.max_tokens,
        });
    }

    Json(ModelsResponse {
        object: "list".to_string(),
        data: models,
    })
}

/// POST /v1/messages
///
/// 创建消息（对话）
pub async fn post_messages(State(state): State<AppState>, body: Bytes) -> Response {
    handle_messages(state, body, false, "/v1/messages").await
}

/// POST /cc/v1/messages
///
/// Claude Code 兼容端点：等待 contextUsageEvent 后再发送 message_start。
pub async fn post_messages_cc(State(state): State<AppState>, body: Bytes) -> Response {
    handle_messages(state, body, true, "/cc/v1/messages").await
}

/// /v1 与 /cc/v1 共享的消息处理逻辑
///
/// 保留原始入站字节 `raw_body`：选中透传凭据时原样转发（`MessagesRequest`
/// 未捕获未知字段，重序列化会丢失，故必须用原始字节）。
async fn handle_messages(
    state: AppState,
    raw_body: Bytes,
    delay_message_start: bool,
    log_path: &str,
) -> Response {
    let mut payload: MessagesRequest = match serde_json::from_slice(&raw_body) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("请求体解析失败: {}", e);
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::new(
                    "invalid_request_error",
                    format!("Invalid request body: {e}"),
                )),
            )
                .into_response();
        }
    };
    tracing::info!(
        path = log_path,
        model = %payload.model,
        max_tokens = %payload.max_tokens,
        stream = %payload.stream,
        message_count = %payload.messages.len(),
        "Received messages request"
    );

    let provider = match &state.kiro_provider {
        Some(p) => p.clone(),
        None => {
            tracing::error!("KiroProvider 未配置");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorResponse::new(
                    "service_unavailable",
                    "Kiro API provider not configured",
                )),
            )
                .into_response();
        }
    };

    override_thinking_from_model_name(&mut payload);

    // 会话标识（round-robin 会话保持用），无则 None
    let session_key = super::converter::request_session_key(&payload);
    tracing::debug!(
        has_session = session_key.is_some(),
        "提取会话标识（用于 round-robin 会话保持）"
    );

    if websearch::has_web_search_tool(&payload) {
        tracing::info!("检测到 WebSearch 工具，路由到 WebSearch 处理");

        let input_tokens = token::count_all_tokens(
            payload.model.clone(),
            payload.system.clone(),
            payload.messages.clone(),
            payload.tools.clone(),
        ) as i32;

        return websearch::handle_websearch_request(provider, &payload, input_tokens).await;
    }

    let conversion_result = match convert_request(&payload) {
        Ok(result) => result,
        Err(e) => {
            // Kiro 翻译失败（如透传专用模型名不在 Kiro 表）：若池内有可服务的 anthropic 透传凭据，
            // fallback 到纯透传（原样转发原始字节）。
            if provider
                .has_passthrough_credential(crate::kiro::model::credentials::Capability::Anthropic)
            {
                tracing::info!(model = %payload.model, "Kiro 翻译失败，fallback 到 anthropic 透传（原样转发）");
                return handle_anthropic_passthrough_only(
                    provider,
                    raw_body,
                    &payload.model,
                    payload.stream,
                    state.passthrough_retry_after,
                    session_key.as_deref(),
                )
                .await;
            }
            let (error_type, message) = conversion_error_parts(&e);
            tracing::warn!("请求转换失败: {}", e);
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::new(error_type, message)),
            )
                .into_response();
        }
    };

    let native_kiro_id = conversion_result
        .native_fields
        .is_some()
        .then(|| super::converter::map_model(&payload.model))
        .flatten();
    let bodies = match conversion_result.into_bodies() {
        Ok(b) => b,
        Err(e) => {
            tracing::error!("序列化请求失败: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse::new(
                    "internal_error",
                    format!("序列化请求失败: {}", e),
                )),
            )
                .into_response();
        }
    };

    tracing::debug!(
        native = bodies.native(),
        "Kiro request body: {}",
        bodies.body
    );
    let request_body = bodies.body;
    let fallback_body = bodies.fallback_body;

    let input_tokens = token::count_all_tokens(
        payload.model.clone(),
        payload.system,
        payload.messages,
        payload.tools,
    ) as i32;

    let thinking_enabled = payload
        .thinking
        .as_ref()
        .map(|t| t.is_enabled())
        .unwrap_or(false);

    let tool_name_map = bodies.tool_name_map;
    let model = payload.model;
    let native = NativeRequest {
        fallback_body,
        kiro_id: native_kiro_id,
    };

    if payload.stream {
        handle_stream_request(
            provider,
            request_body,
            native,
            raw_body,
            &model,
            input_tokens,
            thinking_enabled,
            tool_name_map,
            delay_message_start,
            state.passthrough_retry_after,
            state.cc_message_start_max_delay_ms,
            session_key,
        )
        .await
    } else {
        handle_non_stream_request(
            provider,
            &request_body,
            &native,
            &raw_body,
            &model,
            input_tokens,
            thinking_enabled,
            tool_name_map,
            state.passthrough_retry_after,
            session_key.as_deref(),
        )
        .await
    }
}

/// 结构化字段路径的附加信息
#[derive(Debug, Clone, Default)]
pub(crate) struct NativeRequest {
    /// 兜底请求体（拼文本方式），结构化字段被上游拒绝时使用
    pub fallback_body: Option<String>,
    /// 目标 kiroId（用于封装上游思考签名）；None 表示未使用结构化字段
    pub kiro_id: Option<String>,
}

impl NativeRequest {
    /// 本次成功响应实际生效的 kiroId：改用兜底请求体时思考退回 `<thinking>` 文本，返回 None
    pub fn effective_kiro_id(&self, used_fallback: bool) -> Option<String> {
        if used_fallback {
            tracing::info!("本次响应来自兜底请求体，思考按 <thinking> 文本解析");
            None
        } else {
            self.kiro_id.clone()
        }
    }
}

/// 上游断流后允许的透明重连次数
///
/// 大请求体（长对话）下的典型失败形态：上游在返回首个字节前思考数分钟，
/// 中间链路按空闲超时切断连接，hyper 报 `UnexpectedEof`。这类断开发生在
/// 我们向客户端发出任何 SSE 之前，可以原样重放请求，客户端无感知。
const MAX_STREAM_RESTARTS: usize = 2;

/// 断流重连所需的全部输入：重放上游请求并重建 [`StreamContext`]
///
/// 只在「尚未向客户端输出任何事件」时使用——已经发出 `message_start` 之后
/// 无法重来（协议不允许第二个 `message_start`，且已输出的内容无法撤回）。
struct StreamRestarter {
    provider: std::sync::Arc<crate::kiro::provider::KiroProvider>,
    request_body: String,
    /// 结构化字段路径信息（兜底请求体 + kiroId）
    native: NativeRequest,
    /// 最近一次建流是否用了兜底请求体
    used_fallback: bool,
    /// 原始入站字节（透传凭据重放使用）
    raw_body: Bytes,
    model: String,
    input_tokens: i32,
    thinking_enabled: bool,
    tool_name_map: std::collections::HashMap<String, String>,
    delay_message_start: bool,
    /// 剩余可用的重连次数
    remaining: usize,
    /// 最近一次成功建流的上游凭据 id（-1 = 未知），供监控按凭据统计
    current_credential_id: i64,
    /// 会话标识（round-robin 会话保持），重放时沿用以落回同一凭据
    session_key: Option<String>,
}

impl StreamRestarter {
    /// 构建一个全新的流上下文（重连后旧上下文的 SSE 状态必须丢弃）
    fn build_ctx(&self) -> StreamContext {
        let mut ctx = StreamContext::new_with_thinking(
            self.model.as_str(),
            self.input_tokens,
            self.thinking_enabled,
            self.tool_name_map.clone(),
            self.delay_message_start,
        );
        if self.current_credential_id >= 0 {
            ctx.set_credential_id(self.current_credential_id as u64);
        }
        ctx.set_native_reasoning(self.native.effective_kiro_id(self.used_fallback));
        ctx
    }

    /// 重放上游请求；次数用尽或重放失败返回 None
    ///
    /// 仅服务 Kiro 场景（透传响应已是最终协议 SSE，不进入 create_sse_stream）。
    /// 万一重放命中透传凭据，视为不可重放（返回 None）。
    async fn restart(&mut self) -> Option<reqwest::Response> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        match self
            .provider
            .call_api_stream(crate::kiro::provider::UpstreamRequest {
                kiro_body: &self.request_body,
                fallback_body: self.native.fallback_body.as_deref(),
                raw_body: &self.raw_body,
                capability: crate::kiro::model::credentials::Capability::Anthropic,
                passthrough_only: false,
                protocol: crate::kiro::provider::PassthroughProtocol::Anthropic,
                model_hint: Some(&self.model),
                session_key: self.session_key.as_deref(),
            })
            .await
        {
            Ok(r) if r.passthrough => {
                tracing::warn!("断流重连命中透传凭据，放弃重放");
                None
            }
            Ok(r) => {
                self.current_credential_id = r.credential_id as i64;
                self.used_fallback = r.used_fallback;
                crate::metrics::inc_stream_restarted();
                Some(r.response)
            }
            Err(e) => {
                tracing::error!("断流重连失败: {}", e);
                None
            }
        }
    }
}

/// 纯透传 Anthropic 请求（Kiro 翻译失败的 fallback）
///
/// 仅选 anthropic 透传凭据（`passthrough_only`），原样转发原始字节，不做翻译/解码。
async fn handle_anthropic_passthrough_only(
    provider: std::sync::Arc<crate::kiro::provider::KiroProvider>,
    raw_body: Bytes,
    model: &str,
    stream: bool,
    passthrough_retry_after: bool,
    session_key: Option<&str>,
) -> Response {
    let req = crate::kiro::provider::UpstreamRequest {
        kiro_body: "",
        fallback_body: None,
        raw_body: &raw_body,
        capability: crate::kiro::model::credentials::Capability::Anthropic,
        passthrough_only: true,
        protocol: crate::kiro::provider::PassthroughProtocol::Anthropic,
        model_hint: Some(model),
        session_key,
    };
    let result = if stream {
        provider.call_api_stream(req).await
    } else {
        provider.call_api(req).await
    };
    let upstream = match result {
        Ok(r) => r,
        // 纯透传：上游自己的错误体不含我们的估算，不带 token 数
        Err(e) => return map_provider_error(e, passthrough_retry_after, None),
    };
    passthrough_response(
        upstream.response,
        model,
        upstream.credential_id,
        crate::common::passthrough_stats::PassthroughKind::Anthropic,
    )
}

/// 处理流式请求
#[allow(clippy::too_many_arguments)]
async fn handle_stream_request(
    provider: std::sync::Arc<crate::kiro::provider::KiroProvider>,
    request_body: String,
    native: NativeRequest,
    raw_body: Bytes,
    model: &str,
    input_tokens: i32,
    thinking_enabled: bool,
    tool_name_map: std::collections::HashMap<String, String>,
    delay_message_start: bool,
    passthrough_retry_after: bool,
    cc_message_start_max_delay_ms: u64,
    session_key: Option<String>,
) -> Response {
    let mut restarter = StreamRestarter {
        provider: provider.clone(),
        request_body,
        native,
        used_fallback: false,
        raw_body: raw_body.clone(),
        model: model.to_string(),
        input_tokens,
        thinking_enabled,
        tool_name_map,
        delay_message_start,
        remaining: MAX_STREAM_RESTARTS,
        current_credential_id: -1,
        session_key,
    };

    let upstream = match provider
        .call_api_stream(crate::kiro::provider::UpstreamRequest {
            kiro_body: &restarter.request_body,
            fallback_body: restarter.native.fallback_body.as_deref(),
            raw_body: &raw_body,
            capability: crate::kiro::model::credentials::Capability::Anthropic,
            passthrough_only: false,
            protocol: crate::kiro::provider::PassthroughProtocol::Anthropic,
            model_hint: Some(model),
            session_key: restarter.session_key.as_deref(),
        })
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return map_provider_error(
                e,
                passthrough_retry_after,
                Some(PromptSize::of(model, input_tokens)),
            );
        }
    };

    // 透传凭据：响应已是标准 Anthropic SSE，原样转发（不做 Kiro 解码 / 断流重放）
    if upstream.passthrough {
        return passthrough_response(
            upstream.response,
            model,
            upstream.credential_id,
            crate::common::passthrough_stats::PassthroughKind::Anthropic,
        );
    }

    restarter.current_credential_id = upstream.credential_id as i64;
    restarter.used_fallback = upstream.used_fallback;

    let ctx = restarter.build_ctx();

    // `/cc` 延迟放行 message_start 的兜底上限：仅在延迟模式且配置了正上限时生效。
    let message_start_deadline = if delay_message_start && cc_message_start_max_delay_ms > 0 {
        Some(Duration::from_millis(cc_message_start_max_delay_ms))
    } else {
        None
    };

    let stream = create_sse_stream(upstream.response, ctx, restarter, message_start_deadline);

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .body(Body::from_stream(stream))
        .unwrap()
}

/// 透传响应：原样转发上游响应（保留状态码与 content-type），
/// 旁路 sniff usage 做轻量统计（sniff 不到只记请求计数）。
///
/// 同时用于流式与非流式：透传站返回什么就转发什么，不做协议解码。
pub(crate) fn passthrough_response(
    response: reqwest::Response,
    model: &str,
    credential_id: u64,
    kind: crate::common::passthrough_stats::PassthroughKind,
) -> Response {
    let status = response.status();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();

    let sniffer = crate::common::passthrough_stats::PassthroughUsageSniffer::new(
        model.into(),
        credential_id,
        kind,
    );

    // unfold 持有 sniffer：每个字节块透传的同时喂给 sniffer；流耗尽（None）时
    // sniffer 随 state drop，其 Drop 完成落库（无论是否 sniff 到 usage）。
    let byte_stream = response.bytes_stream();
    let stream = stream::unfold(
        (byte_stream, sniffer),
        |(mut body, mut sniffer)| async move {
            match body.next().await {
                Some(Ok(chunk)) => {
                    sniffer.feed(&chunk);
                    Some((Ok::<Bytes, Infallible>(chunk), (body, sniffer)))
                }
                // 上游出错：结束转发（sniffer 在 state drop 时落库）
                Some(Err(_)) => None,
                None => None,
            }
        },
    );

    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(stream))
        .unwrap()
}

/// Ping 事件间隔（25秒）
const PING_INTERVAL_SECS: u64 = 25;

/// 创建 ping 事件的 SSE 字符串
fn create_ping_sse() -> Bytes {
    Bytes::from("event: ping\ndata: {\"type\": \"ping\"}\n\n")
}

/// 流式解码错误处理：连续失败时标记流失败并向前端发送 error 事件
fn handle_stream_decode_error(events: &mut Vec<SseEvent>, ctx: &mut StreamContext, e: &ParseError) {
    if matches!(
        e,
        ParseError::TooManyErrors { .. } | ParseError::BufferOverflow { .. }
    ) {
        tracing::error!("解码器停止: {}", e);
        ctx.stream_failed = true;
        crate::metrics::inc_stream_decode_failure();
        events.push(StreamContext::create_error_event(&format!(
            "Stream decode failed: {e}"
        )));
    } else {
        tracing::warn!("解码事件失败: {}", e);
    }
}

/// SSE 转换状态机的可变状态
///
/// `body` 泛型化而非装箱：重连时赋的新值来自同一个
/// `reqwest::Response::bytes_stream()`，类型完全相同。
struct SseStreamState<S> {
    /// 上游响应体字节流
    body: S,
    /// Anthropic SSE 转换上下文
    ctx: StreamContext,
    /// event-stream 帧解码器
    decoder: EventStreamDecoder,
    /// 是否已终止（不再拉取上游）
    finished: bool,
    /// ping 保活定时器
    ping: tokio::time::Interval,
    /// 断流重连器
    restarter: StreamRestarter,
    /// 流建立（拿到 200 响应头）的时刻，用于诊断断流距开始的耗时
    started_at: std::time::Instant,
    /// `/cc` 延迟放行 message_start 的兜底定时器（None = 不设上限）
    ///
    /// 只在延迟模式且配置了正上限时为 `Some`。到期后强制放行 message_start，
    /// 避免上游长思考期间客户端只收 ping、触发重试倒计时。放行后置空（一次性）。
    message_start_deadline: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
}

/// 创建 SSE 事件流
fn create_sse_stream(
    response: reqwest::Response,
    ctx: StreamContext,
    restarter: StreamRestarter,
    message_start_deadline: Option<Duration>,
) -> impl Stream<Item = Result<Bytes, Infallible>> {
    let init = SseStreamState {
        body: response.bytes_stream(),
        ctx,
        decoder: EventStreamDecoder::new(),
        finished: false,
        ping: interval(Duration::from_secs(PING_INTERVAL_SECS)),
        restarter,
        started_at: std::time::Instant::now(),
        message_start_deadline: message_start_deadline.map(|d| Box::pin(tokio::time::sleep(d))),
    };

    let processing_stream = stream::unfold(init, |state| async move {
        let SseStreamState {
            mut body,
            mut ctx,
            mut decoder,
            finished,
            mut ping,
            mut restarter,
            mut started_at,
            mut message_start_deadline,
        } = state;

        if finished {
            return None;
        }

        macro_rules! next_state {
            ($finished:expr) => {
                SseStreamState {
                    body,
                    ctx,
                    decoder,
                    finished: $finished,
                    ping,
                    restarter,
                    started_at,
                    message_start_deadline,
                }
            };
        }

        tokio::select! {
            chunk_result = body.next() => {
                match chunk_result {
                    Some(Ok(chunk)) => {
                        let mut events = Vec::new();
                        if let Err(e) = decoder.feed(&chunk) {
                            handle_stream_decode_error(&mut events, &mut ctx, &e);
                        }

                        for result in decoder.decode_iter() {
                            match result {
                                Ok(frame) => {
                                    if let Ok(event) = Event::from_frame(frame) {
                                        events.extend(ctx.take_events_for_kiro(&event));
                                    }
                                }
                                Err(e) => {
                                    handle_stream_decode_error(&mut events, &mut ctx, &e);
                                }
                            }
                        }

                        let bytes: Vec<Result<Bytes, Infallible>> = events
                            .into_iter()
                            .map(|e| Ok(Bytes::from(e.to_sse_string())))
                            .collect();

                        let stream_failed = ctx.stream_failed;
                        Some((stream::iter(bytes), next_state!(stream_failed)))
                    }
                    Some(Err(e)) => {
                        crate::metrics::inc_stream_interrupted();

                        // 尚未向客户端输出任何事件时，断流可以透明重放：
                        // 长对话下上游常在首字节前思考数分钟，链路按空闲超时切断
                        // （hyper 报 UnexpectedEof）。此时客户端还没收到 message_start，
                        // 重放后完全无感知，比返回 error 让客户端整轮失败要好。
                        // 排除本地 720s 超时：那不是链路瞬断，重放只会再等 12 分钟
                        // 并多扣一次配额。
                        if !ctx.client_saw_output()
                            && !e.is_timeout()
                            && let Some(resp) = restarter.restart().await
                        {
                            tracing::warn!(
                                "上游断流且尚未向客户端输出，重放请求（剩余 {} 次，本次尝试等待 {}ms）: {}",
                                restarter.remaining,
                                started_at.elapsed().as_millis(),
                                e
                            );
                            body = resp.bytes_stream();
                            decoder = EventStreamDecoder::new();
                            ctx = restarter.build_ctx();
                            // 重置计时：后续 elapsed 反映「本次重放尝试」等了多久，
                            // 而非从最初尝试累计（否则第 2 次重放的数字会误导）。
                            started_at = std::time::Instant::now();
                            let empty: Vec<Result<Bytes, Infallible>> = Vec::new();
                            return Some((stream::iter(empty), next_state!(false)));
                        }

                        // 走到这里说明透明重放不适用或已兜不住，区分三种原因便于定位根因：
                        // - saw_output：已向客户端输出正文，协议上无法重放（中途断流）
                        // - timeout：本地 720s 硬超时，故意不重放
                        // - 其余：首帧前断流但重放次数用尽 / 重放请求本身失败
                        let elapsed_ms = started_at.elapsed().as_millis();
                        ctx.stream_failed = true;
                        let events = if ctx.client_saw_output() {
                            // 中途断流：已输出正文，协议上无法重放。不向客户端发 error
                            // （那会让 Claude Code 判定整轮失败、重试整轮，多扣配额且
                            // 可能循环），而是以 stop_reason=max_tokens 优雅封口，让客户端
                            // 把已生成部分当作被截断的有效回答接着补全。
                            tracing::warn!(
                                "上游中途断流（已输出正文，无法重放，优雅收尾 max_tokens，距流建立 {}ms）: {:?}",
                                elapsed_ms,
                                e
                            );
                            ctx.finalize_stream_on_interrupt()
                        } else {
                            // 未输出正文却仍走到这里：本地超时（故意不重放），或首帧前
                            // 断流但重放次数用尽 / 重放请求本身失败。此时客户端还没收到
                            // 任何正文，发 error 让它重试整轮是正确的。
                            if e.is_timeout() {
                                tracing::error!(
                                    "读取响应流失败（本地超时，不重放，距流建立 {}ms）: {:?}",
                                    elapsed_ms,
                                    e
                                );
                            } else {
                                tracing::error!(
                                    "读取响应流失败（首帧前断流，重放未兜住，剩余 {} 次，距流建立 {}ms）: {:?}",
                                    restarter.remaining,
                                    elapsed_ms,
                                    e
                                );
                            }
                            let mut events = vec![StreamContext::create_error_event(&format!(
                                "Upstream stream error: {e}"
                            ))];
                            events.extend(ctx.finalize_stream_on_failure());
                            events
                        };
                        let bytes: Vec<Result<Bytes, Infallible>> = events
                            .into_iter()
                            .map(|ev| Ok(Bytes::from(ev.to_sse_string())))
                            .collect();
                        Some((stream::iter(bytes), next_state!(true)))
                    }
                    None => {
                        let final_events = ctx.finalize_stream();
                        let bytes: Vec<Result<Bytes, Infallible>> = final_events
                            .into_iter()
                            .map(|e| Ok(Bytes::from(e.to_sse_string())))
                            .collect();
                        Some((stream::iter(bytes), next_state!(true)))
                    }
                }
            }
            _ = ping.tick() => {
                tracing::trace!("发送 ping 保活事件");
                let bytes: Vec<Result<Bytes, Infallible>> = vec![Ok(create_ping_sse())];
                Some((stream::iter(bytes), next_state!(false)))
            }
            // `/cc` 延迟放行 message_start 的兜底：等待上限到期仍未放行时强制放行。
            // `if` 守卫保证仅在「设了上限 + 仍在等待」时才轮询该分支，
            // 故 unwrap 不会 panic；放行后置空，此分支后续不再触发。
            _ = async { message_start_deadline.as_mut().unwrap().await },
                if message_start_deadline.is_some() && ctx.awaiting_message_start_release() =>
            {
                message_start_deadline = None;
                let events = ctx.force_release_message_start();
                tracing::info!(
                    "/cc message_start 延迟超时，用估算 input_tokens 强制放行（距流建立 {}ms）",
                    started_at.elapsed().as_millis()
                );
                let bytes: Vec<Result<Bytes, Infallible>> = events
                    .into_iter()
                    .map(|e| Ok(Bytes::from(e.to_sse_string())))
                    .collect();
                Some((stream::iter(bytes), next_state!(false)))
            }
        }
    })
    .flatten();

    processing_stream
}

/// 处理非流式请求
#[allow(clippy::too_many_arguments)]
async fn handle_non_stream_request(
    provider: std::sync::Arc<crate::kiro::provider::KiroProvider>,
    request_body: &str,
    native: &NativeRequest,
    raw_body: &Bytes,
    model: &str,
    input_tokens: i32,
    thinking_enabled: bool,
    tool_name_map: std::collections::HashMap<String, String>,
    passthrough_retry_after: bool,
    session_key: Option<&str>,
) -> Response {
    // 调用 Kiro API（支持多凭据故障转移）
    let upstream = match provider
        .call_api(crate::kiro::provider::UpstreamRequest {
            kiro_body: request_body,
            fallback_body: native.fallback_body.as_deref(),
            raw_body,
            capability: crate::kiro::model::credentials::Capability::Anthropic,
            passthrough_only: false,
            protocol: crate::kiro::provider::PassthroughProtocol::Anthropic,
            model_hint: Some(model),
            session_key,
        })
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return map_provider_error(
                e,
                passthrough_retry_after,
                Some(PromptSize::of(model, input_tokens)),
            );
        }
    };

    // 透传凭据：响应为标准 Anthropic JSON/SSE，原样转发（不做 Kiro 解码）
    if upstream.passthrough {
        return passthrough_response(
            upstream.response,
            model,
            upstream.credential_id,
            crate::common::passthrough_stats::PassthroughKind::Anthropic,
        );
    }

    let native_kiro_id = native.effective_kiro_id(upstream.used_fallback);
    let response = upstream.response;
    let credential_id = upstream.credential_id;

    // 读取响应体
    let body_bytes = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::error!("读取响应体失败: {}", e);
            return (
                StatusCode::BAD_GATEWAY,
                Json(ErrorResponse::new(
                    "api_error",
                    format!("读取响应失败: {}", e),
                )),
            )
                .into_response();
        }
    };

    // 解析事件流
    let mut decoder = EventStreamDecoder::new();
    if let Err(e) = decoder.feed(&body_bytes) {
        tracing::warn!("缓冲区溢出: {}", e);
    }

    let mut text_content = String::new();
    // 结构化字段路径：上游思考（文本累积 + 签名，可能多段）
    let mut reasoning_blocks: Vec<(String, Option<String>)> = Vec::new();
    let mut tool_uses: Vec<serde_json::Value> = Vec::new();
    let mut has_tool_use = false;
    let mut stop_reason = "end_turn".to_string();
    // 从 contextUsageEvent 计算的实际输入 tokens
    let mut context_input_tokens: Option<i32> = None;
    let mut token_usage: Option<crate::kiro::model::events::TokenUsage> = None;
    // 本次请求上游计费的 credits 消耗（meteringEvent 累加）
    let mut credits_used: f64 = 0.0;

    // 收集工具调用的增量 JSON
    let mut tool_json_buffers: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();

    for result in decoder.decode_iter() {
        match result {
            Ok(frame) => {
                if let Ok(event) = Event::from_frame(frame) {
                    match event {
                        Event::AssistantResponse(resp) => {
                            text_content.push_str(&resp.content);
                        }
                        Event::ReasoningContent(reasoning) => {
                            if native_kiro_id.is_some() {
                                // 上一段已收到签名则开新段
                                if reasoning_blocks.last().is_none_or(|(_, sig)| sig.is_some()) {
                                    reasoning_blocks.push((String::new(), None));
                                }
                                let last = reasoning_blocks.last_mut().unwrap();
                                if let Some(text) = reasoning.text.as_deref() {
                                    last.0.push_str(text);
                                }
                                if let Some(sig) =
                                    reasoning.signature.as_deref().filter(|s| !s.is_empty())
                                {
                                    last.1 = Some(sig.to_string());
                                }
                            }
                        }
                        Event::ToolUse(tool_use) => {
                            has_tool_use = true;

                            // 累积工具的 JSON 输入
                            let buffer = tool_json_buffers
                                .entry(tool_use.tool_use_id.clone())
                                .or_insert_with(String::new);
                            buffer.push_str(&tool_use.input);

                            // 如果是完整的工具调用，添加到列表
                            if tool_use.stop {
                                let input: serde_json::Value = if buffer.is_empty() {
                                    serde_json::json!({})
                                } else {
                                    serde_json::from_str(buffer).unwrap_or_else(|e| {
                                        tracing::warn!(
                                            "工具输入 JSON 解析失败: {}, tool_use_id: {}",
                                            e,
                                            tool_use.tool_use_id
                                        );
                                        serde_json::json!({})
                                    })
                                };

                                let original_name = tool_name_map
                                    .get(&tool_use.name)
                                    .cloned()
                                    .unwrap_or_else(|| tool_use.name.clone());

                                tool_uses.push(json!({
                                    "type": "tool_use",
                                    "id": tool_use.tool_use_id,
                                    "name": original_name,
                                    "input": input
                                }));
                            }
                        }
                        Event::ContextUsage(context_usage) => {
                            // 从上下文使用百分比计算实际的 input_tokens
                            let window_size = get_context_window_size(model);
                            let actual_input_tokens =
                                (context_usage.context_usage_percentage * (window_size as f64)
                                    / 100.0) as i32;
                            context_input_tokens = Some(actual_input_tokens);
                            // 上下文使用量达到 100% 时，设置 stop_reason 为 model_context_window_exceeded
                            if context_usage.context_usage_percentage >= 100.0 {
                                stop_reason = "model_context_window_exceeded".to_string();
                            }
                            tracing::debug!(
                                "收到 contextUsageEvent: {}%, 计算 input_tokens: {}",
                                context_usage.context_usage_percentage,
                                actual_input_tokens
                            );
                        }
                        Event::Metadata(metadata) => {
                            if let Some(usage) =
                                metadata.token_usage.as_ref().filter(|u| u.has_counts())
                            {
                                tracing::debug!(
                                    uncached_input_tokens = ?usage.uncached_input_tokens,
                                    output_tokens = ?usage.output_tokens,
                                    total_tokens = ?usage.total_tokens,
                                    "收到 metadataEvent，使用上游精确 token 用量"
                                );
                                token_usage = Some(usage.clone());
                            }
                        }
                        Event::Metering(metering) => {
                            // 上游计费事件：累加本次请求消耗的 credits
                            if metering.usage > 0.0 {
                                credits_used += metering.usage;
                            }
                        }
                        Event::InvalidState(invalid) => {
                            tracing::error!(
                                reason = %invalid.reason,
                                message = %invalid.message,
                                "收到 invalidStateEvent，上游报告会话状态非法"
                            );
                            return (
                                StatusCode::BAD_GATEWAY,
                                Json(ErrorResponse::new(
                                    "api_error",
                                    format!("Upstream reported invalid state: {invalid}"),
                                )),
                            )
                                .into_response();
                        }
                        Event::Error {
                            error_code,
                            error_message,
                        } => {
                            return (
                                StatusCode::BAD_GATEWAY,
                                Json(ErrorResponse::new(
                                    "api_error",
                                    format!("{error_code}: {error_message}"),
                                )),
                            )
                                .into_response();
                        }
                        Event::Exception {
                            exception_type,
                            message,
                        } => {
                            if exception_type == "ContentLengthExceededException" {
                                // 模型输出被截断：tool_use 参数 JSON 不完整，整次调用作废。
                                // bytes 与 chars 都记，便于对照 Kiro 官方 WRITE_LIMIT（50 行）。
                                let largest = tool_json_buffers
                                    .iter()
                                    .max_by_key(|(_, buf)| buf.len())
                                    .map(|(id, buf)| (id.clone(), buf.len(), buf.chars().count()));
                                tracing::warn!(
                                    model = %model,
                                    text_bytes = text_content.len(),
                                    tool_count = tool_json_buffers.len(),
                                    largest_tool_id = ?largest.as_ref().map(|(id, _, _)| id),
                                    largest_tool_input_bytes = ?largest.as_ref().map(|(_, b, _)| b),
                                    largest_tool_input_chars = ?largest.as_ref().map(|(_, _, c)| c),
                                    upstream_message = %message,
                                    "上游内容长度超限，输出被截断（stop_reason=max_tokens）"
                                );
                                stop_reason = "max_tokens".to_string();
                            } else {
                                return (
                                    StatusCode::BAD_GATEWAY,
                                    Json(ErrorResponse::new(
                                        "api_error",
                                        format!("{exception_type}: {message}"),
                                    )),
                                )
                                    .into_response();
                            }
                        }
                        _ => {}
                    }
                }
            }
            Err(e) => {
                if matches!(e, ParseError::TooManyErrors { .. }) {
                    tracing::error!("非流式解码器停止: {}", e);
                    return (
                        StatusCode::BAD_GATEWAY,
                        Json(ErrorResponse::new(
                            "api_error",
                            format!("Upstream stream decode failed: {e}"),
                        )),
                    )
                        .into_response();
                }
                tracing::warn!("解码事件失败: {}", e);
            }
        }
    }

    // 确定 stop_reason
    if has_tool_use && stop_reason == "end_turn" {
        stop_reason = "tool_use".to_string();
    }

    // 构建响应内容
    let mut content: Vec<serde_json::Value> = Vec::new();

    if let Some(kiro_id) = native_kiro_id.as_deref() {
        // 结构化字段路径：思考来自 reasoningContentEvent，正文即为纯文本
        for (thinking_text, signature) in &reasoning_blocks {
            match signature {
                Some(sig) => content.push(json!({
                    "type": "thinking",
                    "thinking": thinking_text,
                    "signature": super::converter::wrap_upstream_signature(kiro_id, sig)
                })),
                // 无签名的思考段下一轮无法回放；仍返回内容，签名留空
                None => {
                    tracing::warn!("上游思考段缺少签名（非流式）");
                    content.push(json!({
                        "type": "thinking",
                        "thinking": thinking_text,
                        "signature": ""
                    }));
                }
            }
        }
        tracing::debug!(
            reasoning_blocks = reasoning_blocks.len(),
            text_len = text_content.len(),
            "非流式响应组装（结构化字段路径）"
        );
        if !text_content.is_empty() {
            content.push(json!({"type": "text", "text": text_content}));
        }
    } else if thinking_enabled {
        // 从完整文本中提取 thinking 块
        let (thinking, remaining_text) =
            super::stream::extract_thinking_from_complete_text(&text_content);

        if let Some(thinking_text) = thinking {
            content.push(json!({
                "type": "thinking",
                "thinking": thinking_text,
                "signature": super::stream::compute_thinking_signature(&thinking_text)
            }));
        }

        if !remaining_text.is_empty() {
            content.push(json!({
                "type": "text",
                "text": remaining_text
            }));
        }
    } else if !text_content.is_empty() {
        content.push(json!({
            "type": "text",
            "text": text_content
        }));
    }

    content.extend(tool_uses);

    // token 用量优先级：metadataEvent 精确值 > contextUsageEvent 反推值 > 本地估算
    let final_input_tokens = token_usage
        .as_ref()
        .and_then(|u| u.anthropic_input_tokens())
        .or(context_input_tokens)
        .unwrap_or(input_tokens);
    let final_output_tokens = token_usage
        .as_ref()
        .and_then(|u| u.anthropic_output_tokens())
        .unwrap_or_else(|| token::estimate_output_tokens(&content));

    tracing::info!(
        model = %model,
        credential_id = credential_id as i64,
        credits = credits_used,
        input_tokens = final_input_tokens,
        input_source = super::stream::input_tokens_source(token_usage.as_ref(), context_input_tokens),
        output_tokens = final_output_tokens,
        uncached_input_tokens = ?token_usage.as_ref().and_then(|u| u.uncached_input_tokens),
        total_tokens = ?token_usage.as_ref().and_then(|u| u.total_tokens),
        cache_read_input_tokens = ?token_usage.as_ref().and_then(|u| u.cache_read_input_tokens),
        cache_write_input_tokens = ?token_usage.as_ref().and_then(|u| u.cache_write_input_tokens),
        context_input_tokens = ?context_input_tokens,
        "请求用量汇总（非流式）"
    );

    // 记录模型累计用量（非流式路径，每请求一次）
    crate::model_stats::record(
        model,
        final_input_tokens as i64,
        final_output_tokens as i64,
        credits_used,
    );
    let (cache_read, cache_write) = token_usage
        .as_ref()
        .map(|u| {
            (
                u.cache_read_input_tokens.unwrap_or(0).max(0),
                u.cache_write_input_tokens.unwrap_or(0).max(0),
            )
        })
        .unwrap_or((0, 0));
    crate::stats_db::record(
        model,
        credential_id as i64,
        final_input_tokens as i64,
        final_output_tokens as i64,
        cache_read,
        cache_write,
        credits_used,
    );

    // 构建 Anthropic 响应
    let response_body = json!({
        "id": format!("msg_{}", Uuid::new_v4().to_string().replace('-', "")),
        "type": "message",
        "role": "assistant",
        "content": content,
        "model": model,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": {
            "input_tokens": final_input_tokens,
            "output_tokens": final_output_tokens
        }
    });

    (StatusCode::OK, Json(response_body)).into_response()
}

/// 检测模型名是否包含 "thinking" 后缀，若包含则覆写 thinking 配置
///
/// - Opus / Sonnet 4.6 及以后：覆写为 adaptive 类型（effort = high）
/// - 其他模型：覆写为 enabled 类型
/// - budget_tokens 固定为 20000（adaptive 下不生效）
fn override_thinking_from_model_name(payload: &mut MessagesRequest) {
    let model_lower = payload.model.to_lowercase();
    if !model_lower.contains("thinking") {
        return;
    }

    let adaptive = super::converter::supports_adaptive_thinking(&payload.model);

    let thinking_type = if adaptive { "adaptive" } else { "enabled" };

    tracing::info!(
        model = %payload.model,
        thinking_type = thinking_type,
        "模型名包含 thinking 后缀，覆写 thinking 配置"
    );

    payload.thinking = Some(Thinking {
        thinking_type: thinking_type.to_string(),
        budget_tokens: 20000,
        display: None,
    });

    if adaptive {
        payload.output_config = Some(OutputConfig {
            effort: "high".to_string(),
        });
    }
}

/// POST /v1/messages/count_tokens
///
/// 计算消息的 token 数量
pub async fn count_tokens(
    JsonExtractor(payload): JsonExtractor<CountTokensRequest>,
) -> impl IntoResponse {
    tracing::info!(
        model = %payload.model,
        message_count = %payload.messages.len(),
        "Received POST /v1/messages/count_tokens request"
    );

    let total_tokens = token::count_all_tokens(
        payload.model,
        payload.system,
        payload.messages,
        payload.tools,
    ) as i32;

    Json(CountTokensResponse {
        input_tokens: total_tokens.max(1) as i32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kiro::provider::UpstreamApiError;

    #[test]
    fn test_map_provider_error_passes_through_429() {
        let err = anyhow::Error::new(UpstreamApiError {
            status: 429,
            message: "流式 API 请求失败: 429 Too Many Requests".to_string(),
            retry_after: Some(Duration::from_secs(30)),
        });
        let resp = map_provider_error(err, true, None);
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            resp.headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("30")
        );
    }

    #[test]
    fn test_map_provider_error_429_omits_retry_after_when_disabled() {
        let err = anyhow::Error::new(UpstreamApiError {
            status: 429,
            message: "流式 API 请求失败: 429 Too Many Requests".to_string(),
            retry_after: Some(Duration::from_secs(30)),
        });
        let resp = map_provider_error(err, false, None);
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(resp.headers().get(header::RETRY_AFTER).is_none());
    }

    #[test]
    fn test_map_provider_error_local_rpm_429_includes_retry_after() {
        let err = anyhow::Error::new(UpstreamApiError {
            status: 429,
            message: "local credential RPM limit exceeded (8/min)".to_string(),
            retry_after: Some(Duration::from_secs(12)),
        });
        let resp = map_provider_error(err, true, None);
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            resp.headers()
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("12")
        );
    }

    #[test]
    fn test_map_provider_error_passes_through_402() {
        let err = anyhow::Error::new(UpstreamApiError {
            status: 402,
            message: "流式 API 请求失败（所有凭据已用尽）: 402".to_string(),
            retry_after: None,
        });
        let resp = map_provider_error(err, true, None);
        assert_eq!(resp.status(), StatusCode::PAYMENT_REQUIRED);
    }

    #[test]
    fn test_map_provider_error_other_upstream_status_is_502() {
        // 401/403 等凭据/权限类状态不应透传，仍按 502 处理
        let err = anyhow::Error::new(UpstreamApiError {
            status: 403,
            message: "流式 API 请求失败: 403 Forbidden".to_string(),
            retry_after: None,
        });
        let resp = map_provider_error(err, true, None);
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    }

    #[test]
    fn test_map_provider_error_plain_error_is_502() {
        let err = anyhow::anyhow!("网络发送失败");
        let resp = map_provider_error(err, true, None);
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    }

    #[test]
    fn test_map_provider_error_context_full_is_400() {
        let err = anyhow::anyhow!("xxx CONTENT_LENGTH_EXCEEDS_THRESHOLD yyy");
        let resp = map_provider_error(err, true, None);
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    async fn error_message(resp: Response) -> String {
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        json["error"]["message"].as_str().unwrap().to_string()
    }

    /// 估算值超过窗口时按 Anthropic 官方格式带上数字，Claude Code 据此计算压缩量
    #[tokio::test]
    async fn test_map_provider_error_too_long_includes_token_counts() {
        let size = PromptSize {
            input_tokens: 210_000,
            context_window: 200_000,
        };
        let resp = map_provider_error(
            anyhow::anyhow!("CONTENT_LENGTH_EXCEEDS_THRESHOLD"),
            true,
            Some(size),
        );
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            error_message(resp).await,
            "prompt is too long: 210000 tokens > 200000 maximum"
        );
    }

    /// 估算值未超过窗口（估算偏小）时不报数字，避免给出过小的差值
    #[tokio::test]
    async fn test_map_provider_error_too_long_omits_underestimated_counts() {
        let size = PromptSize {
            input_tokens: 150_000,
            context_window: 200_000,
        };
        let resp = map_provider_error(
            anyhow::anyhow!("CONTENT_LENGTH_EXCEEDS_THRESHOLD"),
            true,
            Some(size),
        );
        let msg = error_message(resp).await;
        assert!(msg.starts_with("prompt is too long: "), "{msg}");
        assert!(!msg.contains("tokens >"), "{msg}");
    }

    /// Claude Code 靠 "prompt is too long" 识别上下文超限并触发 compact
    #[tokio::test]
    async fn test_map_provider_error_too_long_says_prompt_is_too_long() {
        for raw in [
            "xxx CONTENT_LENGTH_EXCEEDS_THRESHOLD yyy",
            "Input is too long for requested model",
        ] {
            let resp = map_provider_error(anyhow::anyhow!(raw.to_string()), true, None);
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["error"]["type"], "invalid_request_error");
            assert!(
                json["error"]["message"]
                    .as_str()
                    .unwrap()
                    .starts_with("prompt is too long"),
                "{json}"
            );
        }
    }
}
