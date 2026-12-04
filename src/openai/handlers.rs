//! OpenAI Chat Completions API Handler

use std::convert::Infallible;
use std::time::Duration;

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
use tokio::time::interval;
use uuid::Uuid;

use crate::anthropic::{
    AppState, conversion_error_parts, convert_request, get_context_window_size,
};
use crate::kiro::model::events::Event;
use crate::kiro::parser::decoder::EventStreamDecoder;
use crate::kiro::parser::error::ParseError;
use crate::token;

use super::converter::to_anthropic_request;
use super::stream::{OpenAiChunk, OpenAiStreamContext, done_sse};
use super::types::{
    AssistantMessage, ChatCompletionChoice, ChatCompletionRequest, ChatCompletionResponse,
    ErrorResponse, FunctionCall, ResponseToolCall, Usage,
};

const PING_INTERVAL_SECS: u64 = 25;

/// POST /v1/chat/completions
pub async fn chat_completions(
    State(state): State<AppState>,
    JsonExtractor(payload): JsonExtractor<ChatCompletionRequest>,
) -> Response {
    tracing::info!(
        model = %payload.model,
        stream = %payload.stream,
        message_count = %payload.messages.len(),
        "Received POST /v1/chat/completions request"
    );

    let provider = match &state.kiro_provider {
        Some(p) => p.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorResponse::new(
                    "server_error",
                    "Kiro API provider not configured",
                )),
            )
                .into_response();
        }
    };

    // OpenAI → Anthropic 格式
    let anthropic_payload = match to_anthropic_request(&payload) {
        Ok(p) => p,
        Err(e) => {
            let (error_type, message) = conversion_error_parts(&e);
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::new(error_type, message)),
            )
                .into_response();
        }
    };

    // 模型名 thinking 后缀处理（与 Anthropic 端点一致）
    let mut anthropic_payload = anthropic_payload;
    override_thinking_from_model_name(&mut anthropic_payload);

    let conversion_result = match convert_request(&anthropic_payload) {
        Ok(r) => r,
        Err(e) => {
            let (error_type, message) = conversion_error_parts(&e);
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::new(error_type, message)),
            )
                .into_response();
        }
    };

    let bodies = match conversion_result.into_bodies() {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse::new(
                    "server_error",
                    format!("序列化请求失败: {}", e),
                )),
            )
                .into_response();
        }
    };

    let input_tokens = token::count_all_tokens(
        anthropic_payload.model.clone(),
        anthropic_payload.system.clone(),
        anthropic_payload.messages.clone(),
        anthropic_payload.tools.clone(),
    ) as i32;

    let thinking_enabled = anthropic_payload
        .thinking
        .as_ref()
        .map(|t| t.is_enabled())
        .unwrap_or(false);

    let native = bodies.native();
    let fallback_body = bodies.fallback_body;
    let request_body = bodies.body;
    let tool_name_map = bodies.tool_name_map;
    tracing::debug!(native, "OpenAI chat Kiro request body: {}", request_body);
    // 会话标识（round-robin 会话保持用），无则 None
    let session_key = crate::anthropic::request_session_key(&anthropic_payload);
    tracing::debug!(
        has_session = session_key.is_some(),
        "提取会话标识（用于 round-robin 会话保持）"
    );
    let include_usage = payload
        .stream_options
        .as_ref()
        .is_some_and(|o| o.include_usage);

    if payload.stream {
        handle_stream_request(
            provider,
            &request_body,
            fallback_body.as_deref(),
            &payload.model,
            input_tokens,
            thinking_enabled,
            tool_name_map,
            include_usage,
            state.passthrough_retry_after,
            session_key.as_deref(),
        )
        .await
    } else {
        handle_non_stream_request(
            provider,
            &request_body,
            fallback_body.as_deref(),
            &payload.model,
            input_tokens,
            thinking_enabled,
            tool_name_map,
            state.passthrough_retry_after,
            session_key.as_deref(),
        )
        .await
    }
}

