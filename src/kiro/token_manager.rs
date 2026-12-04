//! Token 管理模块
//!
//! 负责 Token 过期检测和刷新，支持 Social 和 IdC 认证方式
//! 支持多凭据 (MultiTokenManager) 管理

use anyhow::bail;
use chrono::{DateTime, Duration, Utc};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as TokioMutex;

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration as StdDuration, Instant};

use crate::http_client::{ProxyConfig, build_client};
use crate::kiro::machine_id;
use crate::kiro::model::credentials::{Capability, KiroCredentials};
use crate::kiro::model::model_catalog::{CatalogModel, ListAvailableModelsResponse};
use crate::kiro::model::token_refresh::{
    IdcRefreshRequest, IdcRefreshResponse, RefreshRequest, RefreshResponse,
};
use crate::kiro::model::usage_limits::UsageLimitsResponse;
use crate::model::config::Config;

/// 检查 Token 是否在指定时间内过期
pub(crate) fn is_token_expiring_within(
    credentials: &KiroCredentials,
    minutes: i64,
) -> Option<bool> {
    credentials
        .expires_at
        .as_ref()
        .and_then(|expires_at| DateTime::parse_from_rfc3339(expires_at).ok())
        .map(|expires| expires <= Utc::now() + Duration::minutes(minutes))
}

/// 检查 Token 是否已过期（提前 5 分钟判断）
pub(crate) fn is_token_expired(credentials: &KiroCredentials) -> bool {
    is_token_expiring_within(credentials, 5).unwrap_or(true)
}

/// 检查 Token 是否即将过期（10分钟内）
pub(crate) fn is_token_expiring_soon(credentials: &KiroCredentials) -> bool {
    is_token_expiring_within(credentials, 10).unwrap_or(false)
}

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let result = hasher.finalize();
    format!("{:x}", result)
}

/// 生成 API Key 脱敏展示(前 4 + ... + 后 4,长度不足或非 ASCII 回退 ***)
fn mask_api_key(key: &str) -> String {
    if key.is_ascii() && key.len() > 16 {
        format!("{}...{}", &key[..4], &key[key.len() - 4..])
    } else {
        "***".to_string()
    }
}

/// 验证 refreshToken 的基本有效性
pub(crate) fn validate_refresh_token(credentials: &KiroCredentials) -> anyhow::Result<()> {
    let refresh_token = credentials
        .refresh_token
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("缺少 refreshToken"))?;

    if refresh_token.is_empty() {
        bail!("refreshToken 为空");
    }

    if refresh_token.len() < 100 || refresh_token.ends_with("...") || refresh_token.contains("...")
    {
        bail!(
            "refreshToken 已被截断（长度: {} 字符）。\n\
             这通常是 Kiro IDE 为了防止凭证被第三方工具使用而故意截断的。",
            refresh_token.len()
        );
    }

    Ok(())
}

/// Refresh Token 永久失效错误
///
/// 当服务端返回 400 + `invalid_grant` 时，表示 refreshToken 已被撤销或过期，
/// 不应重试，需立即禁用对应凭据。
#[derive(Debug)]
pub(crate) struct RefreshTokenInvalidError {
    pub message: String,
}

impl fmt::Display for RefreshTokenInvalidError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for RefreshTokenInvalidError {}

/// 凭据级 RPM 已达配置上限，本地拒绝放行（应对客户端返回 429）
#[derive(Debug, Clone)]
pub(crate) struct CredentialRpmExceeded {
    pub limit: u32,
    pub retry_after: StdDuration,
}

impl fmt::Display for CredentialRpmExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "凭据 RPM 已达上限（{} req/min），请在 {} 秒后重试",
            self.limit,
            self.retry_after.as_secs().max(1)
        )
    }
}

impl std::error::Error for CredentialRpmExceeded {}

/// RPM 占位策略（`acquire_context` 使用）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RpmChargeMode {
    /// 新请求或切换到新凭据：正常校验并占位
    Charge,
    /// 同一逻辑 API 请求的重试：已占位凭据不再重复计数
    Reuse(u64),
}

