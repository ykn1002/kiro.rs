//! 思考内容事件
//!
//! 处理 reasoningContentEvent 类型的事件。请求带 `additionalModelRequestFields.thinking`
//! 时上游以独立事件下发模型思考（不再混在 assistantResponseEvent 的文本里）：
//! - `display=summarized`：若干 `{"text": "..."}` 增量，最后一个 `{"signature": "..."}`
//! - `display=omitted`：只有一个 `{"signature": "..."}`
//!
//! 签名是上游对完整思考的校验值，下一轮回放历史时需原样带回；`redactedContent`
//! 目前未观察到，仅解析以免丢字段。

use serde::Deserialize;

use crate::kiro::parser::error::ParseResult;
use crate::kiro::parser::frame::Frame;

use super::base::EventPayload;

/// 思考内容事件
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReasoningContentEvent {
    /// 思考文本增量
    #[serde(default)]
    pub text: Option<String>,
    /// 思考签名（一段思考结束时下发）
    #[serde(default)]
    pub signature: Option<String>,
    /// 被加密隐藏的思考内容
    #[serde(default)]
    pub redacted_content: Option<String>,
}

impl EventPayload for ReasoningContentEvent {
    fn from_frame(frame: &Frame) -> ParseResult<Self> {
        frame.payload_as_json()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_reasoning_payloads() {
        let e: ReasoningContentEvent = serde_json::from_str(r#"{"text":"Let me think"}"#).unwrap();
        assert_eq!(e.text.as_deref(), Some("Let me think"));
        assert!(e.signature.is_none());

        let e: ReasoningContentEvent = serde_json::from_str(r#"{"signature":"EsYBCkYI"}"#).unwrap();
        assert!(e.text.is_none());
        assert_eq!(e.signature.as_deref(), Some("EsYBCkYI"));

        let e: ReasoningContentEvent =
            serde_json::from_str(r#"{"redactedContent":"abc"}"#).unwrap();
        assert_eq!(e.redacted_content.as_deref(), Some("abc"));
    }
}
