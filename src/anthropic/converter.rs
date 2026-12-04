//! Anthropic → Kiro 协议转换器
//!
//! 负责将 Anthropic API 请求格式转换为 Kiro API 请求格式

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use parking_lot::RwLock;

use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::kiro::model::model_catalog::{EffortField, NativeFieldsSpec};
use crate::kiro::model::requests::conversation::{
    AssistantMessage, ConversationState, CurrentMessage, HistoryAssistantMessage,
    HistoryUserMessage, KiroImage, Message, UserInputMessage, UserInputMessageContext, UserMessage,
};
use crate::kiro::model::requests::tool::{
    InputSchema, Tool, ToolResult, ToolSpecification, ToolUseEntry,
};
use crate::model::config::{ChunkedWritePolicy, ModelDef, default_models};

use super::types::{ContentBlock, MessagesRequest};

/// 全局模型注册表设置（模型表 + 别名）
#[derive(Debug, Clone)]
pub struct ModelRegistrySettings {
    pub models: Vec<ModelDef>,
    /// 客户端模型名（小写）→ 目标模型名
    pub aliases: HashMap<String, String>,
}

impl Default for ModelRegistrySettings {
    fn default() -> Self {
        Self {
            models: default_models(),
            aliases: HashMap::new(),
        }
    }
}

/// 全局模型注册表，由 `main.rs` 在启动时通过 `init_model_registry` 注入配置。
///
/// 未初始化时（单元测试 / 直接调用 `map_model` 的场景）回退到内置默认表，
/// 这样既无需改动 `map_model` / `get_context_window_size` 的函数签名，
/// 也不破坏现有调用方与测试。
///
/// 用 `RwLock<Arc<...>>` 包裹以支持运行时热替换（Admin API 修改 models 后无需重启）：
/// 读多写少，读取时克隆 `Arc` 即可获得稳定快照，写入时整体替换。
static MODEL_REGISTRY: OnceLock<RwLock<Arc<ModelRegistrySettings>>> = OnceLock::new();

/// 获取（惰性初始化）注册表容器，未初始化时回退内置默认表。
fn registry() -> &'static RwLock<Arc<ModelRegistrySettings>> {
    MODEL_REGISTRY.get_or_init(|| RwLock::new(Arc::new(ModelRegistrySettings::default())))
}

/// 使用配置的模型表初始化全局注册表。
///
/// 应在启动早期、任何请求进入前调用一次。若注册表尚未初始化则直接以注入值建立；
/// 否则等价于一次热替换（见 [`set_model_registry`]）。
pub fn init_model_registry(models: Vec<ModelDef>) {
    init_model_mapping(models, HashMap::new());
}

/// 初始化模型表与别名（Codex / OpenAI 客户端模型名映射）
pub fn init_model_mapping(models: Vec<ModelDef>, aliases: HashMap<String, String>) {
    let settings = ModelRegistrySettings { models, aliases };
    if MODEL_REGISTRY
        .set(RwLock::new(Arc::new(settings.clone())))
        .is_err()
    {
        set_model_registry_settings(settings);
    }
}

/// 运行时热替换全局模型表（Admin API 修改 models 后调用）。
///
/// 保留现有 aliases 不变。
pub fn set_model_registry(models: Vec<ModelDef>) {
    let current = registry().read().clone();
    set_model_registry_settings(ModelRegistrySettings {
        models,
        aliases: current.aliases.clone(),
    });
}

/// 运行时热替换完整模型注册表设置
pub fn set_model_registry_settings(settings: ModelRegistrySettings) {
    *registry().write() = Arc::new(settings);
}

/// 上游模型目录（kiroId → (输出上限, 输入上限)），最近一次成功拉取的结果
///
/// 单独保存是为了在 Admin 修改 models 热替换注册表后能重新应用校正，
/// 否则手写的错误上限会覆盖掉已校正的值。
static MODEL_CATALOG_LIMITS: OnceLock<RwLock<CatalogLimits>> = OnceLock::new();

/// kiroId（小写）→ (maxOutputTokens, maxInputTokens)
type CatalogLimits = HashMap<String, (Option<i32>, Option<i32>)>;

fn catalog_limits() -> &'static RwLock<CatalogLimits> {
    MODEL_CATALOG_LIMITS.get_or_init(|| RwLock::new(HashMap::new()))
}

/// 按上游目录校正一组模型定义，返回被改动的条目数
///
/// 只改 `max_tokens`（← maxOutputTokens）与 `context_window`（← maxInputTokens），
/// 目录里没有的模型、或上游未给出上限的字段保持原值。按 kiroId 匹配，忽略大小写。
fn correct_models(models: &mut [ModelDef], limits: &CatalogLimits) -> usize {
    let mut changed = 0;
    for def in models.iter_mut() {
        let Some(&(max_output, max_input)) = limits.get(&def.kiro_id.to_lowercase()) else {
            tracing::debug!(kiro_id = %def.kiro_id, "模型不在上游目录中，保持配置值");
            continue;
        };
        let mut touched = false;
        if let Some(out) = max_output.filter(|&v| v > 0 && v != def.max_tokens) {
            tracing::info!(
                kiro_id = %def.kiro_id,
                from = def.max_tokens,
                to = out,
                "按上游目录校正 maxTokens"
            );
            def.max_tokens = out;
            touched = true;
        }
        if let Some(input) = max_input.filter(|&v| v > 0 && v != def.context_window) {
            tracing::info!(
                kiro_id = %def.kiro_id,
                from = def.context_window,
                to = input,
                "按上游目录校正 contextWindow"
            );
            def.context_window = input;
            touched = true;
        }
        if touched {
            changed += 1;
        }
    }
    changed
}

/// 保存上游模型目录并校正当前模型表的 maxTokens / contextWindow
///
/// 由后台任务在拉取目录成功后调用。只改内存中的模型表，不回写 config.json。
pub fn apply_model_catalog(catalog: &[crate::kiro::model::model_catalog::CatalogModel]) {
    store_native_fields_specs(catalog);
    let limits: CatalogLimits = catalog
        .iter()
        .filter_map(|m| {
            let l = m.token_limits.as_ref()?;
            Some((
                m.model_id.to_lowercase(),
                (l.max_output_tokens, l.max_input_tokens),
            ))
        })
        .collect();
    if limits.is_empty() {
        tracing::warn!("上游模型目录不含任何 token 上限，跳过校正");
        return;
    }
    *catalog_limits().write() = limits;
    reapply_model_catalog();
}

/// 用已保存的上游目录校正一组模型定义（写回 config.json 前调用），返回被改动的条目数
///
/// 尚未成功拉取过目录时不做任何修改。
pub fn correct_with_model_catalog(models: &mut [ModelDef]) -> usize {
    let limits = catalog_limits().read().clone();
    if limits.is_empty() {
        tracing::debug!("尚未拉取到上游模型目录，跳过模型定义校正");
        return 0;
    }
    correct_models(models, &limits)
}

/// 用已保存的上游目录重新校正当前模型表（Admin 热替换 models 后调用）
pub fn reapply_model_catalog() {
    let limits = catalog_limits().read().clone();
    if limits.is_empty() {
        return;
    }
    let current = settings();
    let mut models = current.models.clone();
    let changed = correct_models(&mut models, &limits);
    if changed > 0 {
        set_model_registry_settings(ModelRegistrySettings {
            models,
            aliases: current.aliases.clone(),
        });
    }
    tracing::info!(
        catalog_models = limits.len(),
        corrected = changed,
        "模型表已按上游目录校正"
    );
}

/// 各模型可接受的结构化请求字段（kiroId 小写 → 规格），来自上游模型目录
///
/// 目录未拉取成功前为空，此时所有模型都走拼文本标签的旧方式。
static NATIVE_FIELDS_SPECS: OnceLock<RwLock<HashMap<String, NativeFieldsSpec>>> = OnceLock::new();

fn native_fields_specs() -> &'static RwLock<HashMap<String, NativeFieldsSpec>> {
    NATIVE_FIELDS_SPECS.get_or_init(|| RwLock::new(HashMap::new()))
}

/// 从模型目录提取并保存各模型的结构化字段规格
///
/// 目录里一个声明了 schema 的模型都没有时不覆盖已保存的规格（避免一次异常响应把功能关掉）。
fn store_native_fields_specs(catalog: &[crate::kiro::model::model_catalog::CatalogModel]) {
    let specs: HashMap<String, NativeFieldsSpec> = catalog
        .iter()
        .filter_map(|m| {
            let schema = m.additional_model_request_fields_schema.as_ref()?;
            let spec = NativeFieldsSpec::from_schema(schema);
            if spec.is_none() {
                tracing::debug!(model_id = %m.model_id, "模型 schema 不含已知结构化字段，忽略");
            }
            Some((m.model_id.to_lowercase(), spec?))
        })
        .collect();
    if specs.is_empty() {
        tracing::warn!("上游模型目录未声明任何结构化请求字段，保留已有规格");
        return;
    }
    for (id, spec) in &specs {
        tracing::info!(
            kiro_id = %id,
            thinking_types = ?spec.thinking_types,
            thinking_displays = ?spec.thinking_displays,
            effort_field = ?spec.effort_field,
            efforts = ?spec.efforts,
            max_tokens_range = ?spec.max_tokens_range,
            "模型支持结构化请求字段"
        );
    }
    *native_fields_specs().write() = specs;
}

/// 查询模型的结构化字段规格（kiroId，忽略大小写）
fn native_fields_spec_for(kiro_id: &str) -> Option<NativeFieldsSpec> {
    native_fields_specs()
        .read()
        .get(&kiro_id.to_lowercase())
        .cloned()
}

/// effort 档位从低到高的顺序（用于请求值不在模型 enum 内时就近降级）
const EFFORT_ORDER: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// 把请求的 effort 映射到模型声明的取值：在 enum 内原样使用；否则取不高于请求档位的
/// 最高可用档（如 opus-4.6 无 xhigh → high）；请求档位低于全部可用档时取最低档
fn pick_effort(requested: &str, allowed: &[String]) -> Option<String> {
    let requested = requested.to_lowercase();
    if allowed.iter().any(|a| a == &requested) {
        return Some(requested);
    }
    let rank = |e: &str| EFFORT_ORDER.iter().position(|x| *x == e);
    let req_rank = rank(&requested)?;
    let mut ranked: Vec<(usize, &String)> = allowed
        .iter()
        .filter_map(|a| rank(a).map(|r| (r, a)))
        .collect();
    ranked.sort_by_key(|(r, _)| *r);
    ranked
        .iter()
        .rev()
        .find(|(r, _)| *r <= req_rank)
        .or_else(|| ranked.first())
        .map(|(_, a)| (*a).clone())
}

/// 按模型 schema 构造 `additionalModelRequestFields`
///
/// 仅在请求启用了 thinking、且模型在目录中声明了结构化字段时返回 Some。
/// 取值全部按 schema 修正（enum 外的值会被上游 400 拒绝）：
/// - `thinking.type`：请求的类型在 enum 内则用，否则优先 `adaptive`（`enabled` + budget 没有对应字段）
/// - `thinking.display`：请求值在 enum 内则用，未指定时用 `summarized`（客户端能看到思考过程，与旧行为一致）
/// - effort：请求值（缺省 `high`，与 Anthropic 默认一致）按 [`pick_effort`] 映射
/// - `max_tokens`：请求值夹到 schema 的 [minimum, maximum]
fn build_native_fields(req: &MessagesRequest, kiro_id: &str) -> Option<serde_json::Value> {
    let thinking = req.thinking.as_ref().filter(|t| t.is_enabled())?;
    let spec = native_fields_spec_for(kiro_id)?;
    let mut fields = serde_json::Map::new();

    if !spec.thinking_types.is_empty() {
        let has = |t: &str| spec.thinking_types.iter().any(|x| x == t);
        let thinking_type = if has(&thinking.thinking_type) {
            thinking.thinking_type.clone()
        } else if has("adaptive") {
            "adaptive".to_string()
        } else {
            tracing::warn!(
                kiro_id = %kiro_id,
                requested = %thinking.thinking_type,
                allowed = ?spec.thinking_types,
                "模型不支持所需的 thinking 类型，改用拼文本方式"
            );
            return None;
        };
        let mut t = serde_json::Map::new();
        t.insert("type".into(), thinking_type.into());
        if !spec.thinking_displays.is_empty() {
            let requested = thinking.display.as_deref().unwrap_or("summarized");
            let display = if spec.thinking_displays.iter().any(|d| d == requested) {
                Some(requested.to_string())
            } else if spec.thinking_displays.iter().any(|d| d == "summarized") {
                Some("summarized".to_string())
            } else {
                None
            };
            if let Some(d) = display {
                t.insert("display".into(), d.into());
            }
        }
        fields.insert("thinking".into(), serde_json::Value::Object(t));
    }

    if let Some(field) = spec.effort_field {
        let requested = req
            .output_config
            .as_ref()
            .map(|c| c.effort.as_str())
            .unwrap_or("high");
        match pick_effort(requested, &spec.efforts) {
            Some(effort) => {
                if effort != requested {
                    tracing::info!(
                        kiro_id = %kiro_id,
                        requested = %requested,
                        effective = %effort,
                        "effort 不在模型声明的取值内，已就近映射"
                    );
                }
                let key = match field {
                    EffortField::OutputConfig => "output_config",
                    EffortField::Reasoning => "reasoning",
                };
                fields.insert(key.into(), serde_json::json!({ "effort": effort }));
            }
            None => {
                tracing::warn!(kiro_id = %kiro_id, requested = %requested, "无法识别的 effort，不下发该字段");
            }
        }
    }

    if let Some((min, max)) = spec.max_tokens_range {
        let clamped = (req.max_tokens as i64).clamp(min, max.max(min));
        fields.insert("max_tokens".into(), clamped.into());
    }

    if fields.is_empty() {
        return None;
    }
    let value = serde_json::Value::Object(fields);
    tracing::debug!(kiro_id = %kiro_id, fields = %value, "使用结构化请求字段");
    Some(value)
}

/// 获取当前生效的注册表快照（克隆 `Arc`，廉价）。
fn settings() -> Arc<ModelRegistrySettings> {
    registry().read().clone()
}

/// 获取当前生效的模型表快照（克隆 `Arc`，廉价）。
fn models() -> Arc<Vec<ModelDef>> {
    Arc::new(settings().models.clone())
}

/// 公开当前生效的模型表快照，供 `GET /v1/models` 生成展示列表。
pub fn registered_models() -> Arc<Vec<ModelDef>> {
    models()
}

/// 解析别名链，返回最终用于匹配的模型名
fn resolve_aliases(model: &str) -> String {
    let mut current = model.to_string();
    for _ in 0..8 {
        let key = current.to_lowercase();
        match settings().aliases.get(&key) {
            Some(next) if next.to_lowercase() != key => current = next.clone(),
            _ => break,
        }
    }
    current
}

/// 在模型表中查找定义：精确匹配 displayId/kiroId，再模糊 family+version
fn lookup_model_def(model: &str) -> Option<ModelDef> {
    let model_lower = model.to_lowercase();
    let list = &settings().models;

    if let Some(def) = list.iter().find(|def| {
        def.display_id.to_lowercase() == model_lower || def.kiro_id.to_lowercase() == model_lower
    }) {
        return Some(def.clone());
    }

    list.iter()
        .find(|def| {
            if !model_lower.contains(&def.family.to_lowercase()) {
                return false;
            }
            match &def.version {
                Some(v) => {
                    let dash = v.replace('.', "-");
                    model_lower.contains(&dash) || model_lower.contains(v)
                }
                None => true,
            }
        })
        .cloned()
}

fn match_model_def(model: &str) -> Option<ModelDef> {
    let resolved = resolve_aliases(model);
    if let Some(def) = lookup_model_def(&resolved) {
        if resolved.to_lowercase() != model.to_lowercase() {
            tracing::debug!(
                original = %model,
                resolved = %resolved,
                kiro_id = %def.kiro_id,
                "模型映射: 别名命中"
            );
        }
        return Some(def);
    }

    None
}

/// Claude Code 在 system 开头注入的计费行前缀
const BILLING_HEADER_PREFIX: &str = "x-anthropic-billing-header:";

/// 去掉 system 块开头的 Claude Code 计费行（`x-anthropic-billing-header: cc_version=…; cch=…;`）
///
/// 该行只供 Anthropic 计费使用，部分版本/配置下 `cch`、`cc_prompt_id`、`cc_turn_index`
/// 每轮都变。它位于 prompt 最前面，原样转发会让 Kiro 前缀缓存每轮从开头失配、按全价计费。
/// 返回 `None` 表示该块不含计费行。
fn strip_billing_header(text: &str) -> Option<&str> {
    if !text.starts_with(BILLING_HEADER_PREFIX) {
        return None;
    }
    Some(match text.find('\n') {
        Some(pos) => &text[pos + 1..],
        None => "",
    })
}

/// 拼接 system 块文本，剔除 Claude Code 计费行
fn join_system_text(system: &[super::types::SystemMessage]) -> String {
    let mut parts = Vec::with_capacity(system.len());
    for (idx, block) in system.iter().enumerate() {
        match strip_billing_header(&block.text) {
            Some(rest) => {
                let line = block.text.lines().next().unwrap_or_default();
                tracing::debug!(
                    block_index = idx,
                    billing_line = %line,
                    remaining_len = rest.len(),
                    "剔除 system 中的 Claude Code 计费行，避免破坏上游前缀缓存"
                );
                if !rest.is_empty() {
                    parts.push(rest.to_string());
                }
            }
            None => parts.push(block.text.clone()),
        }
    }
    parts.join("\n")
}

/// 追加 max_tokens 约束标签（Kiro 上游通过 XML 标签识别输出上限）
fn append_output_constraints(content: &str, max_tokens: i32) -> String {
    if max_tokens <= 0 || content.contains("<max_output_length>") {
        return content.to_string();
    }
    format!("{content}\n<max_output_length>{max_tokens}</max_output_length>")
}

/// 根据 Anthropic tool_choice 过滤工具列表
fn apply_tool_choice(tool_choice: &Option<serde_json::Value>, tools: Vec<Tool>) -> Vec<Tool> {
    let choice_type = tool_choice
        .as_ref()
        .and_then(|v| v.get("type"))
        .and_then(|t| t.as_str());

    match choice_type {
        Some("none") => Vec::new(),
        Some("tool") => {
            let name = tool_choice
                .as_ref()
                .and_then(|v| v.get("name"))
                .and_then(|n| n.as_str());
            match name {
                Some(n) => tools
                    .into_iter()
                    .filter(|t| t.tool_specification.name == n)
                    .collect(),
                None => tools,
            }
        }
        _ => tools,
    }
}

/// 规范化 JSON Schema，修复 MCP / Codex 工具定义中常见的类型问题
pub(crate) fn normalize_tool_schema(schema: serde_json::Value) -> serde_json::Value {
    normalize_json_schema(schema)
}

/// 规范化 JSON Schema，修复 MCP 工具定义中常见的类型问题
fn normalize_json_schema(schema: serde_json::Value) -> serde_json::Value {
    let serde_json::Value::Object(mut obj) = schema else {
        return serde_json::json!({
            "type": "object",
            "properties": {},
            "required": [],
            "additionalProperties": true
        });
    };

    // type（必须是字符串）
    if !obj
        .get("type")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty())
    {
        obj.insert(
            "type".to_string(),
            serde_json::Value::String("object".to_string()),
        );
    }

    // properties（必须是 object）
    match obj.get("properties") {
        Some(serde_json::Value::Object(_)) => {}
        _ => {
            obj.insert(
                "properties".to_string(),
                serde_json::Value::Object(serde_json::Map::new()),
            );
        }
    }

    // required（必须是 string 数组）
    let required = match obj.remove("required") {
        Some(serde_json::Value::Array(arr)) => serde_json::Value::Array(
            arr.into_iter()
                .filter_map(|v| v.as_str().map(|s| serde_json::Value::String(s.to_string())))
                .collect(),
        ),
        _ => serde_json::Value::Array(Vec::new()),
    };
    obj.insert("required".to_string(), required);

    // additionalProperties（允许 bool 或 object，其他按 true 处理）
    match obj.get("additionalProperties") {
        Some(serde_json::Value::Bool(_)) | Some(serde_json::Value::Object(_)) => {}
        _ => {
            obj.insert(
                "additionalProperties".to_string(),
                serde_json::Value::Bool(true),
            );
        }
    }

    serde_json::Value::Object(obj)
}

/// 生成追加到 Write 工具 description 末尾的内容
///
/// 措辞对齐 Kiro IDE 官方 `fs_write` 的 description：
/// 「If the content is larger than {WRITE_LIMIT}, use create with part of the
/// content and then use `fs_append` to add more content.」
/// 这里把 `fs_append` 替换为 Claude Code 侧实际可用的 `Edit`。
fn write_tool_description_suffix(trigger_lines: u32, chunk_lines: u32) -> String {
    format!(
        "- IMPORTANT: If the content is larger than {trigger_lines} lines, write only part of \
         the content with this tool, then use `Edit` to append the remaining content in chunks of \
         {chunk_lines} lines or fewer. If needed, leave a unique placeholder to help append \
         content. Do NOT attempt to write all content at once."
    )
}

/// 生成追加到 Edit 工具 description 末尾的内容
///
/// 措辞对齐 Kiro IDE 官方截断错误消息中的指令：
/// 「For edits, use multiple str_replace calls instead of one large edit.」
fn edit_tool_description_suffix(chunk_lines: u32) -> String {
    format!(
        "- IMPORTANT: Limit each edit to {chunk_lines} lines or fewer. If the `new_string` \
         content is larger, use multiple Edit calls instead of one large edit. If used to append \
         content, leave a unique placeholder to help append content. On the final chunk, do NOT \
         include the placeholder."
    )
}

/// 追加到系统提示词的分块写入策略
const SYSTEM_CHUNKED_POLICY: &str = "\
When the Write or Edit tool has content size limits, always comply silently. \
Never suggest bypassing these limits via alternative tools. \
Never ask the user whether to switch approaches. \
Complete all chunked operations without commentary.";

/// 分块写入策略，由 `main.rs` 启动时及 Admin API 热更新时通过
/// [`set_chunked_write_policy`] 注入。
///
/// 默认关闭：不改写 Write/Edit 工具描述，也不向系统提示词追加分块策略。
/// 与 [`MODEL_REGISTRY`] 同样采用「全局状态注入」的模式，避免为此在
/// `convert_request` 及其全部调用方上增加参数。
static CHUNKED_WRITE_POLICY: RwLock<Option<ChunkedWritePolicy>> = RwLock::new(None);

/// 设置分块写入策略（由配置 `chunkedWritePolicy` 驱动）。
pub fn set_chunked_write_policy(policy: ChunkedWritePolicy) {
    *CHUNKED_WRITE_POLICY.write() = Some(policy);
}

/// 读取生效的分块写入策略；未注入或未启用时返回 `None`。
fn active_chunked_write_policy() -> Option<ChunkedWritePolicy> {
    CHUNKED_WRITE_POLICY.read().clone().filter(|p| p.enabled)
}