/// 刷新 Token
pub(crate) async fn refresh_token(
    credentials: &KiroCredentials,
    config: &Config,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<KiroCredentials> {
    // API Key 凭据不支持 Token 刷新：底层契约级拦截
    // 其他调用点（try_ensure_token / 活跃路径 / add_credential）在调用前已显式分流 API Key；
    // 仅 force_refresh_token_for 未分流，此处 bail 让错误自然传播为 400 BAD_REQUEST。
    if credentials.is_api_key_credential() {
        bail!("API Key 凭据不支持刷新 Token");
    }

    validate_refresh_token(credentials)?;

    // 根据 auth_method 选择刷新方式
    // 如果未指定 auth_method，根据是否有 clientId/clientSecret 自动判断
    let auth_method = credentials.auth_method.as_deref().unwrap_or_else(|| {
        if credentials.client_id.is_some() && credentials.client_secret.is_some() {
            "idc"
        } else {
            "social"
        }
    });

    if auth_method.eq_ignore_ascii_case("idc")
        || auth_method.eq_ignore_ascii_case("builder-id")
        || auth_method.eq_ignore_ascii_case("iam")
    {
        refresh_idc_token(credentials, config, proxy).await
    } else {
        refresh_social_token(credentials, config, proxy).await
    }
}

/// 刷新 Social Token
async fn refresh_social_token(
    credentials: &KiroCredentials,
    config: &Config,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<KiroCredentials> {
    tracing::info!("正在刷新 Social Token...");

    let refresh_token = credentials.refresh_token.as_ref().unwrap();
    // 优先级：凭据.auth_region > 凭据.region > config.auth_region > config.region
    let region = credentials.effective_auth_region(config);

    let refresh_url = format!("https://prod.{}.auth.desktop.kiro.dev/refreshToken", region);
    let refresh_domain = format!("prod.{}.auth.desktop.kiro.dev", region);
    let machine_id = machine_id::generate_from_credentials(credentials, config);
    let kiro_version = &config.kiro_version;

    let client = build_client(proxy, 60, config.tls_backend)?;
    let body = RefreshRequest {
        refresh_token: refresh_token.to_string(),
    };

    let response = client
        .post(&refresh_url)
        .header("Accept", "application/json, text/plain, */*")
        .header("Content-Type", "application/json")
        .header(
            "User-Agent",
            format!("KiroIDE-{}-{}", kiro_version, machine_id),
        )
        .header("Accept-Encoding", "gzip, compress, deflate, br")
        .header("host", &refresh_domain)
        .header("Connection", "close")
        .json(&body)
        .send()
        .await?;

    let status = response.status();
    if !status.is_success() {
        let body_text = response.text().await.unwrap_or_default();

        // 400 + invalid_grant + Invalid refresh token provided → refreshToken 永久失效
        if status.as_u16() == 400
            && body_text.contains("\"invalid_grant\"")
            && body_text.contains("Invalid refresh token provided")
        {
            return Err(RefreshTokenInvalidError {
                message: format!("Social refreshToken 已失效 (invalid_grant): {}", body_text),
            }
            .into());
        }

        let error_msg = match status.as_u16() {
            401 => "OAuth 凭证已过期或无效，需要重新认证",
            403 => "权限不足，无法刷新 Token",
            429 => "请求过于频繁，已被限流",
            500..=599 => "服务器错误，AWS OAuth 服务暂时不可用",
            _ => "Token 刷新失败",
        };
        bail!("{}: {} {}", error_msg, status, body_text);
    }

    let data: RefreshResponse = response.json().await?;

    let mut new_credentials = credentials.clone();
    new_credentials.access_token = Some(data.access_token);

    if let Some(new_refresh_token) = data.refresh_token {
        new_credentials.refresh_token = Some(new_refresh_token);
    }

    if let Some(profile_arn) = data.profile_arn {
        new_credentials.profile_arn = Some(profile_arn);
    }

    if let Some(expires_in) = data.expires_in {
        let expires_at = Utc::now() + Duration::seconds(expires_in);
        new_credentials.expires_at = Some(expires_at.to_rfc3339());
    }

    Ok(new_credentials)
}

/// 刷新 IdC Token (AWS SSO OIDC)
async fn refresh_idc_token(
    credentials: &KiroCredentials,
    config: &Config,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<KiroCredentials> {
    tracing::info!("正在刷新 IdC Token...");

    let refresh_token = credentials.refresh_token.as_ref().unwrap();
    let client_id = credentials
        .client_id
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("IdC 刷新需要 clientId"))?;
    let client_secret = credentials
        .client_secret
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("IdC 刷新需要 clientSecret"))?;

    // 优先级：凭据.auth_region > 凭据.region > config.auth_region > config.region
    let region = credentials.effective_auth_region(config);
    let refresh_url = format!("https://oidc.{}.amazonaws.com/token", region);
    let os_name = &config.system_version;
    let node_version = &config.node_version;

    let x_amz_user_agent = format!(
        "aws-sdk-js/{} KiroIDE",
        config.effective_sso_oidc_sdk_version()
    );
    let sso_oidc_ver = config.effective_sso_oidc_sdk_version();
    let user_agent = format!(
        "aws-sdk-js/{} ua/2.1 os/{} lang/js md/nodejs#{} api/sso-oidc#{} m/E KiroIDE",
        sso_oidc_ver, os_name, node_version, sso_oidc_ver
    );

    let client = build_client(proxy, 60, config.tls_backend)?;
    let body = IdcRefreshRequest {
        client_id: client_id.to_string(),
        client_secret: client_secret.to_string(),
        refresh_token: refresh_token.to_string(),
        grant_type: "refresh_token".to_string(),
    };

    let response = client
        .post(&refresh_url)
        .header("content-type", "application/json")
        .header("x-amz-user-agent", x_amz_user_agent)
        .header("user-agent", &user_agent)
        .header("host", format!("oidc.{}.amazonaws.com", region))
        .header("amz-sdk-invocation-id", uuid::Uuid::new_v4().to_string())
        .header("amz-sdk-request", "attempt=1; max=3")
        .header("Connection", "close")
        .json(&body)
        .send()
        .await?;

    let status = response.status();
    if !status.is_success() {
        let body_text = response.text().await.unwrap_or_default();

        // 400 + invalid_grant + Invalid refresh token provided → refreshToken 永久失效
        if status.as_u16() == 400
            && body_text.contains("\"invalid_grant\"")
            && body_text.contains("Invalid refresh token provided")
        {
            return Err(RefreshTokenInvalidError {
                message: format!("IdC refreshToken 已失效 (invalid_grant): {}", body_text),
            }
            .into());
        }

        let error_msg = match status.as_u16() {
            401 => "IdC 凭证已过期或无效，需要重新认证",
            403 => "权限不足，无法刷新 Token",
            429 => "请求过于频繁，已被限流",
            500..=599 => "服务器错误，AWS OIDC 服务暂时不可用",
            _ => "IdC Token 刷新失败",
        };
        bail!("{}: {} {}", error_msg, status, body_text);
    }

    let data: IdcRefreshResponse = response.json().await?;

    let mut new_credentials = credentials.clone();
    new_credentials.access_token = Some(data.access_token);

    if let Some(new_refresh_token) = data.refresh_token {
        new_credentials.refresh_token = Some(new_refresh_token);
    }

    if let Some(expires_in) = data.expires_in {
        let expires_at = Utc::now() + Duration::seconds(expires_in);
        new_credentials.expires_at = Some(expires_at.to_rfc3339());
    }

    // 同步更新 profile_arn（如果 IdC 响应中包含）
    if let Some(profile_arn) = data.profile_arn {
        new_credentials.profile_arn = Some(profile_arn);
    }

    Ok(new_credentials)
}

/// 获取使用额度信息
pub(crate) async fn get_usage_limits(
    credentials: &KiroCredentials,
    config: &Config,
    token: &str,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<UsageLimitsResponse> {
    tracing::debug!("正在获取使用额度信息...");

    // 优先级：凭据.api_region > config.api_region > config.region
    let region = credentials.effective_api_region(config);
    let host = format!("q.{}.amazonaws.com", region);
    let machine_id = machine_id::generate_from_credentials(credentials, config);
    let kiro_version = &config.kiro_version;
    let os_name = &config.system_version;
    let node_version = &config.node_version;

    // 构建 URL
    let mut url = format!(
        "https://{}/getUsageLimits?origin=AI_EDITOR&resourceType=AGENTIC_REQUEST",
        host
    );

    // profileArn 是可选的
    if let Some(profile_arn) = &credentials.profile_arn {
        url.push_str(&format!("&profileArn={}", urlencoding::encode(profile_arn)));
    }

    // 构建 User-Agent headers
    let runtime_ver = config.effective_runtime_sdk_version();
    let user_agent = format!(
        "aws-sdk-js/{} ua/2.1 os/{} lang/js md/nodejs#{} api/codewhispererruntime#{} m/N,E KiroIDE-{}-{}",
        runtime_ver, os_name, node_version, runtime_ver, kiro_version, machine_id
    );
    let amz_user_agent = format!(
        "aws-sdk-js/{} KiroIDE-{}-{}",
        runtime_ver, kiro_version, machine_id
    );

    let client = build_client(proxy, 60, config.tls_backend)?;

    let mut request = client
        .get(&url)
        .header("x-amz-user-agent", &amz_user_agent)
        .header("user-agent", &user_agent)
        .header("host", &host)
        .header("amz-sdk-invocation-id", uuid::Uuid::new_v4().to_string())
        .header("amz-sdk-request", "attempt=1; max=1")
        .header("Authorization", format!("Bearer {}", token))
        .header("Connection", "close");

    if credentials.is_api_key_credential() {
        request = request.header("TokenType", "API_KEY");
    }

    let response = request.send().await?;

    let status = response.status();
    if !status.is_success() {
        let body_text = response.text().await.unwrap_or_default();
        let error_msg = match status.as_u16() {
            401 => "认证失败，Token 无效或已过期",
            403 => "权限不足，无法获取使用额度",
            429 => "请求过于频繁，已被限流",
            500..=599 => "服务器错误，AWS 服务暂时不可用",
            _ => "获取使用额度失败",
        };
        bail!("{}: {} {}", error_msg, status, body_text);
    }

    let data: UsageLimitsResponse = response.json().await?;
    Ok(data)
}

/// 模型目录最多翻页次数（防止上游游标异常导致死循环）
const MODEL_CATALOG_MAX_PAGES: usize = 10;

/// 拉取上游模型目录（Kiro 管理接口 `List-Available-Models`）
///
/// 地址为 `https://management.<region>.kiro.dev/List-Available-Models`，region 取凭据的
/// api_region。该接口与 Kiro IDE / kiro-cli 列模型用的是同一个；`q.<region>.amazonaws.com`
/// 上的同名接口对 IdC 订阅返回 403，不能用。
pub(crate) async fn list_available_models(
    credentials: &KiroCredentials,
    config: &Config,
    token: &str,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<Vec<CatalogModel>> {
    let region = credentials.effective_api_region(config);
    let base = format!(
        "https://management.{}.kiro.dev/List-Available-Models",
        region
    );
    let client = build_client(proxy, 60, config.tls_backend)?;

    let mut models = Vec::new();
    let mut next: Option<String> = None;
    for page in 0..MODEL_CATALOG_MAX_PAGES {
        let mut url = format!("{}?origin=AI_EDITOR", base);
        if let Some(profile_arn) = &credentials.profile_arn {
            url.push_str(&format!("&profileArn={}", urlencoding::encode(profile_arn)));
        }
        if let Some(cursor) = &next {
            url.push_str(&format!("&nextToken={}", urlencoding::encode(cursor)));
        }
        tracing::debug!(region, page, "拉取上游模型目录");

        let mut request = client
            .get(&url)
            .header("Accept", "application/json")
            .header("Authorization", format!("Bearer {}", token))
            .header("Connection", "close");
        if credentials.is_api_key_credential() {
            request = request.header("TokenType", "API_KEY");
        }

        let response = request.send().await?;
        let status = response.status();
        if !status.is_success() {
            let body_text = response.text().await.unwrap_or_default();
            bail!("获取模型目录失败: {} {}", status, body_text);
        }
        let data: ListAvailableModelsResponse = response.json().await?;
        tracing::debug!(
            region,
            page,
            count = data.models.len(),
            has_next = data.next_token.is_some(),
            "模型目录分页返回"
        );
        models.extend(data.models);
        match data.next_token.filter(|t| !t.is_empty()) {
            Some(cursor) => next = Some(cursor),
            None => return Ok(models),
        }
    }
    tracing::warn!(
        pages = MODEL_CATALOG_MAX_PAGES,
        count = models.len(),
        "模型目录翻页达到上限，使用已拉到的部分"
    );
    Ok(models)
}

/// ListAvailableProfiles 接口返回的单个 Profile
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AvailableProfile {
    #[serde(default)]
    arn: Option<String>,
}

/// ListAvailableProfiles 接口响应体
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListAvailableProfilesResponse {
    #[serde(default)]
    profiles: Vec<AvailableProfile>,
}

/// 获取可用的 Profile（IdC 账号必需），返回 (arn, region)
///
/// IdC（Builder ID / IAM Identity Center）账号的 OAuth 刷新响应不包含 profileArn，
/// 需要调用 CodeWhisperer 的 `ListAvailableProfiles` 单独获取。
///
/// 该接口使用 AWS JSON 1.0 协议（POST `/`，`X-Amz-Target` 头分发），且仅部署在
/// `us-east-1` 与 `eu-central-1` 两个区域。这里依次查询这两个区域，返回第一个
/// 可用 Profile 的 ARN 及其所在区域（区域取自 ARN 的第 4 段）。
pub(crate) async fn list_available_profile(
    credentials: &KiroCredentials,
    config: &Config,
    token: &str,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<Option<(String, Option<String>)>> {
    // CodeWhisperer Profile 接口仅在以下区域可用
    const PROFILE_REGIONS: [&str; 2] = ["us-east-1", "eu-central-1"];

    let mut last_err: Option<anyhow::Error> = None;
    for region in PROFILE_REGIONS {
        match list_available_profile_in_region(credentials, config, token, proxy, region).await {
            Ok(Some(arn)) => {
                // 从 ARN 解析区域：arn:aws:codewhisperer:<region>:<acct>:profile/<id>
                let arn_region = arn
                    .split(':')
                    .nth(3)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                return Ok(Some((arn, arn_region)));
            }
            Ok(None) => {
                tracing::debug!("区域 {} 未返回可用 Profile", region);
            }
            Err(e) => {
                tracing::debug!("区域 {} 获取 Profile 失败: {}", region, e);
                last_err = Some(e);
            }
        }
    }

    match last_err {
        Some(e) => Err(e),
        None => Ok(None),
    }
}

/// 在指定区域调用 ListAvailableProfiles（AWS JSON 1.0 协议）
async fn list_available_profile_in_region(
    credentials: &KiroCredentials,
    config: &Config,
    token: &str,
    proxy: Option<&ProxyConfig>,
    region: &str,
) -> anyhow::Result<Option<String>> {
    tracing::debug!("正在获取可用 Profile（区域 {}）...", region);

    let host = format!("q.{}.amazonaws.com", region);
    let machine_id = machine_id::generate_from_credentials(credentials, config);
    let kiro_version = &config.kiro_version;
    let os_name = &config.system_version;
    let node_version = &config.node_version;

    let url = format!("https://{}/", host);

    let runtime_ver = config.effective_runtime_sdk_version();
    let user_agent = format!(
        "aws-sdk-js/{} ua/2.1 os/{} lang/js md/nodejs#{} api/codewhisperer#{} m/N,E KiroIDE-{}-{}",
        runtime_ver, os_name, node_version, runtime_ver, kiro_version, machine_id
    );
    let amz_user_agent = format!(
        "aws-sdk-js/{} KiroIDE-{}-{}",
        runtime_ver, kiro_version, machine_id
    );

    let client = build_client(proxy, 60, config.tls_backend)?;

    let mut request = client
        .post(&url)
        .header("content-type", "application/x-amz-json-1.0")
        .header(
            "x-amz-target",
            "AmazonCodeWhispererService.ListAvailableProfiles",
        )
        .header("x-amz-user-agent", &amz_user_agent)
        .header("user-agent", &user_agent)
        .header("host", &host)
        .header("amz-sdk-invocation-id", uuid::Uuid::new_v4().to_string())
        .header("amz-sdk-request", "attempt=1; max=1")
        .header("Authorization", format!("Bearer {}", token))
        .header("Connection", "close")
        // maxResults 可选，请求全部可用 Profile
        .body(r#"{"maxResults":10}"#);

    if credentials.is_api_key_credential() {
        request = request.header("TokenType", "API_KEY");
    }

    let response = request.send().await?;

    let status = response.status();
    if !status.is_success() {
        let body_text = response.text().await.unwrap_or_default();
        bail!("获取 Profile 列表失败: {} {}", status, body_text);
    }

    let data: ListAvailableProfilesResponse = response.json().await?;
    Ok(data.profiles.into_iter().find_map(|p| p.arn))
}

// ============================================================================
// 多凭据 Token 管理器
// ============================================================================

/// 单个凭据条目的状态
struct CredentialEntry {
    /// 凭据唯一 ID
    id: u64,
    /// 凭据信息
    credentials: KiroCredentials,
    /// API 调用连续失败次数
    failure_count: u32,
    /// Token 刷新连续失败次数
    refresh_failure_count: u32,
    /// 是否已禁用
    disabled: bool,
    /// 禁用原因（用于区分手动禁用 vs 自动禁用，便于自愈）
    disabled_reason: Option<DisabledReason>,
    /// API 调用成功次数
    success_count: u64,
    /// 最后一次 API 调用时间（RFC3339 格式）
    last_used_at: Option<String>,
    /// 按模型类别分别记录最近 60 秒内的请求时间戳（用于凭据级 RPM 节流，滑动窗口）
    request_times: ModelRequestTimes,
}

/// 模型类别，用于区分 Opus / Sonnet / Haiku 的独立 RPM 限制
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelClass {
    Opus,
    Sonnet,
    Haiku,
    /// 其他模型，使用通用 `credential_rpm`
    Other,
}

impl ModelClass {
    /// 根据模型名称推断类别
    fn from_model(model: Option<&str>) -> Self {
        match model {
            Some(m) => {
                let lower = m.to_lowercase();
                if lower.contains("opus") {
                    ModelClass::Opus
                } else if lower.contains("sonnet") {
                    ModelClass::Sonnet
                } else if lower.contains("haiku") {
                    ModelClass::Haiku
                } else {
                    ModelClass::Other
                }
            }
            None => ModelClass::Other,
        }
    }

    /// 取得该类别在配置中的有效 RPM 上限（Opus/Sonnet/Haiku 未配置时回退到通用值）
    fn effective_rpm(&self, config: &Config) -> u32 {
        match self {
            ModelClass::Opus => config.credential_rpm_opus.unwrap_or(config.credential_rpm),
            ModelClass::Sonnet => config
                .credential_rpm_sonnet
                .unwrap_or(config.credential_rpm),
            ModelClass::Haiku => config.credential_rpm_haiku.unwrap_or(config.credential_rpm),
            ModelClass::Other => config.credential_rpm,
        }
    }
}

/// 按模型类别维护的请求时间戳滑动窗口
#[derive(Default)]
struct ModelRequestTimes {
    opus: std::collections::VecDeque<Instant>,
    sonnet: std::collections::VecDeque<Instant>,
    haiku: std::collections::VecDeque<Instant>,
    other: std::collections::VecDeque<Instant>,
}

impl ModelRequestTimes {
    fn window_mut(&mut self, class: ModelClass) -> &mut std::collections::VecDeque<Instant> {
        match class {
            ModelClass::Opus => &mut self.opus,
            ModelClass::Sonnet => &mut self.sonnet,
            ModelClass::Haiku => &mut self.haiku,
            ModelClass::Other => &mut self.other,
        }
    }

    fn window(&self, class: ModelClass) -> &std::collections::VecDeque<Instant> {
        match class {
            ModelClass::Opus => &self.opus,
            ModelClass::Sonnet => &self.sonnet,
            ModelClass::Haiku => &self.haiku,
            ModelClass::Other => &self.other,
        }
    }
}

impl CredentialEntry {
    /// 清理指定类别滑动窗口中超过 60 秒的请求时间戳
    fn prune_request_times(&mut self, class: ModelClass, now: Instant) {
        let window = StdDuration::from_secs(60);
        let times = self.request_times.window_mut(class);
        while let Some(&front) = times.front() {
            if now.duration_since(front) >= window {
                times.pop_front();
            } else {
                break;
            }
        }
    }

    /// 判断该凭据在指定模型类别下是否已达到 RPM 上限（rpm 为 0 表示不限制）
    fn is_rpm_exceeded(&mut self, class: ModelClass, rpm: u32, now: Instant) -> bool {
        if rpm == 0 {
            return false;
        }
        self.prune_request_times(class, now);
        self.request_times.window_mut(class).len() as u32 >= rpm
    }

    /// 记录一次指定模型类别的请求（用于 RPM 滑动窗口统计）
    fn record_request(&mut self, class: ModelClass, now: Instant) {
        self.prune_request_times(class, now);
        self.request_times.window_mut(class).push_back(now);
    }

    /// 只读获取指定类别当前窗口内的请求数（调用前应已 prune）
    fn request_times_len(&self, class: ModelClass) -> usize {
        self.request_times.window(class).len()
    }

    /// 清理所有模型类别的滑动窗口，并返回各类别当前 60 秒窗口内的请求数。
    /// 用于 Admin API 暴露凭据级 RPM 实时占用情况。
    fn rpm_window_counts(&mut self, now: Instant) -> RpmWindowCounts {
        for class in [
            ModelClass::Opus,
            ModelClass::Sonnet,
            ModelClass::Haiku,
            ModelClass::Other,
        ] {
            self.prune_request_times(class, now);
        }
        RpmWindowCounts {
            opus: self.request_times_len(ModelClass::Opus) as u32,
            sonnet: self.request_times_len(ModelClass::Sonnet) as u32,
            haiku: self.request_times_len(ModelClass::Haiku) as u32,
            other: self.request_times_len(ModelClass::Other) as u32,
        }
    }
}

/// 禁用原因
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisabledReason {
    /// Admin API 手动禁用
    Manual,
    /// 连续失败达到阈值后自动禁用
    TooManyFailures,
    /// Token 刷新连续失败达到阈值后自动禁用
    TooManyRefreshFailures,
    /// 额度已用尽（如 MONTHLY_REQUEST_COUNT）
    QuotaExceeded,
    /// Refresh Token 永久失效（服务端返回 invalid_grant）
    InvalidRefreshToken,
    /// 凭据配置无效（如 authMethod=api_key 但缺少 kiroApiKey）
    InvalidConfig,
}

/// 统计数据持久化条目
#[derive(Serialize, Deserialize)]
struct StatsEntry {
    success_count: u64,
    last_used_at: Option<String>,
}

// ============================================================================
// Admin API 公开结构
// ============================================================================

/// 各模型类别当前 60 秒滑动窗口内的请求数（凭据级 RPM 实时占用）
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RpmWindowCounts {
    pub opus: u32,
    pub sonnet: u32,
    pub haiku: u32,
    pub other: u32,
}

/// 凭据级 RPM 状态：当前各类别窗口占用 + 生效的上限（0 表示该类别不限制）。
/// 暴露给 Admin API，便于判断 RPM 节流是否生效、是否需要调参。
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RpmStatus {
    /// 各类别当前 60 秒窗口内请求数
    pub counts: RpmWindowCounts,
    /// Opus 生效上限（0 = 不限制）
    pub limit_opus: u32,
    /// Sonnet 生效上限（0 = 不限制）
    pub limit_sonnet: u32,
    /// Haiku 生效上限（0 = 不限制）
    pub limit_haiku: u32,
    /// 其他模型生效上限（0 = 不限制）
    pub limit_other: u32,
}

/// 凭据条目快照（用于 Admin API 读取）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialEntrySnapshot {
    /// 凭据唯一 ID
    pub id: u64,
    /// 优先级
    pub priority: u32,
    /// 是否被禁用
    pub disabled: bool,
    /// 连续失败次数
    pub failure_count: u32,
    /// 认证方式
    pub auth_method: Option<String>,
    /// 是否有 Profile ARN
    pub has_profile_arn: bool,
    /// Token 过期时间
    pub expires_at: Option<String>,
    /// refreshToken 的 SHA-256 哈希（仅 OAuth 凭据，用于前端去重）
    pub refresh_token_hash: Option<String>,
    /// kiroApiKey 的 SHA-256 哈希（仅 API Key 凭据，用于前端去重）
    pub api_key_hash: Option<String>,
    /// kiroApiKey 的脱敏展示（仅 API Key 凭据，用于前端显示）
    pub masked_api_key: Option<String>,
    /// 用户邮箱（用于前端显示）
    pub email: Option<String>,
    /// 自定义备注名（用于前端显示，优先级高于 email）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// API 调用成功次数
    pub success_count: u64,
    /// 最后一次 API 调用时间（RFC3339 格式）
    pub last_used_at: Option<String>,
    /// 是否配置了凭据级代理
    pub has_proxy: bool,
    /// 代理 URL（用于前端展示）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_url: Option<String>,
    /// Token 刷新连续失败次数
    pub refresh_failure_count: u32,
    /// 禁用原因
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    /// 端点名称（未显式配置时返回 None，由 Admin 层回退到默认值）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// 凭据类型（kiro / anthropic / openai；透传凭据用于前端打标签）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// 透传上游 base URL（仅透传凭据，用于前端展示）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// 凭据级 RPM 实时状态（各类别窗口占用 + 生效上限）
    pub rpm: RpmStatus,
}

/// 凭据管理器状态快照
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagerSnapshot {
    /// 凭据条目列表
    pub entries: Vec<CredentialEntrySnapshot>,
    /// 当前活跃凭据 ID
    pub current_id: u64,
    /// 总凭据数量
    pub total: usize,
    /// 可用凭据数量
    pub available: usize,
}

/// 多凭据 Token 管理器
///
/// 支持多个凭据的管理，实现固定优先级 + 故障转移策略
/// 故障统计基于 API 调用结果，而非 Token 刷新结果
pub struct MultiTokenManager {
    /// 应用配置（`RwLock<Arc<...>>` 以支持运行时热替换：Admin API 修改后无需重启）。
    /// 读取时克隆 `Arc` 获得稳定快照，可安全跨 await 持有；写入时整体替换。
    config: RwLock<Arc<Config>>,
    proxy: Option<ProxyConfig>,
    /// 凭据条目列表
    entries: Mutex<Vec<CredentialEntry>>,
    /// 当前活动凭据 ID
    current_id: Mutex<u64>,
    /// 按凭据 ID 的 Token 刷新锁（不同凭据可并行刷新）
    refresh_locks: Mutex<HashMap<u64, Arc<TokioMutex<()>>>>,
    /// 凭据文件路径（用于回写）
    credentials_path: Option<PathBuf>,
    /// 是否为多凭据格式（数组格式才回写）
    is_multiple_format: bool,
    /// 负载均衡模式（运行时可修改）
    load_balancing_mode: Mutex<String>,
    /// round-robin 模式的轮转游标（单调递增，对可用凭据取模）
    round_robin_cursor: AtomicU64,
    /// round-robin 会话保持表：会话标识 → (绑定凭据 id, 最近命中时间)
    ///
    /// 同一会话固定落到同一凭据，避免交替路由破坏上游前缀缓存。
    /// 锁顺序：总是在持有 `entries` 锁之后获取，不可反向。
    session_affinity: Mutex<HashMap<String, (u64, Instant)>>,
    /// 各凭据最近一次查询到的剩余额度（credits），来自上游 getUsageLimits
    ///
    /// round-robin 新会话按剩余额度加权轮转，让各凭据大致同时用完。
    /// 由 `get_usage_limits_for`（Admin 查余额 / 后台定时刷新）写入。
    remaining_quota: Mutex<HashMap<u64, f64>>,
    /// 平滑加权轮转的当前权重状态（凭据 id → current weight）
    ///
    /// 锁顺序：总是在持有 `entries` 锁之后获取，不可反向。
    wrr_current: Mutex<HashMap<u64, f64>>,
    /// 最近一次统计持久化时间（用于 debounce）
    last_stats_save_at: Mutex<Option<Instant>>,
    /// 统计数据是否有未落盘更新
    stats_dirty: AtomicBool,
    /// 按模型展示名的全局 RPM 滑动窗口（跨所有凭据聚合，仅用于监控展示，
    /// 不参与限流决策；限流仍走凭据级四大类窗口）
    model_rpm_windows: Mutex<HashMap<String, std::collections::VecDeque<Instant>>>,
}

/// 每个凭据最大 API 调用失败次数
const MAX_FAILURES_PER_CREDENTIAL: u32 = 3;
/// 会话保持表超过该条目数时，在插入前清理一次过期条目（防止长期运行无限增长）
const SESSION_AFFINITY_PRUNE_THRESHOLD: usize = 256;

/// 会话标识的日志短形式：session UUID 前 8 个字符 + 首条消息指纹前 8 个字符
///
/// 会话标识形如 `{uuid}#{指纹}`，同一 Claude Code 进程的主对话与子 agent 共用 UUID、
/// 指纹不同，日志里需要两段都能区分。
fn short_session(key: &str) -> String {
    match key.split_once('#') {
        Some((sid, fp)) => format!(
            "{}#{}",
            sid.get(..8).unwrap_or(sid),
            fp.get(..8).unwrap_or(fp)
        ),
        None => key.get(..8).unwrap_or(key).to_string(),
    }
}
/// 统计数据持久化防抖间隔
const STATS_SAVE_DEBOUNCE: StdDuration = StdDuration::from_secs(30);

/// API 调用上下文
///
/// 绑定特定凭据的调用上下文，确保 token、credentials 和 id 的一致性
/// 用于解决并发调用时 current_id 竞态问题
#[derive(Clone)]
pub struct CallContext {
    /// 凭据 ID（用于 report_success/report_failure）
    pub id: u64,
    /// 凭据信息（用于构建请求头）
    pub credentials: KiroCredentials,
    /// 访问 Token
    pub token: String,
}

impl MultiTokenManager {
    /// 创建多凭据 Token 管理器
    ///
    /// # Arguments
    /// * `config` - 应用配置
    /// * `credentials` - 凭据列表
    /// * `proxy` - 可选的代理配置
    /// * `credentials_path` - 凭据文件路径（用于回写）
    /// * `is_multiple_format` - 是否为多凭据格式（数组格式才回写）
    pub fn new(
        config: Config,
        credentials: Vec<KiroCredentials>,
        proxy: Option<ProxyConfig>,
        credentials_path: Option<PathBuf>,
        is_multiple_format: bool,
    ) -> anyhow::Result<Self> {
        // 计算当前最大 ID，为没有 ID 的凭据分配新 ID
        let max_existing_id = credentials.iter().filter_map(|c| c.id).max().unwrap_or(0);
        let mut next_id = max_existing_id + 1;
        let mut has_new_ids = false;
        let mut has_new_machine_ids = false;
        let config_ref = &config;

        let entries: Vec<CredentialEntry> = credentials
            .into_iter()
            .map(|mut cred| {
                cred.canonicalize_auth_method();
                let id = cred.id.unwrap_or_else(|| {
                    let id = next_id;
                    next_id += 1;
                    cred.id = Some(id);
                    has_new_ids = true;
                    id
                });
                if cred.machine_id.is_none() {
                    cred.machine_id =
                        Some(machine_id::generate_from_credentials(&cred, config_ref));
                    has_new_machine_ids = true;
                }
                CredentialEntry {
                    id,
                    credentials: cred.clone(),
                    failure_count: 0,
                    refresh_failure_count: 0,
                    disabled: cred.disabled, // 从配置文件读取 disabled 状态
                    disabled_reason: if cred.disabled {
                        Some(DisabledReason::Manual)
                    } else {
                        None
                    },
                    success_count: 0,
                    last_used_at: None,
                    request_times: ModelRequestTimes::default(),
                }
            })
            .collect();

        // 校验 API Key 凭据配置完整性：authMethod=api_key 时必须提供 kiroApiKey
        let mut entries = entries;
        for entry in &mut entries {
            if entry.credentials.kiro_api_key.is_none()
                && entry
                    .credentials
                    .auth_method
                    .as_deref()
                    .map(|m| m.eq_ignore_ascii_case("api_key") || m.eq_ignore_ascii_case("apikey"))
                    .unwrap_or(false)
            {
                tracing::warn!(
                    "凭据 #{} 配置了 authMethod=api_key 但缺少 kiroApiKey 字段，已自动禁用",
                    entry.id
                );
                entry.disabled = true;
                entry.disabled_reason = Some(DisabledReason::InvalidConfig);
            }
        }

        // 检测重复 ID
        let mut seen_ids = std::collections::HashSet::new();
        let mut duplicate_ids = Vec::new();
        for entry in &entries {
            if !seen_ids.insert(entry.id) {
                duplicate_ids.push(entry.id);
            }
        }
        if !duplicate_ids.is_empty() {
            anyhow::bail!("检测到重复的凭据 ID: {:?}", duplicate_ids);
        }

        // 选择初始凭据：优先级最高（priority 最小）的可用凭据，无可用凭据时为 0
        let initial_id = entries
            .iter()
            .filter(|e| !e.disabled)
            .min_by_key(|e| e.credentials.priority)
            .map(|e| e.id)
            .unwrap_or(0);

        let load_balancing_mode = config.load_balancing_mode.clone();
        let manager = Self {
            config: RwLock::new(Arc::new(config)),
            proxy,
            entries: Mutex::new(entries),
            current_id: Mutex::new(initial_id),
            refresh_locks: Mutex::new(HashMap::new()),
            credentials_path,
            is_multiple_format,
            load_balancing_mode: Mutex::new(load_balancing_mode),
            round_robin_cursor: AtomicU64::new(0),
            session_affinity: Mutex::new(HashMap::new()),
            remaining_quota: Mutex::new(HashMap::new()),
            wrr_current: Mutex::new(HashMap::new()),
            last_stats_save_at: Mutex::new(None),
            stats_dirty: AtomicBool::new(false),
            model_rpm_windows: Mutex::new(HashMap::new()),
        };

        // 如果有新分配的 ID 或新生成的 machineId，立即持久化到配置文件
        if has_new_ids || has_new_machine_ids {
            if let Err(e) = manager.persist_credentials() {
                tracing::warn!("补全凭据 ID/machineId 后持久化失败: {}", e);
            } else {
                tracing::info!("已补全凭据 ID/machineId 并写回配置文件");
            }
        }

        // 加载持久化的统计数据（success_count, last_used_at）
        manager.load_stats();

        Ok(manager)
    }

    /// 获取当前配置的快照（克隆 `Arc`，廉价）。
    ///
    /// 返回 `Arc` 而非引用，因配置可被 [`replace_config`](Self::replace_config)
    /// 热替换；持有快照可保证单次调用期间配置一致，且能安全跨 await。
    pub fn config(&self) -> Arc<Config> {
        self.config.read().clone()
    }

    /// 运行时热替换配置（Admin API 修改后调用）。
    ///
    /// 立即对后续读取 `config()` 的逻辑生效（RPM 上限、版本信息、TLS 等）。
    /// 注意：`load_balancing_mode` 由独立的运行时字段维护，不受此方法影响；
    /// `host`/`port` 已在启动时绑定，热替换不会重新绑定监听地址。
    pub fn replace_config(&self, new_config: Config) {
        *self.config.write() = Arc::new(new_config);
    }

    /// 获取凭据总数
    pub fn total_count(&self) -> usize {
        self.entries.lock().len()
    }

    /// 获取可用凭据数量
    pub fn available_count(&self) -> usize {
        self.entries.lock().iter().filter(|e| !e.disabled).count()
    }

    /// 根据负载均衡模式选择下一个凭据
    ///
    /// - priority 模式：选择优先级最高（priority 最小）的可用凭据
    /// - balanced 模式：均衡选择可用凭据
    ///
    /// # 参数
    /// - `model`: 可选的模型名称，用于过滤支持该模型的凭据（如 opus 模型需要付费订阅）
    #[cfg(test)]
    fn select_next_credential(
        &self,
        model: Option<&str>,
        cap: Capability,
        passthrough_only: bool,
    ) -> Option<(u64, KiroCredentials)> {
        self.select_next_credential_for_session(model, cap, passthrough_only, None)
    }

    /// 同 [`select_next_credential`](Self::select_next_credential)，额外接收会话标识。
    ///
    /// round-robin 模式下若开启会话保持（`session_affinity_ttl_secs > 0`）且提供了 `session`：
    /// 会话已绑定且绑定凭据仍在候选集中 → 直接复用（不推进游标）；否则正常轮转并改绑。
    /// 其他模式忽略 `session`。
    fn select_next_credential_for_session(
        &self,
        model: Option<&str>,
        cap: Capability,
        passthrough_only: bool,
        session: Option<&str>,
    ) -> Option<(u64, KiroCredentials)> {
        let mut entries = self.entries.lock();

        // 检查是否是 opus 模型
        let is_opus = model
            .map(|m| m.to_lowercase().contains("opus"))
            .unwrap_or(false);

        // RPM 节流：按模型类别取有效上限，并清理对应类别的滑动窗口
        let class = ModelClass::from_model(model);
        let rpm = class.effective_rpm(&self.config());
        let now = Instant::now();
        if rpm > 0 {
            for e in entries.iter_mut() {
                e.prune_request_times(class, now);
            }
        }

        // 基础可用过滤（禁用状态 / 入站协议能力 / opus 订阅 / 仅透传）
        let base_available = |e: &&CredentialEntry| -> bool {
            if e.disabled {
                return false;
            }
            // 仅透传模式（Kiro 翻译失败时的 fallback）：排除 Kiro 凭据
            if passthrough_only && !e.credentials.is_passthrough() {
                return false;
            }
            // 凭据必须能服务当前入站协议（透传凭据按 kind 隔离）
            if !e.credentials.serves(cap) {
                return false;
            }
            // 如果是 opus 模型，需要检查订阅等级
            if is_opus && !e.credentials.supports_opus() {
                return false;
            }
            true
        };

        // 仅选择该模型类别下尚未达到 RPM 上限的凭据；全部打满时返回 None（由 acquire_context 回 429）。
        let available: Vec<&CredentialEntry> = entries
            .iter()
            .filter(|e| base_available(e))
            .filter(|e| rpm == 0 || (e.request_times_len(class) as u32) < rpm)
            .collect();

        if available.is_empty() {
            return None;
        }

        let mode = self.load_balancing_mode.lock().clone();
        let mode = mode.as_str();

        match mode {
            "balanced" => {
                // Least-Used 策略：选择成功次数最少的凭据
                // 平局时按优先级排序（数字越小优先级越高）
                let entry = available
                    .iter()
                    .min_by_key(|e| (e.success_count, e.credentials.priority))?;

                Some((entry.id, entry.credentials.clone()))
            }
            "round-robin" => {
                // 真·轮询：不看使用次数，在可用候选中按稳定顺序逐个轮转。
                // 先按 (priority, id) 排序保证候选顺序稳定（不受 entries 内部顺序/RPM 过滤抖动影响），
                // 再用单调递增的游标对候选数取模，确保连续请求依次落到不同凭据。
                let ttl_secs = self.config().session_affinity_ttl_secs;
                let session = session.filter(|_| ttl_secs > 0);

                // 会话保持：同一会话固定落到已绑定凭据，避免交替路由破坏上游前缀缓存
                if let Some(key) = session {
                    let ttl = StdDuration::from_secs(ttl_secs);
                    let mut affinity = self.session_affinity.lock();
                    match affinity.get(key).copied() {
                        Some((bound_id, last_seen)) if now.duration_since(last_seen) < ttl => {
                            if let Some(entry) = available.iter().find(|e| e.id == bound_id) {
                                affinity.insert(key.to_string(), (bound_id, now));
                                tracing::debug!(
                                    session = short_session(key),
                                    credential_id = bound_id,
                                    "round-robin 会话保持命中，复用已绑定凭据"
                                );
                                return Some((entry.id, entry.credentials.clone()));
                            }
                            tracing::info!(
                                session = short_session(key),
                                credential_id = bound_id,
                                "round-robin 会话绑定的凭据当前不可用（禁用/不支持该模型/RPM 打满），重新轮转并改绑"
                            );
                        }
                        Some((bound_id, _)) => {
                            tracing::debug!(
                                session = short_session(key),
                                credential_id = bound_id,
                                ttl_secs,
                                "round-robin 会话绑定已过期，重新轮转"
                            );
                        }
                        None => {}
                    }
                }

                let mut ordered: Vec<&CredentialEntry> = available.clone();
                ordered.sort_by_key(|e| (e.credentials.priority, e.id));
                let entry = if session.is_some() {
                    // 新会话：按剩余额度平滑加权轮转，剩余多的凭据分到更多新会话，
                    // 各凭据大致同时用完；交错分配，并发子 agent 不会扎堆到同一凭据
                    self.pick_weighted_by_remaining(&ordered)
                } else {
                    // 无会话请求：逐请求等权轮转
                    let n = ordered.len() as u64;
                    // fetch_add 返回旧值，对当前候选数取模得到本次索引
                    let idx =
                        (self.round_robin_cursor.fetch_add(1, Ordering::Relaxed) % n) as usize;
                    ordered[idx]
                };

                if let Some(key) = session {
                    let ttl = StdDuration::from_secs(ttl_secs);
                    let mut affinity = self.session_affinity.lock();
                    if affinity.len() >= SESSION_AFFINITY_PRUNE_THRESHOLD {
                        let before = affinity.len();
                        affinity.retain(|_, (_, last_seen)| now.duration_since(*last_seen) < ttl);
                        tracing::debug!(
                            before,
                            after = affinity.len(),
                            "清理过期的 round-robin 会话绑定"
                        );
                    }
                    affinity.insert(key.to_string(), (entry.id, now));
                    tracing::info!(
                        session = short_session(key),
                        credential_id = entry.id,
                        "round-robin 新会话绑定凭据"
                    );
                }

                Some((entry.id, entry.credentials.clone()))
            }
            _ => {
                // priority 模式（默认）：选择优先级最高的
                let entry = available.iter().min_by_key(|e| e.credentials.priority)?;
                Some((entry.id, entry.credentials.clone()))
            }
        }
    }

    /// 当所有基础可用凭据都已达到该模型类别的 RPM 上限时，返回距离最早一个请求
    /// 滑出 60 秒窗口的等待时长；只要有任一可用凭据尚有空位则返回 None（无需等待）。
    ///
    /// 仅基于「禁用状态 / opus 订阅」做基础可用过滤，与 `select_next_credential`
    /// 的过滤口径保持一致。无任何可用凭据时返回 None，把"全灭"交给后续报错逻辑处理。
    /// 统计基础可用凭据数（未禁用且满足 opus 订阅要求），与 `select_next_credential` 口径一致。
    fn count_base_available_credentials(
        &self,
        model: Option<&str>,
        cap: Capability,
        passthrough_only: bool,
    ) -> usize {
        let is_opus = model
            .map(|m| m.to_lowercase().contains("opus"))
            .unwrap_or(false);
        self.entries
            .lock()
            .iter()
            .filter(|e| {
                !e.disabled
                    && (!passthrough_only || e.credentials.is_passthrough())
                    && e.credentials.serves(cap)
                    && !(is_opus && !e.credentials.supports_opus())
            })
            .count()
    }

    /// 所有基础可用凭据均已达到 RPM 上限时，构造本地 429 错误。
    fn credential_rpm_exceeded_error(
        &self,
        model: Option<&str>,
        cap: Capability,
        passthrough_only: bool,
    ) -> CredentialRpmExceeded {
        let class = ModelClass::from_model(model);
        let limit = class.effective_rpm(&self.config());
        let retry_after = self
            .rpm_wait_for_slot(model, cap, passthrough_only, Instant::now())
            .unwrap_or_else(|| StdDuration::from_secs(60));
        CredentialRpmExceeded { limit, retry_after }
    }

    fn rpm_wait_for_slot(
        &self,
        model: Option<&str>,
        cap: Capability,
        passthrough_only: bool,
        now: Instant,
    ) -> Option<StdDuration> {
        let class = ModelClass::from_model(model);
        let rpm = class.effective_rpm(&self.config());
        if rpm == 0 {
            return None;
        }
        let is_opus = model
            .map(|m| m.to_lowercase().contains("opus"))
            .unwrap_or(false);

        let mut entries = self.entries.lock();
        let window = StdDuration::from_secs(60);
        let mut min_wait: Option<StdDuration> = None;
        let mut any_available = false;

        for e in entries.iter_mut() {
            if e.disabled
                || (passthrough_only && !e.credentials.is_passthrough())
                || !e.credentials.serves(cap)
                || (is_opus && !e.credentials.supports_opus())
            {
                continue;
            }
            any_available = true;
            e.prune_request_times(class, now);
            if (e.request_times_len(class) as u32) < rpm {
                // 该凭据尚有空位，无需等待
                return None;
            }
            // 已满：取窗口内最早一个时间戳，算出其滑出窗口所需时间
            if let Some(&front) = e.request_times.window(class).front() {
                let wait = window.saturating_sub(now.duration_since(front));
                min_wait = Some(min_wait.map_or(wait, |w| w.min(wait)));
            }
        }

        if any_available { min_wait } else { None }
    }

    /// Reuse 模式下优先选中已占位凭据（即使 RPM 窗口已满，不再重复计数）
    fn try_select_reserved_credential(
        &self,
        model: Option<&str>,
        reserved_id: u64,
    ) -> Option<(u64, KiroCredentials)> {
        let is_opus = model
            .map(|m| m.to_lowercase().contains("opus"))
            .unwrap_or(false);
        let entries = self.entries.lock();
        entries
            .iter()
            .find(|e| e.id == reserved_id && !e.disabled)
            .filter(|e| !is_opus || e.credentials.supports_opus())
            .map(|e| (e.id, e.credentials.clone()))
    }

    /// 获取指定凭据的刷新锁（同凭据串行，不同凭据并行）
    fn refresh_lock_for(&self, id: u64) -> Arc<TokioMutex<()>> {
        let mut locks = self.refresh_locks.lock();
        locks
            .entry(id)
            .or_insert_with(|| Arc::new(TokioMutex::new(())))
            .clone()
    }

    /// 获取 API 调用上下文
    ///
    /// 返回绑定了 id、credentials 和 token 的调用上下文
    /// 确保整个 API 调用过程中使用一致的凭据信息
    ///
    /// 如果 Token 过期或即将过期，会自动刷新
    /// Token 刷新失败会累计到当前凭据，达到阈值后禁用并切换
    ///
    /// # 参数
    /// - `model`: 可选的模型名称，用于过滤支持该模型的凭据（如 opus 模型需要付费订阅）
    /// - `cap`: 入站协议能力，用于按 kind 隔离透传凭据
    /// - `passthrough_only`: 仅选透传凭据（Kiro 翻译失败时的 fallback，排除 Kiro 凭据）
    /// - `rpm_mode`: RPM 占位策略；provider 重试同一凭据时传 `Reuse(id)` 避免重复占槽
    pub async fn acquire_context(
        &self,
        model: Option<&str>,
        cap: Capability,
        passthrough_only: bool,
        rpm_mode: RpmChargeMode,
    ) -> anyhow::Result<CallContext> {
        self.acquire_context_for_session(model, cap, passthrough_only, rpm_mode, None)
            .await
    }

    /// 同 [`acquire_context`](Self::acquire_context)，额外携带会话标识，
    /// 供 round-robin 模式做会话保持（同一会话固定落到同一凭据，保护上游前缀缓存）。
    pub async fn acquire_context_for_session(
        &self,
        model: Option<&str>,
        cap: Capability,
        passthrough_only: bool,
        rpm_mode: RpmChargeMode,
        session: Option<&str>,
    ) -> anyhow::Result<CallContext> {
        let total = self.total_count();
        let max_attempts = (total * MAX_FAILURES_PER_CREDENTIAL as usize).max(1);
        let mut attempt_count = 0;
        let mut rpm_charged_in_call: Option<u64> = None;

        loop {
            if attempt_count >= max_attempts {
                anyhow::bail!(
                    "所有凭据均无法获取有效 Token（可用: {}/{}）",
                    self.available_count(),
                    total
                );
            }

            // 凭据级 RPM 平滑：全部打满时可选等待（最多 credential_rpm_max_wait_ms），
            // 仍无空位则返回 CredentialRpmExceeded（客户端 429）。
            // Reuse 重试时不等待 RPM 空位：占位已在首次 acquire 完成
            let max_wait_ms = self.config().credential_rpm_max_wait_ms;
            if max_wait_ms > 0 && !matches!(rpm_mode, RpmChargeMode::Reuse(_)) {
                let now = Instant::now();
                if let Some(wait) = self.rpm_wait_for_slot(model, cap, passthrough_only, now) {
                    let wait = wait.min(StdDuration::from_millis(max_wait_ms));
                    if !wait.is_zero() {
                        tracing::info!(
                            model = model.unwrap_or("(none)"),
                            wait_ms = wait.as_millis() as u64,
                            "所有可用凭据已达 RPM 上限，等待后放行（凭据级 RPM 平滑生效）"
                        );
                        tokio::time::sleep(wait).await;
                    }
                }
            }

            let (id, credentials) = {
                // balanced / round-robin 模式：每次请求都重新选择，不固定 current_id
                // priority 模式：优先使用 current_id 指向的凭据
                let reselect_each_time = matches!(
                    self.load_balancing_mode.lock().as_str(),
                    "balanced" | "round-robin"
                );

                let reuse_hit = match rpm_mode {
                    RpmChargeMode::Reuse(reserved_id) => {
                        self.try_select_reserved_credential(model, reserved_id)
                    }
                    RpmChargeMode::Charge => None,
                };

                let current_hit = if reselect_each_time {
                    None
                } else {
                    let class = ModelClass::from_model(model);
                    let rpm = class.effective_rpm(&self.config());
                    let now = Instant::now();
                    let mut entries = self.entries.lock();
                    let current_id = *self.current_id.lock();
                    entries
                        .iter_mut()
                        .find(|e| e.id == current_id && !e.disabled)
                        // 当前凭据须能服务本次协议，且满足仅透传约束；否则触发下方分流选择
                        .filter(|e| {
                            e.credentials.serves(cap)
                                && (!passthrough_only || e.credentials.is_passthrough())
                        })
                        // 当前凭据达到该模型类别 RPM 上限时返回 None，触发下方分流选择
                        .and_then(|e| {
                            if e.is_rpm_exceeded(class, rpm, now) {
                                None
                            } else {
                                Some((e.id, e.credentials.clone()))
                            }
                        })
                };

                if let Some(hit) = reuse_hit {
                    hit
                } else if let Some(hit) = current_hit {
                    hit
                } else {
                    // 当前凭据不可用或 balanced 模式，根据负载均衡策略选择
                    let mut best = self.select_next_credential_for_session(
                        model,
                        cap,
                        passthrough_only,
                        session,
                    );

                    // 没有可用凭据：如果是"自动禁用导致全灭"，做一次类似重启的自愈
                    if best.is_none() {
                        let mut entries = self.entries.lock();
                        if entries.iter().any(|e| {
                            e.disabled && e.disabled_reason == Some(DisabledReason::TooManyFailures)
                        }) {
                            tracing::warn!(
                                "所有凭据均已被自动禁用，执行自愈：重置失败计数并重新启用（等价于重启）"
                            );
                            for e in entries.iter_mut() {
                                if e.disabled_reason == Some(DisabledReason::TooManyFailures) {
                                    e.disabled = false;
                                    e.disabled_reason = None;
                                    e.failure_count = 0;
                                }
                            }
                            drop(entries);
                            best = self.select_next_credential_for_session(
                                model,
                                cap,
                                passthrough_only,
                                session,
                            );
                        }
                    }

                    if let Some((new_id, new_creds)) = best {
                        // 更新 current_id
                        let mut current_id = self.current_id.lock();
                        *current_id = new_id;
                        (new_id, new_creds)
                    } else if self.count_base_available_credentials(model, cap, passthrough_only)
                        > 0
                    {
                        let class = ModelClass::from_model(model);
                        if class.effective_rpm(&self.config()) > 0 {
                            return Err(self
                                .credential_rpm_exceeded_error(model, cap, passthrough_only)
                                .into());
                        }
                        let entries = self.entries.lock();
                        let available = entries.iter().filter(|e| !e.disabled).count();
                        anyhow::bail!("所有凭据均已禁用（{}/{}）", available, total);
                    } else {
                        let entries = self.entries.lock();
                        // 注意：必须在 bail! 之前计算 available_count，
                        // 因为 available_count() 会尝试获取 entries 锁，
                        // 而此时我们已经持有该锁，会导致死锁
                        let available = entries.iter().filter(|e| !e.disabled).count();
                        anyhow::bail!("所有凭据均已禁用（{}/{}）", available, total);
                    }
                }
            };

            // 占位 RPM 槽位（在 Token 刷新前完成，减少并发穿透）
            let class = ModelClass::from_model(model);
            let rpm_limit = class.effective_rpm(&self.config());
            if rpm_limit > 0 {
                let now = Instant::now();
                let mut entries = self.entries.lock();
                if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                    let skip_charge = rpm_charged_in_call == Some(id)
                        || matches!(rpm_mode, RpmChargeMode::Reuse(r) if r == id);
                    if !skip_charge {
                        if entry.is_rpm_exceeded(class, rpm_limit, now) {
                            return Err(self
                                .credential_rpm_exceeded_error(model, cap, passthrough_only)
                                .into());
                        }
                        entry.record_request(class, now);
                        rpm_charged_in_call = Some(id);
                    }
                }
            }

            // 尝试获取/刷新 Token
            match self.try_ensure_token(id, &credentials).await {
                Ok(ctx) => {
                    // 记录一次模型级 RPM（用于监控展示，跨凭据聚合）
                    self.record_model_rpm(model, Instant::now());
                    return Ok(ctx);
                }
                Err(e) => {
                    // refreshToken 永久失效 → 立即禁用，不累计重试
                    let has_available = if e.downcast_ref::<RefreshTokenInvalidError>().is_some() {
                        tracing::warn!("凭据 #{} refreshToken 永久失效: {}", id, e);
                        self.report_refresh_token_invalid(id)
                    } else {
                        tracing::warn!("凭据 #{} Token 刷新失败: {}", id, e);
                        self.report_refresh_failure(id)
                    };
                    attempt_count += 1;
                    if !has_available {
                        anyhow::bail!("所有凭据均已禁用（0/{}）", total);
                    }
                }
            }
        }
    }

    /// 选择优先级最高的未禁用凭据作为当前凭据（内部方法）
    ///
    /// 纯粹按优先级选择，不排除当前凭据，用于优先级变更后立即生效
    fn select_highest_priority(&self) {
        let entries = self.entries.lock();
        let mut current_id = self.current_id.lock();

        // 选择优先级最高的未禁用凭据（不排除当前凭据）
        if let Some(best) = entries
            .iter()
            .filter(|e| !e.disabled)
            .min_by_key(|e| e.credentials.priority)
        {
            if best.id != *current_id {
                tracing::info!(
                    "优先级变更后切换凭据: #{} -> #{}（优先级 {}）",
                    *current_id,
                    best.id,
                    best.credentials.priority
                );
                *current_id = best.id;
            }
        }
    }

    /// 尝试使用指定凭据获取有效 Token
    ///
    /// 使用双重检查锁定模式，确保同一时间只有一个刷新操作
    ///
    /// # Arguments
    /// * `id` - 凭据 ID，用于更新正确的条目
    /// * `credentials` - 凭据信息
    async fn try_ensure_token(
        &self,
        id: u64,
        credentials: &KiroCredentials,
    ) -> anyhow::Result<CallContext> {
        // 透传凭据无 Kiro OAuth/刷新概念，token 由 provider 透传分支从 upstream_api_key 取；
        // 这里直接返回上下文（token 用 upstream_api_key 占位），不触发刷新。
        if credentials.is_passthrough() {
            return Ok(CallContext {
                id,
                credentials: credentials.clone(),
                token: credentials.upstream_api_key.clone().unwrap_or_default(),
            });
        }

        // API Key 凭据直接使用 kiro_api_key 作为 Bearer Token，无需刷新
        if credentials.is_api_key_credential() {
            let token = credentials
                .kiro_api_key
                .clone()
                .ok_or_else(|| anyhow::anyhow!("API Key 凭据缺少 kiroApiKey"))?;
            return Ok(CallContext {
                id,
                credentials: credentials.clone(),
                token,
            });
        }

        // 第一次检查（无锁）：快速判断是否需要刷新
        let needs_refresh = is_token_expired(credentials) || is_token_expiring_soon(credentials);

        let creds = if needs_refresh {
            // 获取刷新锁，确保同一时间只有一个刷新操作
            let refresh_lock = self.refresh_lock_for(id);
            let _guard = refresh_lock.lock().await;

            // 第二次检查：获取锁后重新读取凭据，因为其他请求可能已经完成刷新
            let current_creds = {
                let entries = self.entries.lock();
                entries
                    .iter()
                    .find(|e| e.id == id)
                    .map(|e| e.credentials.clone())
                    .ok_or_else(|| anyhow::anyhow!("凭据 #{} 不存在", id))?
            };

            if is_token_expired(&current_creds) || is_token_expiring_soon(&current_creds) {
                // 确实需要刷新
                let effective_proxy = current_creds.effective_proxy(self.proxy.as_ref());
                let new_creds =
                    refresh_token(&current_creds, &self.config(), effective_proxy.as_ref()).await?;

                if is_token_expired(&new_creds) {
                    anyhow::bail!("刷新后的 Token 仍然无效或已过期");
                }

                // 更新凭据
                {
                    let mut entries = self.entries.lock();
                    if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                        entry.credentials = new_creds.clone();
                    }
                }

                // 回写凭据到文件（仅多凭据格式），失败只记录警告
                if let Err(e) = self.persist_credentials() {
                    tracing::warn!("Token 刷新后持久化失败（不影响本次请求）: {}", e);
                }

                new_creds
            } else {
                // 其他请求已经完成刷新，直接使用新凭据
                tracing::debug!("Token 已被其他请求刷新，跳过刷新");
                current_creds
            }
        } else {
            credentials.clone()
        };

        let token = creds
            .access_token
            .clone()
            .ok_or_else(|| anyhow::anyhow!("没有可用的 accessToken"))?;

        {
            let mut entries = self.entries.lock();
            if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                entry.refresh_failure_count = 0;
            }
        }

        // IdC 账号的 OAuth 刷新响应不含 profileArn，但 generateAssistantResponse
        // 等接口要求必须携带。若缺失则通过 ListAvailableProfiles 获取并持久化。
        let creds = if creds.is_idc() && creds.profile_arn.is_none() {
            let effective_proxy = creds.effective_proxy(self.proxy.as_ref());
            match list_available_profile(&creds, &self.config(), &token, effective_proxy.as_ref())
                .await
            {
                Ok(Some((arn, arn_region))) => {
                    tracing::info!(
                        "IdC 凭据 #{} 自动获取 Profile ARN 成功（区域 {:?}）",
                        id,
                        arn_region.as_deref().unwrap_or("?")
                    );
                    let mut updated = creds.clone();
                    updated.profile_arn = Some(arn.clone());
                    // 同步 API 区域到 Profile 所在区域，确保后续请求命中正确端点
                    if let (None, Some(r)) = (&updated.api_region, &arn_region) {
                        updated.api_region = Some(r.clone());
                    }
                    {
                        let mut entries = self.entries.lock();
                        if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                            entry.credentials.profile_arn = updated.profile_arn.clone();
                            if entry.credentials.api_region.is_none() {
                                entry.credentials.api_region = updated.api_region.clone();
                            }
                        }
                    }
                    if let Err(e) = self.persist_credentials() {
                        tracing::warn!("Profile ARN 持久化失败（不影响本次请求）: {}", e);
                    }
                    updated
                }
                Ok(None) => {
                    tracing::warn!("IdC 凭据 #{} 未找到可用 Profile ARN", id);
                    creds
                }
                Err(e) => {
                    tracing::warn!("IdC 凭据 #{} 获取 Profile ARN 失败: {}", id, e);
                    creds
                }
            }
        } else {
            creds
        };

        Ok(CallContext {
            id,
            credentials: creds,
            token,
        })
    }

    /// 将凭据列表回写到源文件
    ///
    /// 仅在以下条件满足时回写：
    /// - 源文件是多凭据格式（数组）
    /// - credentials_path 已设置
    ///
    /// # Returns
    /// - `Ok(true)` - 成功写入文件
    /// - `Ok(false)` - 跳过写入（非多凭据格式或无路径配置）
    /// - `Err(_)` - 写入失败
    fn persist_credentials(&self) -> anyhow::Result<bool> {
        use anyhow::Context;

        // 仅多凭据格式才回写
        if !self.is_multiple_format {
            return Ok(false);
        }

        let path = match &self.credentials_path {
            Some(p) => p,
            None => return Ok(false),
        };

        // 收集所有凭据
        let credentials: Vec<KiroCredentials> = {
            let entries = self.entries.lock();
            entries
                .iter()
                .map(|e| {
                    let mut cred = e.credentials.clone();
                    cred.canonicalize_auth_method();
                    // 同步 disabled 状态到凭据对象
                    cred.disabled = e.disabled;
                    cred
                })
                .collect()
        };

        // 序列化为 pretty JSON
        let json = serde_json::to_string_pretty(&credentials).context("序列化凭据失败")?;

        // 写入文件（在 Tokio runtime 内使用 block_in_place 避免阻塞 worker）
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::block_in_place(|| std::fs::write(path, &json))
                .with_context(|| format!("回写凭据文件失败: {:?}", path))?;
        } else {
            std::fs::write(path, &json).with_context(|| format!("回写凭据文件失败: {:?}", path))?;
        }

        tracing::debug!("已回写凭据到文件: {:?}", path);
        Ok(true)
    }

    /// 记录一次某模型的调用到全局 RPM 滑动窗口（仅用于监控展示，不参与限流）。
    /// 以原始客户端模型名为键，归一化在 Admin 读取时统一处理。
    fn record_model_rpm(&self, model: Option<&str>, now: Instant) {
        let name = match model {
            Some(m) if !m.trim().is_empty() => m.trim().to_string(),
            _ => return,
        };
        let mut windows = self.model_rpm_windows.lock();
        let window = windows.entry(name).or_default();
        let cutoff = StdDuration::from_secs(60);
        while let Some(&front) = window.front() {
            if now.duration_since(front) >= cutoff {
                window.pop_front();
            } else {
                break;
            }
        }
        window.push_back(now);
    }

    /// 各模型当前 60 秒窗口内的调用数（原始模型名 → 计数），供监控展示。
    /// 读取时顺带清理过期时间戳并移除空窗口。
    pub fn model_rpm_snapshot(&self) -> HashMap<String, u32> {
        let now = Instant::now();
        let cutoff = StdDuration::from_secs(60);
        let mut windows = self.model_rpm_windows.lock();
        windows.retain(|_, w| {
            while let Some(&front) = w.front() {
                if now.duration_since(front) >= cutoff {
                    w.pop_front();
                } else {
                    break;
                }
            }
            !w.is_empty()
        });
        windows
            .iter()
            .map(|(k, w)| (k.clone(), w.len() as u32))
            .collect()
    }

    /// 获取缓存目录（凭据文件所在目录）
    pub fn cache_dir(&self) -> Option<PathBuf> {
        self.credentials_path
            .as_ref()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
    }

    /// 统计数据文件路径
    fn stats_path(&self) -> Option<PathBuf> {
        self.cache_dir().map(|d| d.join("kiro_stats.json"))
    }

    /// 从磁盘加载统计数据并应用到当前条目
    fn load_stats(&self) {
        let path = match self.stats_path() {
            Some(p) => p,
            None => return,
        };

        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => return, // 首次运行时文件不存在
        };

        let stats: HashMap<String, StatsEntry> = match serde_json::from_str(&content) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("解析统计缓存失败，将忽略: {}", e);
                return;
            }
        };

        let mut entries = self.entries.lock();
        for entry in entries.iter_mut() {
            if let Some(s) = stats.get(&entry.id.to_string()) {
                entry.success_count = s.success_count;
                entry.last_used_at = s.last_used_at.clone();
            }
        }
        *self.last_stats_save_at.lock() = Some(Instant::now());
        self.stats_dirty.store(false, Ordering::Relaxed);
        tracing::info!("已从缓存加载 {} 条统计数据", stats.len());
    }

    /// 将当前统计数据持久化到磁盘
    fn save_stats(&self) {
        let path = match self.stats_path() {
            Some(p) => p,
            None => return,
        };

        let stats: HashMap<String, StatsEntry> = {
            let entries = self.entries.lock();
            entries
                .iter()
                .map(|e| {
                    (
                        e.id.to_string(),
                        StatsEntry {
                            success_count: e.success_count,
                            last_used_at: e.last_used_at.clone(),
                        },
                    )
                })
                .collect()
        };

        match serde_json::to_string_pretty(&stats) {
            Ok(json) => {
                if let Err(e) = std::fs::write(&path, json) {
                    tracing::warn!("保存统计缓存失败: {}", e);
                } else {
                    *self.last_stats_save_at.lock() = Some(Instant::now());
                    self.stats_dirty.store(false, Ordering::Relaxed);
                }
            }
            Err(e) => tracing::warn!("序列化统计数据失败: {}", e),
        }
    }

    /// 标记统计数据已更新，并按 debounce 策略决定是否立即落盘
    fn save_stats_debounced(&self) {
        self.stats_dirty.store(true, Ordering::Relaxed);

        let should_flush = {
            let last = *self.last_stats_save_at.lock();
            match last {
                Some(last_saved_at) => last_saved_at.elapsed() >= STATS_SAVE_DEBOUNCE,
                None => true,
            }
        };

        if should_flush {
            self.save_stats();
        }
    }

    /// 报告指定凭据 API 调用成功
    ///
    /// 重置该凭据的失败计数
    ///
    /// # Arguments
    /// * `id` - 凭据 ID（来自 CallContext）
    pub fn report_success(&self, id: u64) {
        {
            let mut entries = self.entries.lock();
            if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                entry.failure_count = 0;
                entry.refresh_failure_count = 0;
                entry.success_count += 1;
                entry.last_used_at = Some(Utc::now().to_rfc3339());
                tracing::debug!(
                    "凭据 #{} API 调用成功（累计 {} 次）",
                    id,
                    entry.success_count
                );
            }
        }
        self.save_stats_debounced();
    }

    /// 报告指定凭据 API 调用失败
    ///
    /// 增加失败计数，达到阈值时禁用凭据并切换到优先级最高的可用凭据
    /// 返回是否还有可用凭据可以重试
    ///
    /// # Arguments
    /// * `id` - 凭据 ID（来自 CallContext）
    pub fn report_failure(&self, id: u64) -> bool {
        let result = {
            let mut entries = self.entries.lock();
            let mut current_id = self.current_id.lock();

            let entry = match entries.iter_mut().find(|e| e.id == id) {
                Some(e) => e,
                None => return entries.iter().any(|e| !e.disabled),
            };

            if entry.disabled {
                return entries.iter().any(|e| !e.disabled);
            }

            entry.failure_count += 1;
            entry.last_used_at = Some(Utc::now().to_rfc3339());
            let failure_count = entry.failure_count;

            tracing::warn!(
                "凭据 #{} API 调用失败（{}/{}）",
                id,
                failure_count,
                MAX_FAILURES_PER_CREDENTIAL
            );

            if failure_count >= MAX_FAILURES_PER_CREDENTIAL {
                entry.disabled = true;
                entry.disabled_reason = Some(DisabledReason::TooManyFailures);
                tracing::error!("凭据 #{} 已连续失败 {} 次，已被禁用", id, failure_count);

                // 切换到优先级最高的可用凭据
                if let Some(next) = entries
                    .iter()
                    .filter(|e| !e.disabled)
                    .min_by_key(|e| e.credentials.priority)
                {
                    *current_id = next.id;
                    tracing::info!(
                        "已切换到凭据 #{}（优先级 {}）",
                        next.id,
                        next.credentials.priority
                    );
                } else {
                    tracing::error!("所有凭据均已禁用！");
                }
            }

            entries.iter().any(|e| !e.disabled)
        };
        self.save_stats_debounced();
        result
    }

    /// 报告指定凭据额度已用尽
    ///
    /// 用于处理 402 Payment Required 且 reason 为 `MONTHLY_REQUEST_COUNT` 的场景：
    /// - 立即禁用该凭据（不等待连续失败阈值）
    /// - 切换到下一个可用凭据继续重试
    /// - 返回是否还有可用凭据
    pub fn report_quota_exhausted(&self, id: u64) -> bool {
        let result = {
            let mut entries = self.entries.lock();
            let mut current_id = self.current_id.lock();

            let entry = match entries.iter_mut().find(|e| e.id == id) {
                Some(e) => e,
                None => return entries.iter().any(|e| !e.disabled),
            };

            if entry.disabled {
                return entries.iter().any(|e| !e.disabled);
            }

            entry.disabled = true;
            entry.disabled_reason = Some(DisabledReason::QuotaExceeded);
            entry.last_used_at = Some(Utc::now().to_rfc3339());
            // 设为阈值，便于在管理面板中直观看到该凭据已不可用
            entry.failure_count = MAX_FAILURES_PER_CREDENTIAL;

            tracing::error!("凭据 #{} 额度已用尽（MONTHLY_REQUEST_COUNT），已被禁用", id);

            // 切换到优先级最高的可用凭据
            if let Some(next) = entries
                .iter()
                .filter(|e| !e.disabled)
                .min_by_key(|e| e.credentials.priority)
            {
                *current_id = next.id;
                tracing::info!(
                    "已切换到凭据 #{}（优先级 {}）",
                    next.id,
                    next.credentials.priority
                );
                true
            } else {
                tracing::error!("所有凭据均已禁用！");
                false
            }
        };
        self.save_stats_debounced();
        result
    }

    /// 报告指定凭据刷新 Token 失败。
    ///
    /// 连续刷新失败达到阈值后禁用凭据并切换，阈值内保持当前凭据不切换，
    /// 与 API 401/403 的累计失败策略保持一致。
    pub fn report_refresh_failure(&self, id: u64) -> bool {
        let result = {
            let mut entries = self.entries.lock();
            let mut current_id = self.current_id.lock();

            let entry = match entries.iter_mut().find(|e| e.id == id) {
                Some(e) => e,
                None => return entries.iter().any(|e| !e.disabled),
            };

            if entry.disabled {
                return entries.iter().any(|e| !e.disabled);
            }

            entry.last_used_at = Some(Utc::now().to_rfc3339());
            entry.refresh_failure_count += 1;
            let refresh_failure_count = entry.refresh_failure_count;

            tracing::warn!(
                "凭据 #{} Token 刷新失败（{}/{}）",
                id,
                refresh_failure_count,
                MAX_FAILURES_PER_CREDENTIAL
            );

            if refresh_failure_count < MAX_FAILURES_PER_CREDENTIAL {
                return entries.iter().any(|e| !e.disabled);
            }

            entry.disabled = true;
            entry.disabled_reason = Some(DisabledReason::TooManyRefreshFailures);

            tracing::error!(
                "凭据 #{} Token 已连续刷新失败 {} 次，已被禁用",
                id,
                refresh_failure_count
            );

            if let Some(next) = entries
                .iter()
                .filter(|e| !e.disabled)
                .min_by_key(|e| e.credentials.priority)
            {
                *current_id = next.id;
                tracing::info!(
                    "已切换到凭据 #{}（优先级 {}）",
                    next.id,
                    next.credentials.priority
                );
                true
            } else {
                tracing::error!("所有凭据均已禁用！");
                false
            }
        };
        self.save_stats_debounced();
        result
    }

    /// 报告指定凭据的 refreshToken 永久失效（invalid_grant）。
    ///
    /// 立即禁用凭据，不累计、不重试。
    /// 返回是否还有可用凭据。
    pub fn report_refresh_token_invalid(&self, id: u64) -> bool {
        let result = {
            let mut entries = self.entries.lock();
            let mut current_id = self.current_id.lock();

            let entry = match entries.iter_mut().find(|e| e.id == id) {
                Some(e) => e,
                None => return entries.iter().any(|e| !e.disabled),
            };

            if entry.disabled {
                return entries.iter().any(|e| !e.disabled);
            }

            entry.last_used_at = Some(Utc::now().to_rfc3339());
            entry.disabled = true;
            entry.disabled_reason = Some(DisabledReason::InvalidRefreshToken);

            tracing::error!(
                "凭据 #{} refreshToken 已失效 (invalid_grant)，已立即禁用",
                id
            );

            if let Some(next) = entries
                .iter()
                .filter(|e| !e.disabled)
                .min_by_key(|e| e.credentials.priority)
            {
                *current_id = next.id;
                tracing::info!(
                    "已切换到凭据 #{}（优先级 {}）",
                    next.id,
                    next.credentials.priority
                );
                true
            } else {
                tracing::error!("所有凭据均已禁用！");
                false
            }
        };
        self.save_stats_debounced();
        result
    }

    /// 切换到优先级最高的可用凭据
    ///
    /// 返回是否成功切换
    pub fn switch_to_next(&self) -> bool {
        let entries = self.entries.lock();
        let mut current_id = self.current_id.lock();

        // 选择优先级最高的未禁用凭据（排除当前凭据）
        if let Some(next) = entries
            .iter()
            .filter(|e| !e.disabled && e.id != *current_id)
            .min_by_key(|e| e.credentials.priority)
        {
            *current_id = next.id;
            tracing::info!(
                "已切换到凭据 #{}（优先级 {}）",
                next.id,
                next.credentials.priority
            );
            true
        } else {
            // 没有其他可用凭据，检查当前凭据是否可用
            entries.iter().any(|e| e.id == *current_id && !e.disabled)
        }
    }

    // ========================================================================
    // Admin API 方法
    // ========================================================================

    /// 获取管理器状态快照（用于 Admin API）
    pub fn snapshot(&self) -> ManagerSnapshot {
        let mut entries = self.entries.lock();
        let current_id = *self.current_id.lock();
        let available = entries.iter().filter(|e| !e.disabled).count();
        let total = entries.len();

        // 预先计算各类别生效上限（对所有凭据一致）
        let limit_opus = ModelClass::Opus.effective_rpm(&self.config());
        let limit_sonnet = ModelClass::Sonnet.effective_rpm(&self.config());
        let limit_haiku = ModelClass::Haiku.effective_rpm(&self.config());
        let limit_other = ModelClass::Other.effective_rpm(&self.config());
        let now = Instant::now();

        let snapshots: Vec<CredentialEntrySnapshot> = entries
            .iter_mut()
            .map(|e| {
                let rpm = RpmStatus {
                    counts: e.rpm_window_counts(now),
                    limit_opus,
                    limit_sonnet,
                    limit_haiku,
                    limit_other,
                };
                CredentialEntrySnapshot {
                    id: e.id,
                    priority: e.credentials.priority,
                    disabled: e.disabled,
                    failure_count: e.failure_count,
                    auth_method: if e.credentials.is_api_key_credential() {
                        Some("api_key".to_string())
                    } else {
                        e.credentials.auth_method.as_deref().map(|m| {
                            if m.eq_ignore_ascii_case("builder-id") || m.eq_ignore_ascii_case("iam")
                            {
                                "idc".to_string()
                            } else {
                                m.to_string()
                            }
                        })
                    },
                    has_profile_arn: e.credentials.profile_arn.is_some(),
                    expires_at: if e.credentials.is_api_key_credential() {
                        None // API Key 凭据本地不维护过期时间（服务端策略未知）
                    } else {
                        e.credentials.expires_at.clone()
                    },
                    refresh_token_hash: if e.credentials.is_api_key_credential() {
                        None
                    } else {
                        e.credentials.refresh_token.as_deref().map(sha256_hex)
                    },
                    api_key_hash: if e.credentials.is_api_key_credential() {
                        e.credentials.kiro_api_key.as_deref().map(sha256_hex)
                    } else {
                        None
                    },
                    masked_api_key: if e.credentials.is_api_key_credential() {
                        e.credentials.kiro_api_key.as_deref().map(mask_api_key)
                    } else {
                        None
                    },
                    email: e.credentials.email.clone(),
                    name: e.credentials.name.clone(),
                    success_count: e.success_count,
                    last_used_at: e.last_used_at.clone(),
                    has_proxy: e.credentials.proxy_url.is_some(),
                    proxy_url: e.credentials.proxy_url.clone(),
                    refresh_failure_count: e.refresh_failure_count,
                    disabled_reason: e.disabled_reason.map(|r| {
                        match r {
                            DisabledReason::Manual => "Manual",
                            DisabledReason::TooManyFailures => "TooManyFailures",
                            DisabledReason::TooManyRefreshFailures => "TooManyRefreshFailures",
                            DisabledReason::QuotaExceeded => "QuotaExceeded",
                            DisabledReason::InvalidRefreshToken => "InvalidRefreshToken",
                            DisabledReason::InvalidConfig => "InvalidConfig",
                        }
                        .to_string()
                    }),
                    endpoint: e.credentials.endpoint.clone(),
                    kind: e.credentials.kind.clone(),
                    base_url: e.credentials.base_url.clone(),
                    rpm,
                }
            })
            .collect();

        ManagerSnapshot {
            entries: snapshots,
            current_id,
            total,
            available,
        }
    }

    /// 设置凭据禁用状态（Admin API）
    pub fn set_disabled(&self, id: u64, disabled: bool) -> anyhow::Result<()> {
        {
            let mut entries = self.entries.lock();
            let entry = entries
                .iter_mut()
                .find(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;
            entry.disabled = disabled;
            if !disabled {
                // 启用时重置失败计数
                entry.failure_count = 0;
                entry.refresh_failure_count = 0;
                entry.disabled_reason = None;
            } else {
                entry.disabled_reason = Some(DisabledReason::Manual);
            }
        }
        // 持久化更改
        self.persist_credentials()?;
        Ok(())
    }

    /// 设置凭据优先级（Admin API）
    ///
    /// 修改优先级后会立即按新优先级重新选择当前凭据。
    /// 即使持久化失败，内存中的优先级和当前凭据选择也会生效。
    pub fn set_priority(&self, id: u64, priority: u32) -> anyhow::Result<()> {
        {
            let mut entries = self.entries.lock();
            let entry = entries
                .iter_mut()
                .find(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;
            entry.credentials.priority = priority;
        }
        // 立即按新优先级重新选择当前凭据（无论持久化是否成功）
        self.select_highest_priority();
        // 持久化更改
        self.persist_credentials()?;
        Ok(())
    }

    /// 设置凭据备注名（Admin API）。空字符串视为清除。
    pub fn set_name(&self, id: u64, name: Option<String>) -> anyhow::Result<()> {
        let normalized = name.and_then(|n| {
            let trimmed = n.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        });
        {
            let mut entries = self.entries.lock();
            let entry = entries
                .iter_mut()
                .find(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;
            entry.credentials.name = normalized;
        }
        self.persist_credentials()?;
        Ok(())
    }

    /// 重置凭据失败计数并重新启用（Admin API）
    pub fn reset_and_enable(&self, id: u64) -> anyhow::Result<()> {
        {
            let mut entries = self.entries.lock();
            let entry = entries
                .iter_mut()
                .find(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;
            if entry.disabled_reason == Some(DisabledReason::InvalidConfig) {
                anyhow::bail!("凭据 #{} 因配置无效被禁用，请修正配置后重启服务", id);
            }
            entry.failure_count = 0;
            entry.refresh_failure_count = 0;
            entry.disabled = false;
            entry.disabled_reason = None;
        }
        // 持久化更改
        self.persist_credentials()?;
        Ok(())
    }

    /// 确保指定凭据已具备有效 Token，并在需要时自动获取 Profile ARN（IdC 凭据）。
    ///
    /// 主要用于添加凭据后主动初始化，使 IdC 凭据在首次真正请求前即拥有 profileArn。
    pub async fn ensure_profile_arn_for(&self, id: u64) -> anyhow::Result<()> {
        let credentials = {
            let entries = self.entries.lock();
            entries
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.credentials.clone())
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?
        };
        // try_ensure_token 会在 IdC 凭据缺失 profileArn 时自动获取并持久化
        self.try_ensure_token(id, &credentials).await?;
        Ok(())
    }

    /// 获取指定凭据的使用额度（Admin API）
    /// 取指定凭据的有效 token（快过期时先刷新并持久化），返回 (token, 最新凭据)
    ///
    /// API Key 凭据直接返回 kiroApiKey。供额度查询、模型目录等管理类调用复用。
    async fn valid_token_for(&self, id: u64) -> anyhow::Result<(String, KiroCredentials)> {
        let credentials = {
            let entries = self.entries.lock();
            entries
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.credentials.clone())
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?
        };

        // API Key 凭据直接使用 kiro_api_key，无需刷新
        let token = if credentials.is_api_key_credential() {
            credentials
                .kiro_api_key
                .clone()
                .ok_or_else(|| anyhow::anyhow!("API Key 凭据缺少 kiroApiKey"))?
        } else {
            // 检查是否需要刷新 token
            let needs_refresh =
                is_token_expired(&credentials) || is_token_expiring_soon(&credentials);

            if needs_refresh {
                let refresh_lock = self.refresh_lock_for(id);
                let _guard = refresh_lock.lock().await;
                let current_creds = {
                    let entries = self.entries.lock();
                    entries
                        .iter()
                        .find(|e| e.id == id)
                        .map(|e| e.credentials.clone())
                        .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?
                };

                if is_token_expired(&current_creds) || is_token_expiring_soon(&current_creds) {
                    let effective_proxy = current_creds.effective_proxy(self.proxy.as_ref());
                    let new_creds =
                        refresh_token(&current_creds, &self.config(), effective_proxy.as_ref())
                            .await?;
                    {
                        let mut entries = self.entries.lock();
                        if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                            entry.credentials = new_creds.clone();
                        }
                    }
                    // 持久化失败只记录警告，不影响本次请求
                    if let Err(e) = self.persist_credentials() {
                        tracing::warn!("Token 刷新后持久化失败（不影响本次请求）: {}", e);
                    }
                    new_creds
                        .access_token
                        .ok_or_else(|| anyhow::anyhow!("刷新后无 access_token"))?
                } else {
                    current_creds
                        .access_token
                        .ok_or_else(|| anyhow::anyhow!("凭据无 access_token"))?
                }
            } else {
                credentials
                    .access_token
                    .ok_or_else(|| anyhow::anyhow!("凭据无 access_token"))?
            }
        };

        let credentials = {
            let entries = self.entries.lock();
            entries
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.credentials.clone())
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?
        };

        Ok((token, credentials))
    }

    pub async fn get_usage_limits_for(&self, id: u64) -> anyhow::Result<UsageLimitsResponse> {
        let (token, credentials) = self.valid_token_for(id).await?;

        let effective_proxy = credentials.effective_proxy(self.proxy.as_ref());
        let usage_limits = get_usage_limits(
            &credentials,
            &self.config(),
            &token,
            effective_proxy.as_ref(),
        )
        .await?;

        // 记录剩余额度，供 round-robin 新会话按剩余额度加权轮转
        let remaining = (usage_limits.usage_limit() - usage_limits.current_usage()).max(0.0);
        self.remaining_quota.lock().insert(id, remaining);
        tracing::debug!(
            credential_id = id,
            remaining,
            usage_limit = usage_limits.usage_limit(),
            current_usage = usage_limits.current_usage(),
            "更新凭据剩余额度（round-robin 新会话加权用）"
        );

        // 更新订阅等级到凭据（仅在发生变化时持久化）
        if let Some(subscription_title) = usage_limits.subscription_title() {
            let changed = {
                let mut entries = self.entries.lock();
                if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                    let old_title = entry.credentials.subscription_title.clone();
                    if old_title.as_deref() != Some(subscription_title) {
                        entry.credentials.subscription_title = Some(subscription_title.to_string());
                        tracing::info!(
                            "凭据 #{} 订阅等级已更新: {:?} -> {}",
                            id,
                            old_title,
                            subscription_title
                        );
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };

            if changed {
                if let Err(e) = self.persist_credentials() {
                    tracing::warn!("订阅等级更新后持久化失败（不影响本次请求）: {}", e);
                }
            }
        }

        Ok(usage_limits)
    }

    /// 在候选凭据中按剩余额度做平滑加权轮转（nginx smooth WRR），返回选中的凭据
    ///
    /// - 权重 = 最近一次查询到的剩余额度；未查到的凭据取已知凭据的平均值，全部未知时等权
    ///   （等权时退化为按 `ordered` 顺序依次轮转）
    /// - 平滑加权保证交错分配（如 3:2 → 2,3,2,3,2），连续的新会话不会扎堆到同一凭据
    /// - `ordered` 须已按 `(priority, id)` 排序，权重相同时取靠前者，保证结果稳定
    fn pick_weighted_by_remaining<'a>(
        &self,
        ordered: &[&'a CredentialEntry],
    ) -> &'a CredentialEntry {
        let quota = self.remaining_quota.lock();
        let known: Vec<f64> = ordered
            .iter()
            .filter_map(|e| quota.get(&e.id).copied())
            .collect();
        let fallback = if known.is_empty() {
            1.0
        } else {
            known.iter().sum::<f64>() / known.len() as f64
        };
        let mut weights: Vec<(u64, f64)> = ordered
            .iter()
            .map(|e| (e.id, quota.get(&e.id).copied().unwrap_or(fallback).max(0.0)))
            .collect();
        drop(quota);
        // 全部为 0（理论上额度耗尽的凭据会被禁用，不应出现）时退化为等权
        if weights.iter().all(|(_, w)| *w <= 0.0) {
            weights.iter_mut().for_each(|(_, w)| *w = 1.0);
        }
        let total: f64 = weights.iter().map(|(_, w)| *w).sum();

        let mut current = self.wrr_current.lock();
        // 清掉已不在候选中的凭据状态，避免其累积值在重新出现时造成突发
        current.retain(|id, _| weights.iter().any(|(wid, _)| wid == id));
        let mut best_idx = 0;
        let mut best_val = f64::NEG_INFINITY;
        for (i, (id, w)) in weights.iter().enumerate() {
            let c = current.entry(*id).or_insert(0.0);
            *c += *w;
            if *c > best_val {
                best_val = *c;
                best_idx = i;
            }
        }
        let picked = weights[best_idx].0;
        if let Some(c) = current.get_mut(&picked) {
            *c -= total;
        }
        tracing::debug!(
            weights = ?weights,
            picked,
            "round-robin 新会话按剩余额度加权轮转"
        );
        ordered[best_idx]
    }

    /// 用指定凭据拉取上游模型目录（token 快过期时先刷新）
    pub async fn list_models_for(&self, id: u64) -> anyhow::Result<Vec<CatalogModel>> {
        let (token, credentials) = self.valid_token_for(id).await?;
        let effective_proxy = credentials.effective_proxy(self.proxy.as_ref());
        list_available_models(
            &credentials,
            &self.config(),
            &token,
            effective_proxy.as_ref(),
        )
        .await
    }

    /// 启动后台任务：拉取上游模型目录，校正模型表的 maxTokens / contextWindow
    ///
    /// 启动 5 秒后首次拉取，之后每 6 小时一次。依次尝试可用的 Kiro 凭据，
    /// 第一个成功的为准（同账号凭据目录相同）；全部失败只记日志，沿用当前模型表。
    /// 校正只改内存中的模型表，不回写 config.json。
    pub fn spawn_model_catalog_refresher(self: &Arc<Self>) {
        const FIRST_DELAY: StdDuration = StdDuration::from_secs(5);
        const INTERVAL: StdDuration = StdDuration::from_secs(6 * 3600);
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(FIRST_DELAY).await;
            loop {
                let Some(manager) = weak.upgrade() else {
                    tracing::debug!("MultiTokenManager 已释放，停止模型目录刷新任务");
                    return;
                };
                manager.refresh_model_catalog_once().await;
                drop(manager);
                tokio::time::sleep(INTERVAL).await;
            }
        });
    }

    /// 拉取一次模型目录并应用到全局模型表
    async fn refresh_model_catalog_once(&self) {
        let ids: Vec<u64> = self
            .entries
            .lock()
            .iter()
            .filter(|e| !e.disabled && !e.credentials.is_passthrough())
            .map(|e| e.id)
            .collect();
        if ids.is_empty() {
            tracing::debug!("没有可用的 Kiro 凭据，跳过模型目录校正");
            return;
        }
        for id in ids {
            match self.list_models_for(id).await {
                Ok(catalog) => {
                    tracing::info!(
                        credential_id = id,
                        count = catalog.len(),
                        "已拉取上游模型目录"
                    );
                    crate::anthropic::apply_model_catalog(&catalog);
                    if let Err(e) = self.persist_model_catalog_corrections() {
                        tracing::warn!(
                            "模型目录校正写回 config.json 失败（内存中已生效）: {:#}",
                            e
                        );
                    }
                    return;
                }
                Err(e) => {
                    tracing::warn!(
                        credential_id = id,
                        "拉取上游模型目录失败，尝试下一个凭据: {}",
                        e
                    );
                }
            }
        }
        tracing::warn!("所有凭据均未能拉取模型目录，沿用当前模型表的 maxTokens / contextWindow");
    }

    /// 启动后台任务：定时刷新各 Kiro 凭据的剩余额度（供 round-robin 新会话加权）
    ///
    /// 仅在 round-robin 模式且开启会话保持时刷新，其他情况空转不请求上游。
    /// 启动 30 秒后首次刷新，之后每 10 分钟一次；单个凭据失败只记日志。
    pub fn spawn_remaining_quota_refresher(self: &Arc<Self>) {
        const FIRST_DELAY: StdDuration = StdDuration::from_secs(30);
        const INTERVAL: StdDuration = StdDuration::from_secs(600);
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(FIRST_DELAY).await;
            loop {
                let Some(manager) = weak.upgrade() else {
                    tracing::debug!("MultiTokenManager 已释放，停止剩余额度刷新任务");
                    return;
                };
                let enabled = manager.load_balancing_mode.lock().as_str() == "round-robin"
                    && manager.config().session_affinity_ttl_secs > 0;
                if enabled {
                    let ids: Vec<u64> = manager
                        .entries
                        .lock()
                        .iter()
                        .filter(|e| !e.disabled && !e.credentials.is_passthrough())
                        .map(|e| e.id)
                        .collect();
                    tracing::debug!(credentials = ?ids, "定时刷新凭据剩余额度");
                    for id in ids {
                        if let Err(e) = manager.get_usage_limits_for(id).await {
                            tracing::warn!(
                                credential_id = id,
                                "定时刷新剩余额度失败（沿用上次值）: {}",
                                e
                            );
                        }
                    }
                }
                drop(manager);
                tokio::time::sleep(INTERVAL).await;
            }
        });
    }

    /// 是否存在未禁用的、能服务指定协议的透传凭据
    ///
    /// 用于 handler 在 Kiro 翻译失败（如透传专用模型名不在 Kiro 表）时判断能否 fallback 到透传。
    pub fn has_passthrough_credential(&self, cap: Capability) -> bool {
        self.entries
            .lock()
            .iter()
            .any(|e| !e.disabled && e.credentials.is_passthrough() && e.credentials.serves(cap))
    }

    /// 判断指定凭据是否为透传凭据（Admin API 余额分派用）
    pub fn is_passthrough_credential(&self, id: u64) -> bool {
        self.entries
            .lock()
            .iter()
            .find(|e| e.id == id)
            .map(|e| e.credentials.is_passthrough())
            .unwrap_or(false)
    }

    /// 克隆全部凭据（含敏感字段，供 Admin 导出使用），按 `(priority, id)` 排序
    pub fn credentials_for_export(&self) -> Vec<(u64, KiroCredentials)> {
        let mut list: Vec<(u64, KiroCredentials)> = self
            .entries
            .lock()
            .iter()
            .map(|e| (e.id, e.credentials.clone()))
            .collect();
        list.sort_by_key(|(id, c)| (c.priority, *id));
        list
    }

    /// 获取透传凭据的余额（Admin API）
    ///
    /// 请求上游的 `GET {base_url}/v1/usage`，
    /// 用透传凭据自己的 `upstream_api_key` 作 Bearer。单位为 USD。
    pub async fn get_passthrough_usage_for(
        &self,
        id: u64,
    ) -> anyhow::Result<crate::kiro::model::usage_limits::PassthroughUsageResponse> {
        let credentials = {
            let entries = self.entries.lock();
            entries
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.credentials.clone())
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?
        };

        if !credentials.is_passthrough() {
            anyhow::bail!("凭据 #{} 非透传凭据，不支持 /v1/usage 余额查询", id);
        }

        let base_url = credentials
            .base_url
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("透传凭据缺少 baseUrl"))?;
        let api_key = credentials
            .upstream_api_key
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("透传凭据缺少 upstreamApiKey"))?;

        let url = format!("{}/v1/usage", base_url.trim_end_matches('/'));
        let effective_proxy = credentials.effective_proxy(self.proxy.as_ref());
        let client = build_client(effective_proxy.as_ref(), 30, self.config().tls_backend)?;

        let response = client
            .get(&url)
            .header("Authorization", format!("Bearer {}", api_key))
            .header("Connection", "close")
            .send()
            .await?;

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!("获取透传余额失败: {} {}", status, body);
        }

        let data: crate::kiro::model::usage_limits::PassthroughUsageResponse =
            response.json().await?;
        Ok(data)
    }

    /// 添加新凭据（Admin API）
    ///
    /// # 流程
    /// 1. 验证凭据基本字段（API Key: kiroApiKey 不为空; OAuth: refreshToken 不为空）
    /// 2. 基于 kiroApiKey 或 refreshToken 的 SHA-256 哈希检测重复
    /// 3. OAuth: 尝试刷新 Token 验证凭据有效性; API Key: 跳过
    /// 4. 分配新 ID（当前最大 ID + 1）
    /// 5. 添加到 entries 列表
    /// 6. 持久化到配置文件
    ///
    /// # 返回
    /// - `Ok(u64)` - 新凭据 ID
    /// - `Err(_)` - 验证失败或添加失败
    pub async fn add_credential(&self, new_cred: KiroCredentials) -> anyhow::Result<u64> {
        // 透传凭据：无 Kiro OAuth/刷新概念，独立校验（baseUrl + upstreamApiKey）与去重（按 upstreamApiKey）
        if new_cred.is_passthrough() {
            return self.add_passthrough_credential(new_cred).await;
        }

        // 1. 基本验证
        if new_cred.is_api_key_credential() {
            let api_key = new_cred
                .kiro_api_key
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("API Key 凭据缺少 kiroApiKey"))?;
            if api_key.is_empty() {
                anyhow::bail!("kiroApiKey 为空");
            }
        } else {
            validate_refresh_token(&new_cred)?;
        }

        // 2. 基于哈希检测重复
        if new_cred.is_api_key_credential() {
            let new_api_key = new_cred
                .kiro_api_key
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("缺少 kiroApiKey"))?;
            let new_api_key_hash = sha256_hex(new_api_key);
            let duplicate_exists = {
                let entries = self.entries.lock();
                entries.iter().any(|entry| {
                    entry
                        .credentials
                        .kiro_api_key
                        .as_deref()
                        .map(sha256_hex)
                        .as_deref()
                        == Some(new_api_key_hash.as_str())
                })
            };
            if duplicate_exists {
                anyhow::bail!("凭据已存在（kiroApiKey 重复）");
            }
        } else {
            let new_refresh_token = new_cred
                .refresh_token
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("缺少 refreshToken"))?;
            let new_refresh_token_hash = sha256_hex(new_refresh_token);
            let duplicate_exists = {
                let entries = self.entries.lock();
                entries.iter().any(|entry| {
                    entry
                        .credentials
                        .refresh_token
                        .as_deref()
                        .map(sha256_hex)
                        .as_deref()
                        == Some(new_refresh_token_hash.as_str())
                })
            };
            if duplicate_exists {
                anyhow::bail!("凭据已存在（refreshToken 重复）");
            }
        }

        // 3. 验证凭据有效性（API Key 无需网络刷新）
        let mut validated_cred = if new_cred.is_api_key_credential() {
            new_cred.clone()
        } else {
            let effective_proxy = new_cred.effective_proxy(self.proxy.as_ref());
            refresh_token(&new_cred, &self.config(), effective_proxy.as_ref()).await?
        };

        // 4. 分配新 ID
        let new_id = {
            let entries = self.entries.lock();
            entries.iter().map(|e| e.id).max().unwrap_or(0) + 1
        };

        // 5. 设置 ID 并保留用户输入的元数据
        validated_cred.id = Some(new_id);
        validated_cred.priority = new_cred.priority;
        validated_cred.auth_method = new_cred.auth_method.map(|m| {
            if m.eq_ignore_ascii_case("builder-id") || m.eq_ignore_ascii_case("iam") {
                "idc".to_string()
            } else {
                m
            }
        });
        validated_cred.client_id = new_cred.client_id;
        validated_cred.client_secret = new_cred.client_secret;
        validated_cred.region = new_cred.region;
        validated_cred.auth_region = new_cred.auth_region;
        validated_cred.api_region = new_cred.api_region;
        validated_cred.machine_id = new_cred.machine_id;
        validated_cred.email = new_cred.email;
        validated_cred.proxy_url = new_cred.proxy_url;
        validated_cred.proxy_username = new_cred.proxy_username;
        validated_cred.proxy_password = new_cred.proxy_password;
        validated_cred.kiro_api_key = new_cred.kiro_api_key;

        {
            let mut entries = self.entries.lock();
            entries.push(CredentialEntry {
                id: new_id,
                credentials: validated_cred,
                failure_count: 0,
                refresh_failure_count: 0,
                disabled: false,
                disabled_reason: None,
                success_count: 0,
                last_used_at: None,
                request_times: ModelRequestTimes::default(),
            });
        }

        // 6. 持久化
        self.persist_credentials()?;

        tracing::info!("成功添加凭据 #{}", new_id);
        Ok(new_id)
    }

    /// 添加透传凭据（Admin API）
    ///
    /// 透传凭据无 Kiro OAuth/刷新概念：
    /// - 校验 baseUrl + upstreamApiKey 非空
    /// - 去重按 upstreamApiKey 哈希
    /// - 不做 token 刷新验证
    async fn add_passthrough_credential(&self, new_cred: KiroCredentials) -> anyhow::Result<u64> {
        let base_url = new_cred.base_url.as_deref().unwrap_or("");
        let api_key = new_cred.upstream_api_key.as_deref().unwrap_or("");
        if base_url.is_empty() || api_key.is_empty() {
            anyhow::bail!("透传凭据必须提供 baseUrl 和 upstreamApiKey");
        }

        // 去重：同一 upstreamApiKey 视为重复
        let new_hash = sha256_hex(api_key);
        {
            let entries = self.entries.lock();
            let dup = entries.iter().any(|e| {
                e.credentials
                    .upstream_api_key
                    .as_deref()
                    .map(sha256_hex)
                    .as_deref()
                    == Some(new_hash.as_str())
            });
            if dup {
                anyhow::bail!("凭据已存在（upstreamApiKey 重复）");
            }
        }

        let new_id = {
            let entries = self.entries.lock();
            entries.iter().map(|e| e.id).max().unwrap_or(0) + 1
        };

        let mut cred = new_cred;
        cred.id = Some(new_id);

        {
            let mut entries = self.entries.lock();
            entries.push(CredentialEntry {
                id: new_id,
                credentials: cred,
                failure_count: 0,
                refresh_failure_count: 0,
                disabled: false,
                disabled_reason: None,
                success_count: 0,
                last_used_at: None,
                request_times: ModelRequestTimes::default(),
            });
        }

        self.persist_credentials()?;
        tracing::info!("成功添加透传凭据 #{}", new_id);
        Ok(new_id)
    }

    /// 删除凭据（Admin API）
    ///
    /// # 前置条件
    /// - 凭据必须已禁用（disabled = true）
    ///
    /// # 行为
    /// 1. 验证凭据存在
    /// 2. 验证凭据已禁用
    /// 3. 从 entries 移除
    /// 4. 如果删除的是当前凭据，切换到优先级最高的可用凭据
    /// 5. 如果删除后没有凭据，将 current_id 重置为 0
    /// 6. 持久化到文件
    ///
    /// # 返回
    /// - `Ok(())` - 删除成功
    /// - `Err(_)` - 凭据不存在、未禁用或持久化失败
    pub fn delete_credential(&self, id: u64) -> anyhow::Result<()> {
        let was_current = {
            let mut entries = self.entries.lock();

            // 查找凭据
            let entry = entries
                .iter()
                .find(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;

            // 检查是否已禁用
            if !entry.disabled {
                anyhow::bail!("只能删除已禁用的凭据（请先禁用凭据 #{}）", id);
            }

            // 记录是否是当前凭据
            let current_id = *self.current_id.lock();
            let was_current = current_id == id;

            // 删除凭据
            entries.retain(|e| e.id != id);

            was_current
        };

        // 如果删除的是当前凭据，切换到优先级最高的可用凭据
        if was_current {
            self.select_highest_priority();
        }

        // 如果删除后没有任何凭据，将 current_id 重置为 0（与初始化行为保持一致）
        {
            let entries = self.entries.lock();
            if entries.is_empty() {
                let mut current_id = self.current_id.lock();
                *current_id = 0;
                tracing::info!("所有凭据已删除，current_id 已重置为 0");
            }
        }

        // 持久化更改
        self.persist_credentials()?;

        self.refresh_locks.lock().remove(&id);

        // 立即回写统计数据，清除已删除凭据的残留条目
        self.save_stats();

        tracing::info!("已删除凭据 #{}", id);
        Ok(())
    }

    /// 强制刷新指定凭据的 Token（Admin API）
    ///
    /// 无条件调用上游 API 重新获取 access token，不检查是否过期。
    /// 适用于排查问题、Token 异常但未过期、主动更新凭据状态等场景。
    pub async fn force_refresh_token_for(&self, id: u64) -> anyhow::Result<()> {
        let credentials = {
            let entries = self.entries.lock();
            entries
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.credentials.clone())
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?
        };

        // 获取刷新锁防止并发刷新
        let refresh_lock = self.refresh_lock_for(id);
        let _guard = refresh_lock.lock().await;

        // 无条件调用 refresh_token
        let effective_proxy = credentials.effective_proxy(self.proxy.as_ref());
        let new_creds =
            refresh_token(&credentials, &self.config(), effective_proxy.as_ref()).await?;

        // 更新 entries 中对应凭据
        {
            let mut entries = self.entries.lock();
            if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                entry.credentials = new_creds;
                entry.refresh_failure_count = 0;
            }
        }

        // 持久化
        if let Err(e) = self.persist_credentials() {
            tracing::warn!("强制刷新 Token 后持久化失败: {}", e);
        }

        tracing::info!("凭据 #{} Token 已强制刷新", id);
        Ok(())
    }

    /// 获取负载均衡模式（Admin API）
    pub fn get_load_balancing_mode(&self) -> String {
        self.load_balancing_mode.lock().clone()
    }

    /// 把上游模型目录的校正（maxTokens / contextWindow）写回 config.json 并同步内存配置
    ///
    /// 以磁盘上的最新配置为基底，只改 `models`，其余字段原样保留。
    /// config.json 未显式配置 `models`（使用内置默认表）时不写回，避免把默认表固化进配置文件。
    fn persist_model_catalog_corrections(&self) -> anyhow::Result<()> {
        use anyhow::Context;

        let current = self.config();
        let Some(config_path) = current.config_path().map(|p| p.to_path_buf()) else {
            tracing::warn!("配置文件路径未知，模型目录校正仅在当前进程生效");
            return Ok(());
        };

        let mut disk = Config::load(&config_path)
            .with_context(|| format!("重新加载配置失败: {}", config_path.display()))?;
        let Some(models) = disk.models.as_mut() else {
            tracing::info!("config.json 未显式配置 models（使用内置默认表），不写回模型目录校正");
            return Ok(());
        };
        let changed = crate::anthropic::correct_with_model_catalog(models);
        if changed == 0 {
            tracing::debug!("config.json 中的模型上限已与上游目录一致，无需写回");
            return Ok(());
        }
        let corrected = models.clone();
        disk.save()
            .with_context(|| format!("写回模型目录校正失败: {}", config_path.display()))?;
        tracing::info!(
            path = %config_path.display(),
            corrected = changed,
            "已将模型目录校正写回 config.json"
        );

        // 同步内存配置（Admin 配置页读取的是这里的 models）
        let mut updated = (*current).clone();
        updated.models = Some(corrected);
        self.replace_config(updated);
        Ok(())
    }

    fn persist_load_balancing_mode(&self, mode: &str) -> anyhow::Result<()> {
        use anyhow::Context;

        let config_path = match self.config().config_path() {
            Some(path) => path.to_path_buf(),
            None => {
                tracing::warn!("配置文件路径未知，负载均衡模式仅在当前进程生效: {}", mode);
                return Ok(());
            }
        };

        let mut config = Config::load(&config_path)
            .with_context(|| format!("重新加载配置失败: {}", config_path.display()))?;
        config.load_balancing_mode = mode.to_string();
        config
            .save()
            .with_context(|| format!("持久化负载均衡模式失败: {}", config_path.display()))?;

        Ok(())
    }

    /// 设置负载均衡模式（Admin API）
    pub fn set_load_balancing_mode(&self, mode: String) -> anyhow::Result<()> {
        // 验证模式值
        if mode != "priority" && mode != "balanced" && mode != "round-robin" {
            anyhow::bail!("无效的负载均衡模式: {}", mode);
        }

        let previous_mode = self.get_load_balancing_mode();
        if previous_mode == mode {
            return Ok(());
        }

        *self.load_balancing_mode.lock() = mode.clone();

        if let Err(err) = self.persist_load_balancing_mode(&mode) {
            *self.load_balancing_mode.lock() = previous_mode;
            return Err(err);
        }

        tracing::info!("负载均衡模式已设置为: {}", mode);
        Ok(())
    }
}