pub(crate) fn override_thinking_from_model_name(
    payload: &mut crate::anthropic::types::MessagesRequest,
) {
    let model_lower = payload.model.to_lowercase();
    if !model_lower.contains("thinking") {
        return;
    }

    let adaptive = crate::anthropic::supports_adaptive_thinking(&payload.model);

    let thinking_type = if adaptive { "adaptive" } else { "enabled" };
    tracing::info!(
        model = %payload.model,
        thinking_type = thinking_type,
        "模型名包含 thinking 后缀，覆写 thinking 配置"
    );

    payload.thinking = Some(crate::anthropic::types::Thinking {
        thinking_type: thinking_type.to_string(),
        budget_tokens: 20000,
        display: None,
    });

    if adaptive {
        payload.output_config = Some(crate::anthropic::types::OutputConfig {
            effort: "high".to_string(),
        });
    }
}

fn openai_chunks_to_sse_strings(chunks: Vec<OpenAiChunk>) -> Vec<String> {
    chunks
        .into_iter()
        .map(|c| {
            if c.data == serde_json::Value::String("[DONE]".to_string()) {
                done_sse()
            } else {
                c.to_sse_string()
            }
        })
        .collect()
}

fn append_openai_failure_tail(
    ctx: &mut OpenAiStreamContext,
    sse_parts: &mut Vec<String>,
    include_usage: bool,
) {
    sse_parts.extend(openai_chunks_to_sse_strings(
        ctx.finalize_stream_on_failure(include_usage),
    ));
}

