//! 模型目录查询数据模型
//!
//! Kiro 管理接口 `List-Available-Models`（`management.<region>.kiro.dev`）的响应类型。
//! 只解析用得到的字段：模型 ID、上游的 token 上限，以及结构化请求字段的 schema
//! （`additionalModelRequestFieldsSchema`，决定 thinking / effort / max_tokens 能否以字段形式下发）。

use serde::Deserialize;

/// 单个模型的 token 上限
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenLimits {
    /// 输入（上下文）上限
    #[serde(default)]
    pub max_input_tokens: Option<i32>,
    /// 单次输出上限
    #[serde(default)]
    pub max_output_tokens: Option<i32>,
}

/// 模型目录中的单个模型
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogModel {
    /// Kiro 模型 ID，如 `claude-sonnet-5`
    pub model_id: String,
    /// token 上限（`auto` 等虚拟模型为 null）
    #[serde(default)]
    pub token_limits: Option<TokenLimits>,
    /// 结构化请求字段的 JSON Schema（无此字段的模型带 `additionalModelRequestFields` 会 400）
    #[serde(default)]
    pub additional_model_request_fields_schema: Option<serde_json::Value>,
}

/// effort 所在的字段路径
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffortField {
    /// Claude：`output_config.effort`
    OutputConfig,
    /// GPT 等：`reasoning.effort`
    Reasoning,
}

/// 从 schema 中提取的、某模型可接受的结构化字段取值范围
///
/// 上游按 schema 严格校验（`additionalProperties: false`，值不在 enum 内返回
/// 400 REQUEST_BODY_INVALID），因此只下发这里声明过的字段与取值。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeFieldsSpec {
    /// `thinking.type` 可选值（空 = 不支持 thinking 字段）
    pub thinking_types: Vec<String>,
    /// `thinking.display` 可选值（空 = 不支持 display）
    pub thinking_displays: Vec<String>,
    /// effort 所在字段（None = 不支持 effort）
    pub effort_field: Option<EffortField>,
    /// effort 可选值
    pub efforts: Vec<String>,
    /// `max_tokens` 取值范围（None = 不支持该字段）
    pub max_tokens_range: Option<(i64, i64)>,
}

impl NativeFieldsSpec {
    /// 解析 `additionalModelRequestFieldsSchema`；schema 为空或不含任何已知字段时返回 None
    pub fn from_schema(schema: &serde_json::Value) -> Option<Self> {
        let props = schema.get("properties")?.as_object()?;
        let enum_of = |v: Option<&serde_json::Value>| -> Vec<String> {
            v.and_then(|v| v.get("enum"))
                .and_then(|e| e.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };
        let sub = |key: &str, field: &str| -> Option<&serde_json::Value> {
            props.get(key)?.get("properties")?.get(field)
        };

        let thinking_types = enum_of(sub("thinking", "type"));
        let thinking_displays = enum_of(sub("thinking", "display"));
        let (effort_field, efforts) = if let Some(e) = sub("output_config", "effort") {
            (Some(EffortField::OutputConfig), enum_of(Some(e)))
        } else if let Some(e) = sub("reasoning", "effort") {
            (Some(EffortField::Reasoning), enum_of(Some(e)))
        } else {
            (None, Vec::new())
        };
        let max_tokens_range = props.get("max_tokens").map(|m| {
            let min = m.get("minimum").and_then(|v| v.as_i64()).unwrap_or(1);
            let max = m
                .get("maximum")
                .and_then(|v| v.as_i64())
                .unwrap_or(i64::MAX);
            (min, max)
        });

        let spec = Self {
            thinking_types,
            thinking_displays,
            effort_field: effort_field.filter(|_| !efforts.is_empty()),
            efforts,
            max_tokens_range,
        };
        if spec.thinking_types.is_empty() && spec.effort_field.is_none() {
            return None;
        }
        Some(spec)
    }
}

/// `List-Available-Models` 响应体
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListAvailableModelsResponse {
    #[serde(default)]
    pub models: Vec<CatalogModel>,
    /// 分页游标，为空表示已是最后一页
    #[serde(default)]
    pub next_token: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_list_available_models() {
        // 字段取自 2026-12 实际响应（已删减无关字段）
        let json = r#"{
            "defaultModel": {"modelId": "auto", "tokenLimits": null},
            "models": [
                {"modelId": "auto", "tokenLimits": null},
                {"modelId": "claude-sonnet-5", "modelName": "Claude Sonnet 5",
                 "tokenLimits": {"maxInputTokens": 1000000, "maxOutputTokens": 64000},
                 "additionalModelRequestFieldsSchema": {"type": "object"}},
                {"modelId": "gpt-5.6-sol", "tokenLimits": {"maxInputTokens": 986000, "maxOutputTokens": 64000}}
            ],
            "nextToken": null
        }"#;
        let resp: ListAvailableModelsResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.models.len(), 3);
        assert!(resp.next_token.is_none());
        assert!(resp.models[0].token_limits.is_none());
        let sonnet = resp.models[1].token_limits.as_ref().unwrap();
        assert_eq!(sonnet.max_input_tokens, Some(1_000_000));
        assert_eq!(sonnet.max_output_tokens, Some(64_000));
        assert!(
            resp.models[1]
                .additional_model_request_fields_schema
                .is_some()
        );
        assert!(
            resp.models[0]
                .additional_model_request_fields_schema
                .is_none()
        );
        assert_eq!(
            resp.models[2]
                .token_limits
                .as_ref()
                .unwrap()
                .max_input_tokens,
            Some(986_000)
        );
    }

    #[test]
    fn test_native_fields_spec_from_schema() {
        // 2026-12 claude-opus-5.5 实际 schema
        let opus: serde_json::Value = serde_json::from_str(r#"{"type": "object", "properties": {"thinking": {"type": "object", "properties": {"type": {"type": "string", "enum": ["adaptive"]}, "display": {"type": "string", "enum": ["summarized", "omitted"]}}, "required": ["type"]}, "output_config": {"type": "object", "properties": {"effort": {"type": "string", "enum": ["low", "medium", "high", "xhigh", "max"], "default": "medium"}}}, "max_tokens": {"type": "integer", "minimum": 1024, "maximum": 64000}}, "additionalProperties": false}"#).unwrap();
        let spec = NativeFieldsSpec::from_schema(&opus).unwrap();
        assert_eq!(spec.thinking_types, vec!["adaptive"]);
        assert_eq!(spec.thinking_displays, vec!["summarized", "omitted"]);
        assert_eq!(spec.effort_field, Some(EffortField::OutputConfig));
        assert_eq!(spec.efforts.len(), 5);
        assert_eq!(spec.max_tokens_range, Some((1024, 64000)));

        // gpt-5.6-sol：reasoning.effort，无 thinking / max_tokens
        let gpt: serde_json::Value = serde_json::from_str(r#"{"type": "object", "properties": {"reasoning": {"type": "object", "properties": {"effort": {"type": "string", "enum": ["none", "low", "medium", "high", "xhigh", "max"], "default": "high"}}}}, "additionalProperties": false}"#).unwrap();
        let spec = NativeFieldsSpec::from_schema(&gpt).unwrap();
        assert!(spec.thinking_types.is_empty());
        assert_eq!(spec.effort_field, Some(EffortField::Reasoning));
        assert!(spec.max_tokens_range.is_none());

        // 不含已知字段
        assert!(NativeFieldsSpec::from_schema(&serde_json::json!({"type": "object"})).is_none());
    }
}