impl Drop for MultiTokenManager {
    fn drop(&mut self) {
        if self.stats_dirty.load(Ordering::Relaxed) {
            self.save_stats();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_token_expired_with_expired_token() {
        let mut credentials = KiroCredentials::default();
        credentials.expires_at = Some("2020-01-01T00:00:00Z".to_string());
        assert!(is_token_expired(&credentials));
    }

    #[test]
    fn test_is_token_expired_with_valid_token() {
        let mut credentials = KiroCredentials::default();
        let future = Utc::now() + Duration::hours(1);
        credentials.expires_at = Some(future.to_rfc3339());
        assert!(!is_token_expired(&credentials));
    }

    #[test]
    fn test_is_token_expired_within_5_minutes() {
        let mut credentials = KiroCredentials::default();
        let expires = Utc::now() + Duration::minutes(3);
        credentials.expires_at = Some(expires.to_rfc3339());
        assert!(is_token_expired(&credentials));
    }

    #[test]
    fn test_is_token_expired_no_expires_at() {
        let credentials = KiroCredentials::default();
        assert!(is_token_expired(&credentials));
    }

    #[test]
    fn test_is_token_expiring_soon_within_10_minutes() {
        let mut credentials = KiroCredentials::default();
        let expires = Utc::now() + Duration::minutes(8);
        credentials.expires_at = Some(expires.to_rfc3339());
        assert!(is_token_expiring_soon(&credentials));
    }

    #[test]
    fn test_is_token_expiring_soon_beyond_10_minutes() {
        let mut credentials = KiroCredentials::default();
        let expires = Utc::now() + Duration::minutes(15);
        credentials.expires_at = Some(expires.to_rfc3339());
        assert!(!is_token_expiring_soon(&credentials));
    }

    #[test]
    fn test_validate_refresh_token_missing() {
        let credentials = KiroCredentials::default();
        let result = validate_refresh_token(&credentials);
        assert!(result.is_err());
    }

    #[test]
    fn test_validate_refresh_token_valid() {
        let mut credentials = KiroCredentials::default();
        credentials.refresh_token = Some("a".repeat(150));
        let result = validate_refresh_token(&credentials);
        assert!(result.is_ok());
    }

    #[test]
    fn test_sha256_hex() {
        let result = sha256_hex("test");
        assert_eq!(
            result,
            "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
        );
    }

    #[test]
    fn test_parse_list_available_profiles_response() {
        let body = r#"{
            "profiles": [
                {"arn": "arn:aws:codewhisperer:us-east-1:111:profile/ABC", "profileName": "p1"},
                {"arn": "arn:aws:codewhisperer:us-east-1:222:profile/DEF"}
            ]
        }"#;
        let parsed: ListAvailableProfilesResponse = serde_json::from_str(body).unwrap();
        let arn = parsed.profiles.into_iter().find_map(|p| p.arn);
        assert_eq!(
            arn,
            Some("arn:aws:codewhisperer:us-east-1:111:profile/ABC".to_string())
        );
    }

    #[test]
    fn test_parse_list_available_profiles_empty() {
        let body = r#"{"profiles": []}"#;
        let parsed: ListAvailableProfilesResponse = serde_json::from_str(body).unwrap();
        assert!(parsed.profiles.into_iter().find_map(|p| p.arn).is_none());
    }

    #[tokio::test]
    async fn test_refresh_token_rejects_api_key_credential() {
        let config = Config::default();
        let mut credentials = KiroCredentials::default();
        credentials.kiro_api_key = Some("ksk_test_key_123".to_string());
        credentials.auth_method = Some("api_key".to_string());

        let result = refresh_token(&credentials, &config, None).await;

        assert!(result.is_err(), "API Key 凭据应被 refresh_token 拒绝");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("API Key 凭据不支持刷新"),
            "期望错误消息包含 'API Key 凭据不支持刷新'，实际: {}",
            err_msg
        );
    }