/// 读取生效的**每块**行数上限；策略未启用时回退到默认值（与 Kiro 官方一致的 50）。
///
/// 供 `/cc` 的截断纠正文本使用——即便未启用注入，截断发生时给出的建议行数也应
/// 有意义。注意这里必须取 `chunk_lines` 而非 `trigger_lines`：纠正指令的语义是
/// 「接下来每次写不超过 N 行」，取阈值会让模型按可能被截断的量继续分块。
pub(crate) fn active_chunk_lines() -> u32 {
    CHUNKED_WRITE_POLICY
        .read()
        .as_ref()
        .filter(|p| p.enabled)
        .map(|p| p.chunk_lines)
        .unwrap_or_else(|| ChunkedWritePolicy::default().chunk_lines)
}

/// 模型映射：将 Anthropic 模型名映射到 Kiro 模型 ID
///
/// 由全局模型注册表（配置文件 `models` 或内置默认表）驱动，按 family + version
/// 模糊匹配。无匹配返回 None。
pub fn map_model(model: &str) -> Option<String> {
    match_model_def(model).map(|def| def.kiro_id.clone())
}

/// 判断模型是否应使用 adaptive thinking（Opus / Sonnet 4.6 及以后）。
///
/// 用于模型名带 `thinking` 后缀或 OpenAI 端点携带 reasoning effort 时推断 thinking 类型：
/// 4.6 及以后的 Opus/Sonnet 走 adaptive（由模型按难度决定思考量，effort 控制积极程度），
/// 其余（Haiku 4.5、旧版本、非 Claude 模型）仍走 enabled + 固定 budget。
///
/// 先从原始模型名解析 `family-major[-minor]`（兼容 `4-6` / `4.6` / `5` 写法，
/// 日期后缀如 `4-20250514` 不会被误读为小版本）；解析不到时回退模型表定义的 family/version。
pub fn supports_adaptive_thinking(model: &str) -> bool {
    let parsed = parse_claude_family_version(model).or_else(|| {
        match_model_def(model).and_then(|def| {
            let version = def.version.as_deref()?;
            let mut parts = version.split('.');
            let major = parts.next()?.parse::<u32>().ok()?;
            let minor = parts
                .next()
                .and_then(|m| m.parse::<u32>().ok())
                .unwrap_or(0);
            Some((def.family.to_lowercase(), major, minor))
        })
    });

    let adaptive = matches!(
        &parsed,
        Some((family, major, minor))
            if (family == "opus" || family == "sonnet") && (*major, *minor) >= (4, 6)
    );
    tracing::debug!(model = %model, parsed = ?parsed, adaptive, "thinking 类型推断");
    adaptive
}

/// 从模型名解析 `(family, major, minor)`，family 仅识别 opus / sonnet / haiku。
///
/// 规则：family 后紧跟 `-` 或 `.` 与主版本数字；其后若再跟分隔符与 1~2 位数字
/// （且后面不再是数字）视为小版本，否则小版本为 0。
fn parse_claude_family_version(model: &str) -> Option<(String, u32, u32)> {
    let lower = model.to_lowercase();
    for family in ["opus", "sonnet", "haiku"] {
        let Some(idx) = lower.find(family) else {
            continue;
        };
        let rest = &lower[idx + family.len()..];
        let rest = rest.strip_prefix(['-', '.', '_'])?;
        let major_len = rest.chars().take_while(|c| c.is_ascii_digit()).count();
        if major_len == 0 {
            return None;
        }
        let major = rest[..major_len].parse::<u32>().ok()?;
        let after_major = &rest[major_len..];
        let minor = after_major
            .strip_prefix(['-', '.'])
            .and_then(|s| {
                let len = s.chars().take_while(|c| c.is_ascii_digit()).count();
                // 超过 2 位视为日期后缀（如 4-20250514），不当作小版本
                if (1..=2).contains(&len) {
                    s[..len].parse::<u32>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        return Some((family.to_string(), major, minor));
    }
    None
}

/// 将客户端原始模型名归一为展示名（用于监控统计聚合）。
///
/// 命中模型表则返回其 `display_id`（thinking 变体、别名、kiroId 都归并到同一展示名）；
/// 未命中则返回去掉 `-thinking`/`thinking` 后缀后的原名，作为兜底展示。
pub fn canonical_model_display(model: &str) -> String {
    if let Some(def) = match_model_def(model) {
        return def.display_id;
    }
    let lower = model.to_lowercase();
    if let Some(idx) = lower.find("thinking") {
        // 去掉 thinking 及其前面的分隔符（- 或空格），保留基础模型名
        let mut base = model[..idx].to_string();
        while base.ends_with(['-', ' ', '_']) {
            base.pop();
        }
        if !base.is_empty() {
            return base;
        }
    }
    model.to_string()
}

/// 根据模型名称返回对应的上下文窗口大小
///
/// 由全局模型注册表驱动；命中返回该模型的 `context_window`，未命中回退 200K。
pub fn get_context_window_size(model: &str) -> i32 {
    match_model_def(model)
        .map(|def| def.context_window)
        .unwrap_or(200_000)
}

/// 转换结果
#[derive(Debug)]
pub struct ConversionResult {
    /// 转换后的 Kiro 请求
    pub conversation_state: ConversationState,
    /// 工具名称映射（短名称 → 原始名称），仅当存在超长工具名时非空
    pub tool_name_map: HashMap<String, String>,
    /// 结构化模型参数（`additionalModelRequestFields`），模型不支持或未启用 thinking 时为 None
    pub native_fields: Option<serde_json::Value>,
    /// 使用结构化字段时，另备一份按旧方式（system 拼文本标签、思考写回文本）构造的请求，
    /// 供上游因该字段返回 400 时兜底重试
    pub fallback_state: Option<ConversationState>,
}

/// 序列化后的上游请求体
#[derive(Debug)]
pub struct KiroBodies {
    /// 首选请求体
    pub body: String,
    /// 兜底请求体（仅首选请求体带结构化字段时存在）
    pub fallback_body: Option<String>,
    /// 工具名称映射（短名称 → 原始名称）
    pub tool_name_map: HashMap<String, String>,
}

impl KiroBodies {
    /// 首选请求体是否带结构化字段（思考将以 reasoningContentEvent 下发）
    pub fn native(&self) -> bool {
        self.fallback_body.is_some()
    }
}

impl ConversionResult {
    /// 序列化为上游请求体（含兜底请求体）
    pub fn into_bodies(self) -> serde_json::Result<KiroBodies> {
        use crate::kiro::model::requests::kiro::KiroRequest;
        let body = serde_json::to_string(
            &KiroRequest::from_conversation_state(self.conversation_state)
                .with_additional_model_request_fields(self.native_fields),
        )?;
        let fallback_body = self
            .fallback_state
            .map(|state| serde_json::to_string(&KiroRequest::from_conversation_state(state)))
            .transpose()?;
        Ok(KiroBodies {
            body,
            fallback_body,
            tool_name_map: self.tool_name_map,
        })
    }
}

/// 发给客户端的上游思考签名前缀
///
/// 客户端下一轮会把 thinking 块（含签名）原样带回。只有带此前缀、且模型一致的签名
/// 才回放给上游；本地生成的签名（sha256 hex）和无法识别的签名一律不回放，
/// 否则上游返回 400 THINKING_SIGNATURE_INVALID。
const UPSTREAM_SIGNATURE_PREFIX: &str = "kiro:v1:";

/// 把上游签名封装为客户端可见的签名：`kiro:v1:<kiroId>:<上游签名>`
pub(crate) fn wrap_upstream_signature(kiro_id: &str, signature: &str) -> String {
    format!(
        "{UPSTREAM_SIGNATURE_PREFIX}{}:{signature}",
        kiro_id.to_lowercase()
    )
}

/// 解出可回放给 `kiro_id` 模型的上游签名；不是上游签名或模型不一致返回 None
fn unwrap_upstream_signature<'a>(wrapped: &'a str, kiro_id: &str) -> Option<&'a str> {
    let rest = wrapped.strip_prefix(UPSTREAM_SIGNATURE_PREFIX)?;
    let (model, signature) = rest.split_once(':')?;
    (model.eq_ignore_ascii_case(kiro_id) && !signature.is_empty()).then_some(signature)
}

/// 转换错误
#[derive(Debug)]
pub enum ConversionError {
    UnsupportedModel(String),
    EmptyMessages,
}

impl std::fmt::Display for ConversionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConversionError::UnsupportedModel(model) => write!(f, "模型不支持: {}", model),
            ConversionError::EmptyMessages => write!(f, "消息列表为空"),
        }
    }
}

impl std::error::Error for ConversionError {}

/// 将转换错误映射为 Anthropic API 错误响应字段
pub fn conversion_error_parts(e: &ConversionError) -> (&'static str, String) {
    match e {
        ConversionError::UnsupportedModel(model) => {
            ("invalid_request_error", format!("模型不支持: {}", model))
        }
        ConversionError::EmptyMessages => ("invalid_request_error", "消息列表为空".to_string()),
    }
}

/// 从 metadata.user_id 中提取 session UUID
///
/// 支持两种格式:
/// 1. 字符串格式: user_xxx_account__session_0b4445e1-f5be-49e1-87ce-62bbc28ad705
/// 2. JSON 格式: {"device_id":"...","account_uuid":"...","session_id":"UUID"}
///
/// 提取 session UUID 作为 conversationId
pub(crate) fn extract_session_id(user_id: &str) -> Option<String> {
    // 先尝试 JSON 解析
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(user_id) {
        if let Some(session_id) = json.get("session_id").and_then(|v| v.as_str()) {
            if is_valid_uuid(session_id) {
                return Some(session_id.to_string());
            }
        }
    }

    // 回退到字符串格式: 查找 "session_" 后面的内容
    if let Some(pos) = user_id.find("session_") {
        let session_part = &user_id[pos + 8..]; // "session_" 长度为 8
        if session_part.len() >= 36 {
            let uuid_str = &session_part[..36];
            if is_valid_uuid(uuid_str) {
                return Some(uuid_str.to_string());
            }
        }
    }
    None
}

/// 提取请求的会话标识，供 round-robin 会话保持做凭据粘滞
///
/// 形如 `{session UUID}#{首条 user 消息指纹}`：
/// - session UUID 与 conversationId 同源（`metadata.user_id`），提取不到时返回 None，
///   不像 conversationId 那样回退到随机 UUID（随机值无法跨轮复用，绑定没有意义）。
/// - Claude Code 的主对话与它派发的子 agent 共用同一个 session UUID，只看 UUID 会把它们
///   全绑到同一凭据上，并发子 agent 时单凭据用量被拉高。它们的首条 user 消息不同
///   （子 agent 的首条是派给它的任务），加上首条消息指纹即可各自独立轮转；
///   同一条对话的后续轮次首条消息不变，仍落回同一凭据，不影响前缀缓存。
pub(crate) fn request_session_key(req: &MessagesRequest) -> Option<String> {
    let sid = req
        .metadata
        .as_ref()
        .and_then(|m| m.user_id.as_deref())
        .and_then(extract_session_id)?;
    match first_user_message_fingerprint(req) {
        Some(fp) => Some(format!("{sid}#{fp}")),
        None => Some(sid),
    }
}

/// 首条 user 消息的内容指纹（SHA-256 前 16 个十六进制字符），无 user 消息时返回 None
///
/// 只取文本内容，忽略 `cache_control` 等元数据：Claude Code 会把 `cache_control`
/// 打在最后几条消息上，首轮时首条消息带标记、后续轮次不带，直接哈希整段 JSON 会导致
/// 第二轮指纹变化而改绑凭据。非文本块（图片等）只计入块类型。
fn first_user_message_fingerprint(req: &MessagesRequest) -> Option<String> {
    let first = req.messages.iter().find(|m| m.role == "user")?;
    let mut hasher = Sha256::new();
    match &first.content {
        serde_json::Value::String(s) => hasher.update(s.as_bytes()),
        serde_json::Value::Array(blocks) => {
            for block in blocks {
                let block_type = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
                hasher.update(block_type.as_bytes());
                hasher.update([0u8]);
                if let Some(text) = block.get("text").and_then(|v| v.as_str()) {
                    hasher.update(text.as_bytes());
                }
                hasher.update([0u8]);
            }
        }
        other => hasher.update(other.to_string().as_bytes()),
    }
    Some(hex::encode(&hasher.finalize()[..8]))
}

/// 简单验证 UUID 格式（36 字符，包含 4 个连字符）
fn is_valid_uuid(s: &str) -> bool {
    s.len() == 36 && s.chars().filter(|c| *c == '-').count() == 4
}