fn handle_openai_decode_failure(
    ctx: &mut OpenAiStreamContext,
    sse_parts: &mut Vec<String>,
    e: &ParseError,
    include_usage: bool,
) {
    if matches!(
        e,
        ParseError::TooManyErrors { .. } | ParseError::BufferOverflow { .. }
    ) {
        tracing::error!("解码器停止: {}", e);
        ctx.stream_failed = true;
        crate::metrics::inc_stream_decode_failure();
        sse_parts.push(
            OpenAiStreamContext::create_error_chunk(&format!("Stream decode failed: {e}"))
                .to_sse_string(),
        );
        append_openai_failure_tail(ctx, sse_parts, include_usage);
    } else {
        tracing::warn!("解码事件失败: {}", e);
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_stream_request(
    provider: std::sync::Arc<crate::kiro::provider::KiroProvider>,
    request_body: &str,
    fallback_body: Option<&str>,
    model: &str,
    input_tokens: i32,
    thinking_enabled: bool,
    tool_name_map: std::collections::HashMap<String, String>,
    include_usage: bool,
    passthrough_retry_after: bool,
    session_key: Option<&str>,
) -> Response {
    // Chat Completions 无对应透传协议（透传站为 Responses API），仅走 Kiro
    let upstream = match provider
        .call_api_stream(crate::kiro::provider::UpstreamRequest {
            kiro_body: request_body,
            fallback_body,
            raw_body: &bytes::Bytes::new(),
            capability: crate::kiro::model::credentials::Capability::KiroOnly,
            passthrough_only: false,
            protocol: crate::kiro::provider::PassthroughProtocol::Openai,
            model_hint: Some(model),
            session_key,
        })
        .await
    {
        Ok(r) => r,
        Err(e) => return map_provider_error(e, passthrough_retry_after),
    };
    let native_reasoning = fallback_body.is_some() && !upstream.used_fallback;
    let response = upstream.response;
    let cred_id = upstream.credential_id;

    let mut ctx = OpenAiStreamContext::new(model, input_tokens, thinking_enabled, tool_name_map);
    ctx.set_credential_id(cred_id);
    ctx.set_native_reasoning(native_reasoning);
    let stream = create_openai_sse_stream(response, ctx, include_usage);

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .body(Body::from_stream(stream))
        .unwrap()
}

fn create_openai_sse_stream(
    response: reqwest::Response,
    ctx: OpenAiStreamContext,
    include_usage: bool,
) -> impl Stream<Item = Result<Bytes, Infallible>> {
    let body_stream = response.bytes_stream();

    stream::unfold(
        (
            body_stream,
            ctx,
            EventStreamDecoder::new(),
            false,
            interval(Duration::from_secs(PING_INTERVAL_SECS)),
            include_usage,
        ),
        |(mut body_stream, mut ctx, mut decoder, finished, mut ping_interval, include_usage)| async move {
            if finished {
                return None;
            }

            tokio::select! {
                chunk_result = body_stream.next() => {
                    match chunk_result {
                        Some(Ok(chunk)) => {
                            let mut sse_parts = Vec::new();
                            if let Err(e) = decoder.feed(&chunk) {
                                handle_openai_decode_failure(&mut ctx, &mut sse_parts, &e, include_usage);
                            }

                            for result in decoder.decode_iter() {
                                match result {
                                    Ok(frame) => {
                                        if let Ok(event) = Event::from_frame(frame) {
                                            for openai_chunk in ctx.process_kiro_event(&event) {
                                                if openai_chunk.data == serde_json::Value::String("[DONE]".to_string()) {
                                                    sse_parts.push(done_sse());
                                                } else {
                                                    sse_parts.push(openai_chunk.to_sse_string());
                                                }
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        handle_openai_decode_failure(&mut ctx, &mut sse_parts, &e, include_usage);
                                    }
                                }
                            }

                            let bytes: Vec<Result<Bytes, Infallible>> = sse_parts
                                .into_iter()
                                .map(|s| Ok(Bytes::from(s)))
                                .collect();

                            let stream_failed = ctx.stream_failed;
                            Some((stream::iter(bytes), (body_stream, ctx, decoder, stream_failed, ping_interval, include_usage)))
                        }
                        Some(Err(e)) => {
                            crate::metrics::inc_stream_interrupted();
                            // Chat Completions 首个 chunk（带 role）尽早发出，客户端从流
                            // 开始就已收到，不存在「首帧前透明重放」窗口。中途断流（非本地
                            // 超时）改为以 finish_reason=length 优雅收尾：不发 error chunk
                            // （那会让客户端判定整轮失败、重试整轮，多扣配额且可能循环），
                            // 让客户端把已生成部分当被截断的有效回答。本地 720s 超时不伪装
                            // 成正常结束，仍发 error。
                            let sse_parts: Vec<String> = if e.is_timeout() {
                                tracing::error!("读取响应流失败（本地超时）: {:?}", e);
                                ctx.stream_failed = true;
                                let mut parts = vec![
                                    OpenAiStreamContext::create_error_chunk(&format!(
                                        "Upstream stream error: {e}"
                                    ))
                                    .to_sse_string(),
                                ];
                                append_openai_failure_tail(&mut ctx, &mut parts, include_usage);
                                parts
                            } else {
                                tracing::warn!("上游中途断流（优雅收尾 length）: {:?}", e);
                                ctx.finalize_stream_on_interrupt(include_usage)
                                    .into_iter()
                                    .map(|c| {
                                        if c.data == serde_json::Value::String("[DONE]".to_string()) {
                                            done_sse()
                                        } else {
                                            c.to_sse_string()
                                        }
                                    })
                                    .collect()
                            };
                            let bytes: Vec<Result<Bytes, Infallible>> = sse_parts
                                .into_iter()
                                .map(|s| Ok(Bytes::from(s)))
                                .collect();
                            Some((stream::iter(bytes), (body_stream, ctx, decoder, true, ping_interval, include_usage)))
                        }
                        None => {
                            let final_chunks = ctx.generate_final_chunks(include_usage);
                            let bytes: Vec<Result<Bytes, Infallible>> = final_chunks
                                .into_iter()
                                .map(|c| {
                                    if c.data == serde_json::Value::String("[DONE]".to_string()) {
                                        Ok(Bytes::from(done_sse()))
                                    } else {
                                        Ok(Bytes::from(c.to_sse_string()))
                                    }
                                })
                                .collect();
                            Some((stream::iter(bytes), (body_stream, ctx, decoder, true, ping_interval, include_usage)))
                        }
                    }
                }
                _ = ping_interval.tick() => {
                    // OpenAI 客户端通常不需要 ping，跳过以保持兼容
                    Some((stream::iter(Vec::<Result<Bytes, Infallible>>::new()), (body_stream, ctx, decoder, false, ping_interval, include_usage)))
                }
            }
        },
    )
    .flatten()
}

#[allow(clippy::too_many_arguments)]
async fn handle_non_stream_request(
    provider: std::sync::Arc<crate::kiro::provider::KiroProvider>,
    request_body: &str,
    fallback_body: Option<&str>,
    model: &str,
    input_tokens: i32,
    thinking_enabled: bool,
    tool_name_map: std::collections::HashMap<String, String>,
    passthrough_retry_after: bool,
    session_key: Option<&str>,
) -> Response {
    let upstream = match provider
        .call_api(crate::kiro::provider::UpstreamRequest {
            kiro_body: request_body,
            fallback_body,
            raw_body: &bytes::Bytes::new(),
            capability: crate::kiro::model::credentials::Capability::KiroOnly,
            passthrough_only: false,
            protocol: crate::kiro::provider::PassthroughProtocol::Openai,
            model_hint: Some(model),
            session_key,
        })
        .await
    {
        Ok(r) => r,
        Err(e) => return map_provider_error(e, passthrough_retry_after),
    };
    let native_reasoning = fallback_body.is_some() && !upstream.used_fallback;
    let response = upstream.response;
    let credential_id = upstream.credential_id;

    let body_bytes = match response.bytes().await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                Json(ErrorResponse::new(
                    "server_error",
                    format!("读取响应失败: {}", e),
                )),
            )
                .into_response();
        }
    };

    let mut decoder = EventStreamDecoder::new();
    let _ = decoder.feed(&body_bytes);

    let mut text_content = String::new();
    let mut native_reasoning_text = String::new();
    let mut tool_json_buffers: std::collections::HashMap<String, (String, String)> =
        std::collections::HashMap::new();
    let mut finish_reason = "stop".to_string();
    let mut prompt_tokens = input_tokens;
    let mut credits_used: f64 = 0.0;

    for result in decoder.decode_iter() {
        if let Ok(frame) = result {
            if let Ok(event) = Event::from_frame(frame) {
                match event {
                    Event::AssistantResponse(resp) => text_content.push_str(&resp.content),
                    Event::ReasoningContent(reasoning) if native_reasoning => {
                        if let Some(text) = reasoning.text.as_deref() {
                            native_reasoning_text.push_str(text);
                        }
                    }
                    Event::Metering(metering) => {
                        if metering.usage > 0.0 {
                            credits_used += metering.usage;
                        }
                    }
                    Event::ToolUse(tool_use) => {
                        let entry = tool_json_buffers
                            .entry(tool_use.tool_use_id.clone())
                            .or_insert_with(|| {
                                let name = tool_name_map
                                    .get(&tool_use.name)
                                    .cloned()
                                    .unwrap_or_else(|| tool_use.name.clone());
                                (name, String::new())
                            });
                        entry.1.push_str(&tool_use.input);
                    }
                    Event::ContextUsage(cu) => {
                        let window = get_context_window_size(model);
                        prompt_tokens =
                            (cu.context_usage_percentage * (window as f64) / 100.0) as i32;
                        if cu.context_usage_percentage >= 100.0 {
                            finish_reason = "length".to_string();
                        }
                    }
                    Event::Error {
                        error_code,
                        error_message,
                    } => {
                        return (
                            StatusCode::BAD_GATEWAY,
                            Json(ErrorResponse::new(
                                "server_error",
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
                            finish_reason = "length".to_string();
                        } else {
                            return (
                                StatusCode::BAD_GATEWAY,
                                Json(ErrorResponse::new(
                                    "server_error",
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
    }

    let mut reasoning_content: Option<String> = None;
    let mut content_text = text_content.clone();

    if native_reasoning {
        // 结构化字段路径：思考来自 reasoningContentEvent，正文为纯文本
        reasoning_content = Some(native_reasoning_text).filter(|t| !t.is_empty());
    } else if thinking_enabled {
        let (thinking, remaining) =
            crate::anthropic::extract_thinking_from_complete_text(&text_content);
        reasoning_content = thinking;
        content_text = remaining;
    } else if content_text.contains("<thinking>") {
        // 未启用 thinking 时仍剥离标签，避免泄露给客户端
        let (_, remaining) = crate::anthropic::extract_thinking_from_complete_text(&text_content);
        content_text = remaining;
    }

    let tool_calls: Vec<ResponseToolCall> = tool_json_buffers
        .into_iter()
        .map(|(id, (name, args))| ResponseToolCall {
            id,
            call_type: "function".to_string(),
            function: FunctionCall {
                name,
                arguments: args,
            },
        })
        .collect();

    if !tool_calls.is_empty() && finish_reason == "stop" {
        finish_reason = "tool_calls".to_string();
    }

    let content = if content_text.is_empty() {
        None
    } else {
        Some(content_text)
    };

    let completion_tokens = token::estimate_output_tokens(&[serde_json::json!({
        "type": "text",
        "text": text_content
    })]);

    let message = AssistantMessage {
        role: "assistant".to_string(),
        content,
        reasoning_content,
        tool_calls: if tool_calls.is_empty() {
            None
        } else {
            Some(tool_calls)
        },
    };

    let resp = ChatCompletionResponse {
        id: format!("chatcmpl-{}", Uuid::new_v4().simple()),
        object: "chat.completion".to_string(),
        created: chrono::Utc::now().timestamp(),
        model: model.to_string(),
        choices: vec![ChatCompletionChoice {
            index: 0,
            message,
            finish_reason: Some(finish_reason),
            logprobs: None,
        }],
        usage: Usage {
            prompt_tokens,
            completion_tokens: completion_tokens.max(1),
            total_tokens: prompt_tokens + completion_tokens.max(1),
        },
    };

    // 记录模型累计用量（openai 非流式，每请求一次）
    crate::model_stats::record(
        model,
        prompt_tokens as i64,
        completion_tokens.max(1) as i64,
        credits_used,
    );
    crate::stats_db::record(
        model,
        credential_id as i64,
        prompt_tokens as i64,
        completion_tokens.max(1) as i64,
        0,
        0,
        credits_used,
    );

    (StatusCode::OK, Json(resp)).into_response()
}

pub(crate) fn map_provider_error(err: Error, passthrough_retry_after: bool) -> Response {
    let err_str = err.to_string();

    // 上下文超限：带上 OpenAI 的 context_length_exceeded code，Codex 等客户端据此触发自动压缩
    let context_exceeded = |message: &str| {
        let mut body = ErrorResponse::new("invalid_request_error", message);
        body.error.code = Some("context_length_exceeded".to_string());
        (StatusCode::BAD_REQUEST, Json(body)).into_response()
    };

    if err_str.contains("CONTENT_LENGTH_EXCEEDS_THRESHOLD") {
        tracing::warn!(error = %err, "上游拒绝请求：上下文窗口已满（不应重试）");
        return context_exceeded(
            "Your input exceeds the context window of this model (upstream CONTENT_LENGTH_EXCEEDS_THRESHOLD). Compact or reduce conversation history, system prompt, or tools.",
        );
    }

    if err_str.contains("Input is too long") {
        tracing::warn!(error = %err, "上游拒绝请求：输入过长（不应重试）");
        return context_exceeded(
            "Your input exceeds the context window of this model. Compact or reduce the size of your messages.",
        );
    }

    if let Some(api_err) = err.downcast_ref::<crate::kiro::provider::UpstreamApiError>() {
        match api_err.status {
            429 => {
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
                return (
                    StatusCode::PAYMENT_REQUIRED,
                    Json(ErrorResponse::new(
                        "insufficient_quota",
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
            "server_error",
            format!("上游 API 调用失败: {}", err),
        )),
    )
        .into_response()
}

#[cfg(test)]
mod context_error_tests {
    use super::*;

    /// Codex 等 OpenAI 客户端靠 code=context_length_exceeded 识别上下文超限
    #[tokio::test]
    async fn test_map_provider_error_too_long_has_context_length_code() {
        for raw in [
            "xxx CONTENT_LENGTH_EXCEEDS_THRESHOLD yyy",
            "Input is too long for requested model",
        ] {
            let resp = map_provider_error(anyhow::anyhow!(raw.to_string()), true);
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["error"]["code"], "context_length_exceeded", "{json}");
        }
    }
}