    #[tokio::test]
    async fn test_add_credential_reject_duplicate_refresh_token() {
        let config = Config::default();

        let mut existing = KiroCredentials::default();
        existing.refresh_token = Some("a".repeat(150));

        let manager = MultiTokenManager::new(config, vec![existing], None, None, false).unwrap();

        let mut duplicate = KiroCredentials::default();
        duplicate.refresh_token = Some("a".repeat(150));

        let result = manager.add_credential(duplicate).await;
        assert!(result.is_err());
        assert!(result.err().unwrap().to_string().contains("凭据已存在"));
    }

    #[tokio::test]
    async fn test_add_credential_api_key_success() {
        let config = Config::default();
        let manager = MultiTokenManager::new(config, vec![], None, None, false).unwrap();

        let mut api_key_cred = KiroCredentials::default();
        api_key_cred.kiro_api_key = Some("ksk_test_key_123".to_string());
        api_key_cred.auth_method = Some("api_key".to_string());

        let result = manager.add_credential(api_key_cred).await;
        assert!(result.is_ok());
        let id = result.unwrap();
        assert!(id > 0);
        assert_eq!(manager.total_count(), 1);
        assert_eq!(manager.available_count(), 1);
    }

    #[tokio::test]
    async fn test_add_credential_reject_duplicate_api_key() {
        let config = Config::default();

        let mut existing = KiroCredentials::default();
        existing.kiro_api_key = Some("ksk_existing_key".to_string());
        existing.auth_method = Some("api_key".to_string());

        let manager = MultiTokenManager::new(config, vec![existing], None, None, false).unwrap();

        let mut duplicate = KiroCredentials::default();
        duplicate.kiro_api_key = Some("ksk_existing_key".to_string());
        duplicate.auth_method = Some("api_key".to_string());

        let result = manager.add_credential(duplicate).await;
        assert!(result.is_err());
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("kiroApiKey 重复")
        );
    }

    #[tokio::test]
    async fn test_add_credential_api_key_empty_rejected() {
        let config = Config::default();
        let manager = MultiTokenManager::new(config, vec![], None, None, false).unwrap();

        let mut cred = KiroCredentials::default();
        cred.kiro_api_key = Some(String::new());
        cred.auth_method = Some("api_key".to_string());

        let result = manager.add_credential(cred).await;
        assert!(result.is_err());
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("kiroApiKey 为空")
        );
    }

    #[tokio::test]
    async fn test_add_credential_api_key_missing_key_rejected() {
        let config = Config::default();
        let manager = MultiTokenManager::new(config, vec![], None, None, false).unwrap();

        let mut cred = KiroCredentials::default();
        cred.auth_method = Some("api_key".to_string());
        // kiro_api_key is None

        let result = manager.add_credential(cred).await;
        assert!(result.is_err());
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("缺少 kiroApiKey")
        );
    }

    #[tokio::test]
    async fn test_add_credential_api_key_and_oauth_coexist() {
        let config = Config::default();

        let mut oauth_cred = KiroCredentials::default();
        oauth_cred.refresh_token = Some("a".repeat(150));

        let manager = MultiTokenManager::new(config, vec![oauth_cred], None, None, false).unwrap();

        let mut api_key_cred = KiroCredentials::default();
        api_key_cred.kiro_api_key = Some("ksk_new_key".to_string());
        api_key_cred.auth_method = Some("api_key".to_string());

        let result = manager.add_credential(api_key_cred).await;
        assert!(result.is_ok());
        assert_eq!(manager.total_count(), 2);
        assert_eq!(manager.available_count(), 2);
    }

    // MultiTokenManager 测试

    #[test]
    fn test_multi_token_manager_new() {
        let config = Config::default();
        let mut cred1 = KiroCredentials::default();
        cred1.priority = 0;
        let mut cred2 = KiroCredentials::default();
        cred2.priority = 1;

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();
        assert_eq!(manager.total_count(), 2);
        assert_eq!(manager.available_count(), 2);
    }

    #[test]
    fn test_select_next_credential_round_robin_cycles_in_order() {
        let mut config = Config::default();
        config.load_balancing_mode = "round-robin".to_string();

        // 三个凭据，priority 故意打乱（2,0,1），轮询应按 (priority, id) 稳定顺序轮转
        let mut cred_a = KiroCredentials::default();
        cred_a.priority = 2;
        let mut cred_b = KiroCredentials::default();
        cred_b.priority = 0;
        let mut cred_c = KiroCredentials::default();
        cred_c.priority = 1;

        let manager =
            MultiTokenManager::new(config, vec![cred_a, cred_b, cred_c], None, None, false)
                .unwrap();

        // 凭据 id 按输入顺序分配为 1(prio2)、2(prio0)、3(prio1)
        // 排序后顺序应为 id=2(prio0) → id=3(prio1) → id=1(prio2)
        let picks: Vec<u64> = (0..6)
            .map(|_| {
                manager
                    .select_next_credential(None, Capability::Anthropic, false)
                    .unwrap()
                    .0
            })
            .collect();

        assert_eq!(
            picks,
            vec![2, 3, 1, 2, 3, 1],
            "轮询应按 (priority, id) 顺序循环"
        );
    }

    #[test]
    fn test_select_next_credential_round_robin_ignores_success_count() {
        let mut config = Config::default();
        config.load_balancing_mode = "round-robin".to_string();

        let cred1 = KiroCredentials::default();
        let cred2 = KiroCredentials::default();

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        // 人为把 id=1 的成功次数拉高：balanced 会回避它，但 round-robin 应无视
        {
            let mut entries = manager.entries.lock();
            if let Some(e) = entries.iter_mut().find(|e| e.id == 1) {
                e.success_count = 9999;
            }
        }

        let picks: Vec<u64> = (0..4)
            .map(|_| {
                manager
                    .select_next_credential(None, Capability::Anthropic, false)
                    .unwrap()
                    .0
            })
            .collect();
        // 严格交替，不受 success_count 影响
        assert_eq!(picks, vec![1, 2, 1, 2]);
    }

    #[test]
    fn test_select_next_credential_round_robin_skips_disabled() {
        let mut config = Config::default();
        config.load_balancing_mode = "round-robin".to_string();

        let cred1 = KiroCredentials::default();
        let cred2 = KiroCredentials::default();
        let cred3 = KiroCredentials::default();

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2, cred3], None, None, false).unwrap();

        // 禁用 id=2，轮询应只在 id=1 和 id=3 间循环
        {
            let mut entries = manager.entries.lock();
            if let Some(e) = entries.iter_mut().find(|e| e.id == 2) {
                e.disabled = true;
            }
        }

        let picks: Vec<u64> = (0..4)
            .map(|_| {
                manager
                    .select_next_credential(None, Capability::Anthropic, false)
                    .unwrap()
                    .0
            })
            .collect();
        assert!(
            picks.iter().all(|&id| id == 1 || id == 3),
            "被禁用的 id=2 不应被选中，实际: {:?}",
            picks
        );
        // 两个可用凭据都应出现
        assert!(picks.contains(&1) && picks.contains(&3));
    }

    fn round_robin_manager(n: usize, ttl_secs: u64) -> MultiTokenManager {
        let mut config = Config::default();
        config.load_balancing_mode = "round-robin".to_string();
        config.session_affinity_ttl_secs = ttl_secs;
        let creds = (0..n).map(|_| KiroCredentials::default()).collect();
        MultiTokenManager::new(config, creds, None, None, false).unwrap()
    }

    fn pick_rr(manager: &MultiTokenManager, session: Option<&str>) -> u64 {
        manager
            .select_next_credential_for_session(None, Capability::Anthropic, false, session)
            .unwrap()
            .0
    }

    #[test]
    fn test_round_robin_session_affinity_sticks_to_bound_credential() {
        let manager = round_robin_manager(2, 1800);
        let first = pick_rr(&manager, Some("sess-aaaa-1111"));
        // 同一会话连续请求始终落到同一凭据
        for _ in 0..5 {
            assert_eq!(pick_rr(&manager, Some("sess-aaaa-1111")), first);
        }
    }

    #[test]
    fn test_round_robin_session_affinity_spreads_distinct_sessions() {
        let manager = round_robin_manager(2, 1800);
        let a = pick_rr(&manager, Some("sess-aaaa"));
        let b = pick_rr(&manager, Some("sess-bbbb"));
        // 新会话仍按轮转分配，两个会话分摊到不同凭据
        assert_ne!(a, b);
        // 已绑定会话的命中不推进游标：之后的新会话继续轮转
        assert_eq!(pick_rr(&manager, Some("sess-aaaa")), a);
        assert_eq!(pick_rr(&manager, Some("sess-cccc")), a);
    }

    #[test]
    fn test_round_robin_new_sessions_weighted_by_remaining_quota() {
        let manager = round_robin_manager(2, 1800);
        {
            let mut q = manager.remaining_quota.lock();
            q.insert(1, 3000.0);
            q.insert(2, 2000.0);
        }
        let picks: Vec<u64> = (0..5)
            .map(|i| pick_rr(&manager, Some(&format!("sess-{i}"))))
            .collect();
        // 3:2 平滑加权：交错分配，不连续扎堆
        assert_eq!(picks, vec![1, 2, 1, 2, 1]);
        // 已绑定会话不受权重影响
        assert_eq!(pick_rr(&manager, Some("sess-1")), 2);
    }

    #[test]
    fn test_round_robin_weighted_unknown_quota_uses_average() {
        let manager = round_robin_manager(2, 1800);
        // 只知道凭据 1 的额度：凭据 2 取已知平均值 → 等权交替
        manager.remaining_quota.lock().insert(1, 5000.0);
        let picks: Vec<u64> = (0..4)
            .map(|i| pick_rr(&manager, Some(&format!("sess-{i}"))))
            .collect();
        assert_eq!(picks, vec![1, 2, 1, 2]);
    }

    #[test]
    fn test_round_robin_weighted_skips_disabled() {
        let manager = round_robin_manager(3, 1800);
        {
            let mut q = manager.remaining_quota.lock();
            q.insert(1, 9000.0);
            q.insert(2, 1000.0);
            q.insert(3, 1000.0);
        }
        manager
            .entries
            .lock()
            .iter_mut()
            .find(|e| e.id == 1)
            .unwrap()
            .disabled = true;
        let picks: Vec<u64> = (0..4)
            .map(|i| pick_rr(&manager, Some(&format!("sess-{i}"))))
            .collect();
        assert!(!picks.contains(&1), "禁用凭据不应被选中: {picks:?}");
        assert_eq!(picks, vec![2, 3, 2, 3]);
    }

    #[test]
    fn test_round_robin_without_session_still_rotates() {
        let manager = round_robin_manager(2, 1800);
        let picks: Vec<u64> = (0..4).map(|_| pick_rr(&manager, None)).collect();
        assert_eq!(picks, vec![1, 2, 1, 2]);
    }

    #[test]
    fn test_round_robin_session_affinity_disabled_when_ttl_zero() {
        let manager = round_robin_manager(2, 0);
        let picks: Vec<u64> = (0..4)
            .map(|_| pick_rr(&manager, Some("sess-aaaa")))
            .collect();
        assert_eq!(picks, vec![1, 2, 1, 2], "ttl=0 应关闭会话保持");
    }

    #[test]
    fn test_round_robin_session_affinity_rebinds_when_bound_disabled() {
        let manager = round_robin_manager(2, 1800);
        let first = pick_rr(&manager, Some("sess-aaaa"));
        {
            let mut entries = manager.entries.lock();
            entries.iter_mut().find(|e| e.id == first).unwrap().disabled = true;
        }
        let second = pick_rr(&manager, Some("sess-aaaa"));
        assert_ne!(second, first, "绑定凭据被禁用后应改绑");
        // 原凭据恢复后，会话保持在新绑定上，不回切
        {
            let mut entries = manager.entries.lock();
            entries.iter_mut().find(|e| e.id == first).unwrap().disabled = false;
        }
        assert_eq!(pick_rr(&manager, Some("sess-aaaa")), second);
    }

    #[test]
    fn test_round_robin_session_affinity_expires_after_ttl() {
        let manager = round_robin_manager(2, 1800);
        let first = pick_rr(&manager, Some("sess-aaaa"));
        // 人为把绑定时间拨到 TTL 之前，模拟空闲过期
        {
            let mut affinity = manager.session_affinity.lock();
            let past = Instant::now()
                .checked_sub(StdDuration::from_secs(1801))
                .expect("单调时钟可回拨");
            affinity.insert("sess-aaaa".to_string(), (first, past));
        }
        // 过期后重新轮转：游标已推进一次，下一个是另一凭据
        assert_ne!(pick_rr(&manager, Some("sess-aaaa")), first);
    }

    #[tokio::test]
    async fn test_acquire_context_for_session_sticks_in_round_robin() {
        let mut config = Config::default();
        config.load_balancing_mode = "round-robin".to_string();
        // 会话保持默认关闭，这里显式开启
        config.session_affinity_ttl_secs = 1800;
        let mut c1 = KiroCredentials::default();
        c1.access_token = Some("t1".to_string());
        c1.expires_at = Some((Utc::now() + Duration::hours(1)).to_rfc3339());
        let mut c2 = c1.clone();
        c2.access_token = Some("t2".to_string());
        let manager = MultiTokenManager::new(config, vec![c1, c2], None, None, false).unwrap();

        let mut ids = Vec::new();
        for _ in 0..4 {
            let ctx = manager
                .acquire_context_for_session(
                    None,
                    Capability::Anthropic,
                    false,
                    RpmChargeMode::Charge,
                    Some("sess-aaaa"),
                )
                .await
                .unwrap();
            ids.push(ctx.id);
        }
        assert!(ids.iter().all(|&id| id == ids[0]), "实际: {:?}", ids);
    }

    #[test]
    fn test_set_load_balancing_mode_accepts_round_robin() {
        let manager = MultiTokenManager::new(
            Config::default(),
            vec![KiroCredentials::default()],
            None,
            None,
            false,
        )
        .unwrap();
        assert!(
            manager
                .set_load_balancing_mode("round-robin".to_string())
                .is_ok()
        );
        assert_eq!(manager.get_load_balancing_mode(), "round-robin");
        // 非法模式仍应被拒绝
        assert!(
            manager
                .set_load_balancing_mode("nonsense".to_string())
                .is_err()
        );
    }

    #[test]
    fn test_multi_token_manager_empty_credentials() {
        let config = Config::default();
        let result = MultiTokenManager::new(config, vec![], None, None, false);
        // 支持 0 个凭据启动（可通过管理面板添加）
        assert!(result.is_ok());
        let manager = result.unwrap();
        assert_eq!(manager.total_count(), 0);
        assert_eq!(manager.available_count(), 0);
    }

    #[test]
    fn test_multi_token_manager_duplicate_ids() {
        let config = Config::default();
        let mut cred1 = KiroCredentials::default();
        cred1.id = Some(1);
        let mut cred2 = KiroCredentials::default();
        cred2.id = Some(1); // 重复 ID

        let result = MultiTokenManager::new(config, vec![cred1, cred2], None, None, false);
        assert!(result.is_err());
        let err_msg = result.err().unwrap().to_string();
        assert!(
            err_msg.contains("重复的凭据 ID"),
            "错误消息应包含 '重复的凭据 ID'，实际: {}",
            err_msg
        );
    }

    #[test]
    fn test_multi_token_manager_api_key_missing_kiro_api_key_auto_disabled() {
        let config = Config::default();

        // auth_method=api_key 但缺少 kiro_api_key → 应被自动禁用
        let mut bad_cred = KiroCredentials::default();
        bad_cred.auth_method = Some("api_key".to_string());
        // kiro_api_key 保持 None

        let mut good_cred = KiroCredentials::default();
        good_cred.refresh_token = Some("valid_token".to_string());

        let manager =
            MultiTokenManager::new(config, vec![bad_cred, good_cred], None, None, false).unwrap();
        assert_eq!(manager.total_count(), 2);
        assert_eq!(manager.available_count(), 1); // bad_cred 被禁用，只剩 1 个可用
    }

    #[test]
    fn test_multi_token_manager_api_key_with_kiro_api_key_not_disabled() {
        let config = Config::default();

        // auth_method=api_key 且有 kiro_api_key → 不应被禁用
        let mut cred = KiroCredentials::default();
        cred.auth_method = Some("api_key".to_string());
        cred.kiro_api_key = Some("ksk_test123".to_string());

        let manager = MultiTokenManager::new(config, vec![cred], None, None, false).unwrap();
        assert_eq!(manager.total_count(), 1);
        assert_eq!(manager.available_count(), 1);
    }

    #[test]
    fn test_multi_token_manager_report_failure() {
        let config = Config::default();
        let cred1 = KiroCredentials::default();
        let cred2 = KiroCredentials::default();

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        // 凭据会自动分配 ID（从 1 开始）
        // 前两次失败不会禁用（使用 ID 1）
        assert!(manager.report_failure(1));
        assert!(manager.report_failure(1));
        assert_eq!(manager.available_count(), 2);

        // 第三次失败会禁用第一个凭据
        assert!(manager.report_failure(1));
        assert_eq!(manager.available_count(), 1);

        // 继续失败第二个凭据（使用 ID 2）
        assert!(manager.report_failure(2));
        assert!(manager.report_failure(2));
        assert!(!manager.report_failure(2)); // 所有凭据都禁用了
        assert_eq!(manager.available_count(), 0);
    }

    #[test]
    fn test_multi_token_manager_report_success() {
        let config = Config::default();
        let cred = KiroCredentials::default();

        let manager = MultiTokenManager::new(config, vec![cred], None, None, false).unwrap();

        // 失败两次（使用 ID 1）
        manager.report_failure(1);
        manager.report_failure(1);

        // 成功后重置计数（使用 ID 1）
        manager.report_success(1);

        // 再失败两次不会禁用
        manager.report_failure(1);
        manager.report_failure(1);
        assert_eq!(manager.available_count(), 1);
    }

    #[test]
    fn test_multi_token_manager_switch_to_next() {
        let config = Config::default();
        let mut cred1 = KiroCredentials::default();
        cred1.refresh_token = Some("token1".to_string());
        let mut cred2 = KiroCredentials::default();
        cred2.refresh_token = Some("token2".to_string());

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        let initial_id = manager.snapshot().current_id;

        // 切换到下一个
        assert!(manager.switch_to_next());
        assert_ne!(manager.snapshot().current_id, initial_id);
    }

    #[test]
    fn test_set_load_balancing_mode_persists_to_config_file() {
        let config_path =
            std::env::temp_dir().join(format!("kiro-load-balancing-{}.json", uuid::Uuid::new_v4()));
        std::fs::write(&config_path, r#"{"loadBalancingMode":"priority"}"#).unwrap();

        let config = Config::load(&config_path).unwrap();
        let manager =
            MultiTokenManager::new(config, vec![KiroCredentials::default()], None, None, false)
                .unwrap();

        manager
            .set_load_balancing_mode("balanced".to_string())
            .unwrap();

        let persisted = Config::load(&config_path).unwrap();
        assert_eq!(persisted.load_balancing_mode, "balanced");
        assert_eq!(manager.get_load_balancing_mode(), "balanced");

        std::fs::remove_file(&config_path).unwrap();
    }

    #[tokio::test]
    async fn test_multi_token_manager_acquire_context_auto_recovers_all_disabled() {
        let config = Config::default();
        let mut cred1 = KiroCredentials::default();
        cred1.access_token = Some("t1".to_string());
        cred1.expires_at = Some((Utc::now() + Duration::hours(1)).to_rfc3339());
        let mut cred2 = KiroCredentials::default();
        cred2.access_token = Some("t2".to_string());
        cred2.expires_at = Some((Utc::now() + Duration::hours(1)).to_rfc3339());

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        // 凭据会自动分配 ID（从 1 开始）
        for _ in 0..MAX_FAILURES_PER_CREDENTIAL {
            manager.report_failure(1);
        }
        for _ in 0..MAX_FAILURES_PER_CREDENTIAL {
            manager.report_failure(2);
        }

        assert_eq!(manager.available_count(), 0);

        // 应触发自愈：重置失败计数并重新启用，避免必须重启进程
        let ctx = manager
            .acquire_context(None, Capability::Anthropic, false, RpmChargeMode::Charge)
            .await
            .unwrap();
        assert!(ctx.token == "t1" || ctx.token == "t2");
        assert_eq!(manager.available_count(), 2);
    }

    #[tokio::test]
    async fn test_multi_token_manager_acquire_context_balanced_retries_until_bad_credential_disabled()
     {
        let mut config = Config::default();
        config.load_balancing_mode = "balanced".to_string();

        let mut bad_cred = KiroCredentials::default();
        bad_cred.priority = 0;
        bad_cred.refresh_token = Some("bad".to_string());

        let mut good_cred = KiroCredentials::default();
        good_cred.priority = 1;
        good_cred.access_token = Some("good-token".to_string());
        good_cred.expires_at = Some((Utc::now() + Duration::hours(1)).to_rfc3339());

        let manager =
            MultiTokenManager::new(config, vec![bad_cred, good_cred], None, None, false).unwrap();

        let ctx = manager
            .acquire_context(None, Capability::Anthropic, false, RpmChargeMode::Charge)
            .await
            .unwrap();
        assert_eq!(ctx.id, 2);
        assert_eq!(ctx.token, "good-token");
    }

    #[test]
    fn test_multi_token_manager_report_refresh_failure() {
        let config = Config::default();
        let cred1 = KiroCredentials::default();
        let cred2 = KiroCredentials::default();

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        assert_eq!(manager.available_count(), 2);
        for _ in 0..(MAX_FAILURES_PER_CREDENTIAL - 1) {
            assert!(manager.report_refresh_failure(1));
        }
        assert_eq!(manager.available_count(), 2);

        assert!(manager.report_refresh_failure(1));
        assert_eq!(manager.available_count(), 1);

        let snapshot = manager.snapshot();
        let first = snapshot.entries.iter().find(|e| e.id == 1).unwrap();
        assert!(first.disabled);
        assert_eq!(first.refresh_failure_count, MAX_FAILURES_PER_CREDENTIAL);
        assert_eq!(snapshot.current_id, 2);
    }

    #[tokio::test]
    async fn test_multi_token_manager_refresh_failure_disabled_is_not_auto_recovered() {
        let config = Config::default();
        let cred1 = KiroCredentials::default();
        let cred2 = KiroCredentials::default();

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        for _ in 0..MAX_FAILURES_PER_CREDENTIAL {
            manager.report_refresh_failure(1);
            manager.report_refresh_failure(2);
        }
        assert_eq!(manager.available_count(), 0);

        let err = manager
            .acquire_context(None, Capability::Anthropic, false, RpmChargeMode::Charge)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(
            err.contains("所有凭据均已禁用"),
            "错误应提示所有凭据禁用，实际: {}",
            err
        );
    }

    #[test]
    fn test_multi_token_manager_report_quota_exhausted() {
        let config = Config::default();
        let cred1 = KiroCredentials::default();
        let cred2 = KiroCredentials::default();

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        // 凭据会自动分配 ID（从 1 开始）
        assert_eq!(manager.available_count(), 2);
        assert!(manager.report_quota_exhausted(1));
        assert_eq!(manager.available_count(), 1);

        // 再禁用第二个后，无可用凭据
        assert!(!manager.report_quota_exhausted(2));
        assert_eq!(manager.available_count(), 0);
    }

    #[tokio::test]
    async fn test_multi_token_manager_quota_disabled_is_not_auto_recovered() {
        let config = Config::default();
        let cred1 = KiroCredentials::default();
        let cred2 = KiroCredentials::default();

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        manager.report_quota_exhausted(1);
        manager.report_quota_exhausted(2);
        assert_eq!(manager.available_count(), 0);

        let err = manager
            .acquire_context(None, Capability::Anthropic, false, RpmChargeMode::Charge)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(
            err.contains("所有凭据均已禁用"),
            "错误应提示所有凭据禁用，实际: {}",
            err
        );
        assert_eq!(manager.available_count(), 0);
    }

    // ============ 凭据级 Region 优先级测试 ============

    #[test]
    fn test_credential_region_priority_uses_credential_auth_region() {
        // 凭据配置了 auth_region 时，应使用凭据的 auth_region
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.auth_region = Some("eu-west-1".to_string());

        let region = credentials.effective_auth_region(&config);
        assert_eq!(region, "eu-west-1");
    }

    #[test]
    fn test_credential_region_priority_fallback_to_credential_region() {
        // 凭据未配置 auth_region 但配置了 region 时，应回退到凭据.region
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.region = Some("eu-central-1".to_string());

        let region = credentials.effective_auth_region(&config);
        assert_eq!(region, "eu-central-1");
    }

    #[test]
    fn test_credential_region_priority_fallback_to_config() {
        // 凭据未配置 auth_region 和 region 时，应回退到 config
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let credentials = KiroCredentials::default();
        assert!(credentials.auth_region.is_none());
        assert!(credentials.region.is_none());

        let region = credentials.effective_auth_region(&config);
        assert_eq!(region, "us-west-2");
    }

    #[test]
    fn test_multiple_credentials_use_respective_regions() {
        // 多凭据场景下，不同凭据使用各自的 auth_region
        let mut config = Config::default();
        config.region = "ap-northeast-1".to_string();

        let mut cred1 = KiroCredentials::default();
        cred1.auth_region = Some("us-east-1".to_string());

        let mut cred2 = KiroCredentials::default();
        cred2.region = Some("eu-west-1".to_string());

        let cred3 = KiroCredentials::default(); // 无 region，使用 config

        assert_eq!(cred1.effective_auth_region(&config), "us-east-1");
        assert_eq!(cred2.effective_auth_region(&config), "eu-west-1");
        assert_eq!(cred3.effective_auth_region(&config), "ap-northeast-1");
    }

    #[test]
    fn test_idc_oidc_endpoint_uses_credential_auth_region() {
        // 验证 IdC OIDC endpoint URL 使用凭据 auth_region
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.auth_region = Some("eu-central-1".to_string());

        let region = credentials.effective_auth_region(&config);
        let refresh_url = format!("https://oidc.{}.amazonaws.com/token", region);

        assert_eq!(refresh_url, "https://oidc.eu-central-1.amazonaws.com/token");
    }

    #[test]
    fn test_social_refresh_endpoint_uses_credential_auth_region() {
        // 验证 Social refresh endpoint URL 使用凭据 auth_region
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.auth_region = Some("ap-southeast-1".to_string());

        let region = credentials.effective_auth_region(&config);
        let refresh_url = format!("https://prod.{}.auth.desktop.kiro.dev/refreshToken", region);

        assert_eq!(
            refresh_url,
            "https://prod.ap-southeast-1.auth.desktop.kiro.dev/refreshToken"
        );
    }

    #[test]
    fn test_api_call_uses_effective_api_region() {
        // 验证 API 调用使用 effective_api_region
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.region = Some("eu-west-1".to_string());

        // 凭据.region 不参与 api_region 回退链
        let api_region = credentials.effective_api_region(&config);
        let api_host = format!("q.{}.amazonaws.com", api_region);

        assert_eq!(api_host, "q.us-west-2.amazonaws.com");
    }

    #[test]
    fn test_api_call_uses_credential_api_region() {
        // 凭据配置了 api_region 时，API 调用应使用凭据的 api_region
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.api_region = Some("eu-central-1".to_string());

        let api_region = credentials.effective_api_region(&config);
        let api_host = format!("q.{}.amazonaws.com", api_region);

        assert_eq!(api_host, "q.eu-central-1.amazonaws.com");
    }

    #[test]
    fn test_credential_region_empty_string_treated_as_set() {
        // 空字符串 auth_region 被视为已设置（虽然不推荐，但行为应一致）
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.auth_region = Some("".to_string());

        let region = credentials.effective_auth_region(&config);
        // 空字符串被视为已设置，不会回退到 config
        assert_eq!(region, "");
    }

    #[test]
    fn test_auth_and_api_region_independent() {
        // auth_region 和 api_region 互不影响
        let mut config = Config::default();
        config.region = "default".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.auth_region = Some("auth-only".to_string());
        credentials.api_region = Some("api-only".to_string());

        assert_eq!(credentials.effective_auth_region(&config), "auth-only");
        assert_eq!(credentials.effective_api_region(&config), "api-only");
    }

    /// 构造一个带 N 个有效凭据的 manager，便于 RPM 等待相关测试
    fn make_manager_with_rpm(n: usize, rpm: u32, max_wait_ms: u64) -> MultiTokenManager {
        let mut config = Config::default();
        config.credential_rpm = rpm;
        config.credential_rpm_max_wait_ms = max_wait_ms;

        let creds: Vec<KiroCredentials> = (0..n)
            .map(|i| {
                let mut c = KiroCredentials::default();
                c.priority = i as u32;
                c.access_token = Some(format!("t{}", i));
                c.expires_at = Some((Utc::now() + Duration::hours(1)).to_rfc3339());
                c
            })
            .collect();

        MultiTokenManager::new(config, creds, None, None, false).unwrap()
    }

    /// 构造混池：#1 Kiro（social）、#2 anthropic 透传、#3 openai 透传
    fn make_mixed_pool() -> MultiTokenManager {
        let config = Config::default();
        let kiro = {
            let mut c = KiroCredentials::default();
            c.priority = 0;
            c.access_token = Some("t-kiro".to_string());
            c.expires_at = Some((Utc::now() + Duration::hours(1)).to_rfc3339());
            c
        };
        let anthropic = {
            let mut c = KiroCredentials::default();
            c.priority = 1;
            c.kind = Some("anthropic".to_string());
            c.base_url = Some("https://example.com".to_string());
            c.upstream_api_key = Some("sk-a".to_string());
            c
        };
        let openai = {
            let mut c = KiroCredentials::default();
            c.priority = 2;
            c.kind = Some("openai".to_string());
            c.base_url = Some("https://example.com".to_string());
            c.upstream_api_key = Some("sk-o".to_string());
            c
        };
        MultiTokenManager::new(config, vec![kiro, anthropic, openai], None, None, true).unwrap()
    }

    #[test]
    fn test_capability_isolation_in_selection() {
        let manager = make_mixed_pool();

        // Anthropic 请求：可选 Kiro(#1) 或 anthropic 透传(#2)，priority 模式选 #1
        let hit = manager
            .select_next_credential(None, Capability::Anthropic, false)
            .unwrap();
        assert_eq!(hit.0, 1);

        // 仅透传 + Anthropic：只能选 anthropic 透传(#2)
        let hit = manager
            .select_next_credential(None, Capability::Anthropic, true)
            .unwrap();
        assert_eq!(hit.0, 2);

        // 仅透传 + Openai：只能选 openai 透传(#3)
        let hit = manager
            .select_next_credential(None, Capability::Openai, true)
            .unwrap();
        assert_eq!(hit.0, 3);

        // KiroOnly：只能选 Kiro(#1)
        let hit = manager
            .select_next_credential(None, Capability::KiroOnly, false)
            .unwrap();
        assert_eq!(hit.0, 1);
    }

    #[test]
    fn test_has_passthrough_credential() {
        let manager = make_mixed_pool();
        assert!(manager.has_passthrough_credential(Capability::Anthropic));
        assert!(manager.has_passthrough_credential(Capability::Openai));
        // KiroOnly 无透传凭据服务
        assert!(!manager.has_passthrough_credential(Capability::KiroOnly));

        // 纯 Kiro 池：无任何透传凭据
        let kiro_only = make_manager_with_rpm(2, 0, 0);
        assert!(!kiro_only.has_passthrough_credential(Capability::Anthropic));
        assert!(!kiro_only.has_passthrough_credential(Capability::Openai));
    }

    #[test]
    fn test_select_next_credential_returns_none_when_all_rpm_capped() {
        let manager = make_manager_with_rpm(1, 2, 0);
        let now = Instant::now();
        {
            let mut entries = manager.entries.lock();
            for _ in 0..2 {
                entries[0].record_request(ModelClass::Other, now);
            }
        }
        assert!(
            manager
                .select_next_credential(None, Capability::Anthropic, false)
                .is_none()
        );
    }

    #[tokio::test]
    async fn test_acquire_context_returns_rpm_exceeded_when_capped() {
        let manager = make_manager_with_rpm(1, 1, 0);
        let now = Instant::now();
        {
            let mut entries = manager.entries.lock();
            entries[0].record_request(ModelClass::Other, now);
        }
        match manager
            .acquire_context(None, Capability::Anthropic, false, RpmChargeMode::Charge)
            .await
        {
            Err(e) => assert!(e.downcast_ref::<CredentialRpmExceeded>().is_some()),
            Ok(_) => panic!("expected CredentialRpmExceeded"),
        }
    }

    #[tokio::test]
    async fn test_acquire_context_allows_request_under_rpm_limit() {
        let manager = make_manager_with_rpm(1, 2, 0);
        manager
            .acquire_context(None, Capability::Anthropic, false, RpmChargeMode::Charge)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_acquire_context_reuse_skips_rpm_charge_on_retry() {
        let manager = make_manager_with_rpm(1, 1, 0);
        let ctx = manager
            .acquire_context(None, Capability::Anthropic, false, RpmChargeMode::Charge)
            .await
            .unwrap();
        // 同一逻辑请求重试：Reuse 不再占槽，窗口仍有余量
        manager
            .acquire_context(
                None,
                Capability::Anthropic,
                false,
                RpmChargeMode::Reuse(ctx.id),
            )
            .await
            .unwrap();
        // 新请求再次 Charge 应触发 RPM 上限
        match manager
            .acquire_context(None, Capability::Anthropic, false, RpmChargeMode::Charge)
            .await
        {
            Err(e) => assert!(e.downcast_ref::<CredentialRpmExceeded>().is_some()),
            Ok(_) => panic!("expected CredentialRpmExceeded"),
        }
    }

    #[tokio::test]
    async fn test_acquire_context_reuse_failover_charges_new_credential() {
        let manager = make_manager_with_rpm(2, 1, 0);
        let ctx = manager
            .acquire_context(None, Capability::Anthropic, false, RpmChargeMode::Charge)
            .await
            .unwrap();
        // 禁用首张凭据，Reuse 模式下应切换到第二张并正常占位
        {
            let mut entries = manager.entries.lock();
            if let Some(e) = entries.iter_mut().find(|e| e.id == ctx.id) {
                e.disabled = true;
            }
        }
        manager
            .acquire_context(
                None,
                Capability::Anthropic,
                false,
                RpmChargeMode::Reuse(ctx.id),
            )
            .await
            .unwrap();
    }

    #[test]
    fn test_rpm_wait_for_slot_disabled_when_rpm_zero() {
        // rpm = 0 表示不限制，永远不应等待
        let manager = make_manager_with_rpm(1, 0, 3000);
        assert_eq!(
            manager.rpm_wait_for_slot(None, Capability::Anthropic, false, Instant::now()),
            None
        );
    }

    #[test]
    fn test_rpm_wait_for_slot_has_free_slot() {
        // 单凭据 rpm=5，仅记录 2 次请求 → 仍有空位，无需等待
        let manager = make_manager_with_rpm(1, 5, 3000);
        let now = Instant::now();
        {
            let mut entries = manager.entries.lock();
            for _ in 0..2 {
                entries[0].record_request(ModelClass::Other, now);
            }
        }
        assert_eq!(
            manager.rpm_wait_for_slot(None, Capability::Anthropic, false, now),
            None
        );
    }

    #[test]
    fn test_rpm_wait_for_slot_single_credential_full() {
        // 单凭据 rpm=3，窗口打满 → 应返回一个 (0, 60s] 区间内的等待时长
        let manager = make_manager_with_rpm(1, 3, 3000);
        let now = Instant::now();
        {
            let mut entries = manager.entries.lock();
            for _ in 0..3 {
                entries[0].record_request(ModelClass::Other, now);
            }
        }
        let wait = manager.rpm_wait_for_slot(None, Capability::Anthropic, false, now);
        assert!(wait.is_some(), "单凭据打满时应返回等待时长");
        let wait = wait.unwrap();
        assert!(
            wait > StdDuration::ZERO && wait <= StdDuration::from_secs(60),
            "等待时长应落在 (0, 60s]，实际: {:?}",
            wait
        );
    }

    #[test]
    fn test_rpm_wait_for_slot_multi_credential_one_has_slot() {
        // 两个凭据 rpm=2：一个打满、一个有空位 → 不应等待（分流到有空位的那个）
        let manager = make_manager_with_rpm(2, 2, 3000);
        let now = Instant::now();
        {
            let mut entries = manager.entries.lock();
            for _ in 0..2 {
                entries[0].record_request(ModelClass::Other, now);
            }
            // entries[1] 留空
        }
        assert_eq!(
            manager.rpm_wait_for_slot(None, Capability::Anthropic, false, now),
            None
        );
    }

    #[test]
    fn test_rpm_wait_for_slot_all_credentials_full() {
        // 两个凭据 rpm=2，全部打满 → 应返回等待时长
        let manager = make_manager_with_rpm(2, 2, 3000);
        let now = Instant::now();
        {
            let mut entries = manager.entries.lock();
            for e in entries.iter_mut() {
                for _ in 0..2 {
                    e.record_request(ModelClass::Other, now);
                }
            }
        }
        assert!(
            manager
                .rpm_wait_for_slot(None, Capability::Anthropic, false, now)
                .is_some(),
            "所有凭据打满时应返回等待时长"
        );
    }

    #[test]
    fn test_rpm_wait_for_slot_no_available_credential() {
        // 唯一凭据被禁用 → 无可用凭据，返回 None（交给后续报错逻辑，而非阻塞等待）
        let manager = make_manager_with_rpm(1, 3, 3000);
        let now = Instant::now();
        {
            let mut entries = manager.entries.lock();
            for _ in 0..3 {
                entries[0].record_request(ModelClass::Other, now);
            }
            entries[0].disabled = true;
        }
        assert_eq!(
            manager.rpm_wait_for_slot(None, Capability::Anthropic, false, now),
            None
        );
    }

    #[test]
    fn test_rpm_wait_for_slot_is_per_model_class() {
        // rpm 按模型类别独立计数：Sonnet 打满不影响 Opus 的判断
        let manager = make_manager_with_rpm(1, 2, 3000);
        let now = Instant::now();
        {
            let mut entries = manager.entries.lock();
            for _ in 0..2 {
                entries[0].record_request(ModelClass::Sonnet, now);
            }
        }
        // Sonnet 打满 → 需要等待
        assert!(
            manager
                .rpm_wait_for_slot(Some("claude-sonnet-4"), Capability::Anthropic, false, now)
                .is_some()
        );
        // Opus 窗口为空 → 无需等待
        assert_eq!(
            manager.rpm_wait_for_slot(Some("claude-opus-4"), Capability::Anthropic, false, now),
            None
        );
    }

    #[test]
    fn test_snapshot_exposes_rpm_window_counts_and_limits() {
        // 配置各类别上限，记录若干请求，确认 snapshot 暴露的窗口计数与上限正确
        let mut config = Config::default();
        config.credential_rpm = 0;
        config.credential_rpm_opus = Some(5);
        config.credential_rpm_sonnet = Some(15);

        let mut cred = KiroCredentials::default();
        cred.access_token = Some("t0".to_string());
        cred.expires_at = Some((Utc::now() + Duration::hours(1)).to_rfc3339());
        let manager = MultiTokenManager::new(config, vec![cred], None, None, false).unwrap();

        let now = Instant::now();
        {
            let mut entries = manager.entries.lock();
            for _ in 0..2 {
                entries[0].record_request(ModelClass::Opus, now);
            }
            entries[0].record_request(ModelClass::Sonnet, now);
        }

        let snap = manager.snapshot();
        let item = &snap.entries[0];
        assert_eq!(item.rpm.counts.opus, 2);
        assert_eq!(item.rpm.counts.sonnet, 1);
        assert_eq!(item.rpm.counts.haiku, 0);
        assert_eq!(item.rpm.limit_opus, 5);
        assert_eq!(item.rpm.limit_sonnet, 15);
        // haiku/other 未单独配置且通用值为 0 → 不限制
        assert_eq!(item.rpm.limit_haiku, 0);
        assert_eq!(item.rpm.limit_other, 0);
    }

    #[test]
    fn test_replace_config_hot_swaps_rpm_limits() {
        // 初始无 RPM 限制，热替换为带 Opus 上限的配置后立即生效
        let manager = make_manager_with_rpm(1, 0, 0);
        assert_eq!(ModelClass::Opus.effective_rpm(&manager.config()), 0);

        let mut new_config = Config::default();
        new_config.credential_rpm = 7;
        new_config.credential_rpm_opus = Some(3);
        manager.replace_config(new_config);

        // config() 快照立即反映新值
        assert_eq!(ModelClass::Opus.effective_rpm(&manager.config()), 3);
        // 未单独配置的类别回退到通用 credential_rpm
        assert_eq!(ModelClass::Sonnet.effective_rpm(&manager.config()), 7);
        assert_eq!(manager.config().credential_rpm, 7);
    }
}