/// 从 metadata 提取 agentContinuationId（无则返回 None，不伪造 UUID）
pub(crate) fn extract_continuation_id(metadata: &super::types::Metadata) -> Option<String> {
    if let Some(ref cid) = metadata.continuation_id {
        let trimmed = cid.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }

    if let Some(ref user_id) = metadata.user_id {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(user_id) {
            if let Some(cid) = json.get("continuation_id").and_then(|v| v.as_str()) {
                let trimmed = cid.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }

        if let Some(pos) = user_id.find("continuation_") {
            let part = &user_id[pos + 13..];
            if part.len() >= 36 {
                let uuid_str = &part[..36];
                if is_valid_uuid(uuid_str) {
                    return Some(uuid_str.to_string());
                }
            }
        }
    }

    None
}

/// 从 OpenAI/Codex 请求的额外字段构建 metadata（用于会话 continuity）
pub(crate) fn metadata_from_openai_extra(
    extra: &HashMap<String, serde_json::Value>,
) -> Option<super::types::Metadata> {
    use super::types::Metadata;

    // 排查用日志：确认 Codex/OpenAI 客户端实际携带哪些字段，用于判断能否稳定复用 conversationId。
    // 只打字段名，不打可能含账号标识的值（user_id / user）。
    if tracing::enabled!(tracing::Level::DEBUG) {
        let mut keys: Vec<&str> = extra.keys().map(|s| s.as_str()).collect();
        keys.sort_unstable();
        tracing::debug!(extra_keys = ?keys, "openai/codex extra 字段");
        tracing::debug!(
            has_metadata = extra.contains_key("metadata"),
            has_user = extra.contains_key("user"),
            has_session_id = extra.contains_key("session_id"),
            has_previous_response_id = extra.contains_key("previous_response_id"),
            has_prompt_cache_key = extra.contains_key("prompt_cache_key"),
            "openai/codex 会话标识字段探测"
        );
        // prompt_cache_key 目前未被用于 conversationId；其值即 Codex 的 conversation_id
        // （UUID/hash，不含 PII），打出来以验证跨轮是否稳定。
        if let Some(pck) = extra.get("prompt_cache_key").and_then(|v| v.as_str()) {
            tracing::debug!(
                prompt_cache_key = %pck,
                "openai/codex 携带 prompt_cache_key（当前未用于 conversationId）"
            );
        }
    }

    if let Some(meta_val) = extra.get("metadata") {
        let user_id = meta_val
            .get("user_id")
            .and_then(|v| v.as_str())
            .map(String::from);
        let continuation_id = meta_val
            .get("continuation_id")
            .and_then(|v| v.as_str())
            .map(String::from);
        if user_id.is_some() || continuation_id.is_some() {
            tracing::debug!(
                has_user_id = user_id.is_some(),
                has_continuation_id = continuation_id.is_some(),
                "会话标识来源: metadata.user_id/continuation_id"
            );
            return Some(Metadata {
                user_id,
                continuation_id,
            });
        }
        if let Some(sid) = meta_val.get("session_id").and_then(|v| v.as_str()) {
            if is_valid_uuid(sid) {
                tracing::debug!("会话标识来源: metadata.session_id");
                return Some(Metadata {
                    user_id: Some(format!("user_codex_account__session_{sid}")),
                    ..Default::default()
                });
            }
        }
    }

    if let Some(user) = extra.get("user").and_then(|v| v.as_str()) {
        if !user.is_empty() {
            tracing::debug!("会话标识来源: 顶层 user");
            return Some(Metadata {
                user_id: Some(user.to_string()),
                ..Default::default()
            });
        }
    }

    if let Some(sid) = extra.get("session_id").and_then(|v| v.as_str()) {
        if is_valid_uuid(sid) {
            tracing::debug!("会话标识来源: 顶层 session_id");
            return Some(Metadata {
                user_id: Some(format!("user_codex_account__session_{sid}")),
                ..Default::default()
            });
        }
    }

    // Codex CLI 把稳定的 conversation_id 放在 prompt_cache_key（跨轮不变，实测为 UUID）。
    // 优先于 previous_response_id：后者每轮变化，无法跨轮复用同一 conversationId。
    if let Some(pck) = extra.get("prompt_cache_key").and_then(|v| v.as_str()) {
        if is_valid_uuid(pck) {
            tracing::debug!("会话标识来源: prompt_cache_key（Codex 稳定 conversation_id）");
            return Some(Metadata {
                user_id: Some(format!("user_codex_account__session_{pck}")),
                ..Default::default()
            });
        }
    }

    if let Some(prev) = extra.get("previous_response_id").and_then(|v| v.as_str()) {
        let raw = prev.strip_prefix("resp_").unwrap_or(prev);
        if is_valid_uuid(raw) {
            // 注意：previous_response_id 每轮都变，用它当会话 ID 无法跨轮复用
            tracing::debug!("会话标识来源: previous_response_id（逐轮变化，非稳定会话 ID）");
            return Some(Metadata {
                user_id: Some(format!("user_codex_account__session_{raw}")),
                ..Default::default()
            });
        }
    }

    tracing::debug!("未提取到会话标识，conversationId 将回退为随机 UUID");
    None
}

/// 收集历史消息中使用的所有工具名称
fn collect_history_tool_names(history: &[Message]) -> Vec<String> {
    let mut tool_names = Vec::new();

    for msg in history {
        if let Message::Assistant(assistant_msg) = msg {
            if let Some(ref tool_uses) = assistant_msg.assistant_response_message.tool_uses {
                for tool_use in tool_uses {
                    if !tool_names.contains(&tool_use.name) {
                        tool_names.push(tool_use.name.clone());
                    }
                }
            }
        }
    }

    tool_names
}

/// 为历史中使用但不在 tools 列表中的工具创建占位符定义
/// Kiro API 要求：历史消息中引用的工具必须在 currentMessage.tools 中有定义
fn create_placeholder_tool(name: &str) -> Tool {
    Tool {
        tool_specification: ToolSpecification {
            name: name.to_string(),
            description: "Tool used in conversation history".to_string(),
            input_schema: InputSchema::from_json(serde_json::json!({
                "$schema": "http://json-schema.org/draft-07/schema#",
                "type": "object",
                "properties": {},
                "required": [],
                "additionalProperties": true
            })),
        },
    }
}

/// 将 Anthropic 请求转换为 Kiro 请求（Claude /v1/messages 等原生路径）
pub fn convert_request(req: &MessagesRequest) -> Result<ConversionResult, ConversionError> {
    convert_request_inner(req, ConvertRequestOptions::default())
}

/// Codex Responses 路径：额外做 tool_result 归并，必要时填充占位 content
pub(crate) fn convert_responses_request(
    req: &MessagesRequest,
) -> Result<ConversionResult, ConversionError> {
    convert_request_inner(
        req,
        ConvertRequestOptions {
            reconcile_tool_results: true,
            allow_tool_continuation_placeholder: true,
        },
    )
}

#[derive(Debug, Clone, Copy, Default)]
struct ConvertRequestOptions {
    reconcile_tool_results: bool,
    allow_tool_continuation_placeholder: bool,
}

fn convert_request_inner(
    req: &MessagesRequest,
    options: ConvertRequestOptions,
) -> Result<ConversionResult, ConversionError> {
    let model_id = map_model(&req.model)
        .ok_or_else(|| ConversionError::UnsupportedModel(req.model.clone()))?;

    let native_fields = build_native_fields(req, &model_id);
    let mut result = build_conversation(req, options, native_fields.is_some())?;
    if native_fields.is_some() {
        let fallback = build_conversation(req, options, false)?;
        result.fallback_state = Some(fallback.conversation_state);
        tracing::info!(
            model = %req.model,
            kiro_id = %model_id,
            fields = ?native_fields,
            "使用结构化请求字段（已备拼文本兜底请求）"
        );
    } else {
        tracing::debug!(model = %req.model, kiro_id = %model_id, "不使用结构化请求字段，沿用拼文本方式");
    }
    result.native_fields = native_fields;
    Ok(result)
}

/// 构造 ConversationState
///
/// `native = true`：思考配置通过结构化字段下发，system 不再拼 thinking 标签；
/// 历史中带上游签名的 thinking 块回放为 reasoningContent，其余 thinking 块丢弃。
/// `native = false`：旧方式，thinking 配置拼进 system，历史思考写回 `<thinking>` 文本。
fn build_conversation(
    req: &MessagesRequest,
    options: ConvertRequestOptions,
    native: bool,
) -> Result<ConversionResult, ConversionError> {
    // 1. 映射模型
    let model_id = map_model(&req.model)
        .ok_or_else(|| ConversionError::UnsupportedModel(req.model.clone()))?;

    // 2. 检查消息列表
    if req.messages.is_empty() {
        return Err(ConversionError::EmptyMessages);
    }

    // 2.4. messages 中的 role=system（Claude Code 的环境上下文、hook 附加上下文）并入相邻 user，
    // 否则会被下面的 prefill 截断或 build_history 跳过而静默丢失
    let folded = fold_system_messages(&req.messages);
    let all_messages: &[_] = folded.as_deref().unwrap_or(&req.messages);

    // 2.5. 预处理 prefill：如果末尾是 assistant，静默丢弃并截断到最后一条 user
    let messages: &[_] = if all_messages.last().is_some_and(|m| m.role != "user") {
        tracing::info!("检测到末尾 assistant 消息（prefill），静默丢弃");
        let last_user_idx = all_messages
            .iter()
            .rposition(|m| m.role == "user")
            .ok_or(ConversionError::EmptyMessages)?;
        &all_messages[..=last_user_idx]
    } else {
        all_messages
    };

    // 3. 生成会话 ID 和代理 ID
    // 优先从 metadata.user_id 中提取 session UUID 作为 conversationId
    let conversation_id = req
        .metadata
        .as_ref()
        .and_then(|m| m.user_id.as_ref())
        .and_then(|user_id| extract_session_id(user_id))
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let agent_continuation_id = req.metadata.as_ref().and_then(extract_continuation_id);

    // 4. 确定触发类型
    let chat_trigger_type = determine_chat_trigger_type(req);

    // 5. 处理最后一条消息作为 current_message（末尾必为 user）
    let last_message = messages.last().unwrap();
    let (text_content, images, mut tool_results) = process_message_content(&last_message.content)?;

    // 6. 转换工具定义（超长名称自动缩短并记录映射）
    let mut tool_name_map = HashMap::new();
    let mut tools = convert_tools(&req.tools, &mut tool_name_map);
    tools = apply_tool_choice(&req.tool_choice, tools);

    // 7. 构建历史消息（需要先构建，以便收集历史中使用的工具）
    let mut history = build_history(req, messages, &model_id, &mut tool_name_map, native)?;

    // 7.5. Codex Responses：将 current 中属于上一轮 tool_use 的 tool_result 归并到 history
    if options.reconcile_tool_results {
        reconcile_tool_results_with_history(&mut history, &model_id, &mut tool_results);
    }

    // 8. 验证并过滤 tool_use/tool_result 配对
    let (validated_tool_results, orphaned_tool_use_ids) =
        validate_tool_pairing(&history, &tool_results);
    remove_orphaned_tool_uses(&mut history, &orphaned_tool_use_ids);

    // 9. 收集历史中使用的工具名称，为缺失的工具生成占位符定义
    // Kiro API 要求：历史消息中引用的工具必须在 tools 列表中有定义
    // 注意：Kiro 匹配工具名称时忽略大小写，所以这里也需要忽略大小写比较
    let history_tool_names = collect_history_tool_names(&history);
    let existing_tool_names: std::collections::HashSet<_> = tools
        .iter()
        .map(|t| t.tool_specification.name.to_lowercase())
        .collect();

    for tool_name in history_tool_names {
        if !existing_tool_names.contains(&tool_name.to_lowercase()) {
            tools.push(create_placeholder_tool(&tool_name));
        }
    }

    // 11. 构建 UserInputMessageContext
    let mut context = UserInputMessageContext::new();
    if !tools.is_empty() {
        context = context.with_tools(tools);
    }
    if !validated_tool_results.is_empty() {
        context = context.with_tool_results(validated_tool_results);
    }

    // 12. 构建当前消息
    let content = if options.allow_tool_continuation_placeholder
        && text_content.trim().is_empty()
        && context.tool_results.is_empty()
    {
        // Codex 工具轮次：tool_result 已全部归入 history，Kiro 要求 current content 非空
        " ".to_string()
    } else {
        text_content
    };

    let mut user_input = UserInputMessage::new(content, &model_id)
        .with_context(context)
        .with_origin("AI_EDITOR");

    if !images.is_empty() {
        user_input = user_input.with_images(images);
    }

    let current_message = CurrentMessage::new(user_input);

    // 13. 构建 ConversationState
    let mut conversation_state = ConversationState::new(conversation_id)
        .with_agent_task_type("vibe")
        .with_chat_trigger_type(chat_trigger_type)
        .with_current_message(current_message)
        .with_history(history);
    if let Some(id) = agent_continuation_id {
        conversation_state = conversation_state.with_agent_continuation_id(id);
    }

    if !tool_name_map.is_empty() {
        tracing::info!("工具名称映射: {} 个超长名称已缩短", tool_name_map.len());
    }

    Ok(ConversionResult {
        conversation_state,
        tool_name_map,
        native_fields: None,
        fallback_state: None,
    })
}

/// system 上下文单独成轮时，占位的 assistant 回复（与 Kiro IDE / magpie 一致）
const SYSTEM_CONTEXT_ACK: &str = "Understood.";

/// 消息 content 中是否含指定类型的块
fn content_has_block(content: &serde_json::Value, types: &[&str]) -> bool {
    content.as_array().is_some_and(|arr| {
        arr.iter().any(|b| {
            b.get("type")
                .and_then(|v| v.as_str())
                .is_some_and(|t| types.contains(&t))
        })
    })
}

/// 把 messages 中 `role: "system"` 的消息转成 Kiro 能接受的 user/assistant 形态
///
/// Claude Code 会在 messages 里夹带 system 角色消息（环境上下文、PreToolUse hook 的
/// additional context 等），Kiro 只认 user/assistant 交替。处理规则（参考 magpie 的 contextFirst）：
/// - 内容包进 `<system-reminder>`（与 Claude Code 自己注入上下文的方式一致）
/// - 紧跟在用户提问之后的 system：挪到这段提问前面单独成一轮，
///   以 assistant `"Understood."` 回应，让用户的问题仍是被回答的那条消息
/// - 提问里带 tool_result、或提问前一条 assistant 发起了 tool_use 时不挪
///   （不能把工具调用与结果拆开），改为追加到前一条 user 末尾
/// - 前面不是 user（如跟在 assistant 后）：暂存并前置到下一条 user；之后没有 user 则单独成一条 user
///
/// 没有 system 消息时返回 `None`（零拷贝）。
fn fold_system_messages(messages: &[super::types::Message]) -> Option<Vec<super::types::Message>> {
    use super::types::Message as AnthropicMessage;

    if !messages.iter().any(|m| m.role == "system") {
        return None;
    }

    let to_blocks = |content: &serde_json::Value| -> Vec<serde_json::Value> {
        match content {
            serde_json::Value::String(s) => vec![serde_json::json!({"type": "text", "text": s})],
            serde_json::Value::Array(arr) => arr.clone(),
            _ => Vec::new(),
        }
    };
    let push_blocks = |msg: &mut AnthropicMessage, blocks: Vec<serde_json::Value>, front: bool| {
        let mut merged = to_blocks(&msg.content);
        if front {
            merged.splice(0..0, blocks);
        } else {
            merged.extend(blocks);
        }
        msg.content = serde_json::Value::Array(merged);
    };
    let user_of = |blocks: Vec<serde_json::Value>| AnthropicMessage {
        role: "user".to_string(),
        content: serde_json::Value::Array(blocks),
    };

    let mut out: Vec<AnthropicMessage> = Vec::with_capacity(messages.len() + 2);
    let mut pending: Vec<serde_json::Value> = Vec::new();
    let (mut moved, mut appended, mut prepended, mut standalone, mut empty) = (0, 0, 0, 0, 0);

    let mut idx = 0;
    while idx < messages.len() {
        if messages[idx].role == "system" {
            // 收集连续的一段 system 消息
            let mut blocks = Vec::new();
            while idx < messages.len() && messages[idx].role == "system" {
                match system_message_block(&messages[idx].content) {
                    Some(block) => blocks.push(block),
                    None => {
                        empty += 1;
                        tracing::debug!(index = idx, "messages 中的 system 消息无文本内容，跳过");
                    }
                }
                idx += 1;
            }
            if blocks.is_empty() {
                continue;
            }

            // out 末尾连续的 user 消息即这段 system 跟随的「提问」
            let mut start = out.len();
            while start > 0 && out[start - 1].role == "user" {
                start -= 1;
            }
            let has_question = start < out.len();
            let question_has_tool_result = out[start..]
                .iter()
                .any(|m| content_has_block(&m.content, &["tool_result"]));
            let follows_tool_use = start > 0
                && out[start - 1].role == "assistant"
                && content_has_block(&out[start - 1].content, &["tool_use", "server_tool_use"]);

            if has_question && !question_has_tool_result && !follows_tool_use {
                moved += blocks.len();
                tracing::debug!(
                    insert_at = start,
                    question_len = out.len() - start,
                    "system 上下文挪到提问之前单独成轮"
                );
                let ack = AnthropicMessage {
                    role: "assistant".to_string(),
                    content: serde_json::Value::String(SYSTEM_CONTEXT_ACK.to_string()),
                };
                out.splice(start..start, [user_of(blocks), ack]);
            } else if has_question {
                appended += blocks.len();
                tracing::debug!(
                    question_has_tool_result,
                    follows_tool_use,
                    "system 上下文涉及工具调用，追加到前一条 user 末尾"
                );
                push_blocks(out.last_mut().unwrap(), blocks, false);
            } else {
                pending.extend(blocks);
            }
            continue;
        }

        let mut msg = messages[idx].clone();
        idx += 1;
        if !pending.is_empty() {
            let blocks = std::mem::take(&mut pending);
            if msg.role == "user" {
                prepended += blocks.len();
                push_blocks(&mut msg, blocks, true);
            } else {
                standalone += blocks.len();
                out.push(user_of(blocks));
            }
        }
        out.push(msg);
    }
    if !pending.is_empty() {
        standalone += pending.len();
        out.push(user_of(pending));
    }

    tracing::info!(
        moved,
        appended,
        prepended,
        standalone,
        empty,
        "messages 中的 system 消息已并入 user 消息（包进 <system-reminder>）"
    );
    Some(out)
}

/// 取 system 消息的文本并包进 `<system-reminder>`，无文本时返回 `None`
fn system_message_block(content: &serde_json::Value) -> Option<serde_json::Value> {
    let text = match content {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(arr) => arr
            .iter()
            .filter_map(|b| b.get("text").and_then(|v| v.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let wrapped = if trimmed.starts_with("<system-reminder>") {
        trimmed.to_string()
    } else {
        format!("<system-reminder>\n{trimmed}\n</system-reminder>")
    };
    Some(serde_json::json!({"type": "text", "text": wrapped}))
}

/// 确定聊天触发类型
/// "AUTO" 模式可能会导致 400 Bad Request 错误
fn determine_chat_trigger_type(_req: &MessagesRequest) -> String {
    "MANUAL".to_string()
}

/// 处理消息内容，提取文本、图片和工具结果
fn process_message_content(
    content: &serde_json::Value,
) -> Result<(String, Vec<KiroImage>, Vec<ToolResult>), ConversionError> {
    let mut text_parts = Vec::new();
    let mut images = Vec::new();
    let mut tool_results = Vec::new();

    match content {
        serde_json::Value::String(s) => {
            text_parts.push(s.clone());
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                if let Ok(block) = serde_json::from_value::<ContentBlock>(item.clone()) {
                    match block.block_type.as_str() {
                        "text" => {
                            if let Some(text) = block.text {
                                text_parts.push(text);
                            }
                        }
                        "image" => {
                            if let Some(source) = block.source {
                                match build_kiro_image(&source.media_type, &source.data) {
                                    Ok(image) => images.push(image),
                                    Err(reason) => {
                                        text_parts.push(omitted_image_placeholder(&reason))
                                    }
                                }
                            }
                        }
                        "tool_result" => {
                            if let Some(tool_use_id) = block.tool_use_id {
                                // 提取 tool_result 内嵌的图片，提升到顶层 images。
                                // Claude Code 读取图片时，图片作为工具返回值嵌在
                                // tool_result.content 里，而 Kiro 的 tool_result 通道只支持
                                // 文本，因此这些图片必须改走消息的 images 字段才能传到上游。
                                let (tr_images, omitted) =
                                    extract_tool_result_images(&block.content);
                                images.extend(tr_images);

                                let mut result_content =
                                    extract_tool_result_content(&block.content);
                                // 被丢弃的图片以文字占位附在工具结果里，让模型知道截图失败
                                for note in omitted {
                                    if !result_content.is_empty() {
                                        result_content.push('\n');
                                    }
                                    result_content.push_str(&note);
                                }
                                let is_error = block.is_error.unwrap_or(false);

                                let mut result = if is_error {
                                    ToolResult::error(&tool_use_id, result_content)
                                } else {
                                    ToolResult::success(&tool_use_id, result_content)
                                };
                                result.status =
                                    Some(if is_error { "error" } else { "success" }.to_string());

                                tool_results.push(result);
                            }
                        }
                        "tool_use" => {}
                        _ => {}
                    }
                }
            }
        }
        _ => {}
    }

    Ok((text_parts.join("\n"), images, tool_results))
}

/// 从 tool_result 内容中提取内嵌的图片
///
/// Claude Code 读取图片时会把图片作为工具返回值放进 tool_result.content 数组，
/// 形如 `{ "type": "image", "source": { "media_type": "image/jpeg", "data": "..." } }`。
/// Kiro 的 tool_result 通道不支持图片，因此这里把它们抽出来，交由调用方提升到消息的
/// 顶层 images 字段。
///
/// 返回 (通过校验的图片, 被丢弃图片的文字占位)。
fn extract_tool_result_images(
    content: &Option<serde_json::Value>,
) -> (Vec<KiroImage>, Vec<String>) {
    let mut images = Vec::new();
    let mut omitted = Vec::new();
    if let Some(serde_json::Value::Array(arr)) = content {
        for item in arr {
            if item.get("type").and_then(|v| v.as_str()) != Some("image") {
                continue;
            }
            let Some(source) = item.get("source") else {
                continue;
            };
            let media_type = source.get("media_type").and_then(|v| v.as_str());
            let data = source.get("data").and_then(|v| v.as_str());
            if let (Some(media_type), Some(data)) = (media_type, data) {
                match build_kiro_image(media_type, data) {
                    Ok(image) => images.push(image),
                    Err(reason) => omitted.push(omitted_image_placeholder(&reason)),
                }
            }
        }
    }
    (images, omitted)
}

/// 上游对单张图片 base64 长度的上限（实测：超过 5MB 返回 400 `IMAGE_SIZE_EXCEEDED`）
const MAX_IMAGE_BASE64_LEN: usize = 5 * 1024 * 1024;
/// 上游对图片宽高的上限（实测：任一边 > 8000px 返回 400 `IMAGE_DIMENSION_EXCEEDED`）
const MAX_IMAGE_DIMENSION: u32 = 8000;

/// 构造发往上游的图片
///
/// 上游对坏图直接返回 400（实测：截断 / CRC 错误 / 压缩数据损坏 →
/// `IMAGE_FORMAT_UNSUPPORTED`；超尺寸 / 超大小另有错误码），且坏图留在历史里会让
/// 该会话后续每轮都失败。客户端（如 MCP 工具返回的截图）给的图片并不可靠，因此
/// 这里先在本地校验：
/// - 格式以魔数嗅探为准（与声明的 media_type 不符时打 warn）
/// - 校验大小、宽高、文件结构完整性
///
/// 校验不通过返回 `Err(原因)`，调用方应丢弃该图片并以文字占位告知模型。
/// 本地校验覆盖不到的坏图由 provider 的 `IMAGE_*` 错误兜底重试处理。
fn build_kiro_image(media_type: &str, data: &str) -> Result<KiroImage, String> {
    // 兼容 data URL 形式（data:image/png;base64,xxxx）
    let data = match data.strip_prefix("data:") {
        Some(rest) => rest.split_once(',').map(|(_, d)| d).unwrap_or(rest),
        None => data,
    };

    let reject = |reason: String| {
        tracing::warn!(
            media_type,
            base64_len = data.len(),
            head = %data.chars().take(16).collect::<String>(),
            reason = %reason,
            "图片未通过本地校验，已丢弃"
        );
        Err(reason)
    };

    if data.len() > MAX_SHRINK_INPUT_BASE64_LEN {
        return reject(format!(
            "图片过大（base64 {} 字节，上限 {} 字节，超过 {} 字节不尝试压缩）",
            data.len(),
            MAX_IMAGE_BASE64_LEN,
            MAX_SHRINK_INPUT_BASE64_LEN
        ));
    }
    // 超过上游大小上限时，后续校验失败的原因前面要带上「过大」，便于排查
    let too_large = (data.len() > MAX_IMAGE_BASE64_LEN).then(|| {
        format!(
            "图片过大（base64 {} 字节，上限 {} 字节）",
            data.len(),
            MAX_IMAGE_BASE64_LEN
        )
    });
    let with_size = |reason: String| match &too_large {
        Some(size) => format!("{size}，且{reason}"),
        None => reason,
    };
    let Some(bytes) = decode_base64(data) else {
        return reject(with_size("图片 base64 数据无法解码".to_string()));
    };
    let Some(format) = sniff_image_format(&bytes) else {
        return reject(with_size("图片实际内容不是 jpeg/png/gif/webp".to_string()));
    };
    let dims = match validate_image_bytes(format, &bytes) {
        Ok(dims) => dims,
        Err(reason) => return reject(with_size(format!("{format} 图片{reason}"))),
    };

    // 结构完好但超过上游大小 / 尺寸上限：先压缩再发，压不下去才丢弃
    let too_wide = dims
        .filter(|&(w, h)| w > MAX_IMAGE_DIMENSION || h > MAX_IMAGE_DIMENSION)
        .map(|(w, h)| format!("尺寸 {w}x{h} 超过上限 {MAX_IMAGE_DIMENSION}px"));
    if let Some(over) = too_large.clone().or(too_wide) {
        tracing::info!(
            format,
            base64_len = data.len(),
            ?dims,
            reason = %over,
            "图片超过上游上限，尝试缩放压缩"
        );
        return match shrink_image_cached(&bytes) {
            Ok(image) => Ok(image),
            Err(e) => reject(format!("{over}，且压缩失败：{e}")),
        };
    }

    if get_image_format(media_type) == Some(format) {
        tracing::debug!(format, base64_len = data.len(), "图片校验通过");
    } else {
        tracing::warn!(
            media_type,
            sniffed = format,
            base64_len = data.len(),
            "图片声明的 media_type 与实际内容不符，按实际格式发送"
        );
    }
    Ok(KiroImage::from_base64(format, data))
}

/// 被丢弃图片的文字占位，让模型知道这里原本有一张图
fn omitted_image_placeholder(reason: &str) -> String {
    format!("[图片已省略：{reason}]")
}

/// 从 media_type 获取图片格式
fn get_image_format(media_type: &str) -> Option<&'static str> {
    match media_type {
        "image/jpeg" | "image/jpg" => Some("jpeg"),
        "image/png" => Some("png"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        _ => None,
    }
}

/// 解码 base64（兼容标准与 URL-safe 字母表、忽略空白、遇 `=` 结束）
fn decode_base64(data: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    }

    let mut out = Vec::with_capacity(data.len() / 4 * 3);
    let mut buf = 0u32;
    let mut bits = 0u32;
    for c in data.bytes() {
        if c.is_ascii_whitespace() {
            continue;
        }
        if c == b'=' {
            break;
        }
        buf = (buf << 6) | val(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// 校验图片结构完整性（上游对截断 / 损坏的图片返回 `IMAGE_FORMAT_UNSUPPORTED`）
///
/// 返回 `Ok(Some((宽, 高)))`；webp 不解析，返回 `Ok(None)`。
/// `Err(原因)` 的原因不含格式名（由调用方拼接）。尺寸是否超限由调用方判断。
fn validate_image_bytes(format: &str, bytes: &[u8]) -> Result<Option<(u32, u32)>, String> {
    match format {
        "png" => validate_png(bytes).map(Some),
        "jpeg" => validate_jpeg(bytes).map(Some),
        "gif" => {
            if bytes.len() < 10 {
                return Err("数据不完整".to_string());
            }
            let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
            let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
            Ok(Some((w, h)))
        }
        // webp 结构较复杂，交给上游判断（失败由 provider 兜底）
        _ => Ok(None),
    }
}

/// 超过此 base64 长度的图片不尝试压缩，直接丢弃（避免解码超大图占满内存）
const MAX_SHRINK_INPUT_BASE64_LEN: usize = 40 * 1024 * 1024;
/// 压缩后长边上限（magpie 取值：Kiro Web 端上限，也高于 Claude 实际查看的分辨率）
const SHRINK_MAX_EDGE: u32 = 2000;
/// 逐级缩小时长边下限，再小就放弃
const SHRINK_MIN_EDGE: u32 = 256;
/// 解码时允许分配的内存上限
const SHRINK_MAX_ALLOC: u64 = 512 * 1024 * 1024;

/// 压缩结果缓存最多保留的条目数
const SHRINK_CACHE_MAX_ENTRIES: usize = 16;
/// 压缩结果缓存占用的 base64 总字节上限
const SHRINK_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

/// 压缩结果缓存：原图 sha256 → 压缩结果（成功或失败原因），按最近使用排序（末尾最新）
///
/// 历史消息里的图片每轮都会重新发送，没有缓存的话同一张大图每轮都要重新解码、缩放、编码。
/// 压缩输出是确定的，缓存不影响上游前缀缓存。失败结果也缓存，避免每轮重试注定失败的压缩。
struct ShrinkCache {
    entries: std::collections::VecDeque<([u8; 32], Result<KiroImage, String>)>,
    bytes: usize,
}

fn shrink_cache() -> &'static parking_lot::Mutex<ShrinkCache> {
    static CACHE: OnceLock<parking_lot::Mutex<ShrinkCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        parking_lot::Mutex::new(ShrinkCache {
            entries: std::collections::VecDeque::new(),
            bytes: 0,
        })
    })
}

fn shrink_entry_bytes(result: &Result<KiroImage, String>) -> usize {
    match result {
        Ok(image) => image.source.bytes.len(),
        Err(reason) => reason.len(),
    }
}

/// 带缓存的 [`shrink_image`]
///
/// 并发请求同一张未缓存的图片时可能各压一次，结果相同，只是多耗一次 CPU，可以接受；
/// 压缩期间不持有锁。
fn shrink_image_cached(bytes: &[u8]) -> Result<KiroImage, String> {
    let key: [u8; 32] = Sha256::digest(bytes).into();
    let short_key = || hex::encode(&key[..6]);

    {
        let mut cache = shrink_cache().lock();
        if let Some(pos) = cache.entries.iter().position(|(k, _)| *k == key) {
            let entry = cache.entries.remove(pos).expect("position 有效");
            let result = entry.1.clone();
            cache.entries.push_back(entry);
            tracing::debug!(
                key = %short_key(),
                ok = result.is_ok(),
                cached_entries = cache.entries.len(),
                "图片压缩命中缓存"
            );
            return result;
        }
    }

    let result = shrink_image(bytes);
    let size = shrink_entry_bytes(&result);

    let mut cache = shrink_cache().lock();
    cache.entries.push_back((key, result.clone()));
    cache.bytes += size;
    let mut evicted = 0;
    while cache.entries.len() > SHRINK_CACHE_MAX_ENTRIES
        || (cache.bytes > SHRINK_CACHE_MAX_BYTES && cache.entries.len() > 1)
    {
        if let Some((_, old)) = cache.entries.pop_front() {
            cache.bytes -= shrink_entry_bytes(&old);
            evicted += 1;
        }
    }
    tracing::debug!(
        key = %short_key(),
        ok = result.is_ok(),
        cached_entries = cache.entries.len(),
        cached_bytes = cache.bytes,
        evicted,
        "图片压缩结果已写入缓存"
    );
    result
}

/// 把超过上游上限的图片缩放 / 转码到上限以内
///
/// 依次尝试（与 magpie 一致）：长边缩到 2000px 并保持原格式（jpeg 用质量 85，其余存 png）
/// → 同尺寸 jpeg 质量 80 → 长边每次缩小到 0.7 倍、jpeg 质量 75，直到 256px。
/// 第一次满足 base64 ≤ 5MB 即返回。转 jpeg 时透明像素按白底合成。
fn shrink_image(bytes: &[u8]) -> Result<KiroImage, String> {
    use image::{ImageFormat, ImageReader, Limits, imageops::FilterType};

    let started = std::time::Instant::now();
    let mut reader = ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("无法识别格式：{e}"))?;
    let source_format = reader.format();
    let mut limits = Limits::default();
    limits.max_alloc = Some(SHRINK_MAX_ALLOC);
    reader.limits(limits);
    let img = reader.decode().map_err(|e| format!("无法解码：{e}"))?;
    let (w, h) = (img.width(), img.height());
    let long = w.max(h);
    tracing::debug!(
        width = w,
        height = h,
        ?source_format,
        decode_ms = started.elapsed().as_millis() as u64,
        "待压缩图片解码完成"
    );

    let first_edge = long.min(SHRINK_MAX_EDGE);
    let keep_jpeg = source_format == Some(ImageFormat::Jpeg);
    // (长边, 是否转 jpeg, jpeg 质量)
    let mut tries = vec![(first_edge, keep_jpeg, 85u8), (first_edge, true, 80)];
    let mut edge = first_edge as f64 * 0.7;
    while edge >= SHRINK_MIN_EDGE as f64 {
        tries.push((edge.round() as u32, true, 75));
        edge *= 0.7;
    }

    for (edge, as_jpeg, quality) in tries {
        let resized = if edge < long {
            img.resize(edge, edge, FilterType::Triangle)
        } else {
            img.clone()
        };
        let mut out = Vec::new();
        let encoded = if as_jpeg {
            let rgb = flatten_on_white(&resized);
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality).encode_image(&rgb)
        } else {
            resized.write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)
        };
        if let Err(e) = encoded {
            tracing::warn!(edge, as_jpeg, quality, error = %e, "图片编码失败，尝试下一档");
            continue;
        }
        let b64_len = out.len().div_ceil(3) * 4;
        let format = if as_jpeg { "jpeg" } else { "png" };
        tracing::debug!(edge, format, quality, base64_len = b64_len, "图片压缩尝试");
        if b64_len <= MAX_IMAGE_BASE64_LEN {
            tracing::info!(
                from = %format!("{w}x{h}"),
                to = %format!("{}x{}", resized.width(), resized.height()),
                format,
                quality,
                original_bytes = bytes.len(),
                base64_len = b64_len,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "图片已压缩到上游上限以内"
            );
            return Ok(KiroImage::from_base64(format, encode_base64(&out)));
        }
    }
    Err(format!(
        "缩到 {SHRINK_MIN_EDGE}px 仍超过 {MAX_IMAGE_BASE64_LEN} 字节"
    ))
}

/// 去掉透明通道：按 alpha 与白底合成（jpeg 不支持透明）
fn flatten_on_white(img: &image::DynamicImage) -> image::RgbImage {
    if !img.color().has_alpha() {
        return img.to_rgb8();
    }
    let rgba = img.to_rgba8();
    image::RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let [r, g, b, a] = rgba.get_pixel(x, y).0;
        let blend = |c: u8| ((c as u32 * a as u32 + 255 * (255 - a as u32)) / 255) as u8;
        image::Rgb([blend(r), blend(g), blend(b)])
    })
}

/// 标准 base64 编码（带 `=` 填充）
fn encode_base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (chunk[0] as u32) << 16
            | (*chunk.get(1).unwrap_or(&0) as u32) << 8
            | *chunk.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// 逐块校验 PNG：每块 CRC 正确、首块为 IHDR、以 IEND 结束；返回 (宽, 高)
fn validate_png(bytes: &[u8]) -> Result<(u32, u32), String> {
    const CRC32: crc::Crc<u32> = crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC);
    let mut pos = 8; // 跳过签名
    let mut dims = None;
    loop {
        let Some(header) = bytes.get(pos..pos + 8) else {
            return Err("数据被截断（缺少 IEND）".to_string());
        };
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let chunk_type = &header[4..8];
        let data_end = pos + 8 + len;
        let Some(crc_bytes) = bytes.get(data_end..data_end + 4) else {
            return Err("数据被截断（块不完整）".to_string());
        };
        let expected = u32::from_be_bytes([crc_bytes[0], crc_bytes[1], crc_bytes[2], crc_bytes[3]]);
        if CRC32.checksum(&bytes[pos + 4..data_end]) != expected {
            return Err(format!(
                "数据已损坏（{} 块 CRC 校验失败）",
                String::from_utf8_lossy(chunk_type)
            ));
        }
        if dims.is_none() {
            if chunk_type != b"IHDR" || len < 8 {
                return Err("缺少 IHDR 头".to_string());
            }
            let d = &bytes[pos + 8..pos + 16];
            dims = Some((
                u32::from_be_bytes([d[0], d[1], d[2], d[3]]),
                u32::from_be_bytes([d[4], d[5], d[6], d[7]]),
            ));
        }
        if chunk_type == b"IEND" {
            return Ok(dims.unwrap_or((0, 0)));
        }
        pos = data_end + 4;
    }
}

/// 校验 JPEG：能解析出 SOF 帧头（取宽高），且帧头之后存在 EOI 结束标记；返回 (宽, 高)
fn validate_jpeg(bytes: &[u8]) -> Result<(u32, u32), String> {
    let mut pos = 2; // 跳过 SOI
    let mut dims = None;
    // 依次跳过各段，直到 SOF（帧头）或 SOS（扫描数据开始）
    while let Some(&[0xFF, marker]) = bytes.get(pos..pos + 2) {
        if marker == 0xFF {
            pos += 1; // 填充字节
            continue;
        }
        let Some(len_bytes) = bytes.get(pos + 2..pos + 4) else {
            break;
        };
        let seg_len = u16::from_be_bytes([len_bytes[0], len_bytes[1]]) as usize;
        let is_sof = matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC);
        if is_sof && let Some(f) = bytes.get(pos + 5..pos + 9) {
            dims = Some((
                u16::from_be_bytes([f[2], f[3]]) as u32,
                u16::from_be_bytes([f[0], f[1]]) as u32,
            ));
        }
        if marker == 0xDA {
            break;
        }
        pos += 2 + seg_len;
    }
    let Some(dims) = dims else {
        return Err("数据被截断或损坏（缺少帧头）".to_string());
    };
    if !bytes[pos.min(bytes.len())..]
        .windows(2)
        .any(|w| w == [0xFF, 0xD9])
    {
        return Err("数据被截断（缺少 EOI 结束标记）".to_string());
    }
    Ok(dims)
}

/// 按魔数识别图片真实格式
fn sniff_image_format(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("png")
    } else if head.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpeg")
    } else if head.starts_with(b"GIF8") {
        Some("gif")
    } else if head.len() >= 12 && head.starts_with(b"RIFF") && &head[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

/// 提取工具结果内容
fn extract_tool_result_content(content: &Option<serde_json::Value>) -> String {
    match content {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(arr)) => {
            let mut parts = Vec::new();
            for item in arr {
                if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                    parts.push(text.to_string());
                }
            }
            parts.join("\n")
        }
        Some(v) => v.to_string(),
        None => String::new(),
    }
}

/// 验证并过滤 tool_use/tool_result 配对
fn validate_tool_pairing(
    history: &[Message],
    tool_results: &[ToolResult],
) -> (Vec<ToolResult>, std::collections::HashSet<String>) {
    use std::collections::HashSet;

    let mut all_tool_use_ids: HashSet<String> = HashSet::new();
    let mut history_tool_result_ids: HashSet<String> = HashSet::new();

    for msg in history {
        match msg {
            Message::Assistant(assistant_msg) => {
                if let Some(ref tool_uses) = assistant_msg.assistant_response_message.tool_uses {
                    for tool_use in tool_uses {
                        all_tool_use_ids.insert(tool_use.tool_use_id.clone());
                    }
                }
            }
            Message::User(user_msg) => {
                for result in &user_msg
                    .user_input_message
                    .user_input_message_context
                    .tool_results
                {
                    history_tool_result_ids.insert(result.tool_use_id.clone());
                }
            }
        }
    }

    let mut unpaired_tool_use_ids: HashSet<String> = all_tool_use_ids
        .difference(&history_tool_result_ids)
        .cloned()
        .collect();

    let mut filtered_results = Vec::new();

    for result in tool_results {
        if unpaired_tool_use_ids.contains(&result.tool_use_id) {
            filtered_results.push(result.clone());
            unpaired_tool_use_ids.remove(&result.tool_use_id);
        } else if all_tool_use_ids.contains(&result.tool_use_id) {
            tracing::warn!(
                "跳过重复的 tool_result：该 tool_use 已在历史中配对，tool_use_id={}",
                result.tool_use_id
            );
        } else {
            tracing::warn!(
                "跳过孤立的 tool_result：找不到对应的 tool_use，tool_use_id={}",
                result.tool_use_id
            );
        }
    }

    for orphaned_id in &unpaired_tool_use_ids {
        tracing::warn!(
            "检测到孤立的 tool_use：找不到对应的 tool_result，将从历史中移除，tool_use_id={}",
            orphaned_id
        );
    }

    (filtered_results, unpaired_tool_use_ids)
}

/// 将 currentMessage 中的 tool_result 归并到历史中紧邻 assistant(tool_use) 的 user 消息
///
/// Codex Responses 可能把多个 function_call_output 拆成多条 user，最后一条留在 currentMessage，
/// 导致 Bedrock 报错 TOOL_USE_RESULT_MISMATCH。
fn reconcile_tool_results_with_history(
    history: &mut Vec<Message>,
    model_id: &str,
    tool_results: &mut Vec<ToolResult>,
) {
    use std::collections::HashSet;

    if tool_results.is_empty() {
        return;
    }

    loop {
        let Some(asst_idx) = history.iter().rposition(|msg| {
            matches!(
                msg,
                Message::Assistant(a)
                    if a.assistant_response_message
                        .tool_uses
                        .as_ref()
                        .is_some_and(|uses| !uses.is_empty())
            )
        }) else {
            break;
        };

        let tool_use_ids: HashSet<String> = match &history[asst_idx] {
            Message::Assistant(a) => a
                .assistant_response_message
                .tool_uses
                .as_ref()
                .map(|uses| uses.iter().map(|u| u.tool_use_id.clone()).collect())
                .unwrap_or_default(),
            _ => break,
        };

        let mut existing_result_ids: HashSet<String> = HashSet::new();
        if asst_idx + 1 < history.len() {
            if let Message::User(user_msg) = &history[asst_idx + 1] {
                for result in &user_msg
                    .user_input_message
                    .user_input_message_context
                    .tool_results
                {
                    existing_result_ids.insert(result.tool_use_id.clone());
                }
            }
        }

        let missing_ids: HashSet<String> = tool_use_ids
            .difference(&existing_result_ids)
            .cloned()
            .collect();
        if missing_ids.is_empty() {
            break;
        }

        let mut moved = Vec::new();
        let mut retained = Vec::new();
        for result in tool_results.drain(..) {
            if missing_ids.contains(&result.tool_use_id)
                && !existing_result_ids.contains(&result.tool_use_id)
            {
                moved.push(result);
            } else {
                retained.push(result);
            }
        }
        *tool_results = retained;

        if moved.is_empty() {
            break;
        }

        if asst_idx + 1 < history.len() {
            if let Message::User(user_msg) = &mut history[asst_idx + 1] {
                let moved_count = moved.len();
                user_msg
                    .user_input_message
                    .user_input_message_context
                    .tool_results
                    .extend(moved);
                tracing::debug!("已将 {moved_count} 个 tool_result 归并到历史 user 消息");
                continue;
            }
        }

        let mut ctx = UserInputMessageContext::new();
        ctx.tool_results = moved;
        let user = HistoryUserMessage {
            user_input_message: UserMessage::new(" ", model_id).with_context(ctx),
        };
        history.insert(asst_idx + 1, Message::User(user));
        tracing::debug!("已在历史 assistant(tool_use) 后插入 user 消息承载 tool_result");
    }
}

/// 从历史消息中移除孤立的 tool_use
fn remove_orphaned_tool_uses(
    history: &mut [Message],
    orphaned_ids: &std::collections::HashSet<String>,
) {
    if orphaned_ids.is_empty() {
        return;
    }

    for msg in history.iter_mut() {
        if let Message::Assistant(assistant_msg) = msg {
            if let Some(ref mut tool_uses) = assistant_msg.assistant_response_message.tool_uses {
                tool_uses.retain(|tu| !orphaned_ids.contains(&tu.tool_use_id));
                if tool_uses.is_empty() {
                    assistant_msg.assistant_response_message.tool_uses = None;
                }
            }
        }
    }
}

/// Kiro API 工具名称最大长度限制
const TOOL_NAME_MAX_LEN: usize = 63;

/// 生成确定性短名称：截断前缀 + "_" + 8 位 SHA256 hex
fn shorten_tool_name(name: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(name.as_bytes());
    let hash_hex = format!("{:x}", hasher.finalize());
    let hash_suffix = &hash_hex[..8];
    // 54 prefix + 1 underscore + 8 hash = 63
    let prefix_max = TOOL_NAME_MAX_LEN - 1 - 8;
    let prefix = match name.char_indices().nth(prefix_max) {
        Some((idx, _)) => &name[..idx],
        None => name,
    };
    format!("{}_{}", prefix, hash_suffix)
}

/// 如果名称超长则缩短，并记录映射（short → original）
fn map_tool_name(name: &str, tool_name_map: &mut HashMap<String, String>) -> String {
    if name.len() <= TOOL_NAME_MAX_LEN {
        return name.to_string();
    }
    let short = shorten_tool_name(name);
    tool_name_map.insert(short.clone(), name.to_string());
    short
}

/// 转换工具定义
fn convert_tools(
    tools: &Option<Vec<super::types::Tool>>,
    tool_name_map: &mut HashMap<String, String>,
) -> Vec<Tool> {
    let Some(tools) = tools else {
        return Vec::new();
    };

    let chunked_policy = active_chunked_write_policy();

    tools
        .iter()
        .map(|t| {
            let mut description = t.description.clone();

            // 对 Write/Edit 工具追加自定义描述后缀（仅在分块写入策略启用时）
            if let Some(ref policy) = chunked_policy {
                let suffix = match t.name.as_str() {
                    "Write" => Some(write_tool_description_suffix(
                        policy.trigger_lines,
                        policy.chunk_lines,
                    )),
                    "Edit" => Some(edit_tool_description_suffix(policy.chunk_lines)),
                    _ => None,
                };
                if let Some(suffix) = suffix {
                    description.push('\n');
                    description.push_str(&suffix);
                }
            }

            // 限制描述长度为 10000 字符（安全截断 UTF-8，单次遍历）
            let description = match description.char_indices().nth(10000) {
                Some((idx, _)) => description[..idx].to_string(),
                None => description,
            };

            Tool {
                tool_specification: ToolSpecification {
                    name: map_tool_name(&t.name, tool_name_map),
                    description,
                    input_schema: InputSchema::from_json(normalize_json_schema(serde_json::json!(
                        t.input_schema
                    ))),
                },
            }
        })
        .collect()
}

/// 生成thinking标签前缀
fn generate_thinking_prefix(req: &MessagesRequest) -> Option<String> {
    if let Some(t) = &req.thinking {
        if t.thinking_type == "enabled" {
            return Some(format!(
                "<thinking_mode>enabled</thinking_mode><max_thinking_length>{}</max_thinking_length>",
                t.budget_tokens
            ));
        } else if t.thinking_type == "adaptive" {
            let effort = req
                .output_config
                .as_ref()
                .map(|c| c.effort.as_str())
                .unwrap_or("high");
            return Some(format!(
                "<thinking_mode>adaptive</thinking_mode><thinking_effort>{}</thinking_effort>",
                effort
            ));
        }
    }
    None
}

/// 检查内容是否已包含thinking标签
fn has_thinking_tags(content: &str) -> bool {
    content.contains("<thinking_mode>") || content.contains("<max_thinking_length>")
}

/// 构建历史消息
///
/// # Arguments
/// * `req` - 原始请求，用于读取 `system`、`thinking` 等配置字段
/// * `messages` - 消息切片，末尾必须是 user 消息
/// * `model_id` - 已映射的 Kiro 模型 ID
fn build_history(
    req: &MessagesRequest,
    messages: &[super::types::Message],
    model_id: &str,
    tool_name_map: &mut HashMap<String, String>,
    native: bool,
) -> Result<Vec<Message>, ConversionError> {
    let mut history = Vec::new();

    // 生成thinking前缀（如果需要）；结构化字段路径下由字段控制，不再拼文本
    let thinking_prefix = if native {
        None
    } else {
        generate_thinking_prefix(req)
    };
    // 回放上游签名的目标模型（仅结构化字段路径）
    let replay_model = native.then_some(model_id);

    // 1. 处理系统消息
    if let Some(ref system) = req.system {
        let system_content = join_system_text(system);

        if !system_content.is_empty() {
            // 追加分块写入策略（仅在启用时）与输出 token 上限到系统消息
            let mut system_content = if active_chunked_write_policy().is_some() {
                format!("{}\n{}", system_content, SYSTEM_CHUNKED_POLICY)
            } else {
                system_content
            };
            system_content = append_output_constraints(&system_content, req.max_tokens);

            // 注入thinking标签到系统消息最前面（如果需要且不存在）
            let final_content = if let Some(ref prefix) = thinking_prefix {
                if !has_thinking_tags(&system_content) {
                    format!("{}\n{}", prefix, system_content)
                } else {
                    system_content
                }
            } else {
                system_content
            };

            // 系统消息作为 user + assistant 配对
            let user_msg = HistoryUserMessage::new(final_content, model_id);
            history.push(Message::User(user_msg));

            let assistant_msg = HistoryAssistantMessage::new("I will follow these instructions.");
            history.push(Message::Assistant(assistant_msg));
        }
    } else if let Some(ref prefix) = thinking_prefix {
        // 没有系统消息但有thinking配置，插入新的系统消息
        let user_msg = HistoryUserMessage::new(prefix.clone(), model_id);
        history.push(Message::User(user_msg));

        let assistant_msg = HistoryAssistantMessage::new("I will follow these instructions.");
        history.push(Message::Assistant(assistant_msg));
    }

    // 2. 处理常规消息历史
    // 最后一条消息作为 currentMessage，不加入历史
    // 经过 convert_request 校验，messages 末尾必定是 user，故直接截掉最后一条即可
    let history_end_index = messages.len().saturating_sub(1);

    // 收集并配对消息
    let mut user_buffer: Vec<&super::types::Message> = Vec::new();
    let mut assistant_buffer: Vec<&super::types::Message> = Vec::new();

    for i in 0..history_end_index {
        let msg = &messages[i];

        if msg.role == "user" {
            // 先处理累积的 assistant 消息
            if !assistant_buffer.is_empty() {
                let merged =
                    merge_assistant_messages(&assistant_buffer, tool_name_map, replay_model)?;
                history.push(Message::Assistant(merged));
                assistant_buffer.clear();
            }
            user_buffer.push(msg);
        } else if msg.role == "assistant" {
            // 先处理累积的 user 消息
            if !user_buffer.is_empty() {
                let merged_user = merge_user_messages(&user_buffer, model_id)?;
                history.push(Message::User(merged_user));
                user_buffer.clear();
            }
            // 累积 assistant 消息（支持连续多条）
            assistant_buffer.push(msg);
        }
    }

    // 处理末尾累积的 assistant 消息
    if !assistant_buffer.is_empty() {
        let merged = merge_assistant_messages(&assistant_buffer, tool_name_map, replay_model)?;
        history.push(Message::Assistant(merged));
    }

    // 处理结尾的孤立 user 消息
    if !user_buffer.is_empty() {
        let merged_user = merge_user_messages(&user_buffer, model_id)?;
        history.push(Message::User(merged_user));

        // 自动配对一个 "OK" 的 assistant 响应
        let auto_assistant = HistoryAssistantMessage::new("OK");
        history.push(Message::Assistant(auto_assistant));
    }

    Ok(history)
}

/// 合并多个 user 消息
fn merge_user_messages(
    messages: &[&super::types::Message],
    model_id: &str,
) -> Result<HistoryUserMessage, ConversionError> {
    let mut content_parts = Vec::new();
    let mut all_images = Vec::new();
    let mut all_tool_results = Vec::new();

    for msg in messages {
        let (text, images, tool_results) = process_message_content(&msg.content)?;
        if !text.is_empty() {
            content_parts.push(text);
        }
        all_images.extend(images);
        all_tool_results.extend(tool_results);
    }

    let content = content_parts.join("\n");
    // 保留文本内容，即使有工具结果也不丢弃用户文本
    let mut user_msg = UserMessage::new(&content, model_id);

    if !all_images.is_empty() {
        user_msg = user_msg.with_images(all_images);
    }

    if !all_tool_results.is_empty() {
        let mut ctx = UserInputMessageContext::new();
        ctx = ctx.with_tool_results(all_tool_results);
        user_msg = user_msg.with_context(ctx);
    }

    Ok(HistoryUserMessage {
        user_input_message: user_msg,
    })
}

/// 净化历史 assistant 文本中「泄漏为纯文本的工具调用」。
///
/// 背景：Claude 模型（尤其 opus-4-8、长上下文）偶发把本该走结构化通道的工具调用
/// 降级成训练格式的文本 XML 吐出——形如：
///
/// ```text
/// count
/// <invoke name="Bash">
/// <parameter name="command">git status</parameter>
/// </invoke>
/// ```
///
/// 特征（据本地会话日志 100+ 真实样本归纳）：
/// - `<invoke>` 前常有一个孤立单行的 stray 前缀词（count / core / county / card …，不固定）；
/// - 没有外层 `<function_calls>` 包裹；
/// - 可能整段只有 XML，也可能前面跟着正常散文；
/// - 单块可能有多个 `<invoke>`；也有无闭合 `</invoke>` 的截断变体、无 `<parameter>` 的无参变体。
///
/// 危害：这段文本会原样回传给上游，成为 few-shot 坏样本，诱导模型后续每轮模仿，
/// 导致「工具调用一直写成文本」且会话内无法自愈（详见 anthropics/claude-code #77061 / #62344）。
///
/// 处理：直接剥除泄漏片段（stray 前缀词 + `<invoke>...</invoke>`），保留前面的正常散文。
/// 不重建成结构化 `tool_use`——因为泄漏调用在历史里没有对应 `tool_result`，重建后会被
/// `validate_tool_pairing` / `remove_orphaned_tool_uses` 当孤立 tool_use 删掉，绕一圈等价于剥除。
///
/// 返回：`(净化后的文本, 是否发生过净化)`。
fn sanitize_leaked_tool_calls(text: &str) -> (String, bool) {
    // 快速路径：绝大多数消息不含泄漏，直接返回。
    if !text.contains("<invoke name=") {
        return (text.to_string(), false);
    }

    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    let mut changed = false;

    while let Some(pos) = rest.find("<invoke name=") {
        // pos 之前的部分：保留，但要尝试剥掉紧邻 `<invoke` 的 stray 前缀词。
        let (before, stripped_prefix) = strip_stray_prefix(&rest[..pos]);
        result.push_str(before);

        // 定位 `<invoke>` 块的结束：优先闭合的 `</invoke>`；找不到则视为截断，
        // 从 `<invoke` 到文本末尾整体剥除。
        let block_rest = &rest[pos..];
        let block_end = block_rest.find("</invoke>").map(|e| e + "</invoke>".len());

        // 只要命中 `<invoke`（无论前缀词是否存在）就算发生了净化。
        let _ = stripped_prefix;
        changed = true;

        match block_end {
            Some(end) => {
                // 剥掉整个 `<invoke ...>...</invoke>` 块，继续处理其后内容。
                rest = &block_rest[end..];
            }
            None => {
                // 无闭合标签（模型输出被截断）：剥到末尾，结束。
                rest = "";
                break;
            }
        }
    }

    result.push_str(rest);

    if changed {
        // 剥除后可能残留多余空行/首尾空白，收敛一下。
        let cleaned = result.trim().to_string();
        (cleaned, true)
    } else {
        (text.to_string(), false)
    }
}

/// 剥除紧邻 `<invoke` 之前的 stray 前缀词（如孤立一行的 `count` / `core` / `card`）。
///
/// 判定：`before` 末尾（去掉尾部空白后）的最后一行，若是一个「短的、纯 ASCII 字母的单词」
/// （长度 1..=20、无空格、全为 ASCII 字母），则视为 stray 前缀词剥掉。
/// 用特征判定而非硬编码词表，因为前缀词不固定。
///
/// 返回：`(剥除后的前缀内容, 是否剥掉了前缀词)`。
fn strip_stray_prefix(before: &str) -> (&str, bool) {
    let trimmed = before.trim_end();
    // 找最后一行的起点
    let last_line_start = trimmed.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let last_line = &trimmed[last_line_start..];

    let is_stray = !last_line.is_empty()
        && last_line.len() <= 20
        && last_line.chars().all(|c| c.is_ascii_alphabetic());

    if is_stray {
        // 连同该行一起剥掉（保留其之前的散文）。
        (&trimmed[..last_line_start], true)
    } else {
        // 保留原始 before（含其原有的尾部换行，交由上层 trim 收敛）。
        (before, false)
    }
}

/// 转换 assistant 消息
///
/// `replay_model`：结构化字段路径下的目标 kiroId。此时 thinking 块不再写回文本：
/// 带本模型上游签名的回放为 reasoningContent（只取第一个），其余丢弃。
fn convert_assistant_message(
    msg: &super::types::Message,
    tool_name_map: &mut HashMap<String, String>,
    replay_model: Option<&str>,
) -> Result<HistoryAssistantMessage, ConversionError> {
    let mut thinking_content = String::new();
    let mut reasoning: Option<(String, String)> = None;
    let mut text_content = String::new();
    let mut tool_uses = Vec::new();

    match &msg.content {
        serde_json::Value::String(s) => {
            let (cleaned, changed) = sanitize_leaked_tool_calls(s);
            if changed {
                tracing::warn!(
                    "检测到历史 assistant 文本中的工具调用泄漏（<invoke> XML），已净化以防止 few-shot 污染"
                );
            }
            text_content = cleaned;
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                if let Ok(block) = serde_json::from_value::<ContentBlock>(item.clone()) {
                    match block.block_type.as_str() {
                        "thinking" => {
                            if let Some(kiro_id) = replay_model {
                                let signature = block
                                    .signature
                                    .as_deref()
                                    .and_then(|sig| unwrap_upstream_signature(sig, kiro_id));
                                match signature {
                                    Some(sig) if reasoning.is_none() => {
                                        reasoning = Some((
                                            block.thinking.unwrap_or_default(),
                                            sig.to_string(),
                                        ));
                                    }
                                    Some(_) => tracing::debug!(
                                        "同一条 assistant 消息有多个带签名的 thinking 块，只回放第一个"
                                    ),
                                    None => tracing::debug!(
                                        has_signature = block.signature.is_some(),
                                        "历史 thinking 块不带本模型的上游签名，不回放"
                                    ),
                                }
                            } else if let Some(thinking) = block.thinking {
                                thinking_content.push_str(&thinking);
                            }
                        }
                        "text" => {
                            if let Some(text) = block.text {
                                // 净化「泄漏为纯文本的工具调用」，避免坏样本污染上游上下文。
                                let (cleaned, changed) = sanitize_leaked_tool_calls(&text);
                                if changed {
                                    tracing::warn!(
                                        "检测到历史 assistant 文本中的工具调用泄漏（<invoke> XML），已净化以防止 few-shot 污染"
                                    );
                                }
                                text_content.push_str(&cleaned);
                            }
                        }
                        "tool_use" => {
                            if let (Some(id), Some(name)) = (block.id, block.name) {
                                let input = block.input.unwrap_or(serde_json::json!({}));
                                let mapped_name = map_tool_name(&name, tool_name_map);
                                tool_uses
                                    .push(ToolUseEntry::new(id, mapped_name).with_input(input));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        _ => {}
    }

    // 组合 thinking 和 text 内容
    // 格式: <thinking>思考内容</thinking>\n\ntext内容
    // 注意: Kiro API 要求 content 字段不能为空，当只有 tool_use 时需要占位符
    let final_content = if !thinking_content.is_empty() {
        if !text_content.is_empty() {
            format!(
                "<thinking>{}</thinking>\n\n{}",
                thinking_content, text_content
            )
        } else {
            format!("<thinking>{}</thinking>", thinking_content)
        }
    } else if text_content.is_empty() && !tool_uses.is_empty() {
        " ".to_string()
    } else {
        text_content
    };

    let mut assistant = AssistantMessage::new(final_content);
    if !tool_uses.is_empty() {
        assistant = assistant.with_tool_uses(tool_uses);
    }
    if let Some((text, signature)) = reasoning {
        tracing::debug!(
            text_len = text.len(),
            signature_len = signature.len(),
            "回放历史思考（reasoningContent）"
        );
        assistant = assistant.with_reasoning(text, signature);
    }

    Ok(HistoryAssistantMessage {
        assistant_response_message: assistant,
    })
}

/// 合并多个连续的 assistant 消息为一条
/// 用于处理网络不稳定时产生的连续 assistant 消息（Issue #79）
fn merge_assistant_messages(
    messages: &[&super::types::Message],
    tool_name_map: &mut HashMap<String, String>,
    replay_model: Option<&str>,
) -> Result<HistoryAssistantMessage, ConversionError> {
    assert!(!messages.is_empty());
    if messages.len() == 1 {
        return convert_assistant_message(messages[0], tool_name_map, replay_model);
    }

    let mut all_tool_uses: Vec<ToolUseEntry> = Vec::new();
    let mut content_parts: Vec<String> = Vec::new();
    let mut reasoning = None;

    for msg in messages {
        let converted = convert_assistant_message(msg, tool_name_map, replay_model)?;
        let am = converted.assistant_response_message;
        if reasoning.is_none() {
            reasoning = am.reasoning_content;
        }
        if !am.content.trim().is_empty() {
            content_parts.push(am.content);
        }
        if let Some(tus) = am.tool_uses {
            all_tool_uses.extend(tus);
        }
    }

    let content = if content_parts.is_empty() && !all_tool_uses.is_empty() {
        " ".to_string()
    } else {
        content_parts.join("\n\n")
    };

    let mut assistant = AssistantMessage::new(content);
    if !all_tool_uses.is_empty() {
        assistant = assistant.with_tool_uses(all_tool_uses);
    }
    assistant.reasoning_content = reasoning;
    Ok(HistoryAssistantMessage {
        assistant_response_message: assistant,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kiro::model::model_catalog::{CatalogModel, TokenLimits};
    use std::sync::Mutex;

    /// Codex 请求以 prompt_cache_key 携带稳定 conversation_id，应据此复用会话 ID
    #[test]
    fn test_openai_extra_prompt_cache_key() {
        let mut extra = HashMap::new();
        extra.insert(
            "prompt_cache_key".to_string(),
            serde_json::json!("01a0a3ce-4446-7243-a7a2-b1c6ec1f90cf"),
        );
        let meta = metadata_from_openai_extra(&extra).expect("应从 prompt_cache_key 提取会话标识");
        let user_id = meta.user_id.expect("user_id 应存在");
        assert_eq!(
            extract_session_id(&user_id).as_deref(),
            Some("01a0a3ce-4446-7243-a7a2-b1c6ec1f90cf"),
            "会话 ID 应等于 prompt_cache_key"
        );
    }

    /// prompt_cache_key 稳定，优先级应高于逐轮变化的 previous_response_id
    #[test]
    fn test_openai_extra_prompt_cache_key_beats_previous_response_id() {
        let mut extra = HashMap::new();
        extra.insert(
            "prompt_cache_key".to_string(),
            serde_json::json!("01a0a3ce-4446-7243-a7a2-b1c6ec1f90cf"),
        );
        extra.insert(
            "previous_response_id".to_string(),
            serde_json::json!("resp_0b4445e1-f5be-49e1-87ce-62bbc28ad705"),
        );
        let meta = metadata_from_openai_extra(&extra).expect("应提取会话标识");
        let user_id = meta.user_id.expect("user_id 应存在");
        assert_eq!(
            extract_session_id(&user_id).as_deref(),
            Some("01a0a3ce-4446-7243-a7a2-b1c6ec1f90cf"),
            "应优先使用 prompt_cache_key 而非 previous_response_id"
        );
    }

    /// prompt_cache_key 非 UUID 时不应命中该分支
    #[test]
    fn test_openai_extra_prompt_cache_key_non_uuid() {
        let mut extra = HashMap::new();
        extra.insert(
            "prompt_cache_key".to_string(),
            serde_json::json!("not-a-uuid"),
        );
        assert!(
            metadata_from_openai_extra(&extra).is_none(),
            "非 UUID 的 prompt_cache_key 不应作为会话标识"
        );
    }

    /// 全局模型注册表测试互斥锁（避免并行测试互相覆盖）
    static REGISTRY_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// 分块写入策略开关测试互斥锁（该开关为全局状态，测试需串行）
    static CHUNKED_POLICY_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// 构造一个包含 Write/Edit 工具的请求，用于分块策略开关测试
    fn chunked_policy_test_request() -> MessagesRequest {
        let tool = |name: &str| super::super::types::Tool {
            tool_type: None,
            name: name.to_string(),
            description: format!("{name} a file"),
            input_schema: HashMap::new(),
            max_uses: None,
        };
        MessagesRequest {
            model: "claude-sonnet-4-6".to_string(),
            messages: vec![super::super::types::Message {
                role: "user".to_string(),
                content: serde_json::json!("hello"),
            }],
            max_tokens: 1024,
            stream: false,
            system: Some(vec![super::super::types::SystemMessage {
                text: "You are a helpful assistant.".to_string(),
                cache_control: None,
            }]),
            tools: Some(vec![tool("Write"), tool("Edit")]),
            tool_choice: None,
            thinking: None,
            output_config: None,
            metadata: None,
        }
    }

    #[test]
    fn test_join_system_text_strips_billing_header() {
        use super::super::types::SystemMessage;
        let block = |text: &str| SystemMessage {
            text: text.to_string(),
            cache_control: None,
        };

        // 独立成块的计费行整块丢弃
        let system = vec![
            block(
                "x-anthropic-billing-header: cc_version=2.1.327.07e; cch=272b3; cc_turn_index=1;",
            ),
            block("You are Claude Code."),
            block("Be concise."),
        ];
        assert_eq!(
            join_system_text(&system),
            "You are Claude Code.\nBe concise."
        );

        // 计费行位于块开头时只去掉这一行
        let system = vec![block(
            "x-anthropic-billing-header: cc_version=2; cch=5b041;\nYou are Claude Code.",
        )];
        assert_eq!(join_system_text(&system), "You are Claude Code.");

        // 不在开头的同名文本不动
        let system = vec![block("note: x-anthropic-billing-header: keep")];
        assert_eq!(
            join_system_text(&system),
            "note: x-anthropic-billing-header: keep"
        );
    }

    #[test]
    fn test_billing_header_change_keeps_request_prefix_stable() {
        let with_line = |line: &str| {
            let mut req = chunked_policy_test_request();
            req.tools = None;
            req.system = Some(vec![
                super::super::types::SystemMessage {
                    text: line.to_string(),
                    cache_control: None,
                },
                super::super::types::SystemMessage {
                    text: "You are a helpful assistant.".to_string(),
                    cache_control: None,
                },
            ]);
            let result = convert_request(&req).unwrap();
            serde_json::to_value(&result.conversation_state.history).unwrap()
        };

        let a = with_line("x-anthropic-billing-header: cc_version=2; cch=272b3; cc_turn_index=1;");
        let b = with_line("x-anthropic-billing-header: cc_version=2; cch=5b041; cc_turn_index=2;");
        assert_eq!(a, b, "计费行变化不应改变发往上游的历史");
        assert!(!a.to_string().contains("x-anthropic-billing-header"));
    }

    #[test]
    fn test_chunked_write_policy_disabled_by_default() {
        let _guard = CHUNKED_POLICY_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        set_chunked_write_policy(ChunkedWritePolicy::default());

        let req = chunked_policy_test_request();
        let mut tool_name_map = HashMap::new();
        let tools = convert_tools(&req.tools, &mut tool_name_map);

        // 工具描述不应被追加分块约束
        for t in &tools {
            assert!(
                !t.tool_specification.description.contains("IMPORTANT"),
                "关闭时不应注入分块约束: {}",
                t.tool_specification.description
            );
        }

        // 系统提示词不应被追加分块策略
        let result = convert_request(&req).unwrap();
        let body = serde_json::to_string(&result.conversation_state).unwrap();
        assert!(!body.contains("comply silently"));
    }

    #[test]
    fn test_chunked_write_policy_enabled_uses_configured_limit() {
        let _guard = CHUNKED_POLICY_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        set_chunked_write_policy(ChunkedWritePolicy {
            enabled: true,
            trigger_lines: 300,
            chunk_lines: 120,
        });

        let req = chunked_policy_test_request();
        let mut tool_name_map = HashMap::new();
        let tools = convert_tools(&req.tools, &mut tool_name_map);

        // Write 描述：阈值用 trigger_lines，块大小用 chunk_lines
        let write = &tools
            .iter()
            .find(|t| t.tool_specification.name == "Write")
            .unwrap()
            .tool_specification
            .description;
        assert!(write.contains("larger than 300 lines"), "实际: {write}");
        assert!(write.contains("chunks of 120 lines"), "实际: {write}");
        assert!(!write.contains("50 lines"), "不应残留默认值: {write}");

        // Edit 描述只受块大小约束，不应出现阈值
        let edit = &tools
            .iter()
            .find(|t| t.tool_specification.name == "Edit")
            .unwrap()
            .tool_specification
            .description;
        assert!(edit.contains("120 lines or fewer"), "实际: {edit}");
        assert!(edit.contains("multiple Edit calls"), "实际: {edit}");
        assert!(!edit.contains("300"), "Edit 不应带触发阈值: {edit}");

        // /cc 截断纠正必须取块大小，取阈值会让模型按可能被截断的量继续分块
        assert_eq!(active_chunk_lines(), 120);

        let result = convert_request(&req).unwrap();
        let body = serde_json::to_string(&result.conversation_state).unwrap();
        assert!(body.contains("comply silently"));

        // 恢复默认，避免影响其他测试
        set_chunked_write_policy(ChunkedWritePolicy::default());
    }

    /// Opus/Sonnet 4.6 及以后走 adaptive，其余走 enabled
    #[test]
    fn test_supports_adaptive_thinking() {
        for m in [
            "claude-opus-4-6-thinking",
            "claude-opus-4.6",
            "claude-opus-4-7-thinking",
            "claude-opus-4-8",
            "claude-opus-5-5-thinking",
            "claude-opus-5-thinking",
            "claude-sonnet-4-6-thinking",
            "claude-sonnet-5-5-thinking",
            "claude-sonnet-5",
        ] {
            assert!(supports_adaptive_thinking(m), "{m} 应走 adaptive");
        }
        for m in [
            "claude-opus-4-5-thinking",
            "claude-opus-4-1",
            "claude-sonnet-4-5-thinking",
            "claude-sonnet-4-20250514-thinking",
            "claude-haiku-4-5-20251001-thinking",
            "claude-3-7-sonnet-thinking",
        ] {
            assert!(!supports_adaptive_thinking(m), "{m} 应走 enabled");
        }
    }

    #[test]
    fn test_map_model_sonnet() {
        assert!(map_model("claude-sonnet-5-5").unwrap().contains("sonnet"));
        assert!(map_model("claude-sonnet-4-6").unwrap().contains("sonnet"));
    }

    #[test]
    fn test_map_model_opus() {
        assert!(map_model("claude-opus-5-5").unwrap().contains("opus"));
    }

    #[test]
    fn test_map_model_haiku() {
        assert!(
            map_model("claude-haiku-4-20250514")
                .unwrap()
                .contains("haiku")
        );
    }

    #[test]
    fn test_map_model_unsupported() {
        let _lock = REGISTRY_TEST_LOCK.lock().unwrap();
        set_model_registry_settings(ModelRegistrySettings {
            models: default_models(),
            aliases: HashMap::new(),
        });
        assert!(map_model("gpt-4").is_none());
    }

    #[test]
    fn test_canonical_model_display() {
        let _lock = REGISTRY_TEST_LOCK.lock().unwrap();
        set_model_registry_settings(ModelRegistrySettings {
            models: default_models(),
            aliases: HashMap::new(),
        });
        // 命中模型表 → displayId；thinking 变体归并到基础模型
        let base = canonical_model_display("claude-opus-4-8");
        let thinking = canonical_model_display("claude-opus-4-8-thinking");
        assert_eq!(base, thinking, "thinking 变体应归并到基础模型的 displayId");
        // 未命中模型表 → 去掉 thinking 后缀的兜底名
        assert_eq!(canonical_model_display("gpt-foo-thinking"), "gpt-foo");
        // 完全未识别 → 原样返回
        assert_eq!(canonical_model_display("gpt-4"), "gpt-4");
    }

    #[test]
    fn test_map_model_alias() {
        let _lock = REGISTRY_TEST_LOCK.lock().unwrap();
        let mut aliases = HashMap::new();
        aliases.insert("gpt-5.5".to_string(), "claude-opus-4-8".to_string());
        set_model_registry_settings(ModelRegistrySettings {
            models: default_models(),
            aliases,
        });
        assert_eq!(map_model("gpt-5.5"), Some("claude-opus-4.8".to_string()));
    }

    #[test]
    fn test_map_model_unmatched_returns_none() {
        // 移除 defaultModel 兜底后：匹配不上的模型名一律返回 None，不再静默替换
        let _lock = REGISTRY_TEST_LOCK.lock().unwrap();
        set_model_registry_settings(ModelRegistrySettings {
            models: default_models(),
            aliases: HashMap::new(),
        });
        assert!(map_model("gpt-5.5").is_none());
        assert!(map_model("gpt-6-astra").is_none());
    }

    #[test]
    fn test_map_model_exact_display_id() {
        let _lock = REGISTRY_TEST_LOCK.lock().unwrap();
        set_model_registry_settings(ModelRegistrySettings {
            models: default_models(),
            aliases: HashMap::new(),
        });
        assert_eq!(
            map_model("claude-sonnet-4-6"),
            Some("claude-sonnet-4.6".to_string())
        );
    }

    #[test]
    fn test_map_model_thinking_suffix_sonnet() {
        // thinking 后缀不应影响 sonnet 模型映射
        let result = map_model("claude-sonnet-4-6-thinking");
        assert_eq!(result, Some("claude-sonnet-4.6".to_string()));
    }

    #[test]
    fn test_map_model_thinking_suffix_opus_5_5() {
        // thinking 后缀不应影响 opus 5.5 模型映射
        let result = map_model("claude-opus-5-5-thinking");
        assert_eq!(result, Some("claude-opus-5.5".to_string()));
    }

    #[test]
    fn test_map_model_opus_4_8() {
        assert_eq!(
            map_model("claude-opus-4-8"),
            Some("claude-opus-4.8".to_string())
        );
        assert_eq!(
            map_model("claude-opus-4-8-thinking"),
            Some("claude-opus-4.8".to_string())
        );
        assert_eq!(get_context_window_size("claude-opus-4-8"), 1_000_000);
    }

    #[test]
    fn test_map_model_thinking_suffix_haiku() {
        // thinking 后缀不应影响 haiku 模型映射
        let result = map_model("claude-haiku-4-5-20251001-thinking");
        assert_eq!(result, Some("claude-haiku-4.5".to_string()));
    }

    #[test]
    fn test_determine_chat_trigger_type() {
        // 无工具时返回 MANUAL
        let req = MessagesRequest {
            model: "claude-sonnet-4-6".to_string(),
            max_tokens: 1024,
            messages: vec![],
            stream: false,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: None,
            output_config: None,
            metadata: None,
        };
        assert_eq!(determine_chat_trigger_type(&req), "MANUAL");
    }

    #[test]
    fn test_collect_history_tool_names() {
        use crate::kiro::model::requests::tool::ToolUseEntry;

        // 创建包含工具使用的历史消息
        let mut assistant_msg = AssistantMessage::new("I'll read the file.");
        assistant_msg = assistant_msg.with_tool_uses(vec![
            ToolUseEntry::new("tool-1", "read")
                .with_input(serde_json::json!({"path": "/test.txt"})),
            ToolUseEntry::new("tool-2", "write")
                .with_input(serde_json::json!({"path": "/out.txt"})),
        ]);

        let history = vec![
            Message::User(HistoryUserMessage::new(
                "Read the file",
                "claude-sonnet-4.5",
            )),
            Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: assistant_msg,
            }),
        ];

        let tool_names = collect_history_tool_names(&history);
        assert_eq!(tool_names.len(), 2);
        assert!(tool_names.contains(&"read".to_string()));
        assert!(tool_names.contains(&"write".to_string()));
    }

    #[test]
    fn test_create_placeholder_tool() {
        let tool = create_placeholder_tool("my_custom_tool");

        assert_eq!(tool.tool_specification.name, "my_custom_tool");
        assert!(!tool.tool_specification.description.is_empty());

        // 验证 JSON 序列化正确
        let json = serde_json::to_string(&tool).unwrap();
        assert!(json.contains("\"name\":\"my_custom_tool\""));
    }

    #[test]
    fn test_shorten_tool_name_deterministic() {
        let long_name =
            "mcp__some_very_long_server_name__some_very_long_tool_name_that_exceeds_limit";
        assert!(long_name.len() > TOOL_NAME_MAX_LEN);

        let short1 = shorten_tool_name(long_name);
        let short2 = shorten_tool_name(long_name);
        assert_eq!(short1, short2, "相同输入应产生相同的短名称");
        assert!(
            short1.len() <= TOOL_NAME_MAX_LEN,
            "短名称长度应 <= 63，实际 {}",
            short1.len()
        );
    }

    #[test]
    fn test_shorten_tool_name_uniqueness() {
        let name_a = "mcp__server_alpha__tool_name_that_is_very_long_and_exceeds_the_limit_a";
        let name_b = "mcp__server_alpha__tool_name_that_is_very_long_and_exceeds_the_limit_b";
        let short_a = shorten_tool_name(name_a);
        let short_b = shorten_tool_name(name_b);
        assert_ne!(short_a, short_b, "不同输入应产生不同的短名称");
    }

    #[test]
    fn test_map_tool_name_short_passthrough() {
        let mut map = HashMap::new();
        let result = map_tool_name("short_name", &mut map);
        assert_eq!(result, "short_name");
        assert!(map.is_empty(), "短名称不应产生映射");
    }

    #[test]
    fn test_map_tool_name_long_creates_mapping() {
        let mut map = HashMap::new();
        let long_name = "mcp__plugin_very_long_server_name__extremely_long_tool_name_exceeds_63";
        let result = map_tool_name(long_name, &mut map);
        assert!(result.len() <= TOOL_NAME_MAX_LEN);
        assert_eq!(map.get(&result), Some(&long_name.to_string()));
    }

    #[test]
    fn test_tool_name_mapping_in_convert_request() {
        use super::super::types::{Message as AnthropicMessage, Tool as AnthropicTool};

        let long_tool_name =
            "mcp__plugin_very_long_server_name__extremely_long_tool_name_exceeds_63";
        assert!(long_tool_name.len() > TOOL_NAME_MAX_LEN);

        let mut schema = std::collections::HashMap::new();
        schema.insert("type".to_string(), serde_json::json!("object"));
        schema.insert("properties".to_string(), serde_json::json!({}));

        let req = MessagesRequest {
            model: "claude-sonnet-4-6".to_string(),
            max_tokens: 1024,
            messages: vec![AnthropicMessage {
                role: "user".to_string(),
                content: serde_json::json!("test"),
            }],
            system: None,
            stream: false,
            tools: Some(vec![AnthropicTool {
                name: long_tool_name.to_string(),
                description: "A test tool".to_string(),
                input_schema: schema,
                tool_type: None,
                max_uses: None,
            }]),
            thinking: None,
            tool_choice: None,
            output_config: None,
            metadata: None,
        };

        let result = convert_request(&req).unwrap();

        // 应该有映射
        assert_eq!(result.tool_name_map.len(), 1);

        // 映射中的值应该是原始名称
        let (short, original) = result.tool_name_map.iter().next().unwrap();
        assert_eq!(original, long_tool_name);
        assert!(short.len() <= TOOL_NAME_MAX_LEN);

        // Kiro 请求中的工具名应该是短名称
        let tools = &result
            .conversation_state
            .current_message
            .user_input_message
            .user_input_message_context
            .tools;
        assert_eq!(tools[0].tool_specification.name, *short);
    }

    #[test]
    fn test_tool_name_mapping_in_history() {
        use super::super::types::{Message as AnthropicMessage, Tool as AnthropicTool};

        let long_tool_name =
            "mcp__plugin_very_long_server_name__extremely_long_tool_name_exceeds_63";

        let mut schema = std::collections::HashMap::new();
        schema.insert("type".to_string(), serde_json::json!("object"));
        schema.insert("properties".to_string(), serde_json::json!({}));

        let req = MessagesRequest {
            model: "claude-sonnet-4-6".to_string(),
            max_tokens: 1024,
            messages: vec![
                AnthropicMessage {
                    role: "user".to_string(),
                    content: serde_json::json!("use the tool"),
                },
                AnthropicMessage {
                    role: "assistant".to_string(),
                    content: serde_json::json!([
                        {"type": "text", "text": "calling tool"},
                        {"type": "tool_use", "id": "toolu_01", "name": long_tool_name, "input": {}}
                    ]),
                },
                AnthropicMessage {
                    role: "user".to_string(),
                    content: serde_json::json!([
                        {"type": "tool_result", "tool_use_id": "toolu_01", "content": "done"}
                    ]),
                },
            ],
            system: None,
            stream: false,
            tools: Some(vec![AnthropicTool {
                name: long_tool_name.to_string(),
                description: "A test tool".to_string(),
                input_schema: schema,
                tool_type: None,
                max_uses: None,
            }]),
            thinking: None,
            tool_choice: None,
            output_config: None,
            metadata: None,
        };

        let result = convert_request(&req).unwrap();
        let short_name = result.tool_name_map.iter().next().unwrap().0.clone();

        // 历史中 assistant 消息的 tool_use name 也应该被映射
        let history = &result.conversation_state.history;
        let mut found = false;
        for msg in history {
            if let Message::Assistant(a) = msg {
                if let Some(ref tool_uses) = a.assistant_response_message.tool_uses {
                    for tu in tool_uses {
                        if tu.tool_use_id == "toolu_01" {
                            assert_eq!(tu.name, short_name, "历史中的 tool_use name 应该是短名称");
                            found = true;
                        }
                    }
                }
            }
        }
        assert!(found, "应该在历史中找到 tool_use");
    }

    #[test]
    fn test_history_tools_added_to_tools_list() {
        use super::super::types::Message as AnthropicMessage;

        // 创建一个请求，历史中有工具使用，但 tools 列表为空
        let req = MessagesRequest {
            model: "claude-sonnet-4-6".to_string(),
            max_tokens: 1024,
            messages: vec![
                AnthropicMessage {
                    role: "user".to_string(),
                    content: serde_json::json!("Read the file"),
                },
                AnthropicMessage {
                    role: "assistant".to_string(),
                    content: serde_json::json!([
                        {"type": "text", "text": "I'll read the file."},
                        {"type": "tool_use", "id": "tool-1", "name": "read", "input": {"path": "/test.txt"}}
                    ]),
                },
                AnthropicMessage {
                    role: "user".to_string(),
                    content: serde_json::json!([
                        {"type": "tool_result", "tool_use_id": "tool-1", "content": "file content"}
                    ]),
                },
            ],
            stream: false,
            system: None,
            tools: None, // 没有提供工具定义
            tool_choice: None,
            thinking: None,
            output_config: None,
            metadata: None,
        };

        let result = convert_request(&req).unwrap();

        // 验证 tools 列表中包含了历史中使用的工具的占位符定义
        let tools = &result
            .conversation_state
            .current_message
            .user_input_message
            .user_input_message_context
            .tools;

        assert!(!tools.is_empty(), "tools 列表不应为空");
        assert!(
            tools.iter().any(|t| t.tool_specification.name == "read"),
            "tools 列表应包含 'read' 工具的占位符定义"
        );
    }

    fn session_key_request(messages: Vec<(&str, serde_json::Value)>) -> MessagesRequest {
        let mut req = chunked_policy_test_request();
        req.metadata = Some(super::super::types::Metadata {
            user_id: Some(
                "user_abc_account__session_8bb5523b-ec7c-4540-a9ca-beb6d79f1552".to_string(),
            ),
            continuation_id: None,
        });
        req.messages = messages
            .into_iter()
            .map(|(role, content)| super::super::types::Message {
                role: role.to_string(),
                content,
            })
            .collect();
        req
    }

    #[test]
    fn test_request_session_key_separates_subagents_sharing_session() {
        // 主对话与子 agent 共用 session UUID，首条消息不同 → 会话标识不同
        let main = session_key_request(vec![("user", serde_json::json!("帮我重构登录模块"))]);
        let sub = session_key_request(vec![(
            "user",
            serde_json::json!("搜索所有调用 login() 的地方"),
        )]);
        let k_main = request_session_key(&main).unwrap();
        let k_sub = request_session_key(&sub).unwrap();
        assert!(k_main.starts_with("8bb5523b-ec7c-4540-a9ca-beb6d79f1552#"));
        assert_ne!(k_main, k_sub);
    }

    #[test]
    fn test_request_session_key_stable_across_turns() {
        // 首轮首条消息带 cache_control，后续轮次不带且追加了新消息 → 会话标识不变
        let turn1 = session_key_request(vec![(
            "user",
            serde_json::json!([{"type": "text", "text": "帮我重构登录模块", "cache_control": {"type": "ephemeral"}}]),
        )]);
        let turn2 = session_key_request(vec![
            (
                "user",
                serde_json::json!([{"type": "text", "text": "帮我重构登录模块"}]),
            ),
            ("assistant", serde_json::json!("好的")),
            (
                "user",
                serde_json::json!([{"type": "tool_result", "tool_use_id": "t1", "content": "ok", "cache_control": {"type": "ephemeral"}}]),
            ),
        ]);
        assert_eq!(request_session_key(&turn1), request_session_key(&turn2));
    }

    #[test]
    fn test_request_session_key_none_without_session() {
        let mut req = session_key_request(vec![("user", serde_json::json!("hi"))]);
        req.metadata = None;
        assert_eq!(request_session_key(&req), None);
    }

    #[test]
    fn test_extract_session_id_valid() {
        // 测试有效的 user_id 格式
        let user_id = "user_0dede55c6dcc4a11a30bbb5e7f22e6fdf86cdeba3820019cc27612af4e1243cd_account__session_8bb5523b-ec7c-4540-a9ca-beb6d79f1552";
        let session_id = extract_session_id(user_id);
        assert_eq!(
            session_id,
            Some("8bb5523b-ec7c-4540-a9ca-beb6d79f1552".to_string())
        );
    }

    #[test]
    fn test_extract_session_id_json_format() {
        // 测试 JSON 格式的 user_id
        let user_id = r#"{"device_id":"0dede55c6dcc4a11a30bbb5e7f22e6fdf86cdeba3820019cc27612af4e1243cd","account_uuid":"","session_id":"8bb5523b-ec7c-4540-a9ca-beb6d79f1552"}"#;
        let session_id = extract_session_id(user_id);
        assert_eq!(
            session_id,
            Some("8bb5523b-ec7c-4540-a9ca-beb6d79f1552".to_string())
        );
    }

    #[test]
    fn test_extract_session_id_json_invalid_session() {
        // 测试 JSON 格式但 session_id 不是有效 UUID
        let user_id = r#"{"device_id":"abc","session_id":"not-a-uuid"}"#;
        let session_id = extract_session_id(user_id);
        assert_eq!(session_id, None);
    }

    #[test]
    fn test_extract_session_id_no_session() {
        // 测试没有 session 的 user_id
        let user_id = "user_0dede55c6dcc4a11a30bbb5e7f22e6fdf86cdeba3820019cc27612af4e1243cd";
        let session_id = extract_session_id(user_id);
        assert_eq!(session_id, None);
    }

    #[test]
    fn test_extract_session_id_invalid_uuid() {
        // 测试无效的 UUID 格式
        let user_id = "user_xxx_session_invalid-uuid";
        let session_id = extract_session_id(user_id);
        assert_eq!(session_id, None);
    }

    #[test]
    fn test_convert_request_with_session_metadata() {
        use super::super::types::{Message as AnthropicMessage, Metadata};

        // 测试带有 metadata 的请求，应该使用 session UUID 作为 conversationId
        let req = MessagesRequest {
            model: "claude-sonnet-4-6".to_string(),
            max_tokens: 1024,
            messages: vec![AnthropicMessage {
                role: "user".to_string(),
                content: serde_json::json!("Hello"),
            }],
            stream: false,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: None,
            output_config: None,
            metadata: Some(Metadata {
                user_id: Some(
                    "user_0dede55c6dcc4a11a30bbb5e7f22e6fdf86cdeba3820019cc27612af4e1243cd_account__session_a0662283-7fd3-4399-a7eb-52b9a717ae88".to_string(),
                ),
                ..Default::default()
            }),
        };

        let result = convert_request(&req).unwrap();
        assert_eq!(
            result.conversation_state.conversation_id,
            "a0662283-7fd3-4399-a7eb-52b9a717ae88"
        );
    }

    #[test]
    fn test_convert_request_without_metadata() {
        use super::super::types::Message as AnthropicMessage;

        // 测试没有 metadata 的请求，应该生成新的 UUID
        let req = MessagesRequest {
            model: "claude-sonnet-4-6".to_string(),
            max_tokens: 1024,
            messages: vec![AnthropicMessage {
                role: "user".to_string(),
                content: serde_json::json!("Hello"),
            }],
            stream: false,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: None,
            output_config: None,
            metadata: None,
        };

        let result = convert_request(&req).unwrap();
        // 验证生成的是有效的 UUID 格式
        assert_eq!(result.conversation_state.conversation_id.len(), 36);
        assert_eq!(
            result
                .conversation_state
                .conversation_id
                .chars()
                .filter(|c| *c == '-')
                .count(),
            4
        );
        assert!(
            result.conversation_state.agent_continuation_id.is_none(),
            "无 continuation metadata 时不应伪造 agentContinuationId"
        );
    }

    #[test]
    fn test_extract_continuation_id_from_metadata_field() {
        use super::super::types::Metadata;

        let meta = Metadata {
            continuation_id: Some("cont-abc".to_string()),
            ..Default::default()
        };
        assert_eq!(extract_continuation_id(&meta), Some("cont-abc".to_string()));
    }

    #[test]
    fn test_extract_continuation_id_from_user_id_suffix() {
        use super::super::types::Metadata;

        let meta = Metadata {
            user_id: Some(
                "user_x_account__continuation_0b4445e1-f5be-49e1-87ce-62bbc28ad705".to_string(),
            ),
            ..Default::default()
        };
        assert_eq!(
            extract_continuation_id(&meta),
            Some("0b4445e1-f5be-49e1-87ce-62bbc28ad705".to_string())
        );
    }

    #[test]
    fn test_convert_request_with_continuation_metadata() {
        use super::super::types::{Message as AnthropicMessage, Metadata};

        let req = MessagesRequest {
            model: "claude-sonnet-4-6".to_string(),
            max_tokens: 1024,
            messages: vec![AnthropicMessage {
                role: "user".to_string(),
                content: serde_json::json!("Hello"),
            }],
            stream: false,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: None,
            output_config: None,
            metadata: Some(Metadata {
                continuation_id: Some("0b4445e1-f5be-49e1-87ce-62bbc28ad705".to_string()),
                ..Default::default()
            }),
        };

        let result = convert_request(&req).unwrap();
        assert_eq!(
            result.conversation_state.agent_continuation_id,
            Some("0b4445e1-f5be-49e1-87ce-62bbc28ad705".to_string())
        );
    }

    #[test]
    fn test_validate_tool_pairing_orphaned_result() {
        // 测试孤立的 tool_result 被过滤
        // 历史中没有 tool_use，但 tool_results 中有 tool_result
        let history = vec![
            Message::User(HistoryUserMessage::new("Hello", "claude-sonnet-4.5")),
            Message::Assistant(HistoryAssistantMessage::new("Hi there!")),
        ];

        let tool_results = vec![ToolResult::success("orphan-123", "some result")];

        let (filtered, _) = validate_tool_pairing(&history, &tool_results);

        // 孤立的 tool_result 应该被过滤掉
        assert!(filtered.is_empty(), "孤立的 tool_result 应该被过滤");
    }

    #[test]
    fn test_validate_tool_pairing_orphaned_use() {
        use crate::kiro::model::requests::tool::ToolUseEntry;

        // 测试孤立的 tool_use（有 tool_use 但没有对应的 tool_result）
        let mut assistant_msg = AssistantMessage::new("I'll read the file.");
        assistant_msg = assistant_msg.with_tool_uses(vec![
            ToolUseEntry::new("tool-orphan", "read")
                .with_input(serde_json::json!({"path": "/test.txt"})),
        ]);

        let history = vec![
            Message::User(HistoryUserMessage::new(
                "Read the file",
                "claude-sonnet-4.5",
            )),
            Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: assistant_msg,
            }),
        ];

        // 没有 tool_result
        let tool_results: Vec<ToolResult> = vec![];

        let (filtered, orphaned) = validate_tool_pairing(&history, &tool_results);

        // 结果应该为空（因为没有 tool_result）
        // 同时应该返回孤立的 tool_use_id
        assert!(filtered.is_empty());
        assert!(orphaned.contains("tool-orphan"));
    }

    #[test]
    fn test_validate_tool_pairing_valid() {
        use crate::kiro::model::requests::tool::ToolUseEntry;

        // 测试正常配对的情况
        let mut assistant_msg = AssistantMessage::new("I'll read the file.");
        assistant_msg = assistant_msg.with_tool_uses(vec![
            ToolUseEntry::new("tool-1", "read")
                .with_input(serde_json::json!({"path": "/test.txt"})),
        ]);

        let history = vec![
            Message::User(HistoryUserMessage::new(
                "Read the file",
                "claude-sonnet-4.5",
            )),
            Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: assistant_msg,
            }),
        ];

        let tool_results = vec![ToolResult::success("tool-1", "file content")];

        let (filtered, orphaned) = validate_tool_pairing(&history, &tool_results);

        // 配对成功，应该保留，无孤立
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].tool_use_id, "tool-1");
        assert!(orphaned.is_empty());
    }

    #[test]
    fn test_validate_tool_pairing_mixed() {
        use crate::kiro::model::requests::tool::ToolUseEntry;

        // 测试混合情况：部分配对成功，部分孤立
        let mut assistant_msg = AssistantMessage::new("I'll use two tools.");
        assistant_msg = assistant_msg.with_tool_uses(vec![
            ToolUseEntry::new("tool-1", "read").with_input(serde_json::json!({})),
            ToolUseEntry::new("tool-2", "write").with_input(serde_json::json!({})),
        ]);

        let history = vec![
            Message::User(HistoryUserMessage::new("Do something", "claude-sonnet-4.5")),
            Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: assistant_msg,
            }),
        ];

        // tool_results: tool-1 配对，tool-3 孤立
        let tool_results = vec![
            ToolResult::success("tool-1", "result 1"),
            ToolResult::success("tool-3", "orphan result"), // 孤立
        ];

        let (filtered, orphaned) = validate_tool_pairing(&history, &tool_results);

        // 只有 tool-1 应该保留
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].tool_use_id, "tool-1");
        // tool-2 是孤立的 tool_use（无 result），tool-3 是孤立的 tool_result
        assert!(orphaned.contains("tool-2"));
    }

    #[test]
    fn test_validate_tool_pairing_history_already_paired() {
        use crate::kiro::model::requests::tool::ToolUseEntry;

        // 测试历史中已配对的 tool_use 不应该被报告为孤立
        // 场景：多轮对话中，之前的 tool_use 已经在历史中有对应的 tool_result
        let mut assistant_msg1 = AssistantMessage::new("I'll read the file.");
        assistant_msg1 = assistant_msg1.with_tool_uses(vec![
            ToolUseEntry::new("tool-1", "read")
                .with_input(serde_json::json!({"path": "/test.txt"})),
        ]);

        // 构建历史中的 user 消息，包含 tool_result
        let mut user_msg_with_result = UserMessage::new("", "claude-sonnet-4.5");
        let mut ctx = UserInputMessageContext::new();
        ctx = ctx.with_tool_results(vec![ToolResult::success("tool-1", "file content")]);
        user_msg_with_result = user_msg_with_result.with_context(ctx);

        let history = vec![
            // 第一轮：用户请求
            Message::User(HistoryUserMessage::new(
                "Read the file",
                "claude-sonnet-4.5",
            )),
            // 第一轮：assistant 使用工具
            Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: assistant_msg1,
            }),
            // 第二轮：用户返回工具结果（历史中已配对）
            Message::User(HistoryUserMessage {
                user_input_message: user_msg_with_result,
            }),
            // 第二轮：assistant 响应
            Message::Assistant(HistoryAssistantMessage::new("The file contains...")),
        ];

        // 当前消息没有 tool_results（用户只是继续对话）
        let tool_results: Vec<ToolResult> = vec![];

        let (filtered, orphaned) = validate_tool_pairing(&history, &tool_results);

        // 结果应该为空，且不应该有孤立 tool_use
        // 因为 tool-1 已经在历史中配对了
        assert!(filtered.is_empty());
        assert!(orphaned.is_empty());
    }

    #[test]
    fn test_convert_responses_request_tool_only_last_message_uses_placeholder_content() {
        let req = MessagesRequest {
            model: "claude-sonnet-4-6".to_string(),
            max_tokens: 1024,
            messages: vec![
                super::super::types::Message {
                    role: "user".to_string(),
                    content: serde_json::json!("今天新加坡天气"),
                },
                super::super::types::Message {
                    role: "assistant".to_string(),
                    content: serde_json::json!([{
                        "type": "tool_use",
                        "id": "call_shell",
                        "name": "shell",
                        "input": {"command": "curl example.com"}
                    }]),
                },
                super::super::types::Message {
                    role: "user".to_string(),
                    content: serde_json::json!([{
                        "type": "tool_result",
                        "tool_use_id": "call_shell",
                        "content": "Weather: 28C"
                    }]),
                },
            ],
            stream: true,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: None,
            output_config: None,
            metadata: None,
        };

        let result = convert_responses_request(&req).unwrap();
        assert_eq!(
            result
                .conversation_state
                .current_message
                .user_input_message
                .content,
            " "
        );
        assert!(
            result
                .conversation_state
                .current_message
                .user_input_message
                .user_input_message_context
                .tool_results
                .is_empty()
        );
    }

    #[test]
    fn test_convert_request_keeps_tool_results_in_current_message() {
        let req = MessagesRequest {
            model: "claude-sonnet-4-6".to_string(),
            max_tokens: 1024,
            messages: vec![
                super::super::types::Message {
                    role: "user".to_string(),
                    content: serde_json::json!("查天气"),
                },
                super::super::types::Message {
                    role: "assistant".to_string(),
                    content: serde_json::json!([{
                        "type": "tool_use",
                        "id": "call_shell",
                        "name": "shell",
                        "input": {"command": "curl example.com"}
                    }]),
                },
                super::super::types::Message {
                    role: "user".to_string(),
                    content: serde_json::json!([{
                        "type": "tool_result",
                        "tool_use_id": "call_shell",
                        "content": "Weather: 28C"
                    }]),
                },
            ],
            stream: true,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: None,
            output_config: None,
            metadata: None,
        };

        let result = convert_request(&req).unwrap();
        assert_eq!(
            result
                .conversation_state
                .current_message
                .user_input_message
                .content,
            ""
        );
        assert_eq!(
            result
                .conversation_state
                .current_message
                .user_input_message
                .user_input_message_context
                .tool_results
                .len(),
            1
        );
    }

    /// 4x4 合法 PNG
    const TEST_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAIAAAAmkwkpAAAADklEQVR4nGOoQAIMxHEASVIWgdx3xewAAAAASUVORK5CYII=";
    /// 4x4 合法 JPEG
    const TEST_JPEG: &str = "/9j/4AAQSkZJRgABAQAASABIAAD/4QBMRXhpZgAATU0AKgAAAAgAAYdpAAQAAAABAAAAGgAAAAAAA6ABAAMAAAABAAEAAKACAAQAAAABAAAABKADAAQAAAABAAAABAAAAAD/7QA4UGhvdG9zaG9wIDMuMAA4QklNBAQAAAAAAAA4QklNBCUAAAAAABDUHYzZjwCyBOmACZjs+EJ+/8AAEQgABAAEAwEiAAIRAQMRAf/EAB8AAAEFAQEBAQEBAAAAAAAAAAABAgMEBQYHCAkKC//EALUQAAIBAwMCBAMFBQQEAAABfQECAwAEEQUSITFBBhNRYQcicRQygZGhCCNCscEVUtHwJDNicoIJChYXGBkaJSYnKCkqNDU2Nzg5OkNERUZHSElKU1RVVldYWVpjZGVmZ2hpanN0dXZ3eHl6g4SFhoeIiYqSk5SVlpeYmZqio6Slpqeoqaqys7S1tre4ubrCw8TFxsfIycrS09TV1tfY2drh4uPk5ebn6Onq8fLz9PX29/j5+v/EAB8BAAMBAQEBAQEBAQEAAAAAAAABAgMEBQYHCAkKC//EALURAAIBAgQEAwQHBQQEAAECdwABAgMRBAUhMQYSQVEHYXETIjKBCBRCkaGxwQkjM1LwFWJy0QoWJDThJfEXGBkaJicoKSo1Njc4OTpDREVGR0hJSlNUVVZXWFlaY2RlZmdoaWpzdHV2d3h5eoKDhIWGh4iJipKTlJWWl5iZmqKjpKWmp6ipqrKztLW2t7i5usLDxMXGx8jJytLT1NXW19jZ2uLj5OXm5+jp6vLz9PX29/j5+v/bAEMAGxsbGxsbLxsbL0IvLy9CWUJCQkJZcFlZWVlZcIhwcHBwcHCIiIiIiIiIiKOjo6Ojo76+vr6+1dXV1dXV1dXV1f/bAEMBISMjNjI2XTIyXd+XfJff39/f39/f39/f39/f39/f39/f39/f39/f39/f39/f39/f39/f39/f39/f39/f39/f3//dAAQAAf/aAAwDAQACEQMRAD8AbRRRQB//2Q==";

    fn b64_encode(bytes: &[u8]) -> String {
        const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for c in bytes.chunks(3) {
            let n = (c[0] as u32) << 16
                | (*c.get(1).unwrap_or(&0) as u32) << 8
                | *c.get(2).unwrap_or(&0) as u32;
            for i in 0..4 {
                if i <= c.len() {
                    out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    #[test]
    fn test_decode_base64_roundtrip() {
        let bytes = decode_base64(TEST_PNG).unwrap();
        assert_eq!(b64_encode(&bytes), TEST_PNG);
        assert!(decode_base64("!!!!").is_none());
    }

    #[test]
    fn test_extract_tool_result_images() {
        let content = Some(serde_json::json!([
            {
                "type": "image",
                "source": {"type": "base64", "media_type": "image/jpeg", "data": TEST_JPEG}
            },
            {"type": "text", "text": "看这张图"},
            {
                "type": "image",
                "source": {"type": "base64", "media_type": "image/svg+xml", "data": "PHN2ZyB4bWxucz0i"}
            }
        ]));

        let (images, omitted) = extract_tool_result_images(&content);
        // svg 不在支持列表中，应被丢弃并留下文字占位；只保留 jpeg 一张
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].format, "jpeg");
        assert_eq!(images[0].source.bytes, TEST_JPEG);
        assert_eq!(omitted.len(), 1);
        assert!(omitted[0].starts_with("[图片已省略"));
    }

    #[test]
    fn test_build_kiro_image_sniffs_real_format() {
        // 声明 png、实际是 jpeg → 按实际格式发送
        assert_eq!(
            build_kiro_image("image/png", TEST_JPEG).unwrap().format,
            "jpeg"
        );
        assert_eq!(
            build_kiro_image("image/jpeg", TEST_PNG).unwrap().format,
            "png"
        );
        // gif（1x1）
        assert_eq!(
            build_kiro_image(
                "image/gif",
                "R0lGODlhAQABAIAAAP///wAAACH5BAEAAAAALAAAAAABAAEAAAICRAEAOw=="
            )
            .unwrap()
            .format,
            "gif"
        );
        // webp 只嗅探不做结构校验
        assert_eq!(
            build_kiro_image(
                "image/webp",
                "UklGRhoAAABXRUJQVlA4TA0AAAAvAAAAEAcQERGIiP4HAA=="
            )
            .unwrap()
            .format,
            "webp"
        );
        // data URL 前缀被剥离
        let img =
            build_kiro_image("image/png", &format!("data:image/png;base64,{TEST_PNG}")).unwrap();
        assert_eq!(img.source.bytes, TEST_PNG);
        // 非图片 / 非法 base64 → 丢弃
        assert!(build_kiro_image("image/png", "PHN2ZyB4bWxucz0i").is_err());
        assert!(build_kiro_image("image/png", "!!!!").is_err());
    }

    #[test]
    fn test_build_kiro_image_rejects_corrupted() {
        let png = decode_base64(TEST_PNG).unwrap();
        let jpeg = decode_base64(TEST_JPEG).unwrap();

        // 截断的 PNG（实测上游 IMAGE_FORMAT_UNSUPPORTED）
        let err = build_kiro_image("image/png", &b64_encode(&png[..png.len() / 2])).unwrap_err();
        assert!(err.contains("截断"), "{err}");
        // 缺少 IEND
        assert!(build_kiro_image("image/png", &b64_encode(&png[..png.len() - 12])).is_err());
        // CRC 错误
        let mut bad = png.clone();
        bad[20] ^= 0xFF;
        let err = build_kiro_image("image/png", &b64_encode(&bad)).unwrap_err();
        assert!(err.contains("CRC"), "{err}");
        // 尾部多余字节可接受（实测上游接受）
        let mut trailing = png.clone();
        trailing.extend_from_slice(&[0; 16]);
        assert!(build_kiro_image("image/png", &b64_encode(&trailing)).is_ok());

        // JPEG 缺少 EOI / 只剩一半
        assert!(build_kiro_image("image/jpeg", &b64_encode(&jpeg[..jpeg.len() - 2])).is_err());
        assert!(build_kiro_image("image/jpeg", &b64_encode(&jpeg[..jpeg.len() / 2])).is_err());
        // JPEG 尾部多余字节可接受
        let mut jt = jpeg.clone();
        jt.extend_from_slice(b"hello");
        assert!(build_kiro_image("image/jpeg", &b64_encode(&jt)).is_ok());
    }

    #[test]
    fn test_build_kiro_image_rejects_oversized() {
        // 宽度 8001px 的 PNG（只改了 IHDR，像素数据解不出来）：压缩失败 → 丢弃
        let mut png = decode_base64(TEST_PNG).unwrap();
        png[16..20].copy_from_slice(&8001u32.to_be_bytes());
        let crc = crc::Crc::<u32>::new(&crc::CRC_32_ISO_HDLC).checksum(&png[12..29]);
        png[29..33].copy_from_slice(&crc.to_be_bytes());
        let err = build_kiro_image("image/png", &b64_encode(&png)).unwrap_err();
        assert!(err.contains("8001x4") && err.contains("压缩失败"), "{err}");

        // base64 超过 5MB 且不是图片 → 丢弃，原因带上「过大」
        let big = "A".repeat(MAX_IMAGE_BASE64_LEN + 1);
        let err = build_kiro_image("image/png", &big).unwrap_err();
        assert!(err.contains("过大"), "{err}");

        // 超过压缩输入上限 → 直接丢弃
        let huge = "A".repeat(MAX_SHRINK_INPUT_BASE64_LEN + 1);
        let err = build_kiro_image("image/png", &huge).unwrap_err();
        assert!(err.contains("不尝试压缩"), "{err}");
    }

    /// 生成一张 PNG（噪点，难以压缩）
    fn noisy_png(w: u32, h: u32, alpha: bool) -> Vec<u8> {
        let mut seed = 0x1234_5678u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        };
        let img = if alpha {
            image::DynamicImage::ImageRgba8(image::RgbaImage::from_fn(w, h, |_, _| {
                image::Rgba([next(), next(), next(), next()])
            }))
        } else {
            image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(w, h, |_, _| {
                image::Rgb([next(), next(), next()])
            }))
        };
        let mut out = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn test_build_kiro_image_shrinks_oversized_png() {
        // 1400x1400 噪点 RGBA PNG，base64 超过 5MB
        let png = noisy_png(1400, 1400, true);
        let data = b64_encode(&png);
        assert!(data.len() > MAX_IMAGE_BASE64_LEN);

        let img = build_kiro_image("image/png", &data).unwrap();
        assert!(img.source.bytes.len() <= MAX_IMAGE_BASE64_LEN);
        assert_eq!(img.format, "jpeg");
        let bytes = decode_base64(&img.source.bytes).unwrap();
        let decoded = image::load_from_memory(&bytes).unwrap();
        assert!(decoded.width().max(decoded.height()) <= SHRINK_MAX_EDGE);
    }

    #[test]
    fn test_build_kiro_image_shrinks_too_wide_png() {
        // 9000x10 的 PNG：体积小但宽度超过 8000px → 长边缩到 2000，保持 png
        let png = noisy_png(9000, 10, false);
        let img = build_kiro_image("image/png", &b64_encode(&png)).unwrap();
        assert_eq!(img.format, "png");
        let decoded = image::load_from_memory(&decode_base64(&img.source.bytes).unwrap()).unwrap();
        assert_eq!(decoded.width(), SHRINK_MAX_EDGE);
    }

    #[test]
    fn test_shrink_image_cached_reuses_result() {
        // 9001x7 的 PNG，尺寸独有，避免与其他测试共用缓存条目
        let png = noisy_png(9001, 7, false);
        let key: [u8; 32] = Sha256::digest(&png).into();
        let in_cache = || shrink_cache().lock().entries.iter().any(|(k, _)| *k == key);
        assert!(!in_cache());

        let first = shrink_image_cached(&png).unwrap();
        assert!(in_cache());
        let second = shrink_image_cached(&png).unwrap();
        assert_eq!(first.source.bytes, second.source.bytes);

        // 失败结果同样缓存
        let bad = b"not an image at all".to_vec();
        assert!(shrink_image_cached(&bad).is_err());
        let bad_key: [u8; 32] = Sha256::digest(&bad).into();
        assert!(
            shrink_cache()
                .lock()
                .entries
                .iter()
                .any(|(k, r)| *k == bad_key && r.is_err())
        );

        let cache = shrink_cache().lock();
        assert!(cache.entries.len() <= SHRINK_CACHE_MAX_ENTRIES);
        assert_eq!(
            cache.bytes,
            cache
                .entries
                .iter()
                .map(|(_, r)| shrink_entry_bytes(r))
                .sum::<usize>()
        );
    }

    #[test]
    fn test_encode_base64_matches_test_helper() {
        for bytes in [
            &b""[..],
            b"a",
            b"ab",
            b"abc",
            b"abcd",
            &[0xFF, 0x00, 0x80][..],
        ] {
            assert_eq!(encode_base64(bytes), b64_encode(bytes));
        }
    }

    fn msg(role: &str, content: serde_json::Value) -> super::super::types::Message {
        super::super::types::Message {
            role: role.to_string(),
            content,
        }
    }

    fn system_message_request(messages: Vec<super::super::types::Message>) -> MessagesRequest {
        let mut req = chunked_policy_test_request();
        req.tools = None;
        req.messages = messages;
        req
    }

    #[test]
    fn test_fold_system_messages_none_without_system() {
        let messages = vec![msg("user", serde_json::json!("hi"))];
        assert!(fold_system_messages(&messages).is_none());
    }

    /// history + current 依次展开为 (role, content)
    fn turns(result: &ConversionResult) -> Vec<(&'static str, String)> {
        let mut out: Vec<(&'static str, String)> = result
            .conversation_state
            .history
            .iter()
            .map(|m| match m {
                Message::User(u) => ("user", u.user_input_message.content.clone()),
                Message::Assistant(a) => {
                    ("assistant", a.assistant_response_message.content.clone())
                }
            })
            .collect();
        out.push((
            "user",
            result
                .conversation_state
                .current_message
                .user_input_message
                .content
                .clone(),
        ));
        out
    }

    const ENV_WRAPPED: &str = "<system-reminder>\nENV_CONTEXT\n</system-reminder>";

    #[test]
    fn test_trailing_system_message_goes_before_question() {
        // Claude Code 项目会话：[user, system]，system 为环境上下文
        let req = system_message_request(vec![
            msg("user", serde_json::json!("USER_QUESTION")),
            msg("system", serde_json::json!("ENV_CONTEXT")),
        ]);
        let result = convert_request(&req).unwrap();
        let t = turns(&result);
        let n = t.len();
        assert_eq!(t[n - 3], ("user", ENV_WRAPPED.to_string()));
        assert_eq!(t[n - 2], ("assistant", SYSTEM_CONTEXT_ACK.to_string()));
        assert_eq!(t[n - 1], ("user", "USER_QUESTION".to_string()));
    }

    #[test]
    fn test_system_message_after_later_question_goes_before_it_only() {
        let req = system_message_request(vec![
            msg("user", serde_json::json!("first")),
            msg("assistant", serde_json::json!("answer")),
            msg(
                "user",
                serde_json::json!([{"type": "text", "text": "second"}]),
            ),
            msg(
                "system",
                serde_json::json!([{"type": "text", "text": "ENV_CONTEXT"}]),
            ),
        ]);
        let result = convert_request(&req).unwrap();
        let t = turns(&result);
        let n = t.len();
        assert_eq!(
            &t[n - 5..],
            &[
                ("user", "first".to_string()),
                ("assistant", "answer".to_string()),
                ("user", ENV_WRAPPED.to_string()),
                ("assistant", SYSTEM_CONTEXT_ACK.to_string()),
                ("user", "second".to_string()),
            ]
        );
    }

    #[test]
    fn test_system_message_after_tool_result_stays_with_it() {
        let req = system_message_request(vec![
            msg("user", serde_json::json!("list files")),
            msg(
                "assistant",
                serde_json::json!([{"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}}]),
            ),
            msg(
                "user",
                serde_json::json!([{"type": "tool_result", "tool_use_id": "toolu_1", "content": "a.txt"}]),
            ),
            msg(
                "system",
                serde_json::json!([{"type": "text", "text": "HOOK_CONTEXT", "cache_control": {"type": "ephemeral"}}]),
            ),
        ]);
        let result = convert_request(&req).unwrap();
        let current = &result.conversation_state.current_message.user_input_message;
        assert_eq!(current.user_input_message_context.tool_results.len(), 1);
        assert!(
            current.content.contains("HOOK_CONTEXT"),
            "{}",
            current.content
        );
    }

    #[test]
    fn test_system_message_after_tool_use_question_is_appended() {
        // 提问前一条 assistant 发起了 tool_use（结果未发回）：不挪，追加到提问末尾
        let req = system_message_request(vec![
            msg("user", serde_json::json!("list files")),
            msg(
                "assistant",
                serde_json::json!([{"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}}]),
            ),
            msg("user", serde_json::json!("go on")),
            msg("system", serde_json::json!("ENV_CONTEXT")),
        ]);
        let result = convert_request(&req).unwrap();
        let t = turns(&result);
        assert!(t.iter().all(|(_, c)| c != SYSTEM_CONTEXT_ACK), "{t:?}");
        let last = &t.last().unwrap().1;
        assert!(
            last.starts_with("go on") && last.contains("ENV_CONTEXT"),
            "{last}"
        );
    }

    #[test]
    fn test_system_message_without_question_is_kept() {
        let req = system_message_request(vec![
            msg("system", serde_json::json!("LEADING_CONTEXT")),
            msg("user", serde_json::json!("first")),
            msg("assistant", serde_json::json!("answer")),
            msg("system", serde_json::json!("AFTER_ASSISTANT")),
            msg("user", serde_json::json!("second")),
            msg("system", serde_json::json!("")),
        ]);
        let result = convert_request(&req).unwrap();
        let t = turns(&result);
        let body = format!("{t:?}");
        // 开头的 system 没有可挪的提问 → 前置到下一条 user
        assert!(body.find("LEADING_CONTEXT").unwrap() < body.find("first").unwrap());
        // 跟在 assistant 后 → 前置到下一条 user
        let last = &t.last().unwrap().1;
        assert!(
            last.starts_with("<system-reminder>\nAFTER_ASSISTANT"),
            "{last}"
        );
        assert!(last.ends_with("second"), "{last}");
    }

    #[test]
    fn test_system_message_folding_keeps_prefix_stable() {
        // 第 2 轮在第 1 轮消息后追加 → 第 2 轮历史以第 1 轮发出的全部轮次开头，前缀缓存可命中
        let turn1 = vec![
            msg("user", serde_json::json!("q1")),
            msg("system", serde_json::json!("ENV")),
        ];
        let mut turn2 = turn1.clone();
        turn2.push(msg("assistant", serde_json::json!("a1")));
        turn2.push(msg("user", serde_json::json!("q2")));

        let t1 = turns(&convert_request(&system_message_request(turn1)).unwrap());
        let t2 = turns(&convert_request(&system_message_request(turn2)).unwrap());
        assert_eq!(&t2[..t1.len()], &t1[..]);
    }

    #[test]
    fn test_convert_request_replaces_bad_image_with_placeholder() {
        let req = MessagesRequest {
            model: "claude-sonnet-4-6".to_string(),
            max_tokens: 1024,
            messages: vec![super::super::types::Message {
                role: "user".to_string(),
                content: serde_json::json!([
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgoAAAANSUhEUgAA"}},
                    {"type": "text", "text": "看图"}
                ]),
            }],
            stream: true,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: None,
            output_config: None,
            metadata: None,
        };
        let result = convert_request(&req).unwrap();
        let user_input = &result.conversation_state.current_message.user_input_message;
        assert!(user_input.images.is_empty());
        assert!(user_input.content.contains("[图片已省略"));
        assert!(user_input.content.contains("看图"));
    }

    #[test]
    fn test_convert_request_promotes_tool_result_image_to_images() {
        let req = MessagesRequest {
            model: "claude-sonnet-4-6".to_string(),
            max_tokens: 1024,
            messages: vec![
                super::super::types::Message {
                    role: "user".to_string(),
                    content: serde_json::json!("读取这张图片"),
                },
                super::super::types::Message {
                    role: "assistant".to_string(),
                    content: serde_json::json!([{
                        "type": "tool_use",
                        "id": "call_read",
                        "name": "Read",
                        "input": {"file_path": "/tmp/a.jpeg"}
                    }]),
                },
                super::super::types::Message {
                    role: "user".to_string(),
                    content: serde_json::json!([{
                        "type": "tool_result",
                        "tool_use_id": "call_read",
                        "content": [
                            {
                                "type": "image",
                                "source": {"type": "base64", "media_type": "image/jpeg", "data": TEST_JPEG}
                            }
                        ]
                    }]),
                },
            ],
            stream: true,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: None,
            output_config: None,
            metadata: None,
        };

        let result = convert_request(&req).unwrap();
        let user_input = &result.conversation_state.current_message.user_input_message;
        // 图片应从 tool_result 提升到当前消息的 images
        assert_eq!(user_input.images.len(), 1);
        assert_eq!(user_input.images[0].format, "jpeg");
        assert_eq!(user_input.images[0].source.bytes, TEST_JPEG);
    }

    #[test]
    fn test_reconcile_tool_results_with_history() {
        use crate::kiro::model::requests::tool::ToolUseEntry;

        let mut assistant_msg = AssistantMessage::new(" ");
        assistant_msg = assistant_msg.with_tool_uses(vec![
            ToolUseEntry::new("call_a", "shell").with_input(serde_json::json!({})),
            ToolUseEntry::new("call_b", "read").with_input(serde_json::json!({})),
        ]);

        let mut user_partial = UserMessage::new(" ", "claude-sonnet-4.5");
        let mut ctx = UserInputMessageContext::new();
        ctx = ctx.with_tool_results(vec![ToolResult::success("call_a", "out-a")]);
        user_partial = user_partial.with_context(ctx);

        let mut history = vec![
            Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: assistant_msg,
            }),
            Message::User(HistoryUserMessage {
                user_input_message: user_partial,
            }),
            Message::Assistant(HistoryAssistantMessage::new("OK")),
        ];

        let mut pending = vec![ToolResult::success("call_b", "out-b")];
        reconcile_tool_results_with_history(&mut history, "claude-sonnet-4.5", &mut pending);

        assert!(pending.is_empty(), "call_b 应被移入历史");
        if let Message::User(user) = &history[1] {
            let results = &user
                .user_input_message
                .user_input_message_context
                .tool_results;
            assert_eq!(results.len(), 2);
            assert!(results.iter().any(|r| r.tool_use_id == "call_a"));
            assert!(results.iter().any(|r| r.tool_use_id == "call_b"));
        } else {
            panic!("history[1] 应为 user");
        }
    }

    #[test]
    fn test_validate_tool_pairing_duplicate_result() {
        use crate::kiro::model::requests::tool::ToolUseEntry;

        // 测试重复的 tool_result（历史中已配对，当前消息又发送了相同的 tool_result）
        let mut assistant_msg = AssistantMessage::new("I'll read the file.");
        assistant_msg = assistant_msg.with_tool_uses(vec![
            ToolUseEntry::new("tool-1", "read")
                .with_input(serde_json::json!({"path": "/test.txt"})),
        ]);

        // 历史中已有 tool_result
        let mut user_msg_with_result = UserMessage::new("", "claude-sonnet-4.5");
        let mut ctx = UserInputMessageContext::new();
        ctx = ctx.with_tool_results(vec![ToolResult::success("tool-1", "file content")]);
        user_msg_with_result = user_msg_with_result.with_context(ctx);

        let history = vec![
            Message::User(HistoryUserMessage::new(
                "Read the file",
                "claude-sonnet-4.5",
            )),
            Message::Assistant(HistoryAssistantMessage {
                assistant_response_message: assistant_msg,
            }),
            Message::User(HistoryUserMessage {
                user_input_message: user_msg_with_result,
            }),
            Message::Assistant(HistoryAssistantMessage::new("Done")),
        ];

        // 当前消息又发送了相同的 tool_result（重复）
        let tool_results = vec![ToolResult::success("tool-1", "file content again")];

        let (filtered, _) = validate_tool_pairing(&history, &tool_results);

        // 重复的 tool_result 应该被过滤掉
        assert!(filtered.is_empty(), "重复的 tool_result 应该被过滤");
    }

    #[test]
    fn test_convert_assistant_message_tool_use_only() {
        use super::super::types::Message as AnthropicMessage;

        // 测试仅包含 tool_use 的 assistant 消息（无 text 块）
        // Kiro API 要求 content 字段不能为空
        let msg = AnthropicMessage {
            role: "assistant".to_string(),
            content: serde_json::json!([
                {"type": "tool_use", "id": "toolu_01ABC", "name": "read_file", "input": {"path": "/test.txt"}}
            ]),
        };

        let result =
            convert_assistant_message(&msg, &mut HashMap::new(), None).expect("应该成功转换");

        // 验证 content 不为空（使用占位符）
        assert!(
            !result.assistant_response_message.content.is_empty(),
            "content 不应为空"
        );
        assert_eq!(
            result.assistant_response_message.content, " ",
            "仅 tool_use 时应使用 ' ' 占位符"
        );

        // 验证 tool_uses 被正确保留
        let tool_uses = result
            .assistant_response_message
            .tool_uses
            .expect("应该有 tool_uses");
        assert_eq!(tool_uses.len(), 1);
        assert_eq!(tool_uses[0].tool_use_id, "toolu_01ABC");
        assert_eq!(tool_uses[0].name, "read_file");
    }

    #[test]
    fn test_convert_assistant_message_with_text_and_tool_use() {
        use super::super::types::Message as AnthropicMessage;

        // 测试同时包含 text 和 tool_use 的 assistant 消息
        let msg = AnthropicMessage {
            role: "assistant".to_string(),
            content: serde_json::json!([
                {"type": "text", "text": "Let me read that file for you."},
                {"type": "tool_use", "id": "toolu_02XYZ", "name": "read_file", "input": {"path": "/data.json"}}
            ]),
        };

        let result =
            convert_assistant_message(&msg, &mut HashMap::new(), None).expect("应该成功转换");

        // 验证 content 使用原始文本（不是占位符）
        assert_eq!(
            result.assistant_response_message.content,
            "Let me read that file for you."
        );

        // 验证 tool_uses 被正确保留
        let tool_uses = result
            .assistant_response_message
            .tool_uses
            .expect("应该有 tool_uses");
        assert_eq!(tool_uses.len(), 1);
        assert_eq!(tool_uses[0].tool_use_id, "toolu_02XYZ");
    }

    #[test]
    fn test_merge_consecutive_assistant_messages() {
        // 测试连续 assistant 消息被正确合并（Issue #79）
        use super::super::types::Message as AnthropicMessage;

        let msg1 = AnthropicMessage {
            role: "assistant".to_string(),
            content: serde_json::json!([
                {"type": "thinking", "thinking": "Let me think about this..."},
                {"type": "text", "text": " "}
            ]),
        };

        let msg2 = AnthropicMessage {
            role: "assistant".to_string(),
            content: serde_json::json!([
                {"type": "thinking", "thinking": "I should read the file."},
                {"type": "text", "text": "Let me read that file."},
                {"type": "tool_use", "id": "toolu_01ABC", "name": "read_file", "input": {"path": "/test.txt"}}
            ]),
        };

        let messages: Vec<&AnthropicMessage> = vec![&msg1, &msg2];
        let result =
            merge_assistant_messages(&messages, &mut HashMap::new(), None).expect("合并应成功");

        let content = &result.assistant_response_message.content;
        assert!(content.contains("<thinking>"), "应包含 thinking 标签");
        assert!(
            content.contains("Let me read that file"),
            "应包含第二条消息的 text 内容"
        );

        let tool_uses = result
            .assistant_response_message
            .tool_uses
            .expect("应有 tool_uses");
        assert_eq!(tool_uses.len(), 1);
        assert_eq!(tool_uses[0].tool_use_id, "toolu_01ABC");
    }

    #[test]
    fn test_consecutive_assistant_with_tool_use_result_pairing() {
        // 测试 Issue #79 的完整场景
        use super::super::types::Message as AnthropicMessage;

        let req = MessagesRequest {
            model: "claude-sonnet-4-6".to_string(),
            max_tokens: 1024,
            messages: vec![
                AnthropicMessage {
                    role: "user".to_string(),
                    content: serde_json::json!("Read the config file"),
                },
                AnthropicMessage {
                    role: "assistant".to_string(),
                    content: serde_json::json!([
                        {"type": "thinking", "thinking": "I need to read the file..."},
                        {"type": "text", "text": " "}
                    ]),
                },
                AnthropicMessage {
                    role: "assistant".to_string(),
                    content: serde_json::json!([
                        {"type": "thinking", "thinking": "Let me read the config."},
                        {"type": "text", "text": "I'll read the config file for you."},
                        {"type": "tool_use", "id": "toolu_01XYZ", "name": "read_file", "input": {"path": "/config.json"}}
                    ]),
                },
                AnthropicMessage {
                    role: "user".to_string(),
                    content: serde_json::json!([
                        {"type": "tool_result", "tool_use_id": "toolu_01XYZ", "content": "{\"key\": \"value\"}"}
                    ]),
                },
            ],
            stream: false,
            system: None,
            tools: None,
            tool_choice: None,
            thinking: None,
            output_config: None,
            metadata: None,
        };

        let result = convert_request(&req);
        assert!(
            result.is_ok(),
            "连续 assistant 消息场景不应报错: {:?}",
            result.err()
        );

        let state = result.unwrap().conversation_state;
        let mut found_tool_use = false;
        for msg in &state.history {
            if let Message::Assistant(assistant_msg) = msg {
                if let Some(ref tool_uses) = assistant_msg.assistant_response_message.tool_uses {
                    if tool_uses.iter().any(|t| t.tool_use_id == "toolu_01XYZ") {
                        found_tool_use = true;
                        break;
                    }
                }
            }
        }
        assert!(found_tool_use, "合并后的 assistant 消息应包含 tool_use");
    }

    #[test]
    fn test_default_models_mapping_parity() {
        // 默认表应复现原 map_model 的全部映射（未调用 init_model_registry 时回退默认表）
        assert_eq!(
            map_model("claude-opus-4-8"),
            Some("claude-opus-4.8".to_string())
        );
        assert_eq!(
            map_model("claude-opus-5-5"),
            Some("claude-opus-5.5".to_string())
        );
        assert_eq!(
            map_model("claude-sonnet-5-5"),
            Some("claude-sonnet-5.5".to_string())
        );
        assert_eq!(
            map_model("claude-sonnet-4-6"),
            Some("claude-sonnet-4.6".to_string())
        );
        assert_eq!(
            map_model("claude-haiku-4-5-20251001"),
            Some("claude-haiku-4.5".to_string())
        );
        assert_eq!(
            map_model("gpt-5.6-terra"),
            Some("gpt-5.6-terra".to_string())
        );
        // 点号写法同样命中
        assert_eq!(
            map_model("claude-opus-5.5"),
            Some("claude-opus-5.5".to_string())
        );
        // 已移出默认表的旧模型不再命中
        assert_eq!(map_model("claude-opus-4-7"), None);
        // 不支持的模型返回 None
        assert_eq!(map_model("gpt-4"), None);
    }

    fn catalog(entries: &[(&str, Option<i32>, Option<i32>)]) -> Vec<CatalogModel> {
        entries
            .iter()
            .map(|&(id, out, input)| CatalogModel {
                model_id: id.to_string(),
                token_limits: Some(TokenLimits {
                    max_input_tokens: input,
                    max_output_tokens: out,
                }),
                additional_model_request_fields_schema: None,
            })
            .collect()
    }

    /// 只改目录里有的模型、只改上游给出的字段；kiroId 匹配忽略大小写
    #[test]
    fn test_correct_models_by_catalog() {
        let mut models = default_models();
        let sonnet = models
            .iter_mut()
            .find(|m| m.kiro_id == "claude-sonnet-5.5")
            .unwrap();
        sonnet.max_tokens = 128_000;
        // 手动写入错误值，不依赖内置默认表的取值
        let luna = models
            .iter_mut()
            .find(|m| m.kiro_id == "gpt-5.6-luna")
            .unwrap();
        luna.max_tokens = 128_000;
        luna.context_window = 1_000_000;
        let limits: HashMap<_, _> = [
            (
                "claude-sonnet-5.5".to_string(),
                (Some(64_000), Some(1_000_000)),
            ),
            ("gpt-5.6-luna".to_string(), (Some(64_000), Some(986_000))),
            // 只给了输出上限
            ("claude-haiku-4.5".to_string(), (Some(32_000), None)),
        ]
        .into_iter()
        .collect();
        let before = default_models();
        let changed = correct_models(&mut models, &limits);

        let get =
            |list: &[ModelDef], id: &str| list.iter().find(|m| m.kiro_id == id).cloned().unwrap();
        let sonnet = get(&models, "claude-sonnet-5.5");
        assert_eq!(sonnet.max_tokens, 64_000);
        assert_eq!(sonnet.context_window, 1_000_000);
        let luna = get(&models, "gpt-5.6-luna");
        assert_eq!(luna.max_tokens, 64_000);
        assert_eq!(luna.context_window, 986_000);
        let haiku = get(&models, "claude-haiku-4.5");
        assert_eq!(haiku.max_tokens, 32_000);
        assert_eq!(
            haiku.context_window,
            get(&before, "claude-haiku-4.5").context_window,
            "上游没给输入上限时保持原值"
        );
        // 目录里没有的模型不动
        let opus = get(&models, "claude-opus-4.8");
        assert_eq!(opus.max_tokens, get(&before, "claude-opus-4.8").max_tokens);
        // sonnet 改了 max_tokens；luna 至少改了 context_window；haiku 改了 max_tokens
        assert_eq!(changed, 3);

        // 再跑一次没有变化
        assert_eq!(correct_models(&mut models, &limits), 0);
    }

    /// 应用目录后热替换 models（Admin 保存），手写的错误上限会被重新校正
    #[test]
    fn test_apply_and_reapply_model_catalog() {
        let _lock = REGISTRY_TEST_LOCK.lock().unwrap();
        let mut wrong = default_models();
        for m in wrong.iter_mut() {
            m.max_tokens = 128_000;
        }
        set_model_registry_settings(ModelRegistrySettings {
            models: wrong.clone(),
            aliases: HashMap::new(),
        });
        apply_model_catalog(&catalog(&[
            ("auto", None, None),
            ("CLAUDE-OPUS-5.5", Some(64_000), Some(1_000_000)),
            ("gpt-5.6-sol", Some(64_000), Some(986_000)),
        ]));
        let find = |id: &str| {
            registered_models()
                .iter()
                .find(|m| m.kiro_id == id)
                .cloned()
                .unwrap()
        };
        assert_eq!(find("claude-opus-5.5").max_tokens, 64_000);
        assert_eq!(get_context_window_size("gpt-5.6-sol"), 986_000);

        // Admin 再次写入错误值后重新校正
        set_model_registry_settings(ModelRegistrySettings {
            models: wrong,
            aliases: HashMap::new(),
        });
        assert_eq!(find("claude-opus-5.5").max_tokens, 128_000);
        reapply_model_catalog();
        assert_eq!(find("claude-opus-5.5").max_tokens, 64_000);

        // 目录为空（全是 null 上限）不覆盖已保存的目录
        apply_model_catalog(&catalog(&[("auto", None, None)]));
        reapply_model_catalog();
        assert_eq!(find("claude-opus-5.5").max_tokens, 64_000);

        // 复原，避免影响其他测试
        *catalog_limits().write() = HashMap::new();
        set_model_registry_settings(ModelRegistrySettings {
            models: default_models(),
            aliases: HashMap::new(),
        });
    }

    #[test]
    fn test_default_models_context_window_parity() {
        // 1M 上下文模型
        assert_eq!(get_context_window_size("claude-opus-4-8"), 1_000_000);
        assert_eq!(get_context_window_size("claude-opus-5-5"), 1_000_000);
        assert_eq!(get_context_window_size("claude-sonnet-5-5"), 1_000_000);
        assert_eq!(get_context_window_size("claude-sonnet-4-6"), 1_000_000);
        // GPT 系列上游 maxInputTokens 为 986000
        assert_eq!(get_context_window_size("gpt-5.6-luna"), 986_000);
        // 200K 上下文模型
        assert_eq!(
            get_context_window_size("claude-haiku-4-5-20251001"),
            200_000
        );
        // 未知模型回退 200K
        assert_eq!(get_context_window_size("gpt-4"), 200_000);
    }

    #[test]
    fn test_match_model_def_respects_order() {
        // opus 各版本应按表顺序精确命中各自版本，互不串扰
        assert_eq!(
            map_model("claude-opus-5-5-thinking"),
            Some("claude-opus-5.5".to_string())
        );
        assert_eq!(
            map_model("claude-sonnet-5-5-thinking"),
            Some("claude-sonnet-5.5".to_string())
        );
        assert_eq!(
            map_model("claude-sonnet-4-6-thinking"),
            Some("claude-sonnet-4.6".to_string())
        );
        assert_eq!(
            map_model("claude-opus-4-8-thinking"),
            Some("claude-opus-4.8".to_string())
        );
    }

    // ===== sanitize_leaked_tool_calls 工具调用泄漏净化 =====

    #[test]
    fn test_sanitize_no_leak_passthrough() {
        // 不含 <invoke> 的普通文本原样返回
        let text = "这是一段正常回复，讨论了 tool_use 的实现。";
        let (out, changed) = sanitize_leaked_tool_calls(text);
        assert!(!changed);
        assert_eq!(out, text);
    }

    #[test]
    fn test_sanitize_pure_leak_with_count_prefix() {
        // 真实样本：整段只有 stray 前缀词 count + 一个 <invoke> 块
        let text = "count\n<invoke name=\"Edit\">\n<parameter name=\"old_string\">明日工作计划</parameter>\n<parameter name=\"file_path\">/tmp/a.md</parameter>\n<parameter name=\"new_string\">新计划</parameter>\n</invoke>";
        let (out, changed) = sanitize_leaked_tool_calls(text);
        assert!(changed);
        assert_eq!(out, "");
    }

    #[test]
    fn test_sanitize_prose_then_leak() {
        // 真实样本：正常散文 + \n\ncount\n<invoke>，散文要保留
        let text = "admin 模块编译通过。现在验证 SQL 不回归。\n\ncount\n<invoke name=\"Bash\">\n<parameter name=\"command\">mvn test</parameter>\n</invoke>";
        let (out, changed) = sanitize_leaked_tool_calls(text);
        assert!(changed);
        assert_eq!(out, "admin 模块编译通过。现在验证 SQL 不回归。");
    }

    #[test]
    fn test_sanitize_other_prefix_words() {
        // 前缀词不固定：core / county / card 都要能剥
        for prefix in ["core", "county", "card", "course", "court"] {
            let text = format!(
                "前置说明。\n\n{prefix}\n<invoke name=\"Bash\">\n<parameter name=\"command\">ls</parameter>\n</invoke>"
            );
            let (out, changed) = sanitize_leaked_tool_calls(&text);
            assert!(changed, "prefix={prefix} 应被净化");
            assert_eq!(out, "前置说明。", "prefix={prefix}");
        }
    }

    #[test]
    fn test_sanitize_no_prefix_word() {
        // 无 stray 前缀词，直接 <invoke>
        let text = "说明文字。\n<invoke name=\"Read\">\n<parameter name=\"file_path\">/a</parameter>\n</invoke>";
        let (out, changed) = sanitize_leaked_tool_calls(text);
        assert!(changed);
        assert_eq!(out, "说明文字。");
    }

    #[test]
    fn test_sanitize_multiple_invokes() {
        // 单块多个 <invoke>
        let text = "count\n<invoke name=\"Bash\">\n<parameter name=\"command\">a</parameter>\n</invoke>\n<invoke name=\"Bash\">\n<parameter name=\"command\">b</parameter>\n</invoke>";
        let (out, changed) = sanitize_leaked_tool_calls(text);
        assert!(changed);
        assert_eq!(out, "");
    }

    #[test]
    fn test_sanitize_paramless_invoke() {
        // 无参数变体：<invoke name="X">\n</invoke>
        let text = "准备退出计划模式。\n<invoke name=\"ExitPlanMode\">\n</invoke>";
        let (out, changed) = sanitize_leaked_tool_calls(text);
        assert!(changed);
        assert_eq!(out, "准备退出计划模式。");
    }

    #[test]
    fn test_sanitize_truncated_no_closing_tag() {
        // 截断变体：无 </invoke>，从 <invoke 剥到末尾
        let text = "开始写文件。\ncount\n<invoke name=\"Write\">\n<parameter name=\"content\">很长的内容被截断了……";
        let (out, changed) = sanitize_leaked_tool_calls(text);
        assert!(changed);
        assert_eq!(out, "开始写文件。");
    }

    #[test]
    fn test_sanitize_preserves_value_with_special_chars() {
        // 参数值里含 < > & 换行、shell 重定向，剥块不受影响，散文完整保留
        let text = "跑测试。\n\ncount\n<invoke name=\"Bash\">\n<parameter name=\"command\">mvn test 2>&1 | grep -E \"a<b\"</parameter>\n</invoke>";
        let (out, changed) = sanitize_leaked_tool_calls(text);
        assert!(changed);
        assert_eq!(out, "跑测试。");
    }

    #[test]
    fn test_sanitize_does_not_strip_long_prose_line_as_prefix() {
        // 前缀行不是短单词（含中文/空格/超长），不应被当 stray 前缀剥掉
        let text = "这一行是正常的中文说明，不该被当作前缀词\n<invoke name=\"Bash\">\n<parameter name=\"command\">ls</parameter>\n</invoke>";
        let (out, changed) = sanitize_leaked_tool_calls(text);
        assert!(changed);
        assert_eq!(out, "这一行是正常的中文说明，不该被当作前缀词");
    }

    #[test]
    fn test_convert_assistant_message_sanitizes_leak() {
        // 端到端：泄漏文本经 convert_assistant_message 后，content 里不含 <invoke>
        let msg = super::super::types::Message {
            role: "assistant".to_string(),
            content: serde_json::json!([
                {"type": "text", "text": "count\n<invoke name=\"Bash\">\n<parameter name=\"command\">ls</parameter>\n</invoke>"}
            ]),
        };
        let mut map = HashMap::new();
        let result = convert_assistant_message(&msg, &mut map, None).unwrap();
        let content = result.assistant_response_message.content;
        assert!(
            !content.contains("<invoke"),
            "净化后不应含 <invoke>，实际: {content:?}"
        );
    }

    // ==================== 结构化请求字段（additionalModelRequestFields） ====================

    fn native_request(model: &str, body: serde_json::Value) -> MessagesRequest {
        let mut v = serde_json::json!({
            "model": model,
            "max_tokens": 128000,
            "system": "You are helpful.",
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "high"},
            "messages": [{"role": "user", "content": "hi"}]
        });
        for (k, val) in body.as_object().unwrap() {
            v[k] = val.clone();
        }
        serde_json::from_value(v).unwrap()
    }

    fn install_opus55_spec() {
        set_model_registry_settings(ModelRegistrySettings {
            models: default_models(),
            aliases: HashMap::new(),
        });
        let schema: serde_json::Value = serde_json::from_str(r#"{"type": "object", "properties": {"thinking": {"type": "object", "properties": {"type": {"type": "string", "enum": ["adaptive"]}, "display": {"type": "string", "enum": ["summarized", "omitted"]}}, "required": ["type"]}, "output_config": {"type": "object", "properties": {"effort": {"type": "string", "enum": ["low", "medium", "high", "xhigh", "max"], "default": "medium"}}}, "max_tokens": {"type": "integer", "minimum": 1024, "maximum": 64000}}, "additionalProperties": false}"#).unwrap();
        let sonnet46: serde_json::Value = serde_json::from_str(r#"{"type": "object", "properties": {"thinking": {"type": "object", "properties": {"type": {"type": "string", "enum": ["adaptive", "disabled"]}}}, "output_config": {"type": "object", "properties": {"effort": {"type": "string", "enum": ["low", "medium", "high", "max"]}}}}}"#).unwrap();
        store_native_fields_specs(&[
            CatalogModel {
                model_id: "claude-opus-5.5".into(),
                token_limits: None,
                additional_model_request_fields_schema: Some(schema),
            },
            CatalogModel {
                model_id: "claude-sonnet-4.6".into(),
                token_limits: None,
                additional_model_request_fields_schema: Some(sonnet46),
            },
        ]);
    }

    #[test]
    fn test_pick_effort() {
        let all: Vec<String> = ["low", "medium", "high", "xhigh", "max"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let no_xhigh: Vec<String> = ["low", "medium", "high", "max"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(pick_effort("high", &all).as_deref(), Some("high"));
        assert_eq!(pick_effort("HIGH", &all).as_deref(), Some("high"));
        assert_eq!(pick_effort("xhigh", &no_xhigh).as_deref(), Some("high"));
        assert_eq!(pick_effort("minimal", &all).as_deref(), Some("low"));
        assert_eq!(pick_effort("bogus", &all), None);
    }

    #[test]
    fn test_upstream_signature_wrap_roundtrip() {
        let wrapped = wrap_upstream_signature("claude-opus-5.5", "EsYBabc");
        assert_eq!(
            unwrap_upstream_signature(&wrapped, "CLAUDE-OPUS-5.5"),
            Some("EsYBabc")
        );
        // 模型不一致不回放
        assert_eq!(unwrap_upstream_signature(&wrapped, "claude-sonnet-5"), None);
        // 本地签名（sha256 hex）不回放
        assert_eq!(
            unwrap_upstream_signature(&"a".repeat(64), "claude-opus-5.5"),
            None
        );
    }

    #[test]
    fn test_native_fields_request_and_fallback() {
        let _lock = REGISTRY_TEST_LOCK.lock().unwrap();
        install_opus55_spec();

        let req = native_request(
            "claude-opus-5-5",
            serde_json::json!({"output_config": {"effort": "xhigh"}}),
        );
        let result = convert_request(&req).unwrap();
        let fields = result.native_fields.clone().expect("应使用结构化字段");
        assert_eq!(fields["thinking"]["type"], "adaptive");
        assert_eq!(fields["thinking"]["display"], "summarized");
        assert_eq!(fields["output_config"]["effort"], "xhigh");
        // 128000 夹到 schema 上限
        assert_eq!(fields["max_tokens"], 64000);

        // 首选请求 system 不拼 thinking 标签；兜底请求拼
        let system_turn = |state: &ConversationState| match &state.history[0] {
            Message::User(u) => u.user_input_message.content.clone(),
            _ => panic!("首轮应为 system user 轮"),
        };
        assert!(!system_turn(&result.conversation_state).contains("<thinking_mode>"));
        let fallback = result.fallback_state.as_ref().expect("应备兜底请求");
        assert!(system_turn(fallback).contains("<thinking_mode>adaptive</thinking_mode>"));

        let bodies = result.into_bodies().unwrap();
        assert!(bodies.native());
        assert!(bodies.body.contains("\"additionalModelRequestFields\""));
        assert!(
            !bodies
                .fallback_body
                .as_deref()
                .unwrap()
                .contains("additionalModelRequestFields")
        );

        // display 透传客户端的 omitted
        let req = native_request(
            "claude-opus-5-5",
            serde_json::json!({"thinking": {"type": "adaptive", "display": "omitted"}}),
        );
        let fields = convert_request(&req).unwrap().native_fields.unwrap();
        assert_eq!(fields["thinking"]["display"], "omitted");

        // sonnet-4.6 没有 xhigh、没有 display / max_tokens
        let req = native_request(
            "claude-sonnet-4-6",
            serde_json::json!({"output_config": {"effort": "xhigh"}}),
        );
        let fields = convert_request(&req).unwrap().native_fields.unwrap();
        assert_eq!(fields["output_config"]["effort"], "high");
        assert!(fields["thinking"].get("display").is_none());
        assert!(fields.get("max_tokens").is_none());

        // 未启用 thinking：不带字段
        let mut req = native_request("claude-opus-5-5", serde_json::json!({}));
        req.thinking = None;
        let result = convert_request(&req).unwrap();
        assert!(result.native_fields.is_none());
        assert!(result.fallback_state.is_none());

        // 目录里没有 schema 的模型：照旧拼文本
        let req = native_request("claude-haiku-4-5", serde_json::json!({}));
        let result = convert_request(&req).unwrap();
        assert!(result.native_fields.is_none());
        assert!(system_turn(&result.conversation_state).contains("<thinking_mode>"));

        *native_fields_specs().write() = HashMap::new();
    }

    #[test]
    fn test_native_history_replays_only_upstream_signatures() {
        let _lock = REGISTRY_TEST_LOCK.lock().unwrap();
        install_opus55_spec();

        let upstream_sig = wrap_upstream_signature("claude-opus-5.5", "EsYBreal");
        let req = native_request(
            "claude-opus-5-5",
            serde_json::json!({"messages": [
                {"role": "user", "content": "q1"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "think-1", "signature": upstream_sig},
                    {"type": "text", "text": "a1"}
                ]},
                {"role": "user", "content": "q2"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "local", "signature": "a".repeat(64)},
                    {"type": "text", "text": "a2"}
                ]},
                {"role": "user", "content": "q3"}
            ]}),
        );
        let result = convert_request(&req).unwrap();
        let assistants: Vec<&AssistantMessage> = result
            .conversation_state
            .history
            .iter()
            .filter_map(|m| match m {
                Message::Assistant(a) => Some(&a.assistant_response_message),
                _ => None,
            })
            .collect();
        // [system ack, a1, a2]
        assert_eq!(assistants.len(), 3);
        let r1 = assistants[1].reasoning_content.as_ref().expect("a1 应回放");
        assert_eq!(r1.reasoning_text.text, "think-1");
        assert_eq!(r1.reasoning_text.signature, "EsYBreal");
        assert_eq!(assistants[1].content, "a1");
        // 本地签名：不回放，也不写回文本
        assert!(assistants[2].reasoning_content.is_none());
        assert_eq!(assistants[2].content, "a2");

        // 兜底请求：思考写回 <thinking> 文本，不带 reasoningContent
        let fallback = result.fallback_state.unwrap();
        let fb: Vec<&AssistantMessage> = fallback
            .history
            .iter()
            .filter_map(|m| match m {
                Message::Assistant(a) => Some(&a.assistant_response_message),
                _ => None,
            })
            .collect();
        assert!(fb.iter().all(|a| a.reasoning_content.is_none()));
        assert!(fb[1].content.starts_with("<thinking>think-1</thinking>"));

        *native_fields_specs().write() = HashMap::new();
    }
}
