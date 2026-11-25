//! Admin API 业务逻辑服务

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Duration, Timelike, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[cfg(test)]
#[path = "service_credential_dedup_tests.rs"]
mod credential_dedup_tests;

use crate::admin::types::GlobalProxyResponse;
use crate::http_client::ProxyConfig;
use crate::kiro::auth::idc::{self, BUILDER_ID_START_URL};
use crate::kiro::auth::social;
use crate::kiro::error::UpstreamRateLimitError;
use crate::kiro::model::available_models::ListAvailableModelsResponse;
use crate::kiro::model::credentials::{
    CredentialMetadata, KiroCredentials, credential_metadata_schema,
    normalize_credential_metadata_schema, normalize_import_auth_method,
    validate_credential_metadata, validate_credential_metadata_schema,
    validate_external_idp_endpoint,
};
use crate::kiro::model::events::{Event, strip_tool_use_xml_leaks};
use crate::kiro::model::requests::conversation::{
    ConversationState, CurrentMessage, UserInputMessage,
};
use crate::kiro::model::requests::kiro::KiroRequest;
use crate::kiro::parser::decoder::EventStreamDecoder;
use crate::kiro::provider::KiroProvider;
use crate::kiro::token_manager::{
    priority_key, ExternalIdpReloginCredentials, IdcReloginCredentials, MultiTokenManager,
    ProxyRotationUpdate, RefreshTokenInvalidError,
};
use crate::model::config::Config;

use super::error::AdminServiceError;
use super::quota_alerts::{
    BalanceRound, BalanceSample, QuotaAlerts, UNKNOWN_CYCLE_QUOTA_EXCEEDED_MAX_SECS,
    parse_quota_exceeded_timestamp, quota_exceeded_episode, valid_reset_timestamp,
};
use super::proxy_pool::{mask_proxy_url, GetUrlResult, ProxyAvailability, ProxyPoolManager};
use super::types::{
    AccountRpmLimitConfigResponse, AccountThrottleConfigResponse, AddCredentialRequest,
    AddCredentialResponse, ApiDomainConfig, AssignProxyRequest, AssignRoundRobinResponse,
    AuditSuspendedRequest, AuditSuspendedResponse, AvailableModelItem, AvailableModelsResponse, BalanceResponse, BatchAddProxyRequest,
    BatchImportEvent, CacheMeteringConfigResponse, CacheMeteringStatsResponse,
    CheckRateLimitRequest, CompleteSocialLoginRequest, CredentialMetadataDetail,
    CredentialMetadataSchemaConfig,
    CredentialStateCounts, CredentialStatusItem, CredentialsExportResponse, CredentialsQuery,
    CredentialsStatusResponse, CustomHeadersConfigResponse, CustomModelItem, CustomModelsConfigResponse, EnableOverageAllResult,
    ExportedAccount, ExportedCredentials, GitHubRateLimitInfo, ImageUpdateResponse,
    LoadBalancingModeResponse, LogGovernanceConfigResponse, ModelApiRetryConfigResponse,
    ModelSelectionMode, ModelTestRequest, ModelTestResponse, PollIdcLoginResponse,
    ProxyCheckAllResponse, ProxyCheckResponse, ProxyFailoverConfigResponse, ProxyPoolEntry, ProxyPoolResponse, ProxyRotationResponse,
    QuotaExceededResult, QuotaResetRecoveryConfigResponse, RefusalFallbackConfigResponse,
    SelfHealConfigResponse,
    SessionAffinityConfigResponse, SetAccountRpmLimitConfigRequest,
    SetAccountThrottleConfigRequest, SetCacheMeteringConfigRequest, SetCustomHeadersRequest, SetCustomModelsRequest,
    SetLoadBalancingModeRequest, SetLogGovernanceConfigRequest, SetModelApiRetryConfigRequest,
    SetProxyFailoverConfigRequest,
    SetQuotaResetRecoveryConfigRequest, SetRefusalFallbackConfigRequest, SetSelfHealConfigRequest,
    SetSessionAffinityConfigRequest,
    SetUpdateConfigRequest, StartIdcLoginRequest, StartIdcLoginResponse, StartSocialLoginRequest,
    StartSocialLoginResponse, UpdateCheckInfo, UpdateConfigResponse, UpdateCredentialRequest,
    ToolCompatibilityConfig, UpdateRefreshTokenRequest,
};

/// 余额缓存过期时间（秒），5 分钟
const BALANCE_CACHE_TTL_SECS: i64 = 300;

/// 将原始 metadata 与 schema 合并为客户端可直接消费的字段列表。
///
/// Schema 字段保持其配置顺序，未登记的扩展字段按 key 排序追加；旧凭据缺失的字段
/// 使用 schema 默认值，既避免客户端重复做 join，也不会丢掉自定义 metadata。
fn credential_metadata_details(
    metadata: &CredentialMetadata,
    schema: &serde_json::Value,
) -> BTreeMap<String, CredentialMetadataDetail> {
    let values = match serde_json::to_value(metadata)
        .ok()
        .and_then(|value| value.as_object().cloned())
    {
        Some(values) => values,
        None => return BTreeMap::new(),
    };
    let properties = schema
        .get("properties")
        .and_then(serde_json::Value::as_object);

    let mut keys: Vec<String> = properties
        .map(|fields| fields.keys().cloned().collect())
        .unwrap_or_default();
    let mut extra_keys: Vec<String> = values
        .keys()
        .filter(|key| !properties.is_some_and(|fields| fields.contains_key(*key)))
        .cloned()
        .collect();
    extra_keys.sort();
    keys.extend(extra_keys);

    keys.into_iter()
        .filter_map(|key| {
            let field = properties.and_then(|fields| fields.get(&key));
            let value = values
                .get(&key)
                .cloned()
                .or_else(|| field.and_then(|schema_field| schema_field.get("default").cloned()))?;
            let title = field
                .and_then(|schema_field| schema_field.get("title"))
                .and_then(serde_json::Value::as_str)
                .filter(|title| !title.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| key.clone());
            let description = field
                .and_then(|schema_field| schema_field.get("description"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|description| !description.is_empty())
                .map(str::to_owned);
            let value_label = field
                .and_then(|schema_field| schema_field.get("oneOf"))
                .and_then(serde_json::Value::as_array)
                .and_then(|options| {
                    options.iter().find_map(|opt| {
                        let konst = opt.get("const")?;
                        if konst == &value {
                            opt.get("title")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                        } else {
                            None
                        }
                    })
                });

            Some((
                key,
                CredentialMetadataDetail {
                    title,
                    description,
                    value,
                    value_label,
                },
            ))
        })
        .collect()
}

/// 在线检查更新结果缓存时间（秒），30 分钟。
/// 在线检查更新结果缓存时间（秒），30 分钟。
/// Docker Hub 的 tags 接口对匿名访问有 IP 维度的限流，30 分钟 TTL 既能让用户
/// 看到红点提醒，又能避免短时间内重复请求被限流。
const UPDATE_CHECK_TTL_SECS: i64 = 1800;

/// 缓存的余额条目（含时间戳）
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedBalance {
    /// 缓存时间（Unix 秒）
    cached_at: f64,
    /// 缓存的余额数据
    data: BalanceResponse,
    /// 当前生效试用/奖励额度的最早到期时间（Unix 秒）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    valid_until: Option<f64>,
    /// 若该快照已在对应的 `QuotaExceeded` 禁用周期内采集确认，记录其 episode 标识
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confirmed_quota_exceeded_episode: Option<String>,
    /// 若已确认对应的 `QuotaExceeded` 耗尽周期已结束且凭据仍保持禁用，记录其 episode 标识以避免重复请求上游
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retired_quota_exceeded_episode: Option<String>,
}

fn available_models_response(
    id: u64,
    selection_mode: ModelSelectionMode,
    response: ListAvailableModelsResponse,
) -> AvailableModelsResponse {
    let models = response
        .models
        .into_iter()
        .map(|model| {
            let supported_efforts = model.supported_efforts();
            let (max_input_tokens, max_output_tokens) = model
                .token_limits
                .map(|limits| (limits.max_input_tokens, limits.max_output_tokens))
                .unwrap_or((None, None));
            AvailableModelItem {
                model_id: model.model_id,
                model_name: model.model_name,
                description: model.description,
                max_input_tokens,
                max_output_tokens,
                rate_multiplier: model.rate_multiplier,
                rate_unit: model.rate_unit,
                supported_efforts,
            }
        })
        .collect();

    AvailableModelsResponse {
        id,
        selection_mode,
        models,
    }
}

fn validate_model_id(model_id: &str) -> Result<&str, AdminServiceError> {
    let model_id = model_id.trim();
    if model_id.is_empty() {
        return Err(AdminServiceError::InvalidCredential(
            "模型 ID 不能为空".to_string(),
        ));
    }
    if model_id.len() > 256 || model_id.chars().any(char::is_control) {
        return Err(AdminServiceError::InvalidCredential(
            "模型 ID 格式无效".to_string(),
        ));
    }
    if model_id.eq_ignore_ascii_case("auto") {
        return Err(AdminServiceError::InvalidCredential(
            "自动路由模型不支持直接测试，请选择具体模型".to_string(),
        ));
    }
    Ok(model_id)
}

/// 单条凭据导入结果（服务端内部用，映射为 SSE 事件）
pub(crate) enum ImportStatus {
    Verified,
    /// 直接导入（未验活）成功
    Imported,
    Duplicate,
    Failed,
}

pub(crate) struct ImportItemResult {
    pub status: ImportStatus,
    pub credential_id: Option<u64>,
    pub email: Option<String>,
    pub balance: Option<BalanceResponse>,
    pub error: Option<String>,
    pub rolled_back: bool,
}

impl ImportItemResult {
    /// 转换为 SSE 事件（携带在数组中的下标）
    pub fn into_event(self, index: usize) -> BatchImportEvent {
        let status = match self.status {
            ImportStatus::Verified => "verified",
            ImportStatus::Imported => "imported",
            ImportStatus::Duplicate => "duplicate",
            ImportStatus::Failed => "failed",
        }
        .to_string();
        BatchImportEvent {
            index: Some(index),
            status,
            credential_id: self.credential_id,
            email: self.email,
            usage: self.balance.as_ref().map(|b| {
                format!(
                    "{:.0}/{:.0}",
                    b.current_usage.round(),
                    b.usage_limit.round()
                )
            }),
            subscription: self.balance.and_then(|b| b.subscription_title),
            error: self.error,
            rolled_back: if self.rolled_back { Some(true) } else { None },
            summary: None,
        }
    }
}

/// 缓存的"检查更新"结果
#[derive(Debug, Clone)]
struct CachedUpdateCheck {
    /// 缓存时间
    cached_at: DateTime<Utc>,
    /// 拉取到的更新信息
    info: UpdateCheckInfo,
}

#[derive(Debug, Clone)]
struct RuntimeUpdateConfig {
    previous_version: Option<String>,
    last_applied_at: Option<String>,
    github_token: Option<String>,
    auto_apply: bool,
    auto_apply_time: String,
}

impl RuntimeUpdateConfig {
    fn from_config(config: &Config) -> Self {
        Self {
            previous_version: config.update_previous_version.clone(),
            last_applied_at: config.update_last_applied_at.clone(),
            github_token: config.github_token.clone(),
            auto_apply: config.update_auto_apply,
            auto_apply_time: config.update_auto_apply_time.clone(),
        }
    }

    fn response(&self) -> UpdateConfigResponse {
        UpdateConfigResponse {
            previous_version: self.previous_version.clone(),
            last_applied_at: self.last_applied_at.clone(),
            github_token_set: self
                .github_token
                .as_deref()
                .map(|t| !t.trim().is_empty())
                .unwrap_or(false),
            auto_apply: self.auto_apply,
            auto_apply_time: self.auto_apply_time.clone(),
        }
    }
}

/// Admin 服务
///
/// 封装所有 Admin API 的业务逻辑
pub struct AdminService {
    token_manager: Arc<MultiTokenManager>,
    kiro_provider: Option<Arc<KiroProvider>>,
    balance_cache: Mutex<HashMap<u64, CachedBalance>>,
    cache_path: Option<PathBuf>,
    /// 已注册的端点名称集合（用于 add_credential 校验）
    known_endpoints: HashSet<String>,
    /// 代理 IP 池管理器
    proxy_pool: ProxyPoolManager,
    /// 在线镜像更新运行时配置
    update_config: Mutex<RuntimeUpdateConfig>,
    /// 凭据 metadata schema；设置页修改后即时生效。
    credential_metadata_schema: Mutex<serde_json::Value>,
    /// 最近一次"检查更新"结果（带 TTL，用于减少 GitHub API 调用）
    update_check_cache: Mutex<Option<CachedUpdateCheck>>,
    /// 进行中的 IdC 设备授权会话
    idc_sessions: Arc<Mutex<HashMap<String, IdcAuthSession>>>,
    /// 进行中的 Social 登录会话
    social_sessions: Arc<Mutex<HashMap<String, SocialAuthSession>>>,
    /// 请求链路追踪存储（用于日志治理：开关 + 保留天数运行时可改）
    trace_store: Option<crate::admin::trace_db::SharedTraceStore>,
    /// 用量日志记录器（用于日志治理：保留天数运行时可改）
    usage_recorder: Option<crate::admin::usage_stats::SharedRecorder>,
    /// prompt cache 本地计量模拟句柄（开关运行时可改）
    cache_meter: Option<crate::anthropic::cache_metering::SharedCacheMeter>,
    /// 自定义响应头管理器（热重载）
    custom_headers: Option<crate::model::custom_headers::CustomHeadersManager>,
    custom_headers_update_lock: Mutex<()>,
    /// 上游内容过滤拒答自动回退管理器（热重载）
    refusal_fallback: Option<crate::model::refusal_fallback::RefusalFallbackManager>,
    refusal_fallback_update_lock: Mutex<()>,
    quota_alerts: Result<Arc<QuotaAlerts>, String>,
}

/// Social / Portal 登录会话状态
struct SocialAuthSession {
    auth_endpoint: String,
    /// 发起时生成的 state，用于 Social 流程 CSRF 验证
    state: String,
    code_verifier: String,
    redirect_uri: String,
    expires_at: DateTime<Utc>,
    /// 回调状态机上下文（本地回调服务器与远程手动完成共享 leg-2 状态）
    callback_ctx: Arc<social::PortalCallbackContext>,
    /// 收到 OAuth 回调时的最终结果（Social / ExternalIdp / AwsIdc / Error）
    callback_rx: tokio::sync::Mutex<tokio::sync::oneshot::Receiver<social::PortalCallbackResult>>,
    cred_template: KiroCredentials,
    proxy: Option<ProxyConfig>,
    /// Drop 时自动关闭回调服务器并释放端口
    _server_handle: social::ServerHandle,
    /// 重新登录时更新此凭据的 Token（非 None 时更新已有凭据而非创建新凭据）
    relogin_target_id: Option<u64>,
}

/// IdC 设备授权会话状态
struct IdcAuthSession {
    region: String,
    start_url: String,
    client_id: String,
    client_secret: String,
    device_code: String,
    expires_at: DateTime<Utc>,
    poll_interval: i64,
    /// 登录成功后写入的凭据配置
    cred_template: KiroCredentials,
    /// 用于发起 token 请求的代理
    proxy: Option<ProxyConfig>,
    /// 重新登录时更新此凭据的 Token（非 None 时更新已有凭据而非创建新凭据）
    relogin_target_id: Option<u64>,
}

/// 身份提供商：默认 Start URL 为 AWS Builder ID，自定义 Start URL 为企业 IAM Identity Center
fn idc_provider_for(start_url: &str) -> &'static str {
    if start_url == BUILDER_ID_START_URL {
        "BuilderId"
    } else {
        "Enterprise"
    }
}

/// 解析自动更新触发时间（`HH:MM`，本地 24 小时制）。允许 `H:M` 简写，
/// 例如 `3:0`；解析失败时返回原字符串，便于错误信息提示。
fn parse_auto_apply_time(value: &str) -> Result<(u32, u32), AdminServiceError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(AdminServiceError::InvalidCredential(
            "自动更新时间不能为空".to_string(),
        ));
    }
    let mut parts = trimmed.splitn(2, ':');
    let hour_str = parts.next().unwrap_or("");
    let minute_str = parts.next().unwrap_or("");
    let hour: u32 = hour_str.parse().map_err(|_| {
        AdminServiceError::InvalidCredential(format!(
            "自动更新时间格式无效：{}（应为 HH:MM）",
            value
        ))
    })?;
    let minute: u32 = minute_str.parse().map_err(|_| {
        AdminServiceError::InvalidCredential(format!(
            "自动更新时间格式无效：{}（应为 HH:MM）",
            value
        ))
    })?;
    if hour > 23 || minute > 59 {
        return Err(AdminServiceError::InvalidCredential(format!(
            "自动更新时间超出范围：{}（HH 0-23，MM 0-59）",
            value
        )));
    }
    Ok((hour, minute))
}

/// 把 HH:MM 规范化成 `HH:MM`（两位补零），方便存储和比较。
fn normalize_auto_apply_time(value: &str) -> Result<String, AdminServiceError> {
    let (h, m) = parse_auto_apply_time(value)?;
    Ok(format!("{:02}:{:02}", h, m))
}

/// GitHub `repos/{owner}/{repo}/releases/tags/{tag}` 返回 JSON 中我们关心
/// 的字段，用于在「检查更新」结果里附带本次发布的 changelog。
#[derive(Debug, Deserialize)]
struct GitHubRelease {
    #[serde(default)]
    name: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    published_at: String,
    #[serde(default)]
    tag_name: String,
}

/// 比较两个 semver 字符串。仅按 `MAJOR.MINOR.PATCH` 三段数字比较，忽略
/// 预发布后缀；解析失败的段当作 0 处理（最坏情况下"无更新"）。
fn compare_semver(current: &str, latest: &str) -> std::cmp::Ordering {
    parse_semver_core(current).cmp(&parse_semver_core(latest))
}

/// 解析 semver 三段数字，解析失败的段作 0；用于 latest tag 的稳定排序。
fn parse_semver_core(value: &str) -> [u32; 3] {
    let core = value
        .trim_start_matches('v')
        .split(|c: char| c == '-' || c == '+')
        .next()
        .unwrap_or("");
    let mut out = [0u32; 3];
    for (i, part) in core.splitn(3, '.').enumerate() {
        if i >= 3 {
            break;
        }
        out[i] = part.parse::<u32>().unwrap_or(0);
    }
    out
}

/// 当前构建类型。在线更新走"下载 GitHub Releases 二进制 + 进程退出由
/// docker restart policy 接管重启"的方案。
const BUILD_TYPE: &str = "binary";

/// 暂存路径：下载到 `<exe>.staged`，原子替换前再 mv 到 `<exe>`。
/// 暂存路径：下载到 `<exe>.staged-<version>`，原子替换前再 mv 到 `<exe>`。
/// 文件名中带版本号，便于 apply 复用 pull 已下载的二进制（命中时跳过重新下载）。
fn staged_binary_path(exe: &std::path::Path, version: &str) -> std::path::PathBuf {
    let mut s = exe.as_os_str().to_os_string();
    s.push(format!(
        ".staged-{}",
        version.trim().trim_start_matches('v')
    ));
    std::path::PathBuf::from(s)
}

/// 清理目标版本之外的所有 staged 文件，避免之前下载的旧版本残留干扰。
fn cleanup_other_staged(exe: &std::path::Path, keep_version: &str) {
    let dir = match exe.parent() {
        Some(d) => d,
        None => return,
    };
    let exe_name = match exe.file_name().and_then(|n| n.to_str()) {
        Some(n) => n,
        None => return,
    };
    let keep = format!(
        "{}.staged-{}",
        exe_name,
        keep_version.trim().trim_start_matches('v')
    );
    let prefix = format!("{}.staged-", exe_name);
    let entries = match std::fs::read_dir(dir) {
        Ok(it) => it,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let name = match entry.file_name().into_string() {
            Ok(n) => n,
            Err(_) => continue,
        };
        if name.starts_with(&prefix) && name != keep {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// 将单个凭据映射为嵌套 `Account` 结构
///
/// API Key 凭据无 refreshToken，导出格式无对应字段，跳过。
/// 空字符串字段会被过滤，保持导出 JSON 整洁。
fn credential_to_export_account(cred: KiroCredentials) -> Option<ExportedAccount> {
    let refresh_token = cred
        .refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)?;

    fn non_empty(value: Option<String>) -> Option<String> {
        value
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    // authMethod 规范化："idc" → "IdC"，其余按 social 处理
    // authMethod 规范化："idc" → "IdC"，"external_idp" 保留，其余按 social 处理
    let auth_method = non_empty(cred.auth_method.clone()).map(|m| {
        if m.eq_ignore_ascii_case("idc")
            || m.eq_ignore_ascii_case("builder-id")
            || m.eq_ignore_ascii_case("iam")
        {
            "IdC".to_string()
        } else if cred.is_external_idp_credential() {
            "external_idp".to_string()
        } else {
            "social".to_string()
        }
    });
    let is_idc = auth_method.as_deref() == Some("IdC");
    let is_external_idp = auth_method.as_deref() == Some("external_idp");

    let provider = non_empty(cred.provider.clone());
    // idp 与 provider 同义；缺失时按认证方式回退到合法的身份提供商
    let idp = provider.clone().unwrap_or_else(|| {
        if is_external_idp {
            "AzureAD"
        } else if is_idc {
            "BuilderId"
        } else {
            "Google"
        }
        .to_string()
    });

    let status = if cred.disabled {
        "unknown".to_string()
    } else {
        "active".to_string()
    };

    // expiresAt → 毫秒时间戳（解析失败或缺失时为 0）
    let expires_at_ms = cred
        .expires_at
        .as_deref()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(0);

    // 订阅：最小可用结构（type + 原始 title）
    let subscription = serde_json::json!({
        "type": subscription_type_from_title(cred.subscription_title.as_deref()),
        "title": cred.subscription_title,
    });
    let now_ms = Utc::now().timestamp_millis();
    let usage = serde_json::json!({
        "current": 0,
        "limit": 0,
        "percentUsed": 0,
        "lastUpdated": now_ms,
    });

    // 仅导出真实 profileArn，跳过 BuilderID 占位符
    let profile_arn = cred.effective_profile_arn().map(str::to_string);

    let credentials = ExportedCredentials {
        access_token: non_empty(cred.access_token).unwrap_or_default(),
        csrf_token: String::new(),
        refresh_token: Some(refresh_token),
        client_id: non_empty(cred.client_id),
        client_secret: non_empty(cred.client_secret),
        region: non_empty(cred.region.clone())
            .or_else(|| non_empty(cred.auth_region.clone()))
            .or_else(|| non_empty(cred.api_region.clone())),
        start_url: non_empty(cred.start_url.clone()),
        token_endpoint: non_empty(cred.token_endpoint.clone()),
        issuer_url: non_empty(cred.issuer_url.clone()),
        scopes: non_empty(cred.scopes.clone()),
        expires_at: expires_at_ms,
        auth_method,
        provider: provider.clone(),
    };

    Some(ExportedAccount {
        id: uuid::Uuid::new_v4().to_string(),
        email: non_empty(cred.email).unwrap_or_default(),
        nickname: None,
        idp,
        user_id: None,
        profile_arn,
        machine_id: non_empty(cred.machine_id),
        credentials,
        subscription,
        usage,
        tags: Vec::new(),
        status,
        created_at: now_ms,
        last_used_at: now_ms,
    })
}

/// 由订阅标题推断 `SubscriptionType`（粗粒度，导入方刷新后会自行校正）
fn subscription_type_from_title(title: Option<&str>) -> &'static str {
    let Some(title) = title else { return "Free" };
    let u = title.to_uppercase();
    if u.contains("FREE") {
        "Free"
    } else if u.contains("PRO+") || u.contains("PRO PLUS") || u.contains("PRO_PLUS") {
        "Pro_Plus"
    } else if u.contains("POWER") || u.contains("ENTERPRISE") || u.contains("TEAM") {
        "Enterprise"
    } else if u.contains("PRO") {
        "Pro"
    } else {
        "Free"
    }
}

/// GitHub Release 仓库名（owner/repo）。
/// 在线更新所需的版本号、changelog、二进制资产都从这里取。
const GITHUB_RELEASES_REPO: &str = "ZyphrZero/kiro.rs";

impl AdminService {
    pub fn new(
        token_manager: Arc<MultiTokenManager>,
        known_endpoints: impl IntoIterator<Item = String>,
    ) -> Self {
        let cache_path = token_manager
            .cache_dir()
            .map(|d| d.join("kiro_balance_cache.json"));

        let proxy_pool_path = token_manager.cache_dir().map(|d| d.join("proxy_pool.json"));
        let token_manager_tls_backend = token_manager.config().tls_backend;

        let balance_cache = Self::load_balance_cache_from(&cache_path);
        let update_config = RuntimeUpdateConfig::from_config(token_manager.config());
        let credential_metadata_schema =
            match token_manager.config().credential_metadata_schema.clone() {
                Some(schema) => {
                    let schema = normalize_credential_metadata_schema(schema);
                    match validate_credential_metadata_schema(&schema) {
                        Ok(()) => schema,
                        Err(error) => {
                            tracing::warn!(
                                "配置中的 credentialMetadataSchema 无效，回退内置值: {}",
                                error
                            );
                            credential_metadata_schema()
                        }
                    }
                }
                None => credential_metadata_schema(),
            };

        let svc = Self {
            token_manager,
            kiro_provider: None,
            balance_cache: Mutex::new(balance_cache),
            cache_path,
            known_endpoints: known_endpoints.into_iter().collect(),
            proxy_pool: ProxyPoolManager::new(proxy_pool_path, token_manager_tls_backend),
            update_config: Mutex::new(update_config),
            credential_metadata_schema: Mutex::new(credential_metadata_schema),
            update_check_cache: Mutex::new(None),
            idc_sessions: Arc::new(Mutex::new(HashMap::new())),
            social_sessions: Arc::new(Mutex::new(HashMap::new())),
            trace_store: None,
            usage_recorder: None,
            cache_meter: None,
            custom_headers: None,
            custom_headers_update_lock: Mutex::new(()),
            refusal_fallback: None,
            refusal_fallback_update_lock: Mutex::new(()),
            quota_alerts: Err("额度告警服务尚未初始化".into()),
        };

        // 后台任务：每 5 分钟清理过期的登录会话，防止内存泄漏
        {
            let idc = Arc::clone(&svc.idc_sessions);
            let social = Arc::clone(&svc.social_sessions);
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(300));
                loop {
                    interval.tick().await;
                    let now = Utc::now();
                    idc.lock().retain(|_, s| now < s.expires_at);
                    social.lock().retain(|_, s| now < s.expires_at);
                }
            });
        }

        svc
    }

    pub fn cost_store(&self) -> Option<&super::costs::CostStore> {
        self.kiro_provider.as_ref()?.cost_store()
    }

    pub fn with_kiro_provider(mut self, provider: Arc<KiroProvider>) -> Self {
        self.kiro_provider = Some(provider);
        self
    }

    pub fn with_quota_alerts(mut self, interval: std::time::Duration) -> Self {
        self.quota_alerts = match self.token_manager.cache_dir() {
            Some(directory) => QuotaAlerts::start(
                &directory.join("quota_alerts.db"),
                self.token_manager.clone(),
                interval,
            ),
            None => Err("额度告警需要可持久化的数据目录".into()),
        };
        if let Err(error) = &self.quota_alerts {
            tracing::error!("额度告警不可用（代理服务不受影响）：{error}");
        }
        self
    }

    pub fn quota_alerts(&self) -> Result<&Arc<QuotaAlerts>, AdminServiceError> {
        self.quota_alerts
            .as_ref()
            .map_err(|error| AdminServiceError::InternalError(error.clone()))
    }

    /// 暴露 TokenManager 给 handlers（分组管理需要 count / rename / remove 凭据 groups 字段）
    pub fn token_manager(&self) -> &Arc<MultiTokenManager> {
        &self.token_manager
    }

    /// 注入日志治理句柄（trace 存储 + 用量记录器），用于运行时改保留期/开关。
    pub fn with_log_governance(
        mut self,
        trace_store: Option<crate::admin::trace_db::SharedTraceStore>,
        usage_recorder: Option<crate::admin::usage_stats::SharedRecorder>,
    ) -> Self {
        self.trace_store = trace_store;
        self.usage_recorder = usage_recorder;
        self
    }

    /// 注入 prompt cache 计量模拟句柄，用于运行时切换总开关。
    pub fn with_cache_meter(
        mut self,
        cache_meter: crate::anthropic::cache_metering::SharedCacheMeter,
    ) -> Self {
        self.cache_meter = Some(cache_meter);
        self
    }

    /// 注入自定义响应头管理器
    pub fn with_custom_headers(
        mut self,
        custom_headers: Option<crate::model::custom_headers::CustomHeadersManager>,
    ) -> Self {
        self.custom_headers = custom_headers;
        self
    }

    /// 注入上游内容过滤拒答自动回退管理器
    pub fn with_refusal_fallback(
        mut self,
        refusal_fallback: Option<crate::model::refusal_fallback::RefusalFallbackManager>,
    ) -> Self {
        self.refusal_fallback = refusal_fallback;
        self
    }

    /// 查询 prompt cache 计量模拟配置与运行指标。
    ///
    /// 运行时句柄优先（反映当前真实生效状态）；句柄缺失时回落到 config.json
    /// 显式值、再回落到环境变量与默认值，与启动时的优先级一致，`stats` 为 `null`。
    pub fn get_cache_metering_config(&self) -> CacheMeteringConfigResponse {
        use crate::anthropic::cache_metering::CacheMeter;

        if let Some(meter) = self.cache_meter.as_ref() {
            let stats = meter.stats_total();
            return CacheMeteringConfigResponse {
                enabled: meter.is_enabled(),
                capacity: meter.capacity(),
                persist_enabled: meter.persist_enabled(),
                flush_interval_secs: meter.flush_interval_secs(),
                miss_diagnostics: meter.miss_diagnostics(),
                stats: Some(CacheMeteringStatsResponse {
                    entries_len: meter.len(),
                    hits: stats.hits,
                    misses: stats.misses,
                    miss_no_entry: stats.miss_no_entry,
                    miss_expired: stats.miss_expired,
                    miss_evicted: stats.miss_evicted,
                    miss_no_breakpoint: stats.miss_no_breakpoint,
                    miss_no_seed: stats.miss_no_seed,
                    evicted_total: stats.evicted_total,
                    expired_total: stats.expired_total,
                    tombstone_clears: stats.tombstone_clears,
                }),
            };
        }

        let config = self.token_manager.config();
        CacheMeteringConfigResponse {
            enabled: config
                .cache_metering_enabled
                .or_else(CacheMeter::metering_enabled_from_env)
                .unwrap_or(true),
            capacity: CacheMeter::resolve_capacity(
                config.cache_metering_capacity,
                CacheMeter::capacity_from_env(),
            ),
            persist_enabled: config
                .cache_metering_persist_enabled
                .or_else(CacheMeter::persist_enabled_from_env)
                .unwrap_or(false),
            flush_interval_secs: CacheMeter::resolve_flush_interval_secs(
                config.cache_metering_flush_interval_secs,
                CacheMeter::flush_interval_from_env(),
            ),
            miss_diagnostics: config
                .cache_metering_miss_diagnostics
                .or_else(CacheMeter::miss_diagnostics_from_env)
                .unwrap_or(true),
            stats: None,
        }
    }

    /// 更新 prompt cache 计量模拟配置：改运行时原子值 + 持久化到 config.json。
    pub fn set_cache_metering_config(
        &self,
        req: SetCacheMeteringConfigRequest,
    ) -> Result<CacheMeteringConfigResponse, AdminServiceError> {
        let Some(enabled) = req.enabled else {
            return Err(AdminServiceError::InvalidCredential(
                "请提供 enabled 字段".to_string(),
            ));
        };

        if let Some(meter) = &self.cache_meter {
            meter.set_enabled(enabled);
        }
        if let Err(e) = self
            .token_manager
            .update_config_file(|config| config.cache_metering_enabled = Some(enabled))
        {
            tracing::warn!("持久化 prompt cache 计量开关配置失败: {}", e);
        }

        Ok(self.get_cache_metering_config())
    }

    /// 获取所有凭据状态（兼容旧接口，不分页）
    pub fn get_all_credentials(&self) -> CredentialsStatusResponse {
        self.get_credentials_paged(&CredentialsQuery::default())
    }

    /// 分页、过滤、排序获取凭据状态
    pub fn get_credentials_paged(&self, query: &CredentialsQuery) -> CredentialsStatusResponse {
        let snapshot = self.token_manager.snapshot();
        let exposed_current_id = if self.token_manager.get_load_balancing_mode() == "balanced" {
            0
        } else {
            snapshot.current_id
        };
        let default_endpoint = self.token_manager.config().default_endpoint.clone();
        let metadata_schema = self.credential_metadata_schema.lock().clone();

        // 一次性快照余额缓存，避免 N 次加锁
        let balance_snapshot: HashMap<u64, CachedBalance> = {
            let cache = self.balance_cache.lock();
            cache.clone()
        };
        let now_ts = Utc::now().timestamp() as f64;

        let total = snapshot.total;
        let available = snapshot.available;

        let credentials: Vec<CredentialStatusItem> = snapshot
            .entries
            .into_iter()
            .map(|entry| {
                let (balance, balance_updated_at) = balance_snapshot
                    .get(&entry.id)
                    .filter(|c| (now_ts - c.cached_at) < BALANCE_CACHE_TTL_SECS as f64)
                    .map(|c| (Some(c.data.clone()), Some(c.cached_at)))
                    .unwrap_or((None, None));
                let metadata = credential_metadata_details(&entry.metadata, &metadata_schema);

                CredentialStatusItem {
                    id: entry.id,
                    priority: entry.priority,
                    load_factor: entry.load_factor,
                    disabled: entry.disabled,
                    failure_count: entry.failure_count,
                    total_failure_count: entry.total_failure_count,
                    is_current: entry.id == exposed_current_id,
                    expires_at: entry.expires_at,
                    auth_method: entry.auth_method,
                    provider: entry.provider,
                    has_profile_arn: entry.has_profile_arn,
                    profile_arn: entry.profile_arn,
                    refresh_token_hash: entry.refresh_token_hash,
                    api_key_hash: entry.api_key_hash,
                    masked_api_key: entry.masked_api_key,
                    email: entry.email,
                    subscription_title: entry.subscription_title,
                    success_count: entry.success_count,
                    last_used_at: entry.last_used_at.clone(),
                    has_proxy: entry.has_proxy,
                    proxy_temporary_direct: entry.proxy_temporary_direct,
                    proxy_url: entry.proxy_url,
                    refresh_failure_count: entry.refresh_failure_count,
                    disabled_reason: entry.disabled_reason,
                    throttled_remaining_secs: entry.throttled_remaining_secs,
                    endpoint: entry.endpoint.unwrap_or_else(|| default_endpoint.clone()),
                    groups: entry.groups,
                    source_channel: entry.source_channel,
                    metadata,
                    balance,
                    balance_updated_at,
                    created_at: entry.created_at,
                    region: entry.region,
                    start_url: entry.start_url,
                }
            })
            .collect();

        // 全量各状态统计（不受分页和筛选影响，供前端状态账条展示全局概览）
        let credential_state = |credential: &CredentialStatusItem| {
            if credential.disabled {
                match credential.disabled_reason.as_deref() {
                    Some("QuotaExceeded") => "quota",
                    Some("Suspended") => "suspended",
                    _ => "dead",
                }
            } else if credential.throttled_remaining_secs.unwrap_or(0) > 0 {
                "throttled"
            } else if credential.balance.as_ref().is_some_and(|balance| balance.remaining <= 0.0 || balance.usage_percentage >= 100.0) {
                "quota"
            } else {
                "healthy"
            }
        };
        let mut healthy_count = 0;
        let mut throttled_count = 0;
        let mut quota_count = 0;
        let mut dead_count = 0;
        let mut suspended_count = 0;
        for c in &credentials {
            match credential_state(c) {
                "healthy" => healthy_count += 1,
                "throttled" => throttled_count += 1,
                "quota" => quota_count += 1,
                "suspended" => suspended_count += 1,
                _ => dead_count += 1,
            }
        }
        let state_counts = CredentialStateCounts {
            healthy: healthy_count,
            throttled: throttled_count,
            quota: quota_count,
            dead: dead_count,
            suspended: suspended_count,
            total: credentials.len(),
        };

        // 1. 过滤
        let mut filtered: Vec<CredentialStatusItem> = credentials
            .into_iter()
            .filter(|c| {
                // 搜索过滤
                if let Some(search) = query.effective_search() {
                    let q = search.to_lowercase();
                    let match_email = c
                        .email
                        .as_deref()
                        .map(|s| s.to_lowercase().contains(&q))
                        .unwrap_or(false);
                    let match_channel = c
                        .source_channel
                        .as_deref()
                        .map(|s| s.to_lowercase().contains(&q))
                        .unwrap_or(false);
                    let match_key = c
                        .masked_api_key
                        .as_deref()
                        .map(|s| s.to_lowercase().contains(&q))
                        .unwrap_or(false);
                    let match_id = c.id.to_string().contains(&q);
                    let match_endpoint = c.endpoint.to_lowercase().contains(&q);
                    if !match_email && !match_channel && !match_key && !match_id && !match_endpoint
                    {
                        return false;
                    }
                }

                // 分组过滤
                if let Some(group) = query.effective_group() {
                    if group == "__none__" {
                        if !c.groups.is_empty() {
                            return false;
                        }
                    } else if !c.groups.iter().any(|g| g == group) {
                        return false;
                    }
                }

                // 状态过滤 (healthy / available, cooling / throttled, disabled / dead, overage / quota)
                if let Some(status) = query.effective_status() {
                    match status {
                        "all" => {}
                        "healthy" | "available" if credential_state(c) != "healthy" => return false,
                        "cooling" | "throttled" if credential_state(c) != "throttled" => return false,
                        "disabled" if !c.disabled => return false,
                        "dead" if credential_state(c) != "dead" => return false,
                        "overage" | "quota" if credential_state(c) != "quota" => return false,
                        "suspended" if credential_state(c) != "suspended" => return false,
                        _ => {}
                    }
                }

                // 等级过滤（与前端 detectTier 的取值保持一致）
                if let Some(tier) = query.effective_tier() {
                    let t = c.subscription_title.as_deref().unwrap_or("").to_lowercase();
                    let is_pro_plus = t.contains("pro+") || t.contains("pro plus");
                    let is_pro = t.contains("pro");
                    let is_power = t.contains("power");
                    let is_free = t.contains("free");
                    let is_student = t.contains("student");
                    match tier {
                        "pro" if !is_pro || is_pro_plus => return false,
                        "pro_plus" if !is_pro_plus => return false,
                        "power" if !is_power => return false,
                        "student" if !is_student => return false,
                        "free" if !is_free => return false,
                        "unknown" if is_pro || is_power || is_free || is_student => {
                            return false;
                        }
                        _ => {}
                    }
                }

                true
            })
            .collect();

        let filtered_total = filtered.len();

        // 2. 排序
        let sort_dir_asc = query.effective_sort_dir().eq_ignore_ascii_case("asc");
        let sort_field = query.effective_sort_field().unwrap_or("manual");

        if sort_field == "manual" {
            let invert = self.token_manager.get_invert_priority();
            filtered.sort_by_key(|credential| (priority_key(credential.priority, invert), credential.id));
        } else {
            filtered.sort_by(|a, b| {
                let cmp = match sort_field {
                    "priority" => a.priority.cmp(&b.priority),
                    "successCount" | "success_count" => a.success_count.cmp(&b.success_count),
                    "totalFailureCount" | "total_failure_count" => {
                        a.total_failure_count.cmp(&b.total_failure_count)
                    }
                    "id" => a.id.cmp(&b.id),
                    "name" => {
                        let na = a
                            .email
                            .as_deref()
                            .or(a.source_channel.as_deref())
                            .unwrap_or("");
                        let nb = b
                            .email
                            .as_deref()
                            .or(b.source_channel.as_deref())
                            .unwrap_or("");
                        na.to_lowercase().cmp(&nb.to_lowercase())
                    }
                    "status" => {
                        let rank = |c: &CredentialStatusItem| -> u8 {
                            if c.disabled {
                                3
                            } else if c.throttled_remaining_secs.unwrap_or(0) > 0 {
                                2
                            } else if c.is_current {
                                0
                            } else {
                                1
                            }
                        };
                        rank(a).cmp(&rank(b))
                    }
                    "lastUsedAt" | "last_used_at" => match (&a.last_used_at, &b.last_used_at) {
                        (None, None) => std::cmp::Ordering::Equal,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (Some(ta), Some(tb)) => ta.cmp(tb),
                    },
                    "createdAt" | "created_at" => match (&a.created_at, &b.created_at) {
                        (None, None) => std::cmp::Ordering::Equal,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (Some(ta), Some(tb)) => ta.cmp(tb),
                    },
                    "balance" => {
                        let rem_a = a.balance.as_ref().map(|b| b.remaining);
                        let rem_b = b.balance.as_ref().map(|b| b.remaining);
                        match (rem_a, rem_b) {
                            (Some(ra), Some(rb)) => {
                                ra.partial_cmp(&rb).unwrap_or(std::cmp::Ordering::Equal)
                            }
                            (Some(_), None) => std::cmp::Ordering::Less,
                            (None, Some(_)) => std::cmp::Ordering::Greater,
                            (None, None) => {
                                let pct_a = a.balance.as_ref().map(|b| b.usage_percentage);
                                let pct_b = b.balance.as_ref().map(|b| b.usage_percentage);
                                match (pct_a, pct_b) {
                                    (Some(pa), Some(pb)) => {
                                        pb.partial_cmp(&pa).unwrap_or(std::cmp::Ordering::Equal)
                                    }
                                    _ => std::cmp::Ordering::Equal,
                                }
                            }
                        }
                    }
                    _ => a.priority.cmp(&b.priority),
                };

                let ordered_cmp = if sort_dir_asc { cmp } else { cmp.reverse() };
                if ordered_cmp == std::cmp::Ordering::Equal {
                    a.id.cmp(&b.id)
                } else {
                    ordered_cmp
                }
            });
        }

        // 3. 分页
        let page_size = query.effective_page_size();
        let (page, page_size_opt, result_credentials) = if page_size > 0 {
            let page = query.effective_page();
            let start = page.saturating_sub(1).saturating_mul(page_size);
            let paged = filtered.into_iter().skip(start).take(page_size).collect();
            (Some(page), Some(page_size), paged)
        } else {
            (None, None, filtered)
        };

        CredentialsStatusResponse {
            total,
            filtered_total: if page_size > 0
                || query.effective_search().is_some()
                || query.effective_group().is_some()
                || query.effective_status().is_some()
                || query.effective_tier().is_some()
            {
                Some(filtered_total)
            } else {
                None
            },
            available,
            page,
            page_size: page_size_opt,
            current_id: exposed_current_id,
            state_counts: Some(state_counts),
            metadata_schema,
            credentials: result_credentials,
        }
    }

    pub fn get_credential_metadata_schema(&self) -> CredentialMetadataSchemaConfig {
        CredentialMetadataSchemaConfig {
            schema: self.credential_metadata_schema.lock().clone(),
        }
    }

    pub fn set_credential_metadata_schema(
        &self,
        req: CredentialMetadataSchemaConfig,
    ) -> Result<CredentialMetadataSchemaConfig, AdminServiceError> {
        validate_credential_metadata_schema(&req.schema)
            .map_err(|error| AdminServiceError::InvalidCredential(error.to_string()))?;
        let schema_for_save = req.schema.clone();
        self.token_manager
            .update_config_file(move |config| {
                config.credential_metadata_schema = Some(schema_for_save);
            })
            .map_err(|error| AdminServiceError::InternalError(error.to_string()))?;
        *self.credential_metadata_schema.lock() = req.schema;
        Ok(self.get_credential_metadata_schema())
    }

    /// 导出凭据为兼容 JSON（嵌套 `Account` 格式）
    ///
    /// 返回的结构体含 refreshToken、accessToken、clientSecret 等敏感字段，
    /// 调用方需自行保证传输与存储安全；按 priority 升序排序，与 UI 列表一致。
    /// `id_filter` 为 None 时导出全部凭据；为 Some 时仅导出集合内的 ID。
    pub fn export_credentials(
        &self,
        id_filter: Option<&HashSet<u64>>,
    ) -> CredentialsExportResponse {
        let mut credentials = self.token_manager.clone_all_credentials();
        if let Some(filter) = id_filter {
            credentials.retain(|c| c.id.map(|id| filter.contains(&id)).unwrap_or(false));
        }
        let invert = self.token_manager.get_invert_priority();
        credentials.sort_by_key(|c| {
            (
                priority_key(c.priority, invert),
                c.id.unwrap_or(u64::MAX),
            )
        });

        let accounts = credentials
            .into_iter()
            .filter_map(credential_to_export_account)
            .collect();

        CredentialsExportResponse {
            version: "1.8.3".to_string(),
            exported_at: Utc::now().timestamp_millis(),
            accounts,
            groups: Vec::new(),
            tags: Vec::new(),
        }
    }

    /// 一键禁用所有"已超额"的凭据（remaining ≤ 0 或 usage_percentage ≥ 100）
    ///
    /// 数据来源是 `balance_cache`，所以前端在调用前最好先触发一次"查询信息"
    /// 或等待后台调度器完成首次刷新。返回 (禁用数量, 跳过数量, 已超额未禁用名单)。
    pub fn disable_quota_exceeded(&self) -> QuotaExceededResult {
        let snapshot = self.token_manager.snapshot();
        let current_id = snapshot.current_id;

        let cache_snapshot: HashMap<u64, CachedBalance> = {
            let cache = self.balance_cache.lock();
            cache.clone()
        };
        let now_ts = Utc::now().timestamp() as f64;

        let mut disabled_ids: Vec<u64> = Vec::new();
        let mut skipped_ids: Vec<u64> = Vec::new();
        let mut switched_current = false;

        for entry in snapshot.entries.iter() {
            if entry.disabled {
                continue;
            }
            let cached = match cache_snapshot.get(&entry.id) {
                Some(c) if (now_ts - c.cached_at) < BALANCE_CACHE_TTL_SECS as f64 => c,
                _ => continue,
            };
            let exceeded = cached.data.remaining <= 0.0 || cached.data.usage_percentage >= 100.0;
            if !exceeded {
                continue;
            }
            match self.token_manager.disable_quota_exceeded(entry.id) {
                Ok(()) => {
                    disabled_ids.push(entry.id);
                    if entry.id == current_id {
                        switched_current = true;
                    }
                }
                Err(e) => {
                    tracing::warn!("一键超额：禁用凭据 #{} 失败: {}", entry.id, e);
                    skipped_ids.push(entry.id);
                }
            }
        }

        if switched_current {
            let _ = self.token_manager.switch_to_next();
        }

        QuotaExceededResult {
            disabled_ids,
            skipped_ids,
        }
    }

    /// 通过历史请求日志排查封号凭据并标记为 Suspended
    pub fn audit_suspended_credentials(
        &self,
        req: Option<AuditSuspendedRequest>,
    ) -> Result<AuditSuspendedResponse, AdminServiceError> {
        let trace_store = self.trace_store.as_ref().ok_or_else(|| {
            AdminServiceError::InternalError("未启用链路追踪存储，无法查询历史日志".to_string())
        })?;

        let req = req.unwrap_or_default();
        let only_disabled = req.only_disabled.unwrap_or(true);

        // 确定待扫描的目标凭据候选集合
        let snapshot = self.token_manager.snapshot();
        let requested_ids = req.credential_ids.filter(|ids| !ids.is_empty())
            .map(|ids| ids.into_iter().collect::<HashSet<_>>());
        let candidate_creds: HashSet<u64> = snapshot.entries.iter()
            .filter(|entry| (!only_disabled || entry.disabled)
                && requested_ids.as_ref().is_none_or(|ids| ids.contains(&entry.id)))
            .map(|entry| entry.id)
            .collect();

        let scanned_count = candidate_creds.len();
        if candidate_creds.is_empty() {
            return Ok(AuditSuspendedResponse {
                scanned_count: 0,
                banned_count: 0,
                updated_count: 0,
                updated_ids: Vec::new(),
                banned_ids: Vec::new(),
            });
        }

        // 从 trace 存储拉取各凭据的错误日志与结果分类
        let error_logs = trace_store.query_credential_error_logs()
            .map_err(|error| AdminServiceError::InternalError(format!("查询封禁历史日志失败: {error}")))?;

        // 匹配封号检查逻辑
        let mut banned_ids: HashSet<u64> = HashSet::new();
        for (cred_id, outcome, snippet) in error_logs {
            if !candidate_creds.contains(&cred_id) {
                continue;
            }
            let is_banned = outcome == crate::admin::trace_db::outcome::ACCOUNT_SUSPENDED
                || snippet.as_deref().is_some_and(|body| {
                    crate::kiro::endpoint::default_is_account_suspended(body)
                        || self.token_manager.matches_suspended_ban_keywords(body)
                });
            if is_banned {
                banned_ids.insert(cred_id);
            }
        }

        let banned_count = banned_ids.len();
        let banned_vec: Vec<u64> = banned_ids.into_iter().collect();

        // 批量更新为 Suspended 并持久化
        let updated_ids = self
            .token_manager
            .batch_mark_suspended(&banned_vec)
            .map_err(|e| AdminServiceError::InternalError(e.to_string()))?;
        let updated_count = updated_ids.len();

        tracing::info!(
            "历史日志排查封号完成: 扫描 {} 个凭据，命中 {} 个封号特征，新标记 {} 个凭据为 Suspended",
            scanned_count,
            banned_count,
            updated_count
        );

        Ok(AuditSuspendedResponse {
            scanned_count,
            banned_count,
            updated_count,
            updated_ids,
            banned_ids: banned_vec,
        })
    }

    /// 设置凭据禁用状态
    pub fn set_disabled(&self, id: u64, disabled: bool) -> Result<(), AdminServiceError> {
        // 先获取当前凭据 ID，用于判断是否需要切换
        let snapshot = self.token_manager.snapshot();
        let current_id = snapshot.current_id;

        self.token_manager
            .set_disabled(id, disabled)
            .map_err(|e| self.classify_error(e, id))?;

        // 只有禁用的是当前凭据时才尝试切换到下一个
        if disabled && id == current_id {
            let _ = self.token_manager.switch_to_next();
        }
        Ok(())
    }

    /// 设置凭据优先级
    pub fn set_priority(&self, id: u64, priority: u32) -> Result<(), AdminServiceError> {
        self.token_manager
            .set_priority(id, priority)
            .map_err(|e| self.classify_error(e, id))
    }

    /// 设置凭据负载因子（均衡模式下的调度权重）
    pub fn set_load_factor(&self, id: u64, load_factor: u32) -> Result<(), AdminServiceError> {
        self.token_manager
            .set_load_factor(id, load_factor)
            .map_err(|e| self.classify_error(e, id))
    }

    /// 重置失败计数并重新启用
    pub fn reset_and_enable(&self, id: u64) -> Result<(), AdminServiceError> {
        self.token_manager
            .reset_and_enable(id)
            .map_err(|e| self.classify_error(e, id))
    }

    pub fn clear_throttle(&self, id: u64) -> Result<(), AdminServiceError> {
        self.token_manager
            .clear_throttle(id)
            .map_err(|e| self.classify_error(e, id))
    }

    pub fn reset_success_count(&self, id: Option<u64>) -> Result<u32, AdminServiceError> {
        self.token_manager
            .reset_success_count(id)
            .map_err(|e| self.classify_error(e, id.unwrap_or(0)))
    }

    /// 获取凭据余额（带缓存）
    pub async fn get_balance(&self, id: u64) -> Result<BalanceResponse, AdminServiceError> {
        // 先查缓存
        {
            let cache = self.balance_cache.lock();
            if let Some(cached) = cache.get(&id) {
                let now = Utc::now().timestamp() as f64;
                if (now - cached.cached_at) < BALANCE_CACHE_TTL_SECS as f64 {
                    tracing::debug!("凭据 #{} 余额命中缓存", id);
                    return Ok(cached.data.clone());
                }
            }
        }

        // 缓存未命中或已过期，从上游获取
        let pre_episode = self.current_quota_exceeded_episode(id);
        let (balance, valid_until) = self.fetch_balance(id).await?;
        let post_episode = self.current_quota_exceeded_episode(id);

        // 更新缓存：若查询前后凭据始终处于同一 QuotaExceeded 周期且未跨过重置点，保留/标记禁用后确认快照
        {
            let now_ts = Utc::now().timestamp() as f64;
            let mut cache = self.balance_cache.lock();
            let previous = cache.get(&id);
            let same_episode = pre_episode
                .filter(|episode| post_episode.as_ref() == Some(episode));
            let confirmed_quota_exceeded_episode = same_episode.as_ref().and_then(|episode| {
                let reset_due =
                    quota_reset_is_due(valid_reset_timestamp(balance.next_reset_at), now_ts);
                let already_retired = previous.is_some_and(|prev| {
                    prev.retired_quota_exceeded_episode.as_deref() == Some(episode.as_str())
                });
                let had_relevant_reset = previous
                    .and_then(|prev| quota_exceeded_relevant_reset_at(prev, episode))
                    .is_some();
                let untouched_new_cycle = !had_relevant_reset
                    && balance.current_usage == 0.0
                    && balance.remaining > 0.0;
                (!reset_due && !already_retired && !untouched_new_cycle)
                    .then(|| episode.clone())
            });
            let retired_quota_exceeded_episode = same_episode.and_then(|episode| {
                previous
                    .filter(|prev| {
                        prev.retired_quota_exceeded_episode.as_deref() == Some(episode.as_str())
                    })
                    .map(|_| episode)
            });
            cache.insert(
                id,
                CachedBalance {
                    cached_at: now_ts,
                    data: balance.clone(),
                    valid_until,
                    confirmed_quota_exceeded_episode,
                    retired_quota_exceeded_episode,
                },
            );
        }
        self.save_balance_cache();

        Ok(balance)
    }

    fn current_quota_exceeded_episode(&self, id: u64) -> Option<String> {
        self.token_manager
            .snapshot()
            .entries
            .into_iter()
            .find(|entry| entry.id == id)
            .and_then(|entry| quota_exceeded_episode(&entry))
    }

    /// 从上游获取余额（无缓存）
    async fn fetch_balance(&self, id: u64) -> Result<(BalanceResponse, Option<f64>), AdminServiceError> {
        let usage = self
            .token_manager
            .get_usage_limits_for(id)
            .await
            .map_err(|e| {
                if e.downcast_ref::<RefreshTokenInvalidError>().is_some() {
                    self.token_manager.mark_quota_exceeded_refresh_token_invalid(id);
                }
                self.classify_balance_error(e, id)
            })?;

        let now = Utc::now().timestamp() as f64;
        let (current_usage, usage_limit) = usage
            .credit_totals_at(now)
            .ok_or(AdminServiceError::InvalidBalance { id })?;
        // 允许 remaining 显示为负值：开启超额后实际使用可能超过限额，
        // 直接保留差值便于在 UI 中体现"已欠多少"。
        let remaining = usage_limit - current_usage;
        if let Some(store) = self.cost_store() {
            store.observe_balance(id, serde_json::json!({
                "usedCredits": current_usage,
                "totalCredits": usage_limit,
                "remainingCredits": remaining,
                "nextResetAt": usage.next_reset_at(),
                "overageEnabled": usage.overage_enabled(),
                "buckets": usage.cost_balance_buckets(now),
            }));
        }
        // usage_percentage 同理保留真实值，超额时 > 100%。
        let usage_percentage = if usage_limit > 0.0 {
            current_usage / usage_limit * 100.0
        } else {
            0.0
        };

        Ok((
            BalanceResponse {
                id,
                subscription_title: usage.subscription_title().map(|s| s.to_string()),
                current_usage,
                usage_limit,
                remaining,
                usage_percentage,
                next_reset_at: usage.next_reset_at(),
                overage_enabled: usage.overage_enabled(),
                overage_capable: usage.overage_capable(),
                overage_capability_raw: usage
                    .subscription_info
                    .as_ref()
                    .and_then(|s| s.overage_capability.clone()),
            },
            usage.credit_expiry_at(now),
        ))
    }

    /// 获取指定凭据当前可用的模型列表（实时查询上游，成功后更新共享模型缓存）
    pub async fn get_available_models(
        &self,
        id: u64,
    ) -> Result<AvailableModelsResponse, AdminServiceError> {
        let resp = self
            .token_manager
            .get_available_models_for(id)
            .await
            .map_err(|e| self.classify_balance_error(e, id))?;

        Ok(available_models_response(
            id,
            ModelSelectionMode::Specified,
            resp,
        ))
    }

    /// 使用账号池当前选中的可用凭据实时获取模型列表。
    pub async fn get_current_available_models(
        &self,
    ) -> Result<AvailableModelsResponse, AdminServiceError> {
        let snapshot = self.token_manager.snapshot();
        if snapshot.available == 0 {
            return Err(AdminServiceError::InvalidCredential(
                "没有当前可用凭据，无法查询模型列表".to_string(),
            ));
        }

        let (id, response, is_balanced) = self
            .token_manager
            .get_available_models_for_current()
            .await
            .map_err(|error| self.classify_balance_error(error, snapshot.current_id))?;

        let selection_mode = if is_balanced {
            ModelSelectionMode::Balanced
        } else {
            ModelSelectionMode::Priority
        };
        Ok(available_models_response(id, selection_mode, response))
    }

    /// 对指定模型发送真实、最小化的 Kiro 请求。
    pub async fn test_model(
        &self,
        request: ModelTestRequest,
    ) -> Result<ModelTestResponse, AdminServiceError> {
        let model_id = validate_model_id(&request.model_id)?;

        let provider = self
            .kiro_provider
            .as_ref()
            .ok_or_else(|| AdminServiceError::InternalError("Kiro Provider 未配置".to_string()))?;
        let conversation_state = ConversationState::new(Uuid::new_v4().to_string())
            .with_agent_continuation_id(Uuid::new_v4().to_string())
            .with_agent_task_type("vibe")
            .with_chat_trigger_type("MANUAL")
            .with_current_message(CurrentMessage::new(
                UserInputMessage::new("Reply with exactly: OK", model_id).with_origin("AI_EDITOR"),
            ));
        let body = serde_json::to_string(&KiroRequest {
            conversation_state,
            profile_arn: None,
            additional_model_request_fields: None,
        })
        .map_err(|error| AdminServiceError::InternalError(error.to_string()))?;

        let started = std::time::Instant::now();
        let (credential_id, response_text, credit_usage, credit_unit) =
            tokio::time::timeout(std::time::Duration::from_secs(90), async {
                let mut call = provider.call_api(&body, None, None).await
                    .map_err(|error| AdminServiceError::UpstreamError(error.to_string()))?;
                let mut decoder = EventStreamDecoder::new().with_cost_meter(call.cost_meter.take());
                let mut text = String::new();
                let mut credits = 0.0;
                let mut unit = None;
                while let Some(chunk) = call.response.chunk().await
                    .map_err(|error| AdminServiceError::UpstreamError(error.to_string()))? {
                    decoder.feed(&chunk)
                        .map_err(|error| AdminServiceError::UpstreamError(error.to_string()))?;
                    for frame in decoder.decode_iter() {
                        let frame = frame.map_err(|error| AdminServiceError::UpstreamError(
                            format!("模型响应解析失败: {error}")))?;
                        let event = Event::from_frame(frame).map_err(|error| AdminServiceError::UpstreamError(
                            format!("模型事件解析失败: {error}")))?;
                        match event {
                            Event::AssistantResponse(response) => text.push_str(&response.content),
                            Event::Metering(metering) => {
                                credits += metering.usage;
                                if !metering.unit.is_empty() {
                                    unit = Some(metering.unit);
                                }
                            }
                            Event::Error { error_code, error_message } =>
                                return Err(AdminServiceError::UpstreamError(format!("{error_code}: {error_message}"))),
                            Event::Exception { exception_type, message } =>
                                return Err(AdminServiceError::UpstreamError(format!("{exception_type}: {message}"))),
                            _ => {}
                        }
                    }
                }
                if decoder.has_pending_data() {
                    return Err(AdminServiceError::UpstreamError("模型事件流不完整".into()));
                }
                decoder.finish_cost(true).await;
                Ok((call.credential_id, text, credits, unit))
            })
            .await
            .map_err(|_| AdminServiceError::UpstreamError("模型测试请求超时".to_string()))??;

        let response_text = strip_tool_use_xml_leaks(&response_text);
        if response_text.trim().is_empty() {
            return Err(AdminServiceError::UpstreamError(
                "模型返回了空响应".to_string(),
            ));
        }

        Ok(ModelTestResponse {
            model_id: model_id.to_string(),
            credential_id,
            latency_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            response_text,
            credit_usage: (credit_usage > 0.0).then_some(credit_usage),
            credit_unit,
        })
    }

    /// 批量刷新凭据余额（用于后台调度）
    ///
    /// - 启用凭据每轮常规刷新；
    /// - 因 `QuotaExceeded` 暂停调度的凭据：在本周期内仅补采一次禁用后确认快照，后续轮次直接复用封存快照计入池统计，
    ///   直至 `valid_until`（试用/奖励到期）或 `nextResetAt`（计费周期重置）；
    /// - 到达 `nextResetAt` 后：若开启 `quota_reset_recovery_enabled` 则探测并在额度恢复为正数时重新启用；
    ///   若未开启自动恢复，则跨周期后自动退出池统计且不再轮询上游。
    pub async fn refresh_all_balances(&self) -> (usize, usize) {
        let mut alert_round = BalanceRound::default();
        let snapshot = self.token_manager.snapshot();
        let now_ts = Utc::now().timestamp() as f64;
        let quota_recovery_enabled = self.token_manager.quota_reset_recovery_enabled();
        let (cache_snapshot, fallback_reset_at) = {
            let cache = self.balance_cache.lock();
            let fallback = cache
                .values()
                .find_map(|cached| valid_reset_timestamp(cached.data.next_reset_at));
            (cache.clone(), fallback)
        };
        let mut success = 0_usize;
        let mut failure = 0_usize;

        for entry in snapshot.entries.into_iter() {
            if entry.disabled {
                let Some(episode) = quota_exceeded_episode(&entry) else {
                    continue;
                };
                let qe_ts = parse_quota_exceeded_timestamp(&episode);
                let cached = cache_snapshot.get(&entry.id);
                let relevant_reset_at =
                    cached.and_then(|cached| quota_exceeded_relevant_reset_at(cached, &episode));
                let recovery_reset_at = quota_recovery_reset_at(
                    &cache_snapshot,
                    entry.id,
                    &episode,
                    fallback_reset_at,
                );
                let retired_by_cache = cached.is_some_and(|cached| {
                    cached.retired_quota_exceeded_episode.as_deref() == Some(episode.as_str())
                });
                let reset_due = quota_reset_is_due(relevant_reset_at, now_ts);
                let unknown_cycle_expired = relevant_reset_at.is_none()
                    && qe_ts.is_some_and(|ts| now_ts - ts >= UNKNOWN_CYCLE_QUOTA_EXCEEDED_MAX_SECS);
                let cycle_ended = retired_by_cache || reset_due || unknown_cycle_expired;
                let recovery_ready_in_cache = retired_by_cache
                    && cached.is_some_and(|cached| {
                        cached.data.remaining > 0.0
                            || quota_reset_is_due(
                                valid_reset_timestamp(cached.data.next_reset_at),
                                now_ts,
                            )
                    });
                let quota_recovery_probe = quota_recovery_enabled
                    && (recovery_ready_in_cache || quota_reset_is_due(recovery_reset_at, now_ts));

                if cycle_ended && !quota_recovery_probe {
                    alert_round.retired_quota_exceeded.insert(entry.id, episode);
                    continue;
                }

                if !cycle_ended && !quota_recovery_probe {
                    if let Some(cached) = cached.filter(|cached| {
                        cached.confirmed_quota_exceeded_episode.as_deref()
                            == Some(episode.as_str())
                            && cached
                                .valid_until
                                .is_none_or(|expiry| expiry.is_finite() && expiry > now_ts)
                    }) {
                        alert_round.balances.insert(
                            entry.id,
                            BalanceSample {
                                queried_at: cached.cached_at as i64,
                                balance: Some(cached.data.clone()),
                                valid_until: cached.valid_until,
                                invalid_quota: false,
                                confirmed_quota_exceeded_at: Some(episode),
                            },
                        );
                        continue;
                    }
                }

                match self.fetch_balance(entry.id).await {
                    Ok((balance, valid_until)) => {
                        let queried_i64 = Utc::now().timestamp();
                        let queried_ts = queried_i64 as f64;
                        let untouched_new_cycle = relevant_reset_at.is_none()
                            && balance.current_usage == 0.0
                            && balance.remaining > 0.0;
                        let fetched_reset_due = quota_reset_is_due(
                            valid_reset_timestamp(balance.next_reset_at),
                            queried_ts,
                        );

                        // 此路径只恢复此前因额度耗尽而被禁用的账号。即使超额开关
                        // 仍为开启，也不能证明超额额度尚未耗尽；只有订阅额度在新
                        // 计费周期恢复为正数时才重新加入调度。
                        if (quota_recovery_probe || untouched_new_cycle)
                            && quota_recovery_enabled
                            && balance.remaining > 0.0
                        {
                            let remaining = balance.remaining;
                            let recovered = match self.token_manager.recover_quota_exceeded(entry.id)
                            {
                                Ok(true) => {
                                    tracing::info!(
                                        credential_id = entry.id,
                                        remaining,
                                        "上游计费周期已重置，QuotaExceeded 凭据已恢复可用"
                                    );
                                    true
                                }
                                Ok(false) => {
                                    tracing::debug!(
                                        credential_id = entry.id,
                                        "额度恢复探测期间凭据状态已变化，跳过自动恢复"
                                    );
                                    false
                                }
                                Err(error) => {
                                    tracing::warn!(
                                        credential_id = entry.id,
                                        error = %error,
                                        "额度恢复探测确认余额可用，但恢复凭据失败"
                                    );
                                    false
                                }
                            };
                            {
                                let mut cache = self.balance_cache.lock();
                                cache.insert(
                                    entry.id,
                                    CachedBalance {
                                        cached_at: queried_ts,
                                        data: balance.clone(),
                                        valid_until,
                                        confirmed_quota_exceeded_episode: None,
                                        retired_quota_exceeded_episode: (!recovered)
                                            .then(|| episode.clone()),
                                    },
                                );
                            }
                            if recovered {
                                alert_round.balances.insert(
                                    entry.id,
                                    BalanceSample {
                                        queried_at: queried_i64,
                                        balance: Some(balance),
                                        valid_until,
                                        invalid_quota: false,
                                        confirmed_quota_exceeded_at: None,
                                    },
                                );
                            } else {
                                alert_round.retired_quota_exceeded.insert(entry.id, episode);
                            }
                        } else if cycle_ended || untouched_new_cycle || fetched_reset_due {
                            // 耗尽所属计费周期已结束但凭据仍保持禁用（如未开启自动恢复，或上游新周期可用额度仍非正数）：
                            // 若上游已给出未来新周期的 nextResetAt（!fetched_reset_due），持久化 retired 标记避免后续重复请求；
                            // 若上游 nextResetAt 仍停留在过去（短暂延迟未翻篇），仅本轮排除，保留下轮探测机会。
                            {
                                let mut cache = self.balance_cache.lock();
                                cache.insert(
                                    entry.id,
                                    CachedBalance {
                                        cached_at: queried_ts,
                                        data: balance,
                                        valid_until,
                                        confirmed_quota_exceeded_episode: None,
                                        retired_quota_exceeded_episode: (!fetched_reset_due)
                                            .then(|| episode.clone()),
                                    },
                                );
                            }
                            alert_round.retired_quota_exceeded.insert(entry.id, episode);
                        } else {
                            {
                                let mut cache = self.balance_cache.lock();
                                cache.insert(
                                    entry.id,
                                    CachedBalance {
                                        cached_at: queried_ts,
                                        data: balance.clone(),
                                        valid_until,
                                        confirmed_quota_exceeded_episode: Some(episode.clone()),
                                        retired_quota_exceeded_episode: None,
                                    },
                                );
                            }
                            alert_round.balances.insert(
                                entry.id,
                                BalanceSample {
                                    queried_at: queried_i64,
                                    balance: Some(balance),
                                    valid_until,
                                    invalid_quota: false,
                                    confirmed_quota_exceeded_at: Some(episode),
                                },
                            );
                        }
                        success += 1;
                    }
                    Err(e) => {
                        tracing::warn!("后台刷新凭据 #{} 余额失败: {}", entry.id, e);
                        if cycle_ended {
                            alert_round.retired_quota_exceeded.insert(entry.id, episode);
                        } else if self.current_quota_exceeded_episode(entry.id).as_deref()
                            == Some(episode.as_str())
                        {
                            alert_round.balances.insert(
                                entry.id,
                                BalanceSample {
                                    queried_at: Utc::now().timestamp(),
                                    balance: None,
                                    valid_until: None,
                                    invalid_quota: matches!(
                                        e,
                                        AdminServiceError::InvalidBalance { .. }
                                    ),
                                    confirmed_quota_exceeded_at: Some(episode),
                                },
                            );
                        }
                        failure += 1;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                continue;
            }

            match self.fetch_balance(entry.id).await {
                Ok((balance, valid_until)) => {
                    let queried_i64 = Utc::now().timestamp();
                    alert_round.balances.insert(
                        entry.id,
                        BalanceSample {
                            queried_at: queried_i64,
                            balance: Some(balance.clone()),
                            valid_until,
                            invalid_quota: false,
                            confirmed_quota_exceeded_at: None,
                        },
                    );
                    {
                        let mut cache = self.balance_cache.lock();
                        cache.insert(
                            entry.id,
                            CachedBalance {
                                cached_at: queried_i64 as f64,
                                data: balance,
                                valid_until,
                                confirmed_quota_exceeded_episode: None,
                                retired_quota_exceeded_episode: None,
                            },
                        );
                    }
                    success += 1;
                }
                Err(e) => {
                    tracing::warn!("后台刷新凭据 #{} 余额失败: {}", entry.id, e);
                    alert_round.balances.insert(
                        entry.id,
                        BalanceSample {
                            queried_at: Utc::now().timestamp(),
                            balance: None,
                            valid_until: None,
                            invalid_quota: matches!(e, AdminServiceError::InvalidBalance { .. }),
                            confirmed_quota_exceeded_at: None,
                        },
                    );
                    failure += 1;
                }
            }
            // 节流，避免上游限流
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        }

        if success > 0 {
            self.save_balance_cache();
        }
        alert_round.completed_at = Utc::now().timestamp();
        if let Ok(alerts) = &self.quota_alerts {
            alerts.submit(alert_round);
        }
        (success, failure)
    }

    /// 启动余额后台刷新调度器
    ///
    /// - `interval` 为 0 时不启动任务，包括首次刷新
    /// - 启动后等待 3 秒执行首次刷新
    /// - 每轮刷新完成后等待 `interval` 再启动下一轮
    /// - 调用方持有 `Arc<Self>` 即可，任务在后台 tokio runtime 上运行
    pub fn start_balance_refresher(self: &Arc<Self>, interval: std::time::Duration) {
        if interval.is_zero() {
            tracing::info!("余额后台刷新已关闭，仍可通过面板/API 按需查询");
            return;
        }
        tracing::info!(
            "余额后台刷新已启用，每轮完成后等待 {} 秒",
            interval.as_secs()
        );
        let svc = Arc::clone(self);
        tokio::spawn(async move {
            // 启动后稍等片刻，让上游/Token Manager 准备就绪
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            loop {
                let started = std::time::Instant::now();
                let (ok, err) = svc.refresh_all_balances().await;
                tracing::info!(
                    "余额后台刷新完成：成功 {}，失败 {}，耗时 {:.1}s",
                    ok,
                    err,
                    started.elapsed().as_secs_f32()
                );
                tokio::time::sleep(interval).await;
            }
        });
    }

    /// 启动代理池后台健康检查调度器
    ///
    /// - 启动后稍等片刻再执行首次探测
    /// - 之后按 `interval` 周期循环，执行「自动检测 → 探测 → 自动轮换」完整巡检
    /// - 连续探测失败达阈值的代理自动禁用，恢复连通后自动重新启用
    /// - 使用不可用代理的凭据按配置自动轮换或回退直连
    pub fn start_proxy_health_checker(self: &Arc<Self>, interval: std::time::Duration) {
        let svc = Arc::clone(self);
        tokio::spawn(async move {
            // 启动后稍等片刻，让网络/代理就绪
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            loop {
                let started = std::time::Instant::now();
                let result = svc.check_all_proxies().await;
                tracing::info!(
                    "代理池巡检完成：健康 {}，异常 {}，自动禁用 {}，自动恢复 {}，新检测 {}，耗时 {:.1}s",
                    result.healthy,
                    result.unhealthy,
                    result.auto_disabled,
                    result.auto_recovered,
                    result.detected,
                    started.elapsed().as_secs_f32()
                );
                let rotation = &result.rotation;
                if rotation.rotated > 0
                    || rotation.switched_to_direct > 0
                    || rotation.restored_to_proxy > 0
                    || rotation.unresolved > 0
                {
                    tracing::info!(
                        "凭据代理自动轮换：轮换 {}，回退直连 {}，改回代理 {}，无可用代理 {}",
                        rotation.rotated,
                        rotation.switched_to_direct,
                        rotation.restored_to_proxy,
                        rotation.unresolved
                    );
                }
                tokio::time::sleep(interval).await;
            }
        });
    }

    /// 启动无人值守自动更新调度器。
    ///
    /// 任务始终运行，每分钟唤醒一次：
    /// - `update_auto_apply` 关闭时只是记录"未到点"，不做任何远端调用。
    /// - 开启时，比较当前本地时间与 `update_auto_apply_time`，命中目标分钟
    ///   就触发一次 `apply_image_update`。同一目标版本只会被自动应用一次。
    pub fn start_auto_update_scheduler(self: &Arc<Self>) {
        let svc = Arc::clone(self);
        tokio::spawn(async move {
            // 给 Docker socket / compose 元数据探测留点准备时间
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;

            // 同一分钟避免重复触发；记录最近一次应用过的"日期 + 版本"
            let mut last_run_marker: Option<String> = None;
            let mut last_applied_version: Option<String> = None;

            loop {
                let runtime = svc.update_config.lock().clone();
                if runtime.auto_apply {
                    let target = parse_auto_apply_time(&runtime.auto_apply_time).ok();
                    if let Some((target_hour, target_minute)) = target {
                        let now = chrono::Local::now();
                        let date_minute_marker = format!(
                            "{}-{:02}:{:02}",
                            now.format("%Y-%m-%d"),
                            now.hour(),
                            now.minute()
                        );

                        let hit = now.hour() == target_hour && now.minute() == target_minute;
                        let already_ran_this_minute =
                            last_run_marker.as_deref() == Some(date_minute_marker.as_str());

                        if hit && !already_ran_this_minute {
                            last_run_marker = Some(date_minute_marker);
                            let info = svc.check_update(true).await;
                            if info.has_update
                                && !info.latest_version.is_empty()
                                && last_applied_version.as_deref()
                                    != Some(info.latest_version.as_str())
                            {
                                tracing::info!(
                                    "自动更新：到达计划时间 {}，发现新版本 {}（当前 {}），开始应用",
                                    runtime.auto_apply_time,
                                    info.latest_version,
                                    info.current_version
                                );
                                match svc.apply_image_update().await {
                                    Ok(res) => {
                                        tracing::info!("自动更新完成：{}", res.message);
                                        last_applied_version = Some(info.latest_version);
                                    }
                                    Err(e) => {
                                        tracing::warn!("自动更新失败：{}", e);
                                    }
                                }
                            } else {
                                tracing::info!(
                                    "自动更新：到达计划时间 {}，但当前已是最新版本（{}）",
                                    runtime.auto_apply_time,
                                    info.current_version
                                );
                            }
                        }
                    } else {
                        tracing::warn!(
                            "自动更新时间配置无效：{}，跳过本轮检查",
                            runtime.auto_apply_time
                        );
                    }
                }

                // 30 秒粒度足以可靠命中目标分钟，又不会在系统时间漂移下错过
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            }
        });
    }

    /// 添加新凭据
    pub async fn add_credential(
        &self,
        req: AddCredentialRequest,
    ) -> Result<AddCredentialResponse, AdminServiceError> {
        // 默认获取余额（保持单条添加 / 登录路径的既有行为：加完即可见订阅等级）
        self.add_credential_inner(req, true).await
    }

    /// 添加凭据的核心实现。
    ///
    /// - `fetch_balance = true`：添加后主动拉取余额（含订阅等级 / 邮箱）并写入缓存，
    ///   既是"加完即可见"，也作为 API Key 的有效性校验（即"验活"）。
    /// - `fetch_balance = false`：跳过余额拉取，仅落库（"直接导入"路径），
    ///   订阅信息留待首次请求时按需获取。
    async fn add_credential_inner(
        &self,
        req: AddCredentialRequest,
        fetch_balance: bool,
    ) -> Result<AddCredentialResponse, AdminServiceError> {
        validate_credential_metadata(&req.metadata, &self.credential_metadata_schema.lock())
            .map_err(|error| AdminServiceError::InvalidCredential(error.to_string()))?;
        // 校验端点名：未指定则默认合法，指定则必须已注册
        if let Some(ref name) = req.endpoint {
            if !self.known_endpoints.contains(name) {
                let mut known: Vec<&str> =
                    self.known_endpoints.iter().map(|s| s.as_str()).collect();
                known.sort();
                return Err(AdminServiceError::InvalidCredential(format!(
                    "未知端点 \"{}\"，已注册端点: {:?}",
                    name, known
                )));
            }
        }

        // 规范化 auth_method：识别企业 SSO 别名；带 tokenEndpoint 但未声明时推断为 external_idp。
        let auth_method =
            normalize_import_auth_method(&req.auth_method, req.token_endpoint.as_deref());

        // 企业 SSO 导入校验（安全边界）：
        // - 必须同时具备 clientId 与 tokenEndpoint（refresh_external_idp_token 的前提）；
        // - tokenEndpoint / issuerUrl 必须过 Microsoft allow-list，防止把 refreshToken
        //   外发到内网 / 攻击者控制的主机（SSRF / 凭据外泄）。
        if auth_method == "external_idp" {
            let client_id_ok = req
                .client_id
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
            let token_endpoint = req
                .token_endpoint
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let Some(token_endpoint) = token_endpoint else {
                return Err(AdminServiceError::InvalidCredential(
                    "企业 SSO (external_idp) 需要 clientId 和 tokenEndpoint".to_string(),
                ));
            };
            if !client_id_ok {
                return Err(AdminServiceError::InvalidCredential(
                    "企业 SSO (external_idp) 需要 clientId 和 tokenEndpoint".to_string(),
                ));
            }
            validate_external_idp_endpoint(token_endpoint).map_err(|e| {
                AdminServiceError::InvalidCredential(format!("tokenEndpoint 被拒绝: {}", e))
            })?;
            if let Some(issuer) = req
                .issuer_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                validate_external_idp_endpoint(issuer).map_err(|e| {
                    AdminServiceError::InvalidCredential(format!("issuerUrl 被拒绝: {}", e))
                })?;
            }
        }

        // 构建凭据对象
        let email = req.email.clone();
        let new_cred = KiroCredentials {
            id: None,
            access_token: req.access_token,
            refresh_token: req.refresh_token,
            profile_arn: req.profile_arn,
            expires_at: req.expires_at,
            auth_method: Some(auth_method),
            provider: req.provider,
            client_id: req.client_id,
            client_secret: req.client_secret,
            start_url: req.start_url,
            token_endpoint: req.token_endpoint,
            issuer_url: req.issuer_url,
            scopes: req.scopes,
            priority: req.priority,
            load_factor: req.load_factor.max(1),
            region: req.region,
            auth_region: req.auth_region,
            api_region: req.api_region,
            machine_id: req.machine_id,
            email: req.email,
            subscription_title: None, // 将在首次获取使用额度时自动更新
            proxy_url: req.proxy_url,
            proxy_username: req.proxy_username,
            proxy_password: req.proxy_password,
            proxy_auto_assigned: false,
            proxy_temporary_direct: false,
            disabled: false, // 新添加的凭据默认启用
            disabled_reason: None,
            quota_exceeded_at: None,
            self_heal_consecutive_rounds: 0,
            self_heal_total_count: 0,
            last_self_heal_at: None,
            self_heal_model: None,
            kiro_api_key: req.kiro_api_key,
            endpoint: req.endpoint,
            groups: req.groups,
            source_channel: req.source_channel,
            metadata: req.metadata,
            // 创建时间由 token_manager.add_credential 在入库时统一写入
            created_at: None,
        };

        // 调用 token_manager 添加凭据
        let credential_id = self
            .token_manager
            .add_credential(new_cred)
            .await
            .map_err(|e| self.classify_add_error(e))?;

        // 主动获取余额（含订阅等级 / 邮箱）并写入缓存，添加后立即可见。
        // 仅验活路径需要；"直接导入"路径跳过以省掉这次上游往返。
        if fetch_balance {
            if let Err(e) = self.get_balance(credential_id).await {
                tracing::warn!("添加凭据后刷新余额失败（不影响凭据添加）: {}", e);
            }
        }

        Ok(AddCredentialResponse {
            success: true,
            message: format!("凭据添加成功，ID: {}", credential_id),
            credential_id,
            email,
        })
    }

    /// 批量导入的单条处理。
    ///
    /// - `verify = true`（验活路径）：add（内部 refresh + 缓存 balance）→ 显式取余额验活
    ///   → 失败回滚删除。镜像前端旧流程的"add → getCredentialBalance → 失败回滚"。
    /// - `verify = false`（直接导入路径）：仅 add 落库，不取余额、不回滚。
    ///
    /// 全部在服务端完成，便于在 `buffer_unordered` 下有界并发。
    pub async fn import_one_credential(
        &self,
        req: AddCredentialRequest,
        verify: bool,
    ) -> ImportItemResult {
        // 1. add：去重 / 未知端点 / token 刷新失败在此暴露，未插入即无需回滚。
        //    verify=false 时跳过内部余额拉取。
        let resp = match self.add_credential_inner(req, verify).await {
            Ok(r) => r,
            Err(e) => {
                let msg = e.to_string();
                let is_duplicate = msg.contains("凭据已存在") || msg.contains("重复");
                return ImportItemResult {
                    status: if is_duplicate {
                        ImportStatus::Duplicate
                    } else {
                        ImportStatus::Failed
                    },
                    credential_id: None,
                    email: None,
                    balance: None,
                    error: Some(msg),
                    rolled_back: false,
                };
            }
        };

        // 2. 直接导入：add 成功即完成，不做余额验活、不回滚。
        if !verify {
            return ImportItemResult {
                status: ImportStatus::Imported,
                credential_id: Some(resp.credential_id),
                email: resp.email.clone(),
                balance: None,
                error: None,
                rolled_back: false,
            };
        }

        // 3. 验活路径：显式取余额验活（OAuth 正常路径命中 add 内缓存；
        //    API Key 无 token 刷新，余额拉取即真正的验活，失败则回滚）。
        match self.get_balance(resp.credential_id).await {
            Ok(balance) => ImportItemResult {
                status: ImportStatus::Verified,
                credential_id: Some(resp.credential_id),
                email: resp.email.clone(),
                balance: Some(balance),
                error: None,
                rolled_back: false,
            },
            Err(e) => {
                let msg = e.to_string();
                tracing::warn!(
                    "批量导入凭据 #{} 验活失败，回滚删除: {}",
                    resp.credential_id,
                    msg
                );
                // 回滚：直接删除（delete_credential 会清理 balance 缓存与 trace）。
                // 不先 disable——delete 是整条移除，无 enabled 守卫，足够原子。
                let rolled_back = self.delete_credential(resp.credential_id).is_ok();
                ImportItemResult {
                    status: ImportStatus::Failed,
                    credential_id: Some(resp.credential_id),
                    email: resp.email,
                    balance: None,
                    error: Some(msg),
                    rolled_back,
                }
            }
        }
    }

    /// 更新凭据的可编辑字段（email、proxy 等）
    pub fn update_credential(
        &self,
        id: u64,
        req: UpdateCredentialRequest,
    ) -> Result<(), AdminServiceError> {
        if let Some(metadata) = req.metadata.as_ref() {
            validate_credential_metadata(metadata, &self.credential_metadata_schema.lock())
                .map_err(|error| AdminServiceError::InvalidCredential(error.to_string()))?;
        }
        self.token_manager
            .update_credential(
                id,
                req.email.map(|v| if v.is_empty() { None } else { Some(v) }),
                req.proxy_url
                    .map(|v| if v.is_empty() { None } else { Some(v) }),
                req.proxy_username
                    .map(|v| if v.is_empty() { None } else { Some(v) }),
                req.proxy_password
                    .map(|v| if v.is_empty() { None } else { Some(v) }),
                req.groups,
                req.source_channel
                    .map(|v| if v.is_empty() { None } else { Some(v) }),
                req.metadata,
                req.load_factor,
            )
            .map_err(|e| self.classify_error(e, id))
    }

    /// 删除凭据
    pub fn delete_credential(&self, id: u64) -> Result<(), AdminServiceError> {
        self.token_manager
            .delete_credential(id)
            .map_err(|e| self.classify_delete_error(e, id))?;

        // 清理已删除凭据的余额缓存
        self.invalidate_balance_cache(id);

        if let Some(trace_store) = &self.trace_store {
            trace_store.delete_for_credential(id);
        }

        Ok(())
    }

    /// 从磁盘加载最新配置并应用更新，再写回磁盘。
    ///
    /// 每次读最新文件再写，避免多次调用之间字段互相覆盖。
    fn update_config_file(&self, updater: impl FnOnce(&mut Config)) {
        if let Err(error) = self.token_manager.update_config_file(updater) {
            tracing::warn!("保存配置文件失败: {}", error);
        }
    }

    /// 获取全局代理配置
    pub fn get_global_proxy(&self) -> GlobalProxyResponse {
        let proxy = self.token_manager.proxy();
        GlobalProxyResponse {
            proxy_url: proxy.as_ref().map(|p| p.url.clone()),
            proxy_username: proxy.as_ref().and_then(|p| p.username.clone()),
            proxy_password_set: proxy.as_ref().and_then(|p| p.password.as_ref()).is_some(),
        }
    }

    /// 设置全局代理配置（None url 表示清除）并持久化到配置文件
    pub fn set_global_proxy(
        &self,
        url: Option<String>,
        username: Option<String>,
        password: Option<Option<String>>,
    ) -> Result<(), AdminServiceError> {
        if let Some(ref u) = url {
            let normalized = u.to_ascii_lowercase();
            let valid_prefix = [
                "http://",
                "https://",
                "socks4://",
                "socks4a://",
                "socks5://",
                "socks5h://",
            ]
            .iter()
            .any(|scheme| normalized.starts_with(scheme));
            if !valid_prefix {
                return Err(AdminServiceError::InvalidCredential(
                    "代理 URL 格式无效，需以 http://、https://、socks4://、socks4a://、socks5:// 或 socks5h:// 开头"
                        .to_string(),
                ));
            }
        }

        let username_for_save = username.clone().filter(|s| !s.is_empty());
        let current_password = self.token_manager.proxy().and_then(|proxy| proxy.password);
        let password_for_save = match (url.as_ref(), password) {
            (None, _) => None,
            (Some(_), None) => current_password,
            (Some(_), Some(value)) => value.filter(|s| !s.is_empty()),
        };

        let proxy = url.as_deref().map(|u| {
            let mut cfg = ProxyConfig::new(u);
            cfg.username = username_for_save.clone();
            cfg.password = password_for_save.clone();
            cfg
        });
        // 从磁盘加载最新 config 再写；持久化成功后才切换运行时代理，避免半更新。
        let url_for_save = url;
        self.token_manager
            .update_config_file(move |c| {
                c.proxy_url = url_for_save;
                c.proxy_username = username_for_save;
                c.proxy_password = password_for_save;
            })
            .map_err(|error| AdminServiceError::InternalError(error.to_string()))?;
        self.token_manager.set_global_proxy(proxy);
        Ok(())
    }

    /// 获取所有自定义模型配置。
    pub fn get_custom_models(&self) -> CustomModelsConfigResponse {
        let models = crate::model::custom_models::all()
            .into_iter()
            .map(|m| CustomModelItem {
                id: m.id,
                backend_id: m.backend_id,
                display_name: m.display_name,
                context_window: m.context_window,
                max_tokens: m.max_tokens,
                supports_reasoning: m.supports_reasoning,
                owned_by: m.owned_by,
            })
            .collect();
        CustomModelsConfigResponse { models }
    }

    /// 批量替换自定义模型配置（校验 → 持久化 config.json → 热更新内存注册表）。
    pub fn set_custom_models(
        &self,
        req: SetCustomModelsRequest,
    ) -> Result<CustomModelsConfigResponse, AdminServiceError> {
        // 校验必填字段
        for (i, m) in req.models.iter().enumerate() {
            let id = m.id.trim();
            let backend_id = m.backend_id.trim();
            if id.is_empty() || id.len() > 128 || id.chars().any(char::is_control) {
                return Err(AdminServiceError::InvalidCredential(format!(
                    "第 {} 条模型的 id 必须是 1-128 个非控制字符",
                    i + 1,
                )));
            }
            if backend_id.is_empty()
                || backend_id.len() > 256
                || backend_id.chars().any(char::is_control)
            {
                return Err(AdminServiceError::InvalidCredential(format!(
                    "第 {} 条模型（{}）的 backend_id 必须是 1-256 个非控制字符",
                    i + 1,
                    id,
                )));
            }
            if let Some(value) = m.context_window {
                if !(1..=10_000_000).contains(&value) {
                    return Err(AdminServiceError::InvalidCredential(format!(
                        "第 {} 条模型的 contextWindow 必须在 1 到 10000000 之间",
                        i + 1
                    )));
                }
            }
            if let Some(value) = m.max_tokens {
                if !(1..=1_000_000).contains(&value) {
                    return Err(AdminServiceError::InvalidCredential(format!(
                        "第 {} 条模型的 maxTokens 必须在 1 到 1000000 之间",
                        i + 1
                    )));
                }
            }
        }

        let mut seen_ids = HashSet::new();
        for model in &req.models {
            let key = model.id.trim().to_ascii_lowercase();
            if !seen_ids.insert(key) {
                return Err(AdminServiceError::InvalidCredential(
                    "自定义模型 id 不能重复（不区分大小写）".to_string(),
                ));
            }
        }

        // 转换为 config::CustomModel 并持久化
        let custom_models: Vec<crate::model::config::CustomModel> = req
            .models
            .into_iter()
            .map(|m| crate::model::config::CustomModel {
                id: m.id.trim().to_string(),
                backend_id: m.backend_id.trim().to_string(),
                display_name: m.display_name,
                context_window: m.context_window,
                max_tokens: m.max_tokens,
                supports_reasoning: m.supports_reasoning,
                owned_by: m.owned_by,
            })
            .collect();

        let models_for_config = custom_models.clone();
        self.token_manager
            .update_config_file(move |c| {
                c.custom_models = models_for_config;
            })
            .map_err(|error| AdminServiceError::InternalError(error.to_string()))?;

        // 热更新内存注册表
        crate::model::custom_models::init(custom_models);

        // 使所有已缓存的模型列表失效，确保下次查询反映最新自定义模型
        self.token_manager.invalidate_all_model_caches();

        Ok(self.get_custom_models())
    }

    /// 获取内容过滤拒答自动回退配置与运行期统计
    pub fn get_refusal_fallback_config(&self) -> RefusalFallbackConfigResponse {
        if let Some(mgr) = &self.refusal_fallback {
            let cfg = mgr.config();
            let stats = mgr.stats();
            RefusalFallbackConfigResponse {
                enabled: cfg.enabled,
                models: cfg.models,
                session_ttl_secs: cfg.session_ttl_secs,
                fallback_triggered: stats.fallback_triggered,
                sticky_hits: stats.sticky_hits,
                active_sessions: stats.active_sessions,
            }
        } else {
            let cfg = self.token_manager.config().refusal_fallback.clone();
            RefusalFallbackConfigResponse {
                enabled: cfg.enabled,
                models: cfg.models,
                session_ttl_secs: cfg.session_ttl_secs,
                fallback_triggered: 0,
                sticky_hits: 0,
                active_sessions: 0,
            }
        }
    }

    /// 更新内容过滤拒答自动回退配置（校验 → 持久化 config.json → 热更新内存配置）
    pub fn set_refusal_fallback_config(
        &self,
        req: SetRefusalFallbackConfigRequest,
    ) -> Result<RefusalFallbackConfigResponse, AdminServiceError> {
        use crate::model::refusal_fallback::{RefusalFallbackConfig, RefusalFallbackManager};

        let _guard = self.refusal_fallback_update_lock.lock();
        let current = self
            .refusal_fallback
            .as_ref()
            .map(RefusalFallbackManager::config)
            .unwrap_or_else(|| self.token_manager.config().refusal_fallback.clone());

        let next = RefusalFallbackManager::sanitized_config(RefusalFallbackConfig {
            enabled: req.enabled.unwrap_or(current.enabled),
            models: req.models.unwrap_or(current.models),
            session_ttl_secs: req.session_ttl_secs.unwrap_or(current.session_ttl_secs),
        });
        RefusalFallbackManager::validate_config(&next)
            .map_err(|e| AdminServiceError::InvalidCredential(e.to_string()))?;

        let cfg_for_disk = next.clone();
        self.token_manager
            .update_config_file(move |c| {
                c.refusal_fallback = cfg_for_disk;
            })
            .map_err(|e| AdminServiceError::InternalError(e.to_string()))?;

        if let Some(mgr) = &self.refusal_fallback {
            mgr.set_config(next.clone());
        }
        tracing::info!(
            enabled = next.enabled,
            rules = next.models.len(),
            session_ttl_secs = next.session_ttl_secs,
            "内容过滤拒答自动回退配置已更新"
        );
        Ok(self.get_refusal_fallback_config())
    }

    /// 获取当前配置的自定义响应头列表
    pub fn get_custom_headers(&self) -> CustomHeadersConfigResponse {
        let headers = if let Some(mgr) = &self.custom_headers {
            mgr.get_rules().into_iter().map(Into::into).collect()
        } else {
            crate::model::custom_headers::default_custom_headers()
                .into_iter()
                .map(Into::into)
                .collect()
        };
        CustomHeadersConfigResponse { headers }
    }

    /// 批量替换自定义响应头配置（校验 → 持久化 config.json → 热更新内存规则）
    pub fn set_custom_headers(
        &self,
        req: SetCustomHeadersRequest,
    ) -> Result<CustomHeadersConfigResponse, AdminServiceError> {
        if req.headers.len() > 50 {
            return Err(AdminServiceError::InvalidCredential(
                "自定义响应头最多支持配置 50 条".to_string(),
            ));
        }

        let mut seen_keys = HashSet::new();
        for (i, h) in req.headers.iter().enumerate() {
            let key = h.key.trim();
            if key.is_empty() || key.len() > 128 {
                return Err(AdminServiceError::InvalidCredential(format!(
                    "第 {} 条响应头的 Header Name 必须为 1-128 个字符",
                    i + 1
                )));
            }

            // 严格校验是否符合标准 HTTP Header 名称规范
            if axum::http::header::HeaderName::from_bytes(key.as_bytes()).is_err() {
                return Err(AdminServiceError::InvalidCredential(format!(
                    "第 {} 条响应头的 Header Name（{}）不符合标准 HTTP 规范",
                    i + 1,
                    key
                )));
            }

            // 校验 Value 不含换行符，防止 HTTP Header 注入
            if h.value.contains('\r') || h.value.contains('\n') {
                return Err(AdminServiceError::InvalidCredential(format!(
                    "第 {} 条响应头的 Header Value 不能包含回车或换行符",
                    i + 1
                )));
            }

            if axum::http::header::HeaderValue::from_str(&h.value).is_err() {
                return Err(AdminServiceError::InvalidCredential(format!(
                    "第 {} 条响应头的 Header Value 包含无效字符", i + 1
                )));
            }

            if h.value.len() > 1024 {
                return Err(AdminServiceError::InvalidCredential(format!(
                    "第 {} 条响应头的 Header Value 长度不能超过 1024 个字符",
                    i + 1
                )));
            }

            let lower_key = key.to_ascii_lowercase();
            if !seen_keys.insert(lower_key) {
                return Err(AdminServiceError::InvalidCredential(format!(
                    "自定义响应头 Header Name 不能重复（不区分大小写）: {}",
                    key
                )));
            }
        }

        let rules: Vec<crate::model::custom_headers::CustomHeaderRule> = req
            .headers
            .into_iter()
            .map(|item| crate::model::custom_headers::CustomHeaderRule {
                key: item.key.trim().to_string(),
                value: item.value.trim().to_string(),
                enabled: item.enabled,
            })
            .collect();

        let _update_guard = self.custom_headers_update_lock.lock();
        let rules_for_config = rules.clone();
        self.token_manager
            .update_config_file(move |c| {
                c.custom_headers = rules_for_config;
            })
            .map_err(|error| AdminServiceError::InternalError(error.to_string()))?;

        if let Some(mgr) = &self.custom_headers {
            mgr.set_rules(rules);
        }

        Ok(self.get_custom_headers())
    }

    /// 持久化新的登录API密钥（adminApiKey）到配置文件（内存中的 key 由 handler 层负责更新）
    pub fn persist_admin_key(&self, new_key: &str) {
        let key = new_key.to_string();
        self.update_config_file(move |c| c.admin_api_key = Some(key));
    }

    /// 将系统密钥写回 `config.json`。
    pub fn persist_api_key(&self, new_key: &str) {
        let key = new_key.to_string();
        self.update_config_file(move |c| c.api_key = Some(key));
    }

    /// 获取在线更新配置（GitHub Token 只返回是否已配置）
    pub fn get_update_config(&self) -> UpdateConfigResponse {
        self.update_config.lock().response()
    }

    /// 更新在线更新配置。
    pub fn set_update_config(
        &self,
        req: SetUpdateConfigRequest,
    ) -> Result<UpdateConfigResponse, AdminServiceError> {
        // 在写入运行时之前先校验时间格式，并规范化成两位补零的 HH:MM
        let normalized_time = match req.auto_apply_time.as_deref() {
            Some(value) => Some(normalize_auto_apply_time(value)?),
            None => None,
        };

        // GitHub Token：空字符串表示清除，None 表示保持原值
        let token_update: Option<Option<String>> = req.github_token.as_ref().map(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        });

        {
            let mut runtime = self.update_config.lock();
            if let Some(auto_apply) = req.auto_apply {
                runtime.auto_apply = auto_apply;
            }
            if let Some(time) = &normalized_time {
                runtime.auto_apply_time = time.clone();
            }
            if let Some(token) = &token_update {
                runtime.github_token = token.clone();
            }
        }

        self.update_config_file(move |c| {
            if let Some(auto_apply) = req.auto_apply {
                c.update_auto_apply = auto_apply;
            }
            if let Some(time) = normalized_time {
                c.update_auto_apply_time = time;
            }
            if let Some(token) = token_update {
                c.github_token = token;
            }
        });

        Ok(self.get_update_config())
    }

    /// 下载新版二进制并通过校验和验证（对应前端「拉取镜像」按钮）。
    /// 不替换当前可执行文件，便于用户在正式应用前先确认下载成功。
    /// 下载产物保存到 `<exe>.staged-<version>`，下次 apply 命中同版本时复用。
    pub async fn pull_update_image(&self) -> Result<ImageUpdateResponse, AdminServiceError> {
        let (proxy, token) = {
            let runtime = self.update_config.lock();
            (
                self.token_manager.proxy(),
                runtime.github_token.clone(),
            )
        };
        let exe = super::binary_update::current_executable()?;

        let version = self.resolve_target_version(false).await?;
        let staged = staged_binary_path(&exe, &version);

        // 已经下载过同版本时直接复用，避免重复网络请求
        let reused = staged.exists();
        if !reused {
            super::binary_update::download_release_binary(
                &version,
                proxy.as_ref(),
                token.as_deref(),
                &staged,
            )
            .await?;
        }
        // 清理其它版本的旧 staged 文件，避免占用磁盘
        cleanup_other_staged(&exe, &version);

        Ok(ImageUpdateResponse {
            success: true,
            message: if reused {
                format!("v{} 已下载并校验，可直接执行「更新并重启」", version)
            } else {
                format!("已下载并校验 v{} 二进制，可直接执行「更新并重启」", version)
            },
            output: Some(format!(
                "{}: v{}\nstaged: {}",
                if reused { "reused" } else { "downloaded" },
                version,
                staged.display()
            )),
            applied: false,
            need_restart: false,
        })
    }

    /// 下载新版二进制并替换当前可执行文件，随后让进程退出由
    /// `restart: unless-stopped` 接管重启（对应前端「更新并重启」按钮）。
    /// 若 pull 已经把目标版本下载到 `<exe>.staged-<version>`，跳过重复下载。
    pub async fn apply_image_update(&self) -> Result<ImageUpdateResponse, AdminServiceError> {
        let (proxy, token) = {
            let runtime = self.update_config.lock();
            (
                self.token_manager.proxy(),
                runtime.github_token.clone(),
            )
        };
        let exe = super::binary_update::current_executable()?;

        let version = self.resolve_target_version(true).await?;
        let staged = staged_binary_path(&exe, &version);

        let reused = staged.exists();
        if !reused {
            super::binary_update::download_release_binary(
                &version,
                proxy.as_ref(),
                token.as_deref(),
                &staged,
            )
            .await?;
        }
        cleanup_other_staged(&exe, &version);

        // 记录当前版本作为「上一版本」，供前端展示「回退」按钮
        let previous_version = env!("CARGO_PKG_VERSION").to_string();
        super::binary_update::install_binary(&exe, &staged)?;

        let prev_label = format!("v{}", previous_version);
        let applied_at = chrono::Utc::now().to_rfc3339();
        {
            let mut runtime = self.update_config.lock();
            runtime.previous_version = Some(prev_label.clone());
            runtime.last_applied_at = Some(applied_at.clone());
        }
        let prev_to_persist = prev_label.clone();
        let applied_at_to_persist = applied_at.clone();
        self.update_config_file(move |c| {
            c.update_previous_version = Some(prev_to_persist);
            c.update_last_applied_at = Some(applied_at_to_persist);
        });

        super::binary_update::schedule_self_exit(std::time::Duration::from_secs(2));

        Ok(ImageUpdateResponse {
            success: true,
            message: format!(
                "已替换为 v{}，进程将在 2 秒后退出，由容器重启策略接管",
                version
            ),
            output: Some(format!(
                "previous: v{}\n{}: v{}",
                previous_version,
                if reused { "reused-staged" } else { "installed" },
                version
            )),
            applied: true,
            need_restart: true,
        })
    }

    /// 把可执行文件回退到 `<exe>.backup`，再重启进程。
    pub async fn rollback_image_update(&self) -> Result<ImageUpdateResponse, AdminServiceError> {
        let previous_label = self
            .update_config
            .lock()
            .previous_version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                AdminServiceError::InvalidCredential(
                    "尚未记录可回退的版本，请先执行一次在线更新".to_string(),
                )
            })?
            .to_string();

        let exe = super::binary_update::current_executable()?;
        super::binary_update::restore_backup(&exe)?;
        // 回退后清掉所有 staged：用户已表态"上一次更新是错的"，残留只会误导
        cleanup_other_staged(&exe, "");

        // 回退视为撤销最近一次更新：清空 previous_version 和 last_applied_at
        {
            let mut runtime = self.update_config.lock();
            runtime.previous_version = None;
            runtime.last_applied_at = None;
        }
        self.update_config_file(|c| {
            c.update_previous_version = None;
            c.update_last_applied_at = None;
        });

        super::binary_update::schedule_self_exit(std::time::Duration::from_secs(2));

        Ok(ImageUpdateResponse {
            success: true,
            message: format!(
                "已回退到 {}，进程将在 2 秒后退出，由容器重启策略接管",
                previous_label
            ),
            output: Some(format!("rolled back to: {}", previous_label)),
            applied: true,
            need_restart: true,
        })
    }

    /// 返回 GitHub Releases 上的最新可用版本号（无 `v` 前缀）。
    /// 失败时返回 `InternalError`，调用方应直接返回给前端。
    /// 返回 GitHub Releases 上的最新可用版本号（无 `v` 前缀）。
    /// 失败时返回 `InternalError`，调用方应直接返回给前端。
    ///
    /// `require_update` 为 true 时，若当前版本已经是最新（无更新可用），
    /// 直接返回错误而不是返回相同版本号——避免 apply 流程下载并替换同一版本。
    async fn resolve_target_version(
        &self,
        require_update: bool,
    ) -> Result<String, AdminServiceError> {
        let info = self.check_update(true).await;
        if let Some(warn) = info.warning {
            return Err(AdminServiceError::InternalError(warn));
        }
        if info.latest_version.is_empty() {
            return Err(AdminServiceError::InternalError(
                "无法解析最新版本号（GitHub Releases 返回空）".to_string(),
            ));
        }
        if require_update && !info.has_update {
            return Err(AdminServiceError::InvalidCredential(format!(
                "当前已是最新版本 v{}，无需更新",
                info.current_version
            )));
        }
        Ok(info.latest_version)
    }

    /// 检查 GitHub Releases 上是否存在新版本。
    ///
    /// `force=false` 时优先返回 30 分钟内的缓存结果；`force=true` 时强制查询
    /// 远端。查询失败但有旧缓存时，返回旧缓存并附带 warning。
    pub async fn check_update(&self, force: bool) -> UpdateCheckInfo {
        if !force {
            if let Some(cached) = self.update_check_cache.lock().clone() {
                let age = Utc::now()
                    .signed_duration_since(cached.cached_at)
                    .num_seconds();
                if age < UPDATE_CHECK_TTL_SECS {
                    let mut info = cached.info.clone();
                    info.cached = true;
                    return info;
                }
            }
        }

        match self.fetch_latest_release().await {
            Ok(info) => {
                self.update_check_cache.lock().replace(CachedUpdateCheck {
                    cached_at: Utc::now(),
                    info: info.clone(),
                });
                info
            }
            Err(err) => {
                let warning = format!("检查更新失败：{}", err);
                if let Some(cached) = self.update_check_cache.lock().clone() {
                    let mut info = cached.info.clone();
                    info.cached = true;
                    info.warning = Some(warning);
                    return info;
                }
                UpdateCheckInfo {
                    current_version: env!("CARGO_PKG_VERSION").to_string(),
                    latest_version: String::new(),
                    has_update: false,
                    build_type: BUILD_TYPE.to_string(),
                    release_name: None,
                    release_notes: None,
                    release_url: None,
                    published_at: None,
                    checked_at: Utc::now().to_rfc3339(),
                    cached: false,
                    warning: Some(warning),
                }
            }
        }
    }

    async fn fetch_latest_release(&self) -> Result<UpdateCheckInfo, AdminServiceError> {
        let url = format!(
            "https://api.github.com/repos/{}/releases/latest",
            GITHUB_RELEASES_REPO
        );
        let token = self.update_config.lock().github_token.clone();
        let proxy = self.token_manager.proxy();
        let client = super::binary_update::build_http_client(proxy.as_ref())?;
        let mut req = client
            .get(&url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "kiro-rs-update-checker")
            .timeout(std::time::Duration::from_secs(15));
        if let Some(t) = token.as_deref() {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                req = req.header("Authorization", format!("Bearer {}", trimmed));
            }
        }
        let resp = req.send().await.map_err(|e| {
            AdminServiceError::InternalError(format!("请求 GitHub API 失败: {}", e))
        })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(AdminServiceError::InternalError(format!(
                "GitHub API 返回 {}: {}",
                status,
                body.chars().take(200).collect::<String>()
            )));
        }

        let release: GitHubRelease = resp.json().await.map_err(|e| {
            AdminServiceError::InternalError(format!("解析 GitHub release 失败: {}", e))
        })?;

        let current = env!("CARGO_PKG_VERSION").to_string();
        let latest_version = release.tag_name.trim().trim_start_matches('v').to_string();
        let has_update =
            !latest_version.is_empty() && compare_semver(&current, &latest_version).is_lt();

        Ok(UpdateCheckInfo {
            current_version: current,
            latest_version,
            has_update,
            build_type: BUILD_TYPE.to_string(),
            release_name: Some(release.name).filter(|v| !v.is_empty()),
            release_notes: Some(release.body).filter(|v| !v.is_empty()),
            release_url: Some(release.html_url).filter(|v| !v.is_empty()),
            published_at: Some(release.published_at).filter(|v| !v.is_empty()),
            checked_at: Utc::now().to_rfc3339(),
            cached: false,
            warning: None,
        })
    }

    /// 查询 GitHub API 当前限流配额。
    ///
    /// `req.github_token` 不为空时使用该 token 验证（用于"保存前先试一下"），
    /// 否则使用配置中已保存的 `config.github_token`，再缺则匿名查询。
    /// `/rate_limit` 端点本身不消耗任何配额。
    pub async fn check_rate_limit(&self, req: CheckRateLimitRequest) -> GitHubRateLimitInfo {
        // 优先用入参 token；空字符串视作"尝试匿名"；缺省回退到已保存 token
        let token = req
            .github_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| {
                self.update_config
                    .lock()
                    .github_token
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
            });
        let authenticated = token.is_some();

        let proxy = self.token_manager.proxy();
        let client = match super::binary_update::build_http_client(proxy.as_ref()) {
            Ok(c) => c,
            Err(e) => {
                return GitHubRateLimitInfo {
                    valid: false,
                    authenticated,
                    limit: 0,
                    remaining: 0,
                    used: 0,
                    reset: 0,
                    login: None,
                    warning: Some(format!("构造 HTTP 客户端失败: {}", e)),
                };
            }
        };

        let mut req_builder = client
            .get("https://api.github.com/rate_limit")
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "kiro-rs-update-checker")
            .timeout(std::time::Duration::from_secs(10));
        if let Some(t) = token.as_deref() {
            req_builder = req_builder.header("Authorization", format!("Bearer {}", t));
        }

        let resp = match req_builder.send().await {
            Ok(r) => r,
            Err(e) => {
                return GitHubRateLimitInfo {
                    valid: false,
                    authenticated,
                    limit: 0,
                    remaining: 0,
                    used: 0,
                    reset: 0,
                    login: None,
                    warning: Some(format!("请求 GitHub API 失败: {}", e)),
                };
            }
        };

        let status = resp.status();

        if status == reqwest::StatusCode::UNAUTHORIZED {
            return GitHubRateLimitInfo {
                valid: false,
                authenticated,
                limit: 0,
                remaining: 0,
                used: 0,
                reset: 0,
                login: None,
                warning: Some("GitHub Token 无效或已过期".to_string()),
            };
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return GitHubRateLimitInfo {
                valid: false,
                authenticated,
                limit: 0,
                remaining: 0,
                used: 0,
                reset: 0,
                login: None,
                warning: Some(format!(
                    "GitHub API 返回 {}: {}",
                    status,
                    body.chars().take(200).collect::<String>()
                )),
            };
        }

        let payload: serde_json::Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                return GitHubRateLimitInfo {
                    valid: false,
                    authenticated,
                    limit: 0,
                    remaining: 0,
                    used: 0,
                    reset: 0,
                    login: None,
                    warning: Some(format!("解析 GitHub 响应失败: {}", e)),
                };
            }
        };

        // /rate_limit 返回结构：{ resources: { core: { limit, remaining, used, reset } }, rate: {...} }
        // 其中 `core` 是 REST API 整体配额，最贴合在线更新的实际消耗
        let core = payload
            .get("resources")
            .and_then(|r| r.get("core"))
            .or_else(|| payload.get("rate"));
        let limit = core
            .and_then(|c| c.get("limit"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let remaining = core
            .and_then(|c| c.get("remaining"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let used = core
            .and_then(|c| c.get("used"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let reset = core
            .and_then(|c| c.get("reset"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);

        // 同时尝试拿 token 对应的用户名；失败不影响主结果
        let login = if authenticated {
            self.fetch_github_login(&client, token.as_deref()).await
        } else {
            None
        };

        GitHubRateLimitInfo {
            valid: true,
            authenticated,
            limit,
            remaining,
            used,
            reset,
            login,
            warning: None,
        }
    }

    async fn fetch_github_login(
        &self,
        client: &reqwest::Client,
        token: Option<&str>,
    ) -> Option<String> {
        let mut req = client
            .get("https://api.github.com/user")
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "kiro-rs-update-checker")
            .timeout(std::time::Duration::from_secs(10));
        if let Some(t) = token {
            req = req.header("Authorization", format!("Bearer {}", t));
        }
        let resp = req.send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let payload: serde_json::Value = resp.json().await.ok()?;
        payload
            .get("login")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    }

    /// 获取负载均衡模式与优先级反转
    pub fn get_load_balancing_mode(&self) -> LoadBalancingModeResponse {
        LoadBalancingModeResponse {
            mode: self.token_manager.get_load_balancing_mode(),
            invert_priority: self.token_manager.get_invert_priority(),
        }
    }

    /// 设置负载均衡模式与优先级反转
    pub fn set_load_balancing_mode(
        &self,
        req: SetLoadBalancingModeRequest,
    ) -> Result<LoadBalancingModeResponse, AdminServiceError> {
        if req.mode.is_none() && req.invert_priority.is_none() {
            return Err(AdminServiceError::InvalidCredential(
                "至少需要提供 mode 或 invertPriority 之一".to_string(),
            ));
        }

        if let Some(ref mode) = req.mode
            && mode != "priority"
            && mode != "balanced"
        {
            return Err(AdminServiceError::InvalidCredential(
                "mode 必须是 'priority' 或 'balanced'".to_string(),
            ));
        }

        self.token_manager
            .update_load_balancing_settings(req.mode.as_deref(), req.invert_priority)
            .map_err(|e| AdminServiceError::InternalError(e.to_string()))?;

        Ok(self.get_load_balancing_mode())
    }

    /// 获取对话 / MCP 上游域名
    pub fn get_api_domain(&self) -> ApiDomainConfig {
        ApiDomainConfig {
            domain: self.token_manager.api_domain(),
        }
    }

    /// 设置对话 / MCP 上游域名（运行时生效 + 持久化 config.json）
    pub fn set_api_domain(
        &self,
        req: ApiDomainConfig,
    ) -> Result<ApiDomainConfig, AdminServiceError> {
        self.token_manager
            .set_api_domain(req.domain)
            .map_err(|e| AdminServiceError::InternalError(e.to_string()))?;
        Ok(self.get_api_domain())
    }

    pub fn get_tool_compatibility_mode(&self) -> ToolCompatibilityConfig {
        ToolCompatibilityConfig {
            mode: self.token_manager.tool_compatibility_mode(),
        }
    }

    pub fn set_tool_compatibility_mode(
        &self,
        req: ToolCompatibilityConfig,
    ) -> Result<ToolCompatibilityConfig, AdminServiceError> {
        let mode = self
            .token_manager
            .set_tool_compatibility_mode(req.mode)
            .map_err(|error| AdminServiceError::InternalError(error.to_string()))?;
        Ok(ToolCompatibilityConfig { mode })
    }

    /// 获取会话粘性路由配置与运行时统计
    pub fn get_session_affinity_config(&self) -> SessionAffinityConfigResponse {
        let stats = self.token_manager.session_affinity().stats();
        SessionAffinityConfigResponse {
            enabled: stats.enabled,
            ttl_secs: stats.ttl_secs,
            hits: stats.hits,
            misses: stats.misses,
            active_bindings: stats.active_bindings,
        }
    }

    /// 更新会话粘性路由配置（运行时生效 + 持久化 config.json）
    pub fn set_session_affinity_config(
        &self,
        req: SetSessionAffinityConfigRequest,
    ) -> Result<SessionAffinityConfigResponse, AdminServiceError> {
        if req.enabled.is_none() && req.ttl_secs.is_none() {
            return Err(AdminServiceError::InvalidCredential(
                "至少提供 enabled 或 ttlSecs 一个字段".to_string(),
            ));
        }

        self.token_manager
            .set_session_affinity_config(req.enabled, req.ttl_secs)
            .map_err(|e| AdminServiceError::InvalidCredential(e.to_string()))?;

        Ok(self.get_session_affinity_config())
    }

    /// 获取账号级 429 限流故障转移配置
    pub fn get_account_throttle_config(&self) -> AccountThrottleConfigResponse {
        AccountThrottleConfigResponse {
            failover: self.token_manager.get_account_throttle_failover(),
            cooldown_secs: self.token_manager.get_account_throttle_cooldown_secs(),
            min_hits: self.token_manager.get_account_throttle_min_hits(),
            retry_delay_ms: self.token_manager.get_account_throttle_retry_delay_ms(),
            hit_window_secs: self.token_manager.get_account_throttle_hit_window_secs(),
        }
    }

    /// 更新账号级 429 限流故障转移配置
    pub fn set_account_throttle_config(
        &self,
        req: SetAccountThrottleConfigRequest,
    ) -> Result<AccountThrottleConfigResponse, AdminServiceError> {
        if req.failover.is_none()
            && req.cooldown_secs.is_none()
            && req.min_hits.is_none()
            && req.retry_delay_ms.is_none()
            && req.hit_window_secs.is_none()
        {
            return Err(AdminServiceError::InvalidCredential(
                "至少提供一个配置字段".to_string(),
            ));
        }

        self.token_manager
            .set_account_throttle_config(
                req.failover,
                req.cooldown_secs,
                req.min_hits,
                req.retry_delay_ms,
                req.hit_window_secs,
            )
            .map_err(|e| AdminServiceError::InvalidCredential(e.to_string()))?;

        Ok(self.get_account_throttle_config())
    }

    /// 获取普通模型 API 429 自动重试配置
    pub fn get_model_api_retry_config(&self) -> ModelApiRetryConfigResponse {
        ModelApiRetryConfigResponse {
            enabled: self.token_manager.get_model_api_429_retry_enabled(),
        }
    }

    /// 更新普通模型 API 429 自动重试配置
    pub fn set_model_api_retry_config(
        &self,
        req: SetModelApiRetryConfigRequest,
    ) -> Result<ModelApiRetryConfigResponse, AdminServiceError> {
        self.token_manager
            .set_model_api_429_retry_enabled(req.enabled)
            .map_err(|e| AdminServiceError::InternalError(e.to_string()))?;

        Ok(self.get_model_api_retry_config())
    }

    /// 获取单账号 RPM 限流配置
    pub fn get_account_rpm_limit_config(&self) -> AccountRpmLimitConfigResponse {
        let (enabled, limit) = self.token_manager.get_account_rpm_limit_config();
        AccountRpmLimitConfigResponse { enabled, limit }
    }

    /// 更新单账号 RPM 限流配置
    pub fn set_account_rpm_limit_config(
        &self,
        req: SetAccountRpmLimitConfigRequest,
    ) -> Result<AccountRpmLimitConfigResponse, AdminServiceError> {
        if req.enabled.is_none() && req.limit.is_none() {
            return Err(AdminServiceError::InvalidCredential(
                "至少提供 enabled 或 limit 一个字段".to_string(),
            ));
        }

        self.token_manager
            .set_account_rpm_limit_config(req.enabled, req.limit)
            .map_err(|e| AdminServiceError::InvalidCredential(e.to_string()))?;

        Ok(self.get_account_rpm_limit_config())
    }

    /// 获取月度额度重置后自动恢复配置。
    pub fn get_quota_reset_recovery_config(&self) -> QuotaResetRecoveryConfigResponse {
        QuotaResetRecoveryConfigResponse {
            enabled: self.token_manager.quota_reset_recovery_enabled(),
        }
    }

    /// 更新月度额度重置后自动恢复配置。
    pub fn set_quota_reset_recovery_config(
        &self,
        req: SetQuotaResetRecoveryConfigRequest,
    ) -> Result<QuotaResetRecoveryConfigResponse, AdminServiceError> {
        let Some(enabled) = req.enabled else {
            return Err(AdminServiceError::InvalidCredential(
                "必须提供 enabled 字段".to_string(),
            ));
        };
        self.token_manager
            .set_quota_reset_recovery_enabled(enabled)
            .map_err(|error| AdminServiceError::InternalError(error.to_string()))?;
        Ok(self.get_quota_reset_recovery_config())
    }

    /// 获取自愈治理配置
    pub fn get_self_heal_config(&self) -> SelfHealConfigResponse {
        let (
            suspended_detection_enabled,
            enabled,
            min_interval_secs,
            max_consecutive_rounds,
            consecutive_rounds,
            total_count,
        ) = self.token_manager.get_self_heal_config();
        SelfHealConfigResponse {
            suspended_detection_enabled,
            suspended_ban_keywords: self.token_manager.get_suspended_ban_keywords(),
            enabled,
            min_interval_secs,
            max_consecutive_rounds,
            consecutive_rounds,
            total_count,
        }
    }

    /// 更新自愈治理配置
    pub fn set_self_heal_config(
        &self,
        req: SetSelfHealConfigRequest,
    ) -> Result<SelfHealConfigResponse, AdminServiceError> {
        if req.suspended_detection_enabled.is_none()
            && req.suspended_ban_keywords.is_none()
            && req.enabled.is_none()
            && req.min_interval_secs.is_none()
            && req.max_consecutive_rounds.is_none()
        {
            return Err(AdminServiceError::InvalidCredential(
                "至少提供 suspendedDetectionEnabled / suspendedBanKeywords / enabled / minIntervalSecs / maxConsecutiveRounds 一个字段"
                    .to_string(),
            ));
        }

        self.token_manager
            .set_self_heal_config(
                req.suspended_detection_enabled,
                req.suspended_ban_keywords,
                req.enabled,
                req.min_interval_secs,
                req.max_consecutive_rounds,
            )
            .map_err(|e| AdminServiceError::InvalidCredential(e.to_string()))?;

        Ok(self.get_self_heal_config())
    }

    /// 读取日志治理配置（trace 开关 / trace 保留天数 / usage 保留天数）
    pub fn get_log_governance_config(&self) -> LogGovernanceConfigResponse {
        let cfg = self.token_manager.config();
        LogGovernanceConfigResponse {
            trace_enabled: self
                .trace_store
                .as_ref()
                .map(|s| s.is_enabled())
                .unwrap_or(cfg.trace_enabled),
            trace_retention_days: self
                .trace_store
                .as_ref()
                .map(|s| s.retention_days() as u32)
                .unwrap_or(cfg.trace_retention_days),
            usage_log_retention_days: self
                .usage_recorder
                .as_ref()
                .map(|r| r.retention_days() as u32)
                .unwrap_or(cfg.usage_log_retention_days),
        }
    }

    /// 更新日志治理配置：改运行时原子值 + 持久化到 config.json。
    /// 任一字段缺省表示不修改。
    pub fn set_log_governance_config(
        &self,
        req: SetLogGovernanceConfigRequest,
    ) -> Result<LogGovernanceConfigResponse, AdminServiceError> {
        if req.trace_enabled.is_none()
            && req.trace_retention_days.is_none()
            && req.usage_log_retention_days.is_none()
        {
            return Err(AdminServiceError::InvalidCredential(
                "至少提供 traceEnabled / traceRetentionDays / usageLogRetentionDays 一个字段"
                    .to_string(),
            ));
        }
        // 校验范围：保留天数 1..=365
        for (name, v) in [
            ("traceRetentionDays", req.trace_retention_days),
            ("usageLogRetentionDays", req.usage_log_retention_days),
        ] {
            if let Some(d) = v {
                if !(1..=365).contains(&d) {
                    return Err(AdminServiceError::InvalidCredential(format!(
                        "{} 必须在 1..=365 内: {}",
                        name, d
                    )));
                }
            }
        }

        // 先改运行时原子值
        if let Some(enabled) = req.trace_enabled {
            if let Some(s) = &self.trace_store {
                s.set_enabled(enabled);
            }
        }
        if let Some(days) = req.trace_retention_days {
            if let Some(s) = &self.trace_store {
                s.set_retention_days(days);
            }
        }
        if let Some(days) = req.usage_log_retention_days {
            if let Some(r) = &self.usage_recorder {
                r.set_retention_days(days as i64);
            }
        }

        // 持久化到 config.json
        if let Err(e) = self.persist_log_governance_config(&req) {
            tracing::warn!("持久化日志治理配置失败（运行时已生效）: {}", e);
        }

        Ok(self.get_log_governance_config())
    }

    fn persist_log_governance_config(
        &self,
        req: &SetLogGovernanceConfigRequest,
    ) -> anyhow::Result<()> {
        self.token_manager.update_config_file(|config| {
            if let Some(value) = req.trace_enabled {
                config.trace_enabled = value;
            }
            if let Some(value) = req.trace_retention_days {
                config.trace_retention_days = value;
            }
            if let Some(value) = req.usage_log_retention_days {
                config.usage_log_retention_days = value;
            }
        })
    }

    /// 更新指定凭据的 refreshToken（仅限已禁用凭据）
    pub fn update_refresh_token(
        &self,
        id: u64,
        req: UpdateRefreshTokenRequest,
    ) -> Result<(), AdminServiceError> {
        self.token_manager
            .update_refresh_token(id, req.refresh_token, req.access_token, req.expires_at)
            .map_err(|e| {
                let msg = e.to_string();
                if msg.contains("不存在") {
                    AdminServiceError::NotFound { id }
                } else if msg.contains("只能为已禁用")
                    || msg.contains("refreshToken 重复")
                    || msg.contains("已被截断")
                    || msg.contains("refreshToken 为空")
                    || msg.contains("缺少 refreshToken")
                {
                    AdminServiceError::InvalidCredential(msg)
                } else {
                    AdminServiceError::InternalError(msg)
                }
            })
    }

    /// 一键开启所有"可开启超额且当前未开启"凭据的超额
    /// 数据来源是 balance_cache（5 分钟有效）；若缓存缺失或 capable 状态未知则乐观尝试，
    /// 由上游 setUserPreference 接口本身决定是否成功（不支持的订阅会返回 4xx 失败）。
    pub async fn enable_overage_for_all_capable(&self) -> EnableOverageAllResult {
        let snapshot = self.token_manager.snapshot();
        let cache_snapshot: HashMap<u64, CachedBalance> = {
            let cache = self.balance_cache.lock();
            cache.clone()
        };
        let now_ts = Utc::now().timestamp() as f64;

        // 选出需要操作的 ID 列表
        let mut targets: Vec<u64> = Vec::new();
        let mut skipped: Vec<u64> = Vec::new();
        for entry in snapshot.entries.iter() {
            if entry.disabled {
                skipped.push(entry.id);
                continue;
            }
            let cached = cache_snapshot
                .get(&entry.id)
                .filter(|c| (now_ts - c.cached_at) < BALANCE_CACHE_TTL_SECS as f64);

            match cached {
                // 缓存命中：明确不可开启，跳过
                Some(c) if c.data.overage_capable == Some(false) => {
                    skipped.push(entry.id);
                    continue;
                }
                // 缓存命中：明确已开启，跳过
                Some(c) if c.data.overage_enabled == Some(true) => {
                    skipped.push(entry.id);
                    continue;
                }
                // 其它（缓存缺失 / 状态未知 / 明确可开启未开启）— 乐观尝试
                _ => targets.push(entry.id),
            }
        }

        let mut enabled_ids: Vec<u64> = Vec::new();
        let mut failed_ids: Vec<u64> = Vec::new();
        let mut failure_messages: Vec<String> = Vec::new();

        for id in targets {
            match self
                .token_manager
                .set_user_preference_for(id, "ENABLED")
                .await
            {
                Ok(()) => {
                    enabled_ids.push(id);
                    // 失效本地缓存
                    let mut cache = self.balance_cache.lock();
                    cache.remove(&id);
                }
                Err(e) => {
                    tracing::warn!("一键开启超额：凭据 #{} 失败: {}", id, e);
                    failed_ids.push(id);
                    failure_messages.push(e.to_string());
                }
            }
            // 节流
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }

        if !enabled_ids.is_empty() {
            self.save_balance_cache();
        }

        EnableOverageAllResult {
            enabled_ids,
            skipped_ids: skipped,
            failed_ids,
            failure_messages,
        }
    }

    /// 强制刷新指定凭据的 Token
    pub async fn force_refresh_token(&self, id: u64) -> Result<(), AdminServiceError> {
        self.token_manager
            .force_refresh_token_for(id)
            .await
            .map_err(|e| self.classify_balance_error(e, id))
    }

    /// 设置凭据的"超额"开关（ENABLED / DISABLED）
    /// 成功后会主动失效本地余额缓存，让下次列表刷新展示最新 overage 状态
    pub async fn set_overage(&self, id: u64, enabled: bool) -> Result<(), AdminServiceError> {
        let status = if enabled { "ENABLED" } else { "DISABLED" };
        self.token_manager
            .set_user_preference_for(id, status)
            .await
            .map_err(|e| self.classify_balance_error(e, id))?;

        // 让本地缓存的 overage 状态失效（下次刷新时重新拉）
        self.invalidate_balance_cache(id);

        // 异步触发一次新的余额查询（不阻塞响应）
        let svc_handle = self.token_manager.clone();
        tokio::spawn(async move {
            if let Err(e) = svc_handle.get_usage_limits_for(id).await {
                tracing::warn!("超额状态变更后预热余额失败 #{}: {}", id, e);
            }
        });

        Ok(())
    }

    // ============ 余额缓存持久化 ============

    fn load_balance_cache_from(cache_path: &Option<PathBuf>) -> HashMap<u64, CachedBalance> {
        let path = match cache_path {
            Some(p) => p,
            None => return HashMap::new(),
        };

        let content = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(_) => return HashMap::new(),
        };

        // 文件中使用字符串 key 以兼容 JSON 格式
        let map: HashMap<String, CachedBalance> = match serde_json::from_str(&content) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!("解析余额缓存失败，将忽略: {}", e);
                return HashMap::new();
            }
        };

        map.into_iter()
            .filter_map(|(k, v)| {
                let id = k.parse::<u64>().ok()?;
                // 缓存的新鲜度仍由调用方按 TTL 判断。这里保留过期条目，以便
                // 服务重启后还能在 nextResetAt 到达时复查 QuotaExceeded 凭据。
                Some((id, v))
            })
            .collect()
    }

    /// 作废某个凭据的余额缓存并落盘
    fn invalidate_balance_cache(&self, id: u64) {
        self.balance_cache.lock().remove(&id);
        self.save_balance_cache();
    }

    fn save_balance_cache(&self) {
        let path = match &self.cache_path {
            Some(p) => p,
            None => return,
        };

        // 持有锁期间完成序列化和写入，防止并发损坏
        let cache = self.balance_cache.lock();
        let map: HashMap<String, &CachedBalance> =
            cache.iter().map(|(k, v)| (k.to_string(), v)).collect();

        match serde_json::to_string_pretty(&map) {
            Ok(json) => {
                if let Err(e) = std::fs::write(path, json) {
                    tracing::warn!("保存余额缓存失败: {}", e);
                }
            }
            Err(e) => tracing::warn!("序列化余额缓存失败: {}", e),
        }
    }

    // ============ 代理池管理 ============

    /// 获取代理池列表（含凭据引用计数）
    pub fn get_proxy_pool(&self) -> ProxyPoolResponse {
        let proxies = self.proxy_pool.list();
        let credentials = {
            let snapshot = self.token_manager.snapshot();
            snapshot.entries
        };

        let pool: Vec<ProxyPoolEntry> = proxies
            .into_iter()
            .map(|p| {
                let count = credentials
                    .iter()
                    .filter(|c| c.proxy_url.as_deref().map(|u| u == p.url).unwrap_or(false))
                    .count() as u32;
                ProxyPoolEntry {
                    id: p.id,
                    url: p.url,
                    label: p.label,
                    enabled: p.enabled,
                    credential_count: count,
                    health: p.health,
                    latency_ms: p.latency_ms,
                    last_checked_at: p.last_checked_at,
                    consecutive_failures: p.consecutive_failures,
                    auto_disabled: p.auto_disabled,
                    auto_detected: p.auto_detected,
                }
            })
            .collect();

        ProxyPoolResponse {
            total: pool.len(),
            proxies: pool,
        }
    }

    /// 添加代理到池中
    pub fn add_proxy(
        &self,
        url: String,
        label: Option<String>,
    ) -> Result<ProxyPoolEntry, AdminServiceError> {
        let entry = self
            .proxy_pool
            .add(url, label)
            .map_err(|e| AdminServiceError::InvalidCredential(e.to_string()))?;
        Ok(ProxyPoolEntry {
            id: entry.id,
            url: entry.url,
            label: entry.label,
            enabled: entry.enabled,
            credential_count: 0,
            health: entry.health,
            latency_ms: entry.latency_ms,
            last_checked_at: entry.last_checked_at,
            consecutive_failures: entry.consecutive_failures,
            auto_disabled: entry.auto_disabled,
            auto_detected: entry.auto_detected,
        })
    }

    /// 批量添加代理
    pub fn batch_add_proxies(
        &self,
        req: BatchAddProxyRequest,
    ) -> (Vec<ProxyPoolEntry>, Vec<String>) {
        let (added, errors) = self.proxy_pool.batch_add(req.urls);
        let result = added
            .into_iter()
            .map(|e| ProxyPoolEntry {
                id: e.id,
                url: e.url,
                label: e.label,
                enabled: e.enabled,
                credential_count: 0,
                health: e.health,
                latency_ms: e.latency_ms,
                last_checked_at: e.last_checked_at,
                consecutive_failures: e.consecutive_failures,
                auto_disabled: e.auto_disabled,
                auto_detected: e.auto_detected,
            })
            .collect();
        (result, errors)
    }

    /// 删除代理池中的代理
    pub fn delete_proxy(&self, id: u64) -> Result<(), AdminServiceError> {
        self.proxy_pool.delete(id).map_err(|e| {
            let msg = e.to_string();
            if msg.contains("不存在") {
                AdminServiceError::NotFound { id }
            } else {
                AdminServiceError::InternalError(msg)
            }
        })
    }

    /// 设置代理启用/禁用状态
    pub fn set_proxy_enabled(&self, id: u64, enabled: bool) -> Result<(), AdminServiceError> {
        self.proxy_pool
            .set_enabled(id, enabled)
            .map_err(|_| AdminServiceError::NotFound { id })
    }

    /// 将代理池中的代理分配给指定凭据
    pub fn assign_proxy_to_credential(
        &self,
        credential_id: u64,
        req: AssignProxyRequest,
    ) -> Result<(), AdminServiceError> {
        let proxy_url = match req.proxy_id {
            Some(proxy_id) => {
                let url = match self.proxy_pool.get_url(proxy_id) {
                    GetUrlResult::Ok(url) => url,
                    GetUrlResult::NotFound => {
                        return Err(AdminServiceError::NotFound { id: proxy_id });
                    }
                    GetUrlResult::Disabled => {
                        return Err(AdminServiceError::InvalidCredential(format!(
                            "代理 #{} 已被禁用，请先启用后再分配",
                            proxy_id
                        )));
                    }
                    GetUrlResult::NotShareable => {
                        return Err(AdminServiceError::InvalidCredential(format!(
                            "代理 #{} 的认证信息不可共享，请在代理池中显式配置后再分配",
                            proxy_id
                        )));
                    }
                };
                Some(url)
            }
            None => None, // 清除代理
        };

        self.token_manager
            .update_credential(
                credential_id,
                None,            // email 不修改
                Some(proxy_url), // 设置或清除 proxy_url（Some(None) = 清除，Some(Some(url)) = 设置）
                None,            // proxy_username 不修改
                None,            // proxy_password 不修改
                None,            // groups 不修改
                None,            // source_channel 不修改
                None,            // metadata 不修改
                None,            // load_factor 不修改
            )
            .map_err(|e| {
                let msg = e.to_string();
                if msg.contains("不存在") {
                    AdminServiceError::NotFound { id: credential_id }
                } else {
                    AdminServiceError::InternalError(msg)
                }
            })
    }

    /// 即时探测单个代理的连通性（供 UI「测试」按钮调用）
    pub async fn check_proxy(&self, id: u64) -> Result<ProxyCheckResponse, AdminServiceError> {
        let entry = self
            .proxy_pool
            .check_one(id)
            .await
            .map_err(|_| AdminServiceError::NotFound { id })?;
        Ok(ProxyCheckResponse {
            id: entry.id,
            health: entry.health,
            latency_ms: entry.latency_ms,
            last_checked_at: entry.last_checked_at,
            enabled: entry.enabled,
            auto_disabled: entry.auto_disabled,
        })
    }

    /// 执行一轮完整的代理健康巡检：自动检测 → 探测 → 自动轮换。
    ///
    /// 三步顺序固定，缺一步会让后续判定失去依据：
    /// 1. 把凭据实际在用、但未登记到池内的代理（含全局代理）登记进池，否则这些
    ///    地址永远没有探测记录，不可用也无从发现；
    /// 2. 全量探测（含此前自动禁用的条目，用于自动恢复），刷新可用性判定；
    /// 3. 按最新判定轮换凭据代理。
    pub async fn check_all_proxies(&self) -> ProxyCheckAllResponse {
        let detected = self.detect_credential_proxies();
        let summary = self.proxy_pool.check_all().await;
        let rotation = self.rotate_unavailable_credential_proxies();
        ProxyCheckAllResponse {
            healthy: summary.healthy,
            unhealthy: summary.unhealthy,
            auto_disabled: summary.auto_disabled,
            auto_recovered: summary.auto_recovered,
            detected,
            rotation,
        }
    }

    /// 把凭据实际在用、但尚未登记到代理池的代理登记进池，纳入健康检查范围。
    ///
    /// 覆盖全局代理与凭据级代理；显式直连（`proxy_url == "direct"`）的凭据不产生
    /// 待检测地址。返回新登记的条目数。
    fn detect_credential_proxies(&self) -> usize {
        let mut in_use: Vec<ProxyConfig> = Vec::new();

        // 全局代理即使当前没有凭据回退到它，也纳入检测：它是新增凭据的默认出口
        if let Some(proxy) = self.token_manager.proxy() {
            in_use.push(proxy);
        }
        for cred in self.token_manager.credential_proxy_snapshot() {
            for proxy in [cred.in_use_proxy, cred.recovery_proxy].into_iter().flatten() {
                if !in_use.contains(&proxy) {
                    in_use.push(proxy);
                }
            }
        }

        self.proxy_pool.register_detected(&in_use)
    }

    /// 按代理池最新可用性判定轮换凭据代理。
    ///
    /// 处理三类凭据：
    /// - 在用代理被判定不可用：改为池内其它可用代理；无可用代理时，按
    ///   `proxy_direct_fallback_enabled` 决定回退直连或保持原配置；
    /// - 此前被自动回退直连、当前池内已有可用代理：改回代理；
    /// - 其余凭据（代理可用、未登记、或用户显式直连）不做改动。
    ///
    /// `proxy_auto_rotate_enabled` 关闭时直接返回空结果，不做任何改写。
    fn rotate_unavailable_credential_proxies(&self) -> ProxyRotationResponse {
        let (auto_rotate_enabled, direct_fallback_enabled) =
            self.token_manager.get_proxy_failover_config();
        if !auto_rotate_enabled {
            return ProxyRotationResponse::default();
        }

        let available = self.proxy_pool.assignable_urls();
        let credentials = self.token_manager.credential_proxy_snapshot();

        let mut result = ProxyRotationResponse::default();
        let mut updates: Vec<ProxyRotationUpdate> = Vec::new();
        // 轮换目标在可用代理间轮转，避免所有凭据挤到同一个代理上
        let mut cursor = 0usize;
        // 无可用代理的凭据汇总后只记一条日志：这类凭据可能成批出现（例如整批账号
        // 共用一个失效代理），逐条打 ERROR 会把日志刷满
        let mut unresolved_ids: Vec<u64> = Vec::new();

        for cred in &credentials {
            // 已禁用的凭据不参与调度，轮换它的代理没有意义，也不该产生告警
            if cred.disabled {
                continue;
            }
            let update = |target| ProxyRotationUpdate {
                id: cred.id,
                target,
                generation: cred.generation,
                global_generation: cred.global_generation,
            };

            let current_url = match &cred.in_use_proxy_url {
                Some(url) => url.clone(),
                None => {
                    if cred.temporary_direct && cred.recovery_proxy.as_ref().is_some_and(|proxy| self.proxy_pool.availability_for_proxy(proxy) == ProxyAvailability::Available) {
                        updates.push(update(None));
                        result.restored_to_proxy += 1;
                        continue;
                    }
                    // 当前直连。仅回收「自动回退直连」的凭据，用户显式配置的直连不动
                    if cred.explicit_direct && cred.auto_assigned && !available.is_empty() {
                        let target = available[cursor % available.len()].clone();
                        cursor += 1;
                        tracing::info!(
                            "凭据 #{} 此前因无可用代理回退直连，准备改回代理: {}",
                            cred.id,
                            mask_proxy_url(&target)
                        );
                        updates.push(update(Some(target)));
                        result.restored_to_proxy += 1;
                    }
                    continue;
                }
            };

            // 未登记的代理没有探测记录，不做可用性推断
            if cred.in_use_proxy.as_ref().is_none_or(|proxy| self.proxy_pool.availability_for_proxy(proxy) != ProxyAvailability::Unavailable) {
                continue;
            }

            // 从 cursor 起找第一个不等于当前地址的可用代理；命中后把 cursor 推到它之后，
            // 让后续凭据继续往下轮转，避免都落到同一个代理上
            let target = (0..available.len()).find_map(|offset| {
                let index = (cursor + offset) % available.len();
                (available[index] != current_url).then(|| (index, available[index].clone()))
            });

            match target {
                Some((index, url)) => {
                    cursor = index + 1;
                    tracing::warn!(
                        "凭据 #{} 在用代理不可用，准备轮换: {} -> {}",
                        cred.id,
                        mask_proxy_url(&current_url),
                        mask_proxy_url(&url)
                    );
                    updates.push(update(Some(url)));
                    result.rotated += 1;
                }
                None if direct_fallback_enabled => {
                    tracing::warn!(
                        "凭据 #{} 在用代理 {} 不可用且无其它可用代理，准备按配置回退直连",
                        cred.id,
                        mask_proxy_url(&current_url)
                    );
                    updates.push(update(Some(KiroCredentials::PROXY_DIRECT.to_string())));
                    result.switched_to_direct += 1;
                }
                None => {
                    unresolved_ids.push(cred.id);
                    result.unresolved += 1;
                }
            }
        }

        if !unresolved_ids.is_empty() {
            // 只列前若干个 id，避免单行日志过长
            const MAX_LISTED: usize = 10;
            let listed: Vec<String> = unresolved_ids
                .iter()
                .take(MAX_LISTED)
                .map(u64::to_string)
                .collect();
            let suffix = if unresolved_ids.len() > MAX_LISTED {
                format!(" 等 {} 个", unresolved_ids.len())
            } else {
                String::new()
            };
            tracing::error!(
                "{} 个启用中的凭据在用代理不可用且无其它可用代理；直连回退未开启，保持原配置（凭据 #{}{}）",
                unresolved_ids.len(),
                listed.join(", #"),
                suffix
            );
        }

        if !updates.is_empty()
            && let Err(e) = self.token_manager.apply_proxy_rotation(&updates)
        {
            tracing::error!("代理自动轮换结果持久化失败: {}", e);
            return ProxyRotationResponse {
                unresolved: result.unresolved + updates.len(),
                ..ProxyRotationResponse::default()
            };
        }

        result
    }

    /// 读取代理故障转移配置
    pub fn get_proxy_failover_config(&self) -> ProxyFailoverConfigResponse {
        let (auto_rotate_enabled, direct_fallback_enabled) =
            self.token_manager.get_proxy_failover_config();
        ProxyFailoverConfigResponse {
            auto_rotate_enabled,
            direct_fallback_enabled,
        }
    }

    /// 更新代理故障转移配置
    pub fn set_proxy_failover_config(
        &self,
        req: SetProxyFailoverConfigRequest,
    ) -> Result<ProxyFailoverConfigResponse, AdminServiceError> {
        if req.auto_rotate_enabled.is_none() && req.direct_fallback_enabled.is_none() {
            return Err(AdminServiceError::InvalidCredential(
                "至少提供 autoRotateEnabled / directFallbackEnabled 一个字段".to_string(),
            ));
        }

        self.token_manager
            .set_proxy_failover_config(req.auto_rotate_enabled, req.direct_fallback_enabled)
            .map_err(|e| AdminServiceError::InternalError(e.to_string()))?;

        Ok(self.get_proxy_failover_config())
    }

    /// 按当前代理池状态立即执行一次凭据代理轮换（不重新探测）
    pub fn rotate_credential_proxies(&self) -> ProxyRotationResponse {
        self.rotate_unavailable_credential_proxies()
    }

    /// 将可用代理（已启用且非 Unhealthy）按轮询方式批量分配给凭据
    ///
    /// - `credential_ids` 为 None 时对全部凭据分配
    /// - 无可用代理时返回错误
    pub fn assign_proxies_round_robin(
        &self,
        credential_ids: Option<Vec<u64>>,
    ) -> Result<AssignRoundRobinResponse, AdminServiceError> {
        let urls = self.proxy_pool.assignable_urls();
        if urls.is_empty() {
            return Err(AdminServiceError::InvalidCredential(
                "没有可用代理（需已启用且健康检查未失败）".to_string(),
            ));
        }

        let target_ids: Vec<u64> = match credential_ids {
            Some(ids) if !ids.is_empty() => ids,
            _ => self
                .token_manager
                .snapshot()
                .entries
                .iter()
                .map(|c| c.id)
                .collect(),
        };

        let mut assigned = 0;
        for (i, cred_id) in target_ids.iter().enumerate() {
            let url = urls[i % urls.len()].clone();
            if self
                .token_manager
                .update_credential(
                    *cred_id,
                    None,
                    Some(Some(url)),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .is_ok()
            {
                assigned += 1;
            }
        }

        Ok(AssignRoundRobinResponse {
            assigned,
            proxy_count: urls.len(),
        })
    }

    // ============ 错误分类 ============

    /// 分类简单操作错误（set_disabled, set_priority, reset_and_enable）
    fn classify_error(&self, e: anyhow::Error, id: u64) -> AdminServiceError {
        if let Some(error) = classify_rate_limit(&e) {
            return error;
        }
        let msg = e.to_string();
        if msg.contains("不存在") {
            AdminServiceError::NotFound { id }
        } else {
            AdminServiceError::InternalError(msg)
        }
    }

    /// 分类余额查询错误（可能涉及上游 API 调用）
    fn classify_balance_error(&self, e: anyhow::Error, id: u64) -> AdminServiceError {
        if let Some(error) = classify_rate_limit(&e) {
            return error;
        }
        let msg = e.to_string();

        if e.downcast_ref::<RefreshTokenInvalidError>().is_some() {
            return AdminServiceError::InvalidCredential(msg);
        }

        // 1. 凭据不存在
        if msg.contains("不存在") {
            return AdminServiceError::NotFound { id };
        }

        // 2. API Key 凭据不支持刷新：客户端请求错误，映射为 400
        if msg.contains("API Key 凭据不支持刷新") {
            return AdminServiceError::InvalidCredential(msg);
        }

        // 3. 上游明确指出凭据缺少或携带了错误的 Profile ARN，属于导入凭据不完整/无效。
        if msg.contains("Invalid profileArn") {
            return AdminServiceError::InvalidCredential(
                "凭据缺少或包含无效 profileArn，无法查询余额；请重新登录获取 profileArn，或导入包含 profileArn 的完整凭据"
                    .to_string(),
            );
        }

        // 3. 上游服务错误特征：HTTP 响应错误或网络错误
        let is_upstream_error = msg.contains("获取使用额度失败") ||
            msg.contains("获取可用模型失败") ||
            msg.contains("设置用户偏好失败") ||
            // HTTP 响应错误（来自 refresh_*_token 的错误消息）
            msg.contains("凭证已过期或无效") ||
            msg.contains("权限不足") ||
            msg.contains("已被限流") ||
            msg.contains("服务器错误") ||
            msg.contains("Token 刷新失败") ||
            msg.contains("暂时不可用") ||
            // 网络错误（reqwest 错误格式）
            msg.contains("error sending request") ||
            msg.contains("error trying to connect") ||
            msg.contains("connection") ||
            msg.contains("timeout") ||
            msg.contains("timed out") ||
            msg.contains("proxy") ||
            msg.contains("SOCKS") ||
            msg.contains("dns") ||
            msg.contains("DNS");

        if is_upstream_error {
            AdminServiceError::UpstreamError(msg)
        } else {
            // 4. 默认归类为内部错误（本地验证失败、配置错误等）
            // 包括：缺少 refreshToken、refreshToken 已被截断、无法生成 machineId 等
            AdminServiceError::InternalError(msg)
        }
    }

    /// 分类添加凭据错误
    fn classify_add_error(&self, e: anyhow::Error) -> AdminServiceError {
        if let Some(error) = classify_rate_limit(&e) {
            return error;
        }
        let msg = e.to_string();

        // 凭据验证失败（refreshToken 无效、格式错误等）
        let is_invalid_credential = msg.contains("缺少 refreshToken")
            || msg.contains("refreshToken 为空")
            || msg.contains("refreshToken 已被截断")
            || msg.contains("凭据已存在")
            || msg.contains("refreshToken 重复")
            || msg.contains("kiroApiKey 重复")
            || msg.contains("缺少 kiroApiKey")
            || msg.contains("kiroApiKey 为空")
            || msg.contains("凭证已过期或无效")
            || msg.contains("权限不足")
            || msg.contains("已被限流");

        if is_invalid_credential {
            AdminServiceError::InvalidCredential(msg)
        } else if msg.contains("error trying to connect")
            || msg.contains("connection")
            || msg.contains("timeout")
        {
            AdminServiceError::UpstreamError(msg)
        } else {
            AdminServiceError::InternalError(msg)
        }
    }

    // ── Social / Portal 登录（PKCE OAuth，支持 Google / GitHub 与 Organization 邮箱）──

    /// 发起 Portal 登录，返回 portal URL 供用户在浏览器打开
    ///
    /// 始终在服务端本机启动临时 TCP 回调服务器（同时监听 127.0.0.1 与 [::1]），
    /// `redirect_uri` 为 `http://localhost:{port}`（兼容 Social、Microsoft Entra ID / Okta、AWS IdC）。
    /// 本机浏览器授权后自动完成；远程访问时用户从地址栏复制回调 URL，经 `complete_social_login` 手动完成。
    pub async fn start_social_login(
        &self,
        req: StartSocialLoginRequest,
    ) -> Result<StartSocialLoginResponse, AdminServiceError> {
        let cred_template = KiroCredentials {
            auth_method: Some("social".to_string()),
            priority: req.priority,
            email: req.email.clone(),
            proxy_url: req.proxy_url.clone(),
            ..Default::default()
        };
        self.begin_portal_login(req, cred_template, None).await
    }

    async fn begin_portal_login(
        &self,
        req: StartSocialLoginRequest,
        cred_template: KiroCredentials,
        relogin_target_id: Option<u64>,
    ) -> Result<StartSocialLoginResponse, AdminServiceError> {
        let global_proxy = self.token_manager.proxy();
        let proxy = req
            .proxy_url
            .as_deref()
            .map(ProxyConfig::new)
            .or(global_proxy);

        let auth_endpoint = req
            .auth_endpoint
            .unwrap_or_else(|| social::KIRO_AUTH_ENDPOINT.to_string());

        let (code_verifier, code_challenge) = social::generate_pkce();
        let state = uuid::Uuid::new_v4().to_string();

        let (port, v4_listener, v6_listener) = social::bind_available_port()
            .map_err(|e| AdminServiceError::InternalError(e.to_string()))?;

        let callback_ctx = Arc::new(social::PortalCallbackContext {
            port,
            expected_social_state: state.clone(),
            leg2: Arc::new(Mutex::new(None)),
            config: self.token_manager.config().clone(),
            proxy: proxy.clone(),
        });

        let (tx, rx) = tokio::sync::oneshot::channel::<social::PortalCallbackResult>();
        let server_handle =
            social::start_callback_server(v4_listener, v6_listener, Arc::clone(&callback_ctx), tx);

        let redirect_uri = format!("http://localhost:{}", port);
        let portal_url = social::build_portal_url(&state, &code_challenge, &redirect_uri);

        let expires_at = Utc::now() + Duration::minutes(10);
        let session_id = uuid::Uuid::new_v4().to_string();

        let session = SocialAuthSession {
            auth_endpoint,
            state,
            code_verifier,
            redirect_uri,
            expires_at,
            callback_ctx,
            callback_rx: tokio::sync::Mutex::new(rx),
            cred_template,
            proxy,
            _server_handle: server_handle,
            relogin_target_id,
        };

        self.social_sessions
            .lock()
            .insert(session_id.clone(), session);

        Ok(StartSocialLoginResponse {
            session_id,
            portal_url,
            expires_at: expires_at.to_rfc3339(),
        })
    }

    /// 轮询一次 Social / Organization 登录状态
    pub async fn poll_social_login(
        &self,
        session_id: &str,
    ) -> Result<PollIdcLoginResponse, AdminServiceError> {
        use tokio::sync::oneshot::error::TryRecvError;

        // 一次加锁同时完成：过期检查 + 非阻塞回调接收，消除 TOCTOU
        enum PollOutcome {
            Expired,
            Closed,
            Pending,
            Received(social::PortalCallbackResult),
        }

        let outcome = {
            let sessions = self.social_sessions.lock();
            let Some(session) = sessions.get(session_id) else {
                return Err(AdminServiceError::NotFound { id: 0 });
            };

            if Utc::now() >= session.expires_at {
                PollOutcome::Expired
            } else {
                match session.callback_rx.try_lock() {
                    Ok(mut rx) => match rx.try_recv() {
                        Ok(data) => PollOutcome::Received(data),
                        Err(TryRecvError::Empty) => PollOutcome::Pending,
                        Err(TryRecvError::Closed) => PollOutcome::Closed,
                    },
                    Err(_) => PollOutcome::Pending,
                }
            }
        };

        match outcome {
            PollOutcome::Pending => return Ok(PollIdcLoginResponse::Pending),
            PollOutcome::Expired => {
                self.social_sessions.lock().remove(session_id);
                return Ok(PollIdcLoginResponse::Expired);
            }
            PollOutcome::Closed => {
                self.social_sessions.lock().remove(session_id);
                return Err(AdminServiceError::InternalError(
                    "登录回调服务器已关闭，请重新发起登录".to_string(),
                ));
            }
            PollOutcome::Received(callback) => {
                self.do_complete_social_login(session_id, callback).await
            }
        }
    }

    /// 内部：完成 Portal 登录的 token 兑换和凭据创建（支持 Social / ExternalIdp / AwsIdc）
    async fn do_complete_social_login(
        &self,
        session_id: &str,
        callback: social::PortalCallbackResult,
    ) -> Result<PollIdcLoginResponse, AdminServiceError> {
        if let social::PortalCallbackResult::Error(msg) = callback {
            self.social_sessions.lock().remove(session_id);
            return Err(AdminServiceError::InternalError(msg));
        }

        // Social 流程先做 CSRF state 校验（校验失败时不移除 session，保持可继续轮询）
        if let social::PortalCallbackResult::Social { ref state, .. } = callback {
            let sessions = self.social_sessions.lock();
            let s = sessions
                .get(session_id)
                .ok_or(AdminServiceError::NotFound { id: 0 })?;
            if state != &s.state {
                tracing::warn!(
                    "Social 登录 state 不匹配（期望 {}, 收到 {}），已拒绝",
                    s.state,
                    state
                );
                return Err(AdminServiceError::InternalError(
                    "OAuth state 不匹配，请重新发起登录".to_string(),
                ));
            }
        }

        // 移除 session（含 code_verifier 等敏感数据）
        let session = self
            .social_sessions
            .lock()
            .remove(session_id)
            .ok_or(AdminServiceError::NotFound { id: 0 })?;

        let config = self.token_manager.config();

        match callback {
            social::PortalCallbackResult::Social {
                code,
                login_option,
                path,
                ..
            } => {
                let full_redirect_uri = if login_option.is_empty() {
                    format!("{}{}", session.redirect_uri, path)
                } else {
                    format!(
                        "{}{}?login_option={}",
                        session.redirect_uri,
                        path,
                        urlencoding::encode(&login_option),
                    )
                };

                let token = social::exchange_code_for_token(
                    &session.auth_endpoint,
                    &code,
                    &session.code_verifier,
                    &full_redirect_uri,
                    config,
                    session.proxy.as_ref(),
                )
                .await
                .map_err(|e| AdminServiceError::InternalError(e.to_string()))?;

                if let Some(target_id) = session.relogin_target_id {
                    let refresh_token = token.refresh_token.ok_or_else(|| {
                        AdminServiceError::InternalError(
                            "Social 登录未返回 refreshToken，无法更新凭据".to_string(),
                        )
                    })?;
                    self.do_relogin_update(target_id, refresh_token)
                        .map_err(|e| AdminServiceError::InternalError(e.to_string()))?;
                    tracing::info!("Social 重新登录成功，凭据 #{} Token 已更新", target_id);
                    return Ok(PollIdcLoginResponse::Success {
                        credential_id: target_id,
                    });
                }

                let mut new_cred = session.cred_template;
                new_cred.access_token = Some(token.access_token);
                new_cred.refresh_token = token.refresh_token;
                new_cred.expires_at = token.expires_at.or_else(|| {
                    token
                        .expires_in
                        .map(|secs| (Utc::now() + Duration::seconds(secs)).to_rfc3339())
                });
                if let Some(arn) = token.profile_arn {
                    new_cred.profile_arn = Some(arn);
                }

                let credential_id = self
                    .token_manager
                    .add_credential(new_cred)
                    .await
                    .map_err(|e| AdminServiceError::InternalError(e.to_string()))?;

                if let Err(e) = self.get_balance(credential_id).await {
                    tracing::warn!("Social 登录后刷新余额失败（不影响登录）: {}", e);
                }

                tracing::info!("Social 登录成功，已添加凭据 #{}", credential_id);
                Ok(PollIdcLoginResponse::Success { credential_id })
            }

            social::PortalCallbackResult::ExternalIdp {
                code,
                code_verifier,
                token_endpoint,
                issuer_url,
                client_id,
                scopes,
                redirect_uri,
                region,
            } => {
                let token = social::exchange_external_idp_code(
                    &token_endpoint,
                    &client_id,
                    &code,
                    &code_verifier,
                    &redirect_uri,
                    &scopes,
                    config,
                    session.proxy.as_ref(),
                )
                .await
                .map_err(|e| AdminServiceError::InternalError(e.to_string()))?;

                let refresh_token = token.refresh_token.filter(|s| !s.is_empty());
                let expires_at = token
                    .expires_in
                    .map(|secs| (Utc::now() + Duration::seconds(secs)).to_rfc3339());
                let provider = social::external_idp_provider_for(&issuer_url).to_string();
                let jwt_email = social::extract_email_from_jwt(&token.access_token);

                if let Some(target_id) = session.relogin_target_id {
                    let rt = refresh_token.ok_or_else(|| {
                        AdminServiceError::InternalError(
                            "企业 SSO 登录未返回 refreshToken，无法更新凭据".to_string(),
                        )
                    })?;
                    self.token_manager
                        .replace_external_idp_relogin_credentials(
                            target_id,
                            ExternalIdpReloginCredentials {
                                access_token: token.access_token,
                                refresh_token: rt,
                                expires_at,
                                client_id,
                                token_endpoint,
                                issuer_url,
                                scopes: (!scopes.trim().is_empty()).then_some(scopes),
                                region,
                                email: jwt_email,
                                provider,
                            },
                        )
                        .await
                        .map_err(|e| AdminServiceError::InternalError(e.to_string()))?;
                    self.invalidate_balance_cache(target_id);
                    tracing::info!(
                        "企业 SSO (external_idp) 重新登录成功，凭据 #{} 凭据已完整更新",
                        target_id
                    );
                    return Ok(PollIdcLoginResponse::Success {
                        credential_id: target_id,
                    });
                }

                let mut new_cred = session.cred_template;
                if new_cred.email.as_deref().is_none_or(|e| e.trim().is_empty()) {
                    new_cred.email = jwt_email;
                }
                new_cred.auth_method = Some("external_idp".to_string());
                new_cred.provider = Some(provider);
                new_cred.access_token = Some(token.access_token);
                new_cred.refresh_token = refresh_token;
                new_cred.expires_at = expires_at;
                new_cred.client_id = Some(client_id);
                new_cred.token_endpoint = Some(token_endpoint);
                new_cred.issuer_url = Some(issuer_url);
                if !scopes.trim().is_empty() {
                    new_cred.scopes = Some(scopes);
                }
                if let Some(r) = region {
                    new_cred.region = Some(r);
                }

                let credential_id = self
                    .token_manager
                    .add_credential(new_cred)
                    .await
                    .map_err(|e| AdminServiceError::InternalError(e.to_string()))?;

                if let Err(e) = self.get_balance(credential_id).await {
                    tracing::warn!("企业 SSO 登录后刷新余额失败（不影响登录）: {}", e);
                }

                tracing::info!("企业 SSO (external_idp) 登录成功，已添加凭据 #{}", credential_id);
                Ok(PollIdcLoginResponse::Success { credential_id })
            }

            social::PortalCallbackResult::AwsIdc {
                code,
                code_verifier,
                client_id,
                client_secret,
                token_endpoint,
                start_url,
                region,
                redirect_uri,
            } => {
                let token = idc::exchange_auth_code_for_token(
                    &region,
                    token_endpoint.as_deref(),
                    &client_id,
                    &client_secret,
                    &code,
                    &code_verifier,
                    &redirect_uri,
                    config,
                    session.proxy.as_ref(),
                )
                .await
                .map_err(|e| AdminServiceError::InternalError(e.to_string()))?;

                let provider = idc_provider_for(&start_url).to_string();
                let expires_at = token
                    .expires_in
                    .map(|secs| (Utc::now() + Duration::seconds(secs)).to_rfc3339());

                if let Some(target_id) = session.relogin_target_id {
                    let refresh_token = token.refresh_token.ok_or_else(|| {
                        AdminServiceError::InvalidCredential(
                            "IdC 登录未返回 refreshToken，无法更新凭据".to_string(),
                        )
                    })?;
                    self.token_manager
                        .replace_idc_relogin_credentials(
                            target_id,
                            IdcReloginCredentials {
                                access_token: token.access_token,
                                refresh_token,
                                expires_at,
                                client_id,
                                client_secret,
                                region,
                                start_url,
                                provider,
                            },
                        )
                        .await
                        .map_err(|e| AdminServiceError::InternalError(e.to_string()))?;
                    self.invalidate_balance_cache(target_id);
                    tracing::info!("AWS IdC 重新登录成功，凭据 #{} Token 已更新", target_id);
                    return Ok(PollIdcLoginResponse::Success {
                        credential_id: target_id,
                    });
                }

                let mut new_cred = session.cred_template;
                new_cred.auth_method = Some("idc".to_string());
                new_cred.provider = Some(provider);
                new_cred.access_token = Some(token.access_token);
                new_cred.refresh_token = token.refresh_token;
                new_cred.expires_at = expires_at;
                new_cred.client_id = Some(client_id);
                new_cred.client_secret = Some(client_secret);
                new_cred.start_url = Some(start_url);
                new_cred.region = Some(region);

                let credential_id = self
                    .token_manager
                    .add_credential(new_cred)
                    .await
                    .map_err(|e| AdminServiceError::InternalError(e.to_string()))?;

                if let Err(e) = self.get_balance(credential_id).await {
                    tracing::warn!("AWS IdC 登录后刷新余额失败（不影响登录）: {}", e);
                }

                tracing::info!("AWS IdC (Portal) 登录成功，已添加凭据 #{}", credential_id);
                Ok(PollIdcLoginResponse::Success { credential_id })
            }

            social::PortalCallbackResult::Error(_) => unreachable!(),
        }
    }

    /// 手动完成 Social / Organization 登录：远程访问时从浏览器地址栏粘贴回调 URL，
    /// 复用与本地回调服务器相同的状态机（支持两段式外部 IdP / AWS IdC 跳转）。
    pub async fn complete_social_login(
        &self,
        session_id: &str,
        req: CompleteSocialLoginRequest,
    ) -> Result<PollIdcLoginResponse, AdminServiceError> {
        let callback_ctx = {
            let sessions = self.social_sessions.lock();
            let s = sessions
                .get(session_id)
                .ok_or(AdminServiceError::NotFound { id: 0 })?;
            if Utc::now() >= s.expires_at {
                return Ok(PollIdcLoginResponse::Expired);
            }
            Arc::clone(&s.callback_ctx)
        };

        // 优先走完整 callbackUrl 状态机（兼容 Social、ExternalIdp leg-1/leg-2、AwsIdc leg-1/leg-2）
        if let Some(raw_url) = req.callback_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let parsed = reqwest::Url::parse(raw_url).map_err(|_| {
                AdminServiceError::InvalidCredential("回调 URL 格式无效，请复制完整地址栏 URL".to_string())
            })?;
            let path_and_query = match parsed.query() {
                Some(q) => format!("{}?{}", parsed.path(), q),
                None => parsed.path().to_string(),
            };
            return match social::process_portal_callback(&callback_ctx, &path_and_query).await {
                social::CallbackAction::Redirect(authorize_url) => {
                    Ok(PollIdcLoginResponse::Redirect { authorize_url })
                }
                social::CallbackAction::Complete(result) => {
                    self.do_complete_social_login(session_id, result).await
                }
                social::CallbackAction::Ignore | social::CallbackAction::NotFound => {
                    Err(AdminServiceError::InvalidCredential(
                        "无法识别的回调 URL 或 state 不匹配，请确认粘贴了完整的重定向地址".to_string(),
                    ))
                }
            };
        }

        // 旧客户端兼容：仅传 code/state/loginOption/path
        let callback = social::PortalCallbackResult::Social {
            code: req.code,
            login_option: req.login_option,
            path: req.path,
            state: req.state,
        };
        self.do_complete_social_login(session_id, callback).await
    }

    /// 分类删除凭据错误
    fn classify_delete_error(&self, e: anyhow::Error, id: u64) -> AdminServiceError {
        let msg = e.to_string();
        if msg.contains("不存在") {
            AdminServiceError::NotFound { id }
        } else if msg.contains("只能删除已禁用的凭据") || msg.contains("请先禁用凭据")
        {
            AdminServiceError::InvalidCredential(msg)
        } else {
            AdminServiceError::InternalError(msg)
        }
    }

    // ── IdC 设备授权登录 ──────────────────────────────────────────────────────

    /// 发起 IdC 设备授权，返回验证码和 URL
    pub async fn start_idc_login(
        &self,
        req: StartIdcLoginRequest,
    ) -> Result<StartIdcLoginResponse, AdminServiceError> {
        // 代理：优先用请求级，否则回退全局
        let proxy = req
            .proxy_url
            .as_deref()
            .map(ProxyConfig::new)
            .or(self.token_manager.proxy());

        let start_url = req
            .start_url
            .unwrap_or_else(|| BUILDER_ID_START_URL.to_string());

        // 新建凭据独有的字段，其余由设备授权流程统一填充
        let cred_template = KiroCredentials {
            priority: req.priority,
            email: req.email,
            proxy_url: req.proxy_url,
            ..Default::default()
        };

        self.begin_idc_device_authorization(req.region, start_url, proxy, cred_template, None)
            .await
    }

    /// 注册 OIDC 客户端、发起设备授权并登记会话。首次登录与重新登录共用。
    ///
    /// `cred_template` 只需带调用方独有的字段（如 priority/email），IdC 相关字段
    /// （authMethod / provider / clientId / clientSecret / startUrl / region）在此统一写入。
    async fn begin_idc_device_authorization(
        &self,
        region: String,
        start_url: String,
        proxy: Option<ProxyConfig>,
        mut cred_template: KiroCredentials,
        relogin_target_id: Option<u64>,
    ) -> Result<StartIdcLoginResponse, AdminServiceError> {
        let config = self.token_manager.config();

        // 1. 注册 OIDC 客户端
        let reg = idc::register_client(&region, &start_url, config, proxy.as_ref())
            .await
            .map_err(|e| AdminServiceError::InternalError(e.to_string()))?;

        // 2. 发起设备授权
        let device = idc::start_device_authorization(
            &region,
            &start_url,
            &reg.client_id,
            &reg.client_secret,
            config,
            proxy.as_ref(),
        )
        .await
        .map_err(|e| AdminServiceError::InternalError(e.to_string()))?;

        let expires_at = Utc::now() + Duration::seconds(device.expires_in);
        let session_id = Uuid::new_v4().to_string();

        cred_template.auth_method = Some("idc".to_string());
        cred_template.provider = Some(idc_provider_for(&start_url).to_string());
        cred_template.client_id = Some(reg.client_id.clone());
        cred_template.client_secret = Some(reg.client_secret.clone());
        cred_template.start_url = Some(start_url.clone());
        cred_template.region = Some(region.clone());

        let session = IdcAuthSession {
            region,
            start_url,
            client_id: reg.client_id,
            client_secret: reg.client_secret,
            device_code: device.device_code,
            expires_at,
            poll_interval: device.interval.max(5),
            cred_template,
            proxy,
            relogin_target_id,
        };

        let poll_interval = session.poll_interval;
        self.idc_sessions.lock().insert(session_id.clone(), session);

        Ok(StartIdcLoginResponse {
            session_id,
            user_code: device.user_code,
            verification_uri: device.verification_uri,
            verification_uri_complete: device.verification_uri_complete,
            expires_at: expires_at.to_rfc3339(),
            poll_interval,
        })
    }

    /// 轮询一次 IdC 登录状态
    pub async fn poll_idc_login(
        &self,
        session_id: &str,
    ) -> Result<PollIdcLoginResponse, AdminServiceError> {
        let (
            region,
            start_url,
            client_id,
            client_secret,
            device_code,
            _expires_at,
            proxy,
            cred_template,
            relogin_target_id,
        ) = {
            let sessions = self.idc_sessions.lock();
            let s = sessions
                .get(session_id)
                .ok_or_else(|| AdminServiceError::NotFound { id: 0 })?;

            if Utc::now() >= s.expires_at {
                return Ok(PollIdcLoginResponse::Expired);
            }

            (
                s.region.clone(),
                s.start_url.clone(),
                s.client_id.clone(),
                s.client_secret.clone(),
                s.device_code.clone(),
                s.expires_at,
                s.proxy.clone(),
                s.cred_template.clone(),
                s.relogin_target_id,
            )
        };

        let config = self.token_manager.config();

        match idc::poll_token(
            &region,
            &client_id,
            &client_secret,
            &device_code,
            config,
            proxy.as_ref(),
        )
        .await
        {
            idc::PollResult::Pending => Ok(PollIdcLoginResponse::Pending),
            idc::PollResult::Expired => {
                self.idc_sessions.lock().remove(session_id);
                Ok(PollIdcLoginResponse::Expired)
            }
            idc::PollResult::Error(e) => Err(AdminServiceError::InternalError(e.to_string())),
            idc::PollResult::Success(token) => {
                self.idc_sessions.lock().remove(session_id);

                // 重新登录模式：更新已有凭据而非创建新凭据
                if let Some(target_id) = relogin_target_id {
                    let refresh_token = token.refresh_token.ok_or_else(|| {
                        AdminServiceError::InvalidCredential(
                            "IdC 登录未返回 refreshToken，无法更新凭据".to_string(),
                        )
                    })?;
                    let expires_at = token
                        .expires_in
                        .map(|secs| (Utc::now() + Duration::seconds(secs)).to_rfc3339());
                    let provider = idc_provider_for(&start_url).to_string();

                    self.token_manager
                        .replace_idc_relogin_credentials(
                            target_id,
                            IdcReloginCredentials {
                                access_token: token.access_token,
                                refresh_token,
                                expires_at,
                                client_id,
                                client_secret,
                                region,
                                start_url,
                                provider,
                            },
                        )
                        .await
                        .map_err(|e| AdminServiceError::InternalError(e.to_string()))?;

                    // 订阅等级/邮箱可能随新身份变化，作废旧缓存待下次查询重建
                    self.invalidate_balance_cache(target_id);
                    tracing::info!("IdC 重新登录成功，凭据 #{} Token 已更新", target_id);
                    return Ok(PollIdcLoginResponse::Success {
                        credential_id: target_id,
                    });
                }

                // 写入凭据
                let mut new_cred = cred_template;
                new_cred.access_token = Some(token.access_token);
                new_cred.refresh_token = token.refresh_token;
                if let Some(secs) = token.expires_in {
                    new_cred.expires_at = Some((Utc::now() + Duration::seconds(secs)).to_rfc3339());
                }

                let credential_id = self
                    .token_manager
                    .add_credential(new_cred)
                    .await
                    .map_err(|e| AdminServiceError::InternalError(e.to_string()))?;

                // 主动刷新余额（含订阅等级 / 邮箱）并写入缓存，登录后立即可见
                if let Err(e) = self.get_balance(credential_id).await {
                    tracing::warn!("IdC 登录后刷新余额失败（不影响登录）: {}", e);
                }

                tracing::info!("IdC 设备授权登录成功，已添加凭据 #{}", credential_id);
                Ok(PollIdcLoginResponse::Success { credential_id })
            }
        }
    }

    /// 内部：重新登录完成后更新已有凭据的 Token（禁用→更新→重置→启用）
    fn do_relogin_update(&self, target_id: u64, refresh_token: String) -> anyhow::Result<()> {
        // 先禁用（update_refresh_token 要求凭据处于禁用状态）
        self.token_manager.set_disabled(target_id, true)?;
        // 更新 refreshToken（同时清空 accessToken 和 expiresAt，系统会在下次使用时自动刷新）
        self.token_manager
            .update_refresh_token(target_id, refresh_token, None, None)?;
        // 重置失败计数并重新启用
        self.token_manager.reset_and_enable(target_id)?;
        Ok(())
    }

    /// 发起 Social / Organization 重新登录（更新已有凭据的 Token 而非创建新凭据）
    pub async fn start_social_relogin(
        &self,
        target_id: u64,
        req: StartSocialLoginRequest,
    ) -> Result<StartSocialLoginResponse, AdminServiceError> {
        // 验证目标凭据存在
        {
            let snapshot = self.token_manager.snapshot();
            if !snapshot.entries.iter().any(|e| e.id == target_id) {
                return Err(AdminServiceError::NotFound { id: target_id });
            }
        }

        self.begin_portal_login(req, KiroCredentials::default(), Some(target_id))
            .await
    }

    /// 发起 IdC 重新登录（更新已有凭据的 Token 而非创建新凭据）
    pub async fn start_idc_relogin(
        &self,
        target_id: u64,
        req: StartIdcLoginRequest,
    ) -> Result<StartIdcLoginResponse, AdminServiceError> {
        let existing_credential = self
            .token_manager
            .clone_credential(target_id)
            .ok_or(AdminServiceError::NotFound { id: target_id })?;

        let proxy = req
            .proxy_url
            .as_deref()
            .map(ProxyConfig::new)
            .or(self.token_manager.proxy());

        // 未指定时沿用原凭据的接入点，避免重新登录悄悄换到 Builder ID
        let start_url = req
            .start_url
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .or(existing_credential.start_url.as_deref())
            .unwrap_or(BUILDER_ID_START_URL)
            .to_string();
        let region = if req.region.trim().is_empty() {
            existing_credential
                .auth_region
                .as_deref()
                .or(existing_credential.region.as_deref())
                .unwrap_or(self.token_manager.config().effective_auth_region())
                .to_string()
        } else {
            req.region.trim().to_string()
        };

        self.begin_idc_device_authorization(
            region,
            start_url,
            proxy,
            KiroCredentials::default(),
            Some(target_id),
        )
        .await
    }
}

/// `nextResetAt` 是上游 Usage Limits 响应的 Unix 秒时间戳。只有到期后才对
/// QuotaExceeded 凭据发起一次恢复探测，避免把被禁用账号持续查询上游。
fn quota_reset_is_due(reset_at: Option<f64>, now_ts: f64) -> bool {
    valid_reset_timestamp(reset_at).is_some_and(|reset_at| (reset_at as i64) <= now_ts as i64)
}

/// 返回缓存中与本次 `QuotaExceeded` 耗尽周期相匹配的上游 `nextResetAt`；
/// 若缓存的 `nextResetAt` 早于本次 `QuotaExceeded` 发生时间（旧周期残留缓存），返回 `None`。
fn quota_exceeded_relevant_reset_at(cached: &CachedBalance, episode: &str) -> Option<f64> {
    let reset_at = valid_reset_timestamp(cached.data.next_reset_at)?;
    let confirmed_same = cached.confirmed_quota_exceeded_episode.as_deref() == Some(episode);
    let qe_ts = parse_quota_exceeded_timestamp(episode);
    (confirmed_same || qe_ts.is_none_or(|ts| ts < reset_at)).then_some(reset_at)
}

/// 返回某个 QuotaExceeded 凭据的恢复检查时间。优先取它自身匹配当前耗尽周期的
/// `nextResetAt`；只有凭据自身完全没有 `nextResetAt` 缓存时才使用同池备用时间。
fn quota_recovery_reset_at(
    cache: &HashMap<u64, CachedBalance>,
    credential_id: u64,
    episode: &str,
    fallback: Option<f64>,
) -> Option<f64> {
    let cached = cache.get(&credential_id);
    quota_exceeded_relevant_reset_at_opt(cached, episode).or_else(|| {
        let qe_ts = parse_quota_exceeded_timestamp(episode);
        cached
            .is_none_or(|c| c.data.next_reset_at.is_none())
            .then_some(fallback)
            .flatten()
            .and_then(|reset_at| valid_reset_timestamp(Some(reset_at)))
            .filter(|reset_at| qe_ts.is_none_or(|ts| ts < *reset_at))
    })
}

fn quota_exceeded_relevant_reset_at_opt(
    cached: Option<&CachedBalance>,
    episode: &str,
) -> Option<f64> {
    cached.and_then(|cached| quota_exceeded_relevant_reset_at(cached, episode))
}

fn classify_rate_limit(error: &anyhow::Error) -> Option<AdminServiceError> {
    error
        .downcast_ref::<UpstreamRateLimitError>()
        .map(|rate_limit| AdminServiceError::RateLimited {
            retry_after: rate_limit.retry_after().map(str::to_string),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_recovery_probe_waits_for_upstream_reset_time() {
        let balance = |next_reset_at| BalanceResponse {
            id: 1,
            subscription_title: None,
            current_usage: 100.0,
            usage_limit: 100.0,
            remaining: 0.0,
            usage_percentage: 100.0,
            next_reset_at,
            overage_enabled: Some(false),
            overage_capable: None,
            overage_capability_raw: None,
        };

        assert!(quota_reset_is_due(
            balance(Some(100.0)).next_reset_at,
            100.0
        ));
        assert!(quota_reset_is_due(balance(Some(99.0)).next_reset_at, 100.0));
        assert!(!quota_reset_is_due(
            balance(Some(101.0)).next_reset_at,
            100.0
        ));
        assert!(!quota_reset_is_due(balance(None).next_reset_at, 100.0));
    }

    #[test]
    fn quota_recovery_uses_own_reset_time_before_fallback() {
        let balance = |next_reset_at| CachedBalance {
            cached_at: 1.0,
            data: BalanceResponse {
                id: 1,
                subscription_title: None,
                current_usage: 0.0,
                usage_limit: 100.0,
                remaining: 100.0,
                usage_percentage: 0.0,
                next_reset_at,
                overage_enabled: None,
                overage_capable: None,
                overage_capability_raw: None,
            },
            valid_until: None,
            confirmed_quota_exceeded_episode: None,
            retired_quota_exceeded_episode: None,
        };
        let cache = HashMap::from([(1, balance(Some(200.0))), (2, balance(Some(100.0)))]);

        assert_eq!(
            quota_recovery_reset_at(&cache, 1, "1970-01-01T00:00:50Z", Some(100.0)),
            Some(200.0)
        );
        assert_eq!(
            quota_recovery_reset_at(&cache, 3, "1970-01-01T00:00:50Z", Some(100.0)),
            Some(100.0)
        );
        assert_eq!(
            quota_recovery_reset_at(&cache, 3, "1970-01-01T00:00:50Z", None),
            None
        );
        // 若缓存中的 nextResetAt 早于本次 QuotaExceeded 发生时间（旧周期残留缓存），不得误判为已到期
        assert_eq!(
            quota_recovery_reset_at(&cache, 1, "1970-01-01T00:04:10Z", Some(100.0)),
            None
        );
    }

    #[test]
    fn available_models_response_preserves_both_token_limits() {
        let upstream: ListAvailableModelsResponse = serde_json::from_value(serde_json::json!({
            "models": [{
                "modelId": "claude-sonnet-4.5",
                "modelName": "Claude Sonnet 4.5",
                "tokenLimits": {
                    "maxInputTokens": 200000,
                    "maxOutputTokens": 64000
                }
            }]
        }))
        .unwrap();

        let response = available_models_response(7, ModelSelectionMode::Specified, upstream);

        assert_eq!(response.id, 7);
        assert_eq!(response.models.len(), 1);
        assert_eq!(response.models[0].max_input_tokens, Some(200000));
        assert_eq!(response.models[0].max_output_tokens, Some(64000));
        assert_eq!(
            serde_json::to_value(&response).unwrap()["selectionMode"],
            "specified"
        );
    }

    #[test]
    fn available_models_response_exposes_rate_and_efforts() {
        let upstream: ListAvailableModelsResponse = serde_json::from_value(serde_json::json!({
            "models": [
                {
                    "modelId": "claude-sonnet-5.5",
                    "rateMultiplier": 1.3,
                    "rateUnit": "Credit",
                    "additionalModelRequestFieldsSchema": {
                        "properties": { "output_config": { "properties": { "effort": {
                            "enum": ["low", "high", "max"]
                        }}}}
                    }
                },
                { "modelId": "plain" }
            ]
        }))
        .unwrap();

        let response = available_models_response(1, ModelSelectionMode::Priority, upstream);
        let json = serde_json::to_value(&response).unwrap();

        assert_eq!(json["models"][0]["rateMultiplier"], 1.3);
        assert_eq!(json["models"][0]["rateUnit"], "Credit");
        assert_eq!(
            json["models"][0]["supportedEfforts"],
            serde_json::json!(["low", "high", "max"])
        );
        // 上游没给的字段整体省略，保持对旧前端兼容
        assert!(json["models"][1].get("rateMultiplier").is_none());
        assert!(json["models"][1].get("supportedEfforts").is_none());
    }

    #[test]
    fn model_id_validation_trims_and_rejects_invalid_values() {
        assert_eq!(
            validate_model_id("  claude-sonnet-4.5  ").unwrap(),
            "claude-sonnet-4.5"
        );
        assert!(validate_model_id("   ").is_err());
        assert!(validate_model_id("claude\nsonnet").is_err());
        assert!(validate_model_id("auto").is_err());
        assert!(validate_model_id("AUTO").is_err());
        assert!(validate_model_id(&"x".repeat(257)).is_err());
    }

    #[test]
    fn metadata_details_include_schema_description_and_current_value() {
        let mut metadata = CredentialMetadata::default();
        metadata
            .extra
            .insert("region".to_string(), serde_json::json!("us-east-1"));
        let mut schema = credential_metadata_schema();
        schema["properties"]["region"] = serde_json::json!({
            "title": "区域",
            "description": "凭据所属区域",
            "type": "string"
        });

        let details = credential_metadata_details(&metadata, &schema);
        let region = details.get("region").expect("应返回扩展 metadata 字段");

        assert_eq!(region.title, "区域");
        assert_eq!(region.description.as_deref(), Some("凭据所属区域"));
        assert_eq!(region.value, serde_json::json!("us-east-1"));
    }

    /// 构造一个带代理池、可控开关的测试 service。
    ///
    /// `credentials` 的 `proxy_url` 决定各凭据在用代理；`global_proxy` 为未显式配置
    /// 代理的凭据提供回退出口。
    fn proxy_rotation_service(
        credentials: Vec<KiroCredentials>,
        global_proxy: Option<&str>,
        auto_rotate: bool,
        direct_fallback: bool,
    ) -> AdminService {
        let mut config = Config::default();
        config.proxy_auto_rotate_enabled = auto_rotate;
        config.proxy_direct_fallback_enabled = direct_fallback;
        let manager = Arc::new(
            MultiTokenManager::new(
                config,
                credentials,
                global_proxy.map(ProxyConfig::new),
                None,
                false,
            )
            .unwrap(),
        );
        AdminService::new(manager, Vec::new())
    }

    /// 把代理池内指定 URL 置为「探测失败」状态（模拟健康检查判定不可用）。
    fn mark_proxy_unhealthy(service: &AdminService, url: &str) {
        let entry = service
            .proxy_pool
            .list()
            .into_iter()
            .find(|e| e.url == url)
            .expect("代理应已登记在池内");
        service.proxy_pool.set_enabled(entry.id, false).unwrap();
    }

    fn credential_proxy_url(service: &AdminService, id: u64) -> Option<String> {
        service
            .token_manager
            .credential_proxy_snapshot()
            .into_iter()
            .find(|c| c.id == id)
            .expect("凭据应存在")
            .in_use_proxy_url
    }

    #[tokio::test]
    async fn detect_registers_global_and_credential_proxies() {
        let cred = KiroCredentials {
            proxy_url: Some("socks5://10.0.0.2:1080".to_string()),
            ..KiroCredentials::default()
        };
        let service =
            proxy_rotation_service(vec![cred], Some("http://10.0.0.1:8080"), true, false);

        let detected = service.detect_credential_proxies();

        assert_eq!(detected, 2);
        let urls: Vec<String> = service.proxy_pool.list().into_iter().map(|e| e.url).collect();
        assert!(urls.contains(&"http://10.0.0.1:8080".to_string()));
        assert!(urls.contains(&"socks5://10.0.0.2:1080".to_string()));
        assert!(service.proxy_pool.list().iter().all(|e| e.auto_detected));

        // 再次检测不重复登记
        assert_eq!(service.detect_credential_proxies(), 0);
    }

    #[tokio::test]
    async fn authenticated_proxy_recovers_after_temporary_direct_fallback() {
        use base64::Engine;
        use std::sync::atomic::{AtomicBool, Ordering};
        let healthy = Arc::new(AtomicBool::new(false));
        let state = healthy.clone();
        let expected = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode("user:password"));
        let app = axum::Router::new().fallback(move |headers: axum::http::HeaderMap| {
            let state = state.clone();
            let expected = expected.clone();
            async move {
                if state.load(Ordering::Relaxed) && headers.get("proxy-authorization").and_then(|value| value.to_str().ok()) == Some(expected.as_str()) {
                    axum::http::StatusCode::NO_CONTENT
                } else {
                    axum::http::StatusCode::SERVICE_UNAVAILABLE
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let credential = KiroCredentials {
            proxy_url: Some(format!("http://{address}")),
            proxy_username: Some("user".into()),
            proxy_password: Some("password".into()),
            ..Default::default()
        };
        let service = proxy_rotation_service(vec![credential], None, true, true);
        assert_eq!(service.detect_credential_proxies(), 1);
        assert_eq!(service.proxy_pool.check_all_for_url("http://example.test/health").await.unhealthy, 1);
        assert_eq!(service.rotate_unavailable_credential_proxies().switched_to_direct, 1);
        let direct = service.token_manager.clone_credential(1).unwrap();
        assert!(direct.proxy_temporary_direct);
        assert!(service.get_all_credentials().credentials[0].proxy_temporary_direct);
        assert_eq!(direct.proxy_password.as_deref(), Some("password"));
        healthy.store(true, Ordering::Relaxed);
        service.detect_credential_proxies();
        assert_eq!(service.proxy_pool.check_all_for_url("http://example.test/health").await.healthy, 1);
        assert_eq!(service.rotate_unavailable_credential_proxies().restored_to_proxy, 1);
        let restored = service.token_manager.clone_credential(1).unwrap();
        assert!(!restored.proxy_temporary_direct);
        assert_eq!(restored.effective_proxy(None).unwrap().password.as_deref(), Some("password"));
        task.abort();
    }

    #[tokio::test]
    async fn rotation_skips_disabled_credentials() {
        // 已禁用的凭据不参与调度，代理不可用也不该被轮换或计入告警
        let enabled = KiroCredentials {
            proxy_url: Some("socks5://10.0.0.2:1080".to_string()),
            ..KiroCredentials::default()
        };
        let disabled = KiroCredentials {
            proxy_url: Some("socks5://10.0.0.2:1080".to_string()),
            disabled: true,
            ..KiroCredentials::default()
        };
        let service = proxy_rotation_service(vec![enabled, disabled], None, true, false);
        service.detect_credential_proxies();
        mark_proxy_unhealthy(&service, "socks5://10.0.0.2:1080");

        let result = service.rotate_unavailable_credential_proxies();

        // 只有启用中的那个凭据计入 unresolved
        assert_eq!(result.unresolved, 1);
        assert_eq!(result.rotated, 0);
    }

    #[tokio::test]
    async fn rotation_spreads_credentials_across_available_proxies() {
        let creds: Vec<KiroCredentials> = (0..4)
            .map(|_| KiroCredentials {
                proxy_url: Some("socks5://10.0.0.2:1080".to_string()),
                ..KiroCredentials::default()
            })
            .collect();
        let service = proxy_rotation_service(creds, None, true, false);
        for port in [3, 4] {
            service
                .proxy_pool
                .add(format!("socks5://10.0.0.{port}:1080"), None)
                .unwrap();
        }
        service.detect_credential_proxies();
        mark_proxy_unhealthy(&service, "socks5://10.0.0.2:1080");

        assert_eq!(service.rotate_unavailable_credential_proxies().rotated, 4);

        // 4 个凭据应均摊到 2 个可用代理上，而非全部挤在同一个
        let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for cred in service.token_manager.credential_proxy_snapshot() {
            *counts.entry(cred.in_use_proxy_url.unwrap()).or_default() += 1;
        }
        assert_eq!(counts.len(), 2);
        assert!(counts.values().all(|&c| c == 2), "分布不均: {counts:?}");
    }

    #[tokio::test]
    async fn rotation_clears_stale_credential_proxy_auth() {
        // 轮换前的认证信息属于旧代理，套到新代理上只会认证失败
        let cred = KiroCredentials {
            proxy_url: Some("socks5://10.0.0.2:1080".to_string()),
            proxy_username: Some("old-user".to_string()),
            proxy_password: Some("old-pass".to_string()),
            ..KiroCredentials::default()
        };
        let service = proxy_rotation_service(vec![cred], None, true, false);
        service
            .proxy_pool
            .add("socks5://10.0.0.3:1080".to_string(), None)
            .unwrap();
        service.detect_credential_proxies();
        mark_proxy_unhealthy(&service, "socks5://10.0.0.2:1080");

        assert_eq!(service.rotate_unavailable_credential_proxies().rotated, 1);

        let creds = service.token_manager.clone_all_credentials();
        assert_eq!(
            creds[0].proxy_url.as_deref(),
            Some("socks5://10.0.0.3:1080")
        );
        assert!(creds[0].proxy_username.is_none());
        assert!(creds[0].proxy_password.is_none());
    }

    #[tokio::test]
    async fn rotation_moves_credential_off_unavailable_proxy() {
        let cred = KiroCredentials {
            proxy_url: Some("socks5://10.0.0.2:1080".to_string()),
            ..KiroCredentials::default()
        };
        let service = proxy_rotation_service(vec![cred], None, true, false);
        service
            .proxy_pool
            .add("socks5://10.0.0.3:1080".to_string(), None)
            .unwrap();
        service.detect_credential_proxies();
        mark_proxy_unhealthy(&service, "socks5://10.0.0.2:1080");

        let result = service.rotate_unavailable_credential_proxies();

        assert_eq!(result.rotated, 1);
        assert_eq!(result.switched_to_direct, 0);
        assert_eq!(result.unresolved, 0);
        assert_eq!(
            credential_proxy_url(&service, 1),
            Some("socks5://10.0.0.3:1080".to_string())
        );
    }

    #[tokio::test]
    async fn rotation_falls_back_to_direct_only_when_enabled() {
        let make = |direct_fallback: bool| {
            let cred = KiroCredentials {
                proxy_url: Some("socks5://10.0.0.2:1080".to_string()),
                ..KiroCredentials::default()
            };
            let service = proxy_rotation_service(vec![cred], None, true, direct_fallback);
            service.detect_credential_proxies();
            mark_proxy_unhealthy(&service, "socks5://10.0.0.2:1080");
            service
        };

        // 关闭直连回退：保持原代理，计入 unresolved
        let service = make(false);
        let result = service.rotate_unavailable_credential_proxies();
        assert_eq!(result.unresolved, 1);
        assert_eq!(result.switched_to_direct, 0);
        assert_eq!(
            credential_proxy_url(&service, 1),
            Some("socks5://10.0.0.2:1080".to_string())
        );

        // 开启直连回退：改为 direct
        let service = make(true);
        let result = service.rotate_unavailable_credential_proxies();
        assert_eq!(result.switched_to_direct, 1);
        assert_eq!(result.unresolved, 0);
        assert_eq!(credential_proxy_url(&service, 1), None);
    }

    #[tokio::test]
    async fn rotation_restores_auto_direct_credential_when_proxy_recovers() {
        let cred = KiroCredentials {
            proxy_url: Some("socks5://10.0.0.2:1080".to_string()),
            ..KiroCredentials::default()
        };
        let service = proxy_rotation_service(vec![cred], None, true, true);
        service.detect_credential_proxies();
        mark_proxy_unhealthy(&service, "socks5://10.0.0.2:1080");
        assert_eq!(
            service.rotate_unavailable_credential_proxies().switched_to_direct,
            1
        );

        // 池内重新出现可用代理后，自动回退直连的凭据改回代理
        service
            .proxy_pool
            .add("socks5://10.0.0.9:1080".to_string(), None)
            .unwrap();
        let result = service.rotate_unavailable_credential_proxies();

        assert_eq!(result.restored_to_proxy, 1);
        assert_eq!(
            credential_proxy_url(&service, 1),
            Some("socks5://10.0.0.9:1080".to_string())
        );
    }

    #[tokio::test]
    async fn rotation_leaves_user_configured_direct_credential_untouched() {
        let cred = KiroCredentials {
            proxy_url: Some(KiroCredentials::PROXY_DIRECT.to_string()),
            ..KiroCredentials::default()
        };
        let service = proxy_rotation_service(vec![cred], None, true, true);
        service
            .proxy_pool
            .add("socks5://10.0.0.3:1080".to_string(), None)
            .unwrap();

        let result = service.rotate_unavailable_credential_proxies();

        assert_eq!(result.restored_to_proxy, 0);
        assert_eq!(credential_proxy_url(&service, 1), None);
    }

    #[tokio::test]
    async fn rotation_skips_untracked_proxy_without_probe_record() {
        let cred = KiroCredentials {
            proxy_url: Some("socks5://10.0.0.2:1080".to_string()),
            ..KiroCredentials::default()
        };
        // 不调用 detect：该代理没有任何探测记录
        let service = proxy_rotation_service(vec![cred], None, true, true);
        service
            .proxy_pool
            .add("socks5://10.0.0.3:1080".to_string(), None)
            .unwrap();

        let result = service.rotate_unavailable_credential_proxies();

        assert_eq!(result.rotated, 0);
        assert_eq!(result.unresolved, 0);
        assert_eq!(
            credential_proxy_url(&service, 1),
            Some("socks5://10.0.0.2:1080".to_string())
        );
    }

    #[tokio::test]
    async fn rotation_disabled_switch_makes_no_change() {
        let cred = KiroCredentials {
            proxy_url: Some("socks5://10.0.0.2:1080".to_string()),
            ..KiroCredentials::default()
        };
        let service = proxy_rotation_service(vec![cred], None, false, true);
        service
            .proxy_pool
            .add("socks5://10.0.0.3:1080".to_string(), None)
            .unwrap();
        service.detect_credential_proxies();
        mark_proxy_unhealthy(&service, "socks5://10.0.0.2:1080");

        let result = service.rotate_unavailable_credential_proxies();

        assert_eq!(result.rotated, 0);
        assert_eq!(result.unresolved, 0);
        assert_eq!(
            credential_proxy_url(&service, 1),
            Some("socks5://10.0.0.2:1080".to_string())
        );
    }

    #[tokio::test]
    async fn rotation_rewrites_credential_relying_on_unavailable_global_proxy() {
        // 凭据未配置代理，实际走全局代理；全局代理不可用时也应被轮换
        let service = proxy_rotation_service(
            vec![KiroCredentials::default()],
            Some("http://10.0.0.1:8080"),
            true,
            false,
        );
        service
            .proxy_pool
            .add("socks5://10.0.0.3:1080".to_string(), None)
            .unwrap();
        service.detect_credential_proxies();
        mark_proxy_unhealthy(&service, "http://10.0.0.1:8080");

        let result = service.rotate_unavailable_credential_proxies();

        assert_eq!(result.rotated, 1);
        assert_eq!(
            credential_proxy_url(&service, 1),
            Some("socks5://10.0.0.3:1080".to_string())
        );
    }

    #[tokio::test]
    async fn manual_proxy_edit_clears_auto_assigned_flag() {
        let cred = KiroCredentials {
            proxy_url: Some("socks5://10.0.0.2:1080".to_string()),
            ..KiroCredentials::default()
        };
        let service = proxy_rotation_service(vec![cred], None, true, true);
        service.detect_credential_proxies();
        mark_proxy_unhealthy(&service, "socks5://10.0.0.2:1080");
        service.rotate_unavailable_credential_proxies();

        let snapshot = service.token_manager.credential_proxy_snapshot();
        assert!(snapshot[0].auto_assigned);

        // 用户手动改为直连后，自动轮换不再把它改回代理
        service
            .token_manager
            .update_credential(
                1,
                None,
                Some(Some(KiroCredentials::PROXY_DIRECT.to_string())),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        assert!(!service.token_manager.credential_proxy_snapshot()[0].auto_assigned);

        service
            .proxy_pool
            .add("socks5://10.0.0.7:1080".to_string(), None)
            .unwrap();
        let result = service.rotate_unavailable_credential_proxies();
        assert_eq!(result.restored_to_proxy, 0);
        assert_eq!(credential_proxy_url(&service, 1), None);
    }

    #[tokio::test]
    async fn global_proxy_response_redacts_password() {
        let proxy = ProxyConfig::new("socks5h://127.0.0.1:1080").with_auth("user", "secret");
        let manager = Arc::new(
            MultiTokenManager::new(Config::default(), Vec::new(), Some(proxy), None, false)
                .unwrap(),
        );
        let service = AdminService::new(manager, Vec::new());

        let response = service.get_global_proxy();
        let json = serde_json::to_value(response).unwrap();

        assert_eq!(json["proxyPasswordSet"], true);
        assert!(json.get("proxyPassword").is_none());
        assert!(!json.to_string().contains("secret"));
    }

    #[tokio::test]
    async fn balanced_credentials_snapshot_has_no_single_current_credential() {
        let mut config = Config::default();
        config.load_balancing_mode = "balanced".to_string();

        let first = KiroCredentials {
            priority: 0,
            ..KiroCredentials::default()
        };
        let second = KiroCredentials {
            priority: 1,
            ..KiroCredentials::default()
        };
        let manager = Arc::new(
            MultiTokenManager::new(config, vec![first, second], None, None, false).unwrap(),
        );
        let service = AdminService::new(manager, Vec::new());

        let response = service.get_all_credentials();

        assert_eq!(response.current_id, 0);
        assert!(response.credentials.iter().all(|item| !item.is_current));
    }

    #[tokio::test]
    async fn priority_credentials_snapshot_preserves_single_current_credential() {
        let mut config = Config::default();
        config.load_balancing_mode = "priority".to_string();

        let first = KiroCredentials {
            priority: 0,
            ..KiroCredentials::default()
        };
        let second = KiroCredentials {
            priority: 1,
            ..KiroCredentials::default()
        };
        let manager = Arc::new(
            MultiTokenManager::new(config, vec![first, second], None, None, false).unwrap(),
        );
        let service = AdminService::new(manager, Vec::new());

        let response = service.get_all_credentials();

        assert_eq!(response.current_id, 1);
        assert!(response.credentials[0].is_current);
        assert!(!response.credentials[1].is_current);
    }

    fn paged_credentials_service() -> AdminService {
        let credentials = vec![
            KiroCredentials {
                priority: 0,
                email: Some("alpha@example.com".to_string()),
                groups: vec!["team-a".to_string()],
                ..KiroCredentials::default()
            },
            KiroCredentials {
                priority: 1,
                email: Some("beta@example.com".to_string()),
                groups: vec!["team-b".to_string()],
                ..KiroCredentials::default()
            },
            KiroCredentials {
                priority: 2,
                email: Some("gamma@example.com".to_string()),
                disabled: true,
                disabled_reason: Some("Manual".to_string()),
                ..KiroCredentials::default()
            },
        ];
        let manager = Arc::new(
            MultiTokenManager::new(Config::default(), credentials, None, None, false).unwrap(),
        );
        AdminService::new(manager, Vec::new())
    }

    #[tokio::test]
    async fn credentials_without_query_params_keep_legacy_shape() {
        let service = paged_credentials_service();
        let response = service.get_all_credentials();

        // 不传任何参数时行为与旧接口一致：全量、按 priority/id 排序、不返回分页字段
        assert_eq!(response.total, 3);
        assert_eq!(response.credentials.len(), 3);
        assert!(response.filtered_total.is_none());
        assert!(response.page.is_none());
        assert!(response.page_size.is_none());
        assert_eq!(
            response
                .credentials
                .iter()
                .map(|c| c.priority)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    #[tokio::test]
    async fn credentials_pagination_returns_page_and_filtered_total() {
        let service = paged_credentials_service();
        let query = CredentialsQuery {
            page: Some(2),
            page_size: Some(2),
            ..CredentialsQuery::default()
        };
        let response = service.get_credentials_paged(&query);

        assert_eq!(response.total, 3);
        assert_eq!(response.filtered_total, Some(3));
        assert_eq!(response.page, Some(2));
        assert_eq!(response.page_size, Some(2));
        assert_eq!(response.credentials.len(), 1);
        assert_eq!(response.credentials[0].priority, 2);
    }

    #[tokio::test]
    async fn credentials_pagination_with_overflowing_offset_returns_empty_page() {
        let service = paged_credentials_service();
        let response = service.get_credentials_paged(&CredentialsQuery {
            page: Some(usize::MAX),
            page_size: Some(2),
            ..CredentialsQuery::default()
        });
        assert_eq!(response.filtered_total, Some(3));
        assert!(response.credentials.is_empty());
    }

    #[tokio::test]
    async fn credential_state_counts_and_filters_distinguish_suspension_and_quota() {
        let service = paged_credentials_service();
        service.token_manager.report_suspended_for_request(1, None, None);
        service.token_manager.report_quota_exhausted_for_request(2, None, None);
        let response = service.get_credentials_paged(&CredentialsQuery::default());
        let counts = response.state_counts.unwrap();
        assert_eq!(counts.suspended, 1);
        assert_eq!(counts.quota, 1);
        for (status, expected_id) in [("suspended", 1), ("quota", 2)] {
            let filtered = service.get_credentials_paged(&CredentialsQuery {
                status: Some(status.to_string()), ..CredentialsQuery::default()
            });
            assert_eq!(filtered.credentials.len(), 1);
            assert_eq!(filtered.credentials[0].id, expected_id);
        }
    }

    #[tokio::test]
    async fn suspended_audit_respects_only_disabled_for_explicit_ids() {
        let mut service = paged_credentials_service();
        service.trace_store = Some(Arc::new(crate::admin::trace_db::TraceStore::open_in_memory().unwrap()));
        let result = service.audit_suspended_credentials(Some(AuditSuspendedRequest {
            credential_ids: Some(vec![1]),
            only_disabled: Some(true),
        })).unwrap();
        assert_eq!(result.scanned_count, 0);
        assert_eq!(result.updated_count, 0);
    }

    #[tokio::test]
    async fn credentials_search_and_status_filters_are_applied() {
        let service = paged_credentials_service();

        let search = service.get_credentials_paged(&CredentialsQuery {
            search: Some("ALPHA".to_string()),
            ..CredentialsQuery::default()
        });
        assert_eq!(search.filtered_total, Some(1));
        assert_eq!(search.credentials.len(), 1);
        assert_eq!(
            search.credentials[0].email.as_deref(),
            Some("alpha@example.com")
        );

        // dead 是 disabled 的别名
        let dead = service.get_credentials_paged(&CredentialsQuery {
            status: Some("dead".to_string()),
            ..CredentialsQuery::default()
        });
        assert_eq!(dead.filtered_total, Some(1));
        assert!(dead.credentials[0].disabled);

        // healthy 排除被禁用的凭据
        let healthy = service.get_credentials_paged(&CredentialsQuery {
            status: Some("healthy".to_string()),
            ..CredentialsQuery::default()
        });
        assert_eq!(healthy.filtered_total, Some(2));
        assert!(healthy.credentials.iter().all(|c| !c.disabled));

        // 状态统计始终基于全量
        let counts = healthy.state_counts.expect("应返回全量状态统计");
        assert_eq!(counts.total, 3);
        assert_eq!(counts.dead, 1);
    }

    #[tokio::test]
    async fn credentials_group_and_tier_filters_are_applied() {
        let service = paged_credentials_service();

        let team_a = service.get_credentials_paged(&CredentialsQuery {
            group: Some("team-a".to_string()),
            ..CredentialsQuery::default()
        });
        assert_eq!(team_a.filtered_total, Some(1));
        assert_eq!(
            team_a.credentials[0].email.as_deref(),
            Some("alpha@example.com")
        );

        // 未分组：只有第三条（gamma）没有绑定分组
        let ungrouped = service.get_credentials_paged(&CredentialsQuery {
            group: Some("__none__".to_string()),
            ..CredentialsQuery::default()
        });
        assert_eq!(ungrouped.filtered_total, Some(1));
        assert_eq!(
            ungrouped.credentials[0].email.as_deref(),
            Some("gamma@example.com")
        );

        // 没有订阅等级时归入 unknown
        let unknown = service.get_credentials_paged(&CredentialsQuery {
            tier: Some("unknown".to_string()),
            ..CredentialsQuery::default()
        });
        assert_eq!(unknown.filtered_total, Some(3));
    }

    #[test]
    fn typed_upstream_rate_limit_is_classified_without_losing_retry_after() {
        let error = anyhow::Error::new(UpstreamRateLimitError::new(Some("120".to_string())));
        let classified = classify_rate_limit(&error).expect("应识别类型化上游 429");

        match classified {
            AdminServiceError::RateLimited { retry_after } => {
                assert_eq!(retry_after.as_deref(), Some("120"));
            }
            other => panic!("预期 RateLimited，实际为 {other:?}"),
        }
    }

    #[tokio::test]
    async fn invalid_refresh_token_is_classified_as_bad_request() {
        let manager = Arc::new(
            MultiTokenManager::new(Config::default(), Vec::new(), None, None, false).unwrap(),
        );
        let service = AdminService::new(manager, Vec::new());
        let error = anyhow::Error::new(RefreshTokenInvalidError {
            message: "IdC refreshToken 已失效 (invalid_grant)".to_string(),
        });

        let classified = service.classify_balance_error(error, 1);
        assert!(matches!(
            &classified,
            AdminServiceError::InvalidCredential(_)
        ));
        assert_eq!(
            classified.status_code(),
            axum::http::StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn semver_compares_correctly() {
        use std::cmp::Ordering;
        assert_eq!(compare_semver("0.3.0", "0.3.1"), Ordering::Less);
        assert_eq!(compare_semver("v0.3.1", "0.3.1"), Ordering::Equal);
        assert_eq!(compare_semver("1.0.0", "0.99.99"), Ordering::Greater);
        assert_eq!(compare_semver("0.3.1-rc.1", "0.3.1"), Ordering::Equal);
    }

    #[test]
    fn export_uses_nested_account_format() {
        let mut cred = KiroCredentials::default();
        cred.refresh_token = Some("rt-123".to_string());
        cred.client_id = Some("cid".to_string());
        cred.client_secret = Some("csec".to_string());
        cred.auth_method = Some("idc".to_string());
        cred.provider = Some("Enterprise".to_string());
        cred.region = Some("us-east-1".to_string());
        cred.email = Some("e@example.com".to_string());
        cred.expires_at = Some("2026-06-06T00:00:00Z".to_string());
        // 占位符 profileArn 应在导出时被剥离
        cred.profile_arn =
            Some(crate::kiro::model::credentials::BUILDER_ID_PROFILE_ARN.to_string());

        let acc = credential_to_export_account(cred).expect("应生成账号");

        // 嵌套 credentials 结构
        assert_eq!(acc.credentials.refresh_token.as_deref(), Some("rt-123"));
        assert_eq!(acc.credentials.client_id.as_deref(), Some("cid"));
        // authMethod 规范化为 "IdC"
        assert_eq!(acc.credentials.auth_method.as_deref(), Some("IdC"));
        // expiresAt 解析为毫秒时间戳
        assert!(acc.credentials.expires_at > 0);
        // idp 取 provider
        assert_eq!(acc.idp, "Enterprise");
        // 占位符 profileArn 被跳过
        assert_eq!(acc.profile_arn, None);
        // 必填的 csrfToken 输出空串
        assert_eq!(acc.credentials.csrf_token, "");
    }

    #[test]
    fn export_skips_api_key_credentials() {
        let mut cred = KiroCredentials::default();
        cred.kiro_api_key = Some("ksk_abc".to_string());
        cred.auth_method = Some("api_key".to_string());
        // 无 refreshToken → 跳过
        assert!(credential_to_export_account(cred).is_none());
    }

    #[test]
    fn subscription_type_mapping() {
        assert_eq!(subscription_type_from_title(Some("KIRO FREE")), "Free");
        assert_eq!(subscription_type_from_title(Some("KIRO PRO+")), "Pro_Plus");
        assert_eq!(subscription_type_from_title(Some("KIRO PRO")), "Pro");
        assert_eq!(
            subscription_type_from_title(Some("KIRO POWER")),
            "Enterprise"
        );
        assert_eq!(subscription_type_from_title(None), "Free");
    }
}

#[cfg(test)]
mod balance_refresher_tests {
    use super::*;

    fn service() -> Arc<AdminService> {
        let manager = Arc::new(
            MultiTokenManager::new(Config::default(), Vec::new(), None, None, false).unwrap(),
        );
        Arc::new(AdminService::new(manager, Vec::new()))
    }

    #[tokio::test]
    async fn balance_refresher_zero_does_not_spawn_task() {
        let service = service();
        service.start_balance_refresher(std::time::Duration::ZERO);
        assert_eq!(Arc::strong_count(&service), 1);
        let weak = Arc::downgrade(&service);
        drop(service);
        assert!(weak.upgrade().is_none());
    }

    #[tokio::test]
    async fn balance_refresher_positive_interval_spawns_task() {
        let service = service();
        service.start_balance_refresher(std::time::Duration::from_secs(1800));
        assert_eq!(Arc::strong_count(&service), 2);
    }
}

#[cfg(test)]
mod cache_metering_config_tests {
    use super::*;
    use crate::anthropic::cache_metering::CacheMeter;

    fn service_with(config: Config) -> AdminService {
        let manager =
            Arc::new(MultiTokenManager::new(config, Vec::new(), None, None, false).unwrap());
        AdminService::new(manager, Vec::new())
    }

    /// Review Focus 4：句柄缺失时 stats 为 null、配置回落到 config/env/默认，不得 panic。
    #[tokio::test]
    async fn config_falls_back_without_cache_meter_handle() {
        let service = service_with(Config::default());
        let resp = service.get_cache_metering_config();
        let json = serde_json::to_value(&resp).unwrap();

        assert_eq!(json["capacity"], 262_144, "回落到内置默认容量");
        assert_eq!(json["persistEnabled"], false);
        assert_eq!(json["flushIntervalSecs"], 300);
        assert_eq!(json["missDiagnostics"], true);
        assert!(json["stats"].is_null(), "句柄缺失时 stats 必须是 null");
    }

    /// config.json 显式值在句柄缺失时也要生效（而不是永远吐默认值）。
    #[tokio::test]
    async fn config_explicit_values_win_without_handle() {
        let mut config = Config::default();
        config.cache_metering_capacity = Some(4_096);
        config.cache_metering_persist_enabled = Some(true);
        config.cache_metering_flush_interval_secs = Some(600);
        config.cache_metering_miss_diagnostics = Some(false);

        let json = serde_json::to_value(service_with(config).get_cache_metering_config()).unwrap();
        assert_eq!(json["capacity"], 4_096);
        assert_eq!(json["persistEnabled"], true);
        assert_eq!(json["flushIntervalSecs"], 600);
        assert_eq!(json["missDiagnostics"], false);
        assert!(json["stats"].is_null());
    }

    /// 有句柄时一律以运行时真实值为准，config.json 里写什么都不算数。
    #[tokio::test]
    async fn runtime_handle_overrides_config_values() {
        let mut config = Config::default();
        // 故意和句柄对着写，验证优先级
        config.cache_metering_capacity = Some(262_144);
        config.cache_metering_flush_interval_secs = Some(300);
        config.cache_metering_miss_diagnostics = Some(true);

        let meter = Arc::new(
            CacheMeter::new(None)
                .with_capacity(4_096)
                .with_miss_diagnostics(false)
                .with_flush_interval_secs(600),
        );
        meter.record_entry(1, 10, 300);
        assert_eq!(meter.lookup_and_renew(1), Some(10));
        assert_eq!(meter.lookup_and_renew(2), None);

        let service = service_with(config).with_cache_meter(meter);
        let json = serde_json::to_value(service.get_cache_metering_config()).unwrap();

        assert_eq!(json["capacity"], 4_096, "以句柄为准");
        assert_eq!(json["flushIntervalSecs"], 600);
        assert_eq!(json["missDiagnostics"], false);
        assert_eq!(json["persistEnabled"], false);
        assert_eq!(json["stats"]["entriesLen"], 1);
        assert_eq!(json["stats"]["hits"], 1);
        assert_eq!(json["stats"]["missNoEntry"], 1);
    }

    /// PUT 只改 `enabled`，其余只读字段必须原样保留（回归：别被顺手覆写成默认值）。
    #[tokio::test]
    async fn put_only_toggles_enabled() {
        let meter = Arc::new(
            CacheMeter::new(None)
                .with_capacity(4_096)
                .with_flush_interval_secs(600)
                .with_miss_diagnostics(false),
        );
        let service = service_with(Config::default()).with_cache_meter(meter);

        let before = serde_json::to_value(service.get_cache_metering_config()).unwrap();
        let resp = service
            .set_cache_metering_config(SetCacheMeteringConfigRequest {
                enabled: Some(false),
            })
            .expect("PUT 应成功");
        let after = serde_json::to_value(&resp).unwrap();

        assert_eq!(after["enabled"], false, "enabled 必须被改掉");
        for key in [
            "capacity",
            "flushIntervalSecs",
            "missDiagnostics",
            "persistEnabled",
        ] {
            assert_eq!(after[key], before[key], "{key} 是只读字段，PUT 不得改动");
        }
    }

    #[tokio::test]
    async fn test_admin_service_custom_headers() {
        use crate::admin::types::CustomHeaderItem;

        let custom_headers = crate::model::custom_headers::CustomHeadersManager::new(
            crate::model::custom_headers::default_custom_headers(),
        );
        let service =
            service_with(Config::default()).with_custom_headers(Some(custom_headers.clone()));

        // 默认配置
        let res = service.get_custom_headers();
        assert_eq!(res.headers.len(), 2);
        assert_eq!(res.headers[0].key, "X-Oneapi-Request-Id");
        assert_eq!(res.headers[0].value, "{trace_id}");

        // 校验非法 key
        let invalid_key_req = SetCustomHeadersRequest {
            headers: vec![CustomHeaderItem {
                key: "Invalid Header Name With Space".to_string(),
                value: "val".to_string(),
                enabled: true,
            }],
        };
        assert!(service.set_custom_headers(invalid_key_req).is_err());

        // 校验 CRLF 注入
        let crlf_req = SetCustomHeadersRequest {
            headers: vec![CustomHeaderItem {
                key: "X-Trace-Id".to_string(),
                value: "abc\r\nInjected-Header: bad".to_string(),
                enabled: true,
            }],
        };
        assert!(service.set_custom_headers(crlf_req).is_err());

        let nul_req = SetCustomHeadersRequest {
            headers: vec![CustomHeaderItem {
                key: "X-Trace-Id".to_string(),
                value: "invalid\0value".to_string(),
                enabled: true,
            }],
        };
        assert!(service.set_custom_headers(nul_req).is_err());

        // 校验重复 Header Name
        let dup_req = SetCustomHeadersRequest {
            headers: vec![
                CustomHeaderItem {
                    key: "x-custom-key".to_string(),
                    value: "1".to_string(),
                    enabled: true,
                },
                CustomHeaderItem {
                    key: "X-CUSTOM-KEY".to_string(),
                    value: "2".to_string(),
                    enabled: true,
                },
            ],
        };
        assert!(service.set_custom_headers(dup_req).is_err());

        // 合法配置与热更新
        let valid_req = SetCustomHeadersRequest {
            headers: vec![
                CustomHeaderItem {
                    key: "X-Oneapi-Request-Id".to_string(),
                    value: "{trace_id}".to_string(),
                    enabled: true,
                },
                CustomHeaderItem {
                    key: "X-Upstream-Model".to_string(),
                    value: "{model}".to_string(),
                    enabled: true,
                },
                CustomHeaderItem {
                    key: "X-Custom-Group".to_string(),
                    value: "{group}".to_string(),
                    enabled: false,
                },
            ],
        };
        let updated = service.set_custom_headers(valid_req).unwrap();
        assert_eq!(updated.headers.len(), 3);
        assert_eq!(updated.headers[1].key, "X-Upstream-Model");
        assert_eq!(updated.headers[1].value, "{model}");
        assert!(!updated.headers[2].enabled);

        // 验证内存规则也同步热更新
        let active_names = custom_headers.get_active_header_names();
        assert_eq!(active_names.len(), 2);
    }

    #[tokio::test]
    async fn test_admin_service_load_balancing_and_invert_priority() {
        let first = KiroCredentials {
            priority: 10,
            refresh_token: Some("rt1".to_string()),
            ..KiroCredentials::default()
        };
        let second = KiroCredentials {
            priority: 90,
            refresh_token: Some("rt2".to_string()),
            ..KiroCredentials::default()
        };
        let manager = std::sync::Arc::new(
            MultiTokenManager::new(Config::default(), vec![first, second], None, None, false)
                .unwrap(),
        );
        let service = AdminService::new(manager, Vec::new());

        // 默认状态
        let initial_lb = service.get_load_balancing_mode();
        assert_eq!(initial_lb.mode, "priority");
        assert!(!initial_lb.invert_priority);

        // 默认排序：priority=10 在前，priority=90 在后
        let list1 = service.get_all_credentials();
        assert_eq!(list1.credentials[0].priority, 10);
        assert_eq!(list1.credentials[1].priority, 90);

        // 切换 invert_priority = true
        let updated = service
            .set_load_balancing_mode(SetLoadBalancingModeRequest {
                mode: None,
                invert_priority: Some(true),
            })
            .unwrap();
        assert_eq!(updated.mode, "priority");
        assert!(updated.invert_priority);

        // 导出顺序反转：数值大的（rt2）排在前面
        let exported = service.export_credentials(None);
        assert_eq!(
            exported.accounts[0].credentials.refresh_token.as_deref(),
            Some("rt2")
        );
        assert_eq!(
            exported.accounts[1].credentials.refresh_token.as_deref(),
            Some("rt1")
        );

        // 只改 mode 不影响 invert_priority
        let updated_mode = service
            .set_load_balancing_mode(SetLoadBalancingModeRequest {
                mode: Some("balanced".to_string()),
                invert_priority: None,
            })
            .unwrap();
        assert_eq!(updated_mode.mode, "balanced");
        assert!(updated_mode.invert_priority);
    }

    #[tokio::test]
    async fn refresh_all_balances_reuses_frozen_quota_exceeded_snapshot_until_reset() {
        let cred = KiroCredentials {
            id: Some(1),
            email: Some("quota@example.com".to_string()),
            ..KiroCredentials::default()
        };
        let manager = Arc::new(
            MultiTokenManager::new(Config::default(), vec![cred], None, None, false).unwrap(),
        );
        manager.report_quota_exhausted_for_request(1, None, None);
        let episode = manager
            .snapshot()
            .entries
            .into_iter()
            .find(|entry| entry.id == 1)
            .and_then(|entry| quota_exceeded_episode(&entry))
            .unwrap();

        let service = AdminService::new(manager, Vec::new());
        let now = Utc::now().timestamp();

        // 1. 仅有禁用前旧缓存（confirmed_quota_exceeded_episode = None）时，必须触发一次补采；
        //    此测试凭据无 access_token，补采立即返回失败，池概况应标记 failed_accounts=1 并暂停整体判断
        service.balance_cache.lock().insert(
            1,
            CachedBalance {
                cached_at: (now - 60) as f64,
                data: BalanceResponse {
                    id: 1,
                    subscription_title: None,
                    current_usage: 60.0,
                    usage_limit: 100.0,
                    remaining: 40.0,
                    usage_percentage: 60.0,
                    next_reset_at: Some((now + 86400) as f64),
                    overage_enabled: Some(false),
                    overage_capable: Some(false),
                    overage_capability_raw: None,
                },
                valid_until: None,
                confirmed_quota_exceeded_episode: None,
                retired_quota_exceeded_episode: None,
            },
        );
        let (ok, err) = service.refresh_all_balances().await;
        assert_eq!((ok, err), (0, 1));
        if let Ok(alerts) = service.quota_alerts() {
            let overview = alerts.response().overview;
            assert_eq!(overview.quota_exceeded_accounts, 1);
            assert_eq!(overview.failed_accounts, 1);
            assert!(!overview.complete);
            assert_eq!(overview.percentage, None);
        }

        // 2. 写入禁用后确认快照：refresh_all_balances 应零上游请求复用封存快照并计入池概况
        service.balance_cache.lock().insert(
            1,
            CachedBalance {
                cached_at: (now - 3600) as f64,
                data: BalanceResponse {
                    id: 1,
                    subscription_title: None,
                    current_usage: 100.0,
                    usage_limit: 100.0,
                    remaining: 0.0,
                    usage_percentage: 100.0,
                    next_reset_at: Some((now + 86400) as f64),
                    overage_enabled: Some(false),
                    overage_capable: Some(false),
                    overage_capability_raw: None,
                },
                valid_until: None,
                confirmed_quota_exceeded_episode: Some(episode.clone()),
                retired_quota_exceeded_episode: None,
            },
        );
        let (ok, err) = service.refresh_all_balances().await;
        assert_eq!((ok, err), (0, 0));
        if let Ok(alerts) = service.quota_alerts() {
            let overview = alerts.response().overview;
            assert_eq!(overview.enabled_accounts, 0);
            assert_eq!(overview.quota_exceeded_accounts, 1);
            assert!(overview.complete);
            assert_eq!(overview.percentage, Some(100.0));
        }

        // 3. 周期中途试用/奖励到期（valid_until <= now < next_reset_at）：不得继续复用旧总额度，需触发重采
        service
            .balance_cache
            .lock()
            .get_mut(&1)
            .unwrap()
            .valid_until = Some((now - 1) as f64);
        let (ok, err) = service.refresh_all_balances().await;
        assert_eq!((ok, err), (0, 1));

        // 4. 到达 next_reset_at 且未开启自动恢复（默认 false）：零上游请求自动退出新周期池统计
        {
            let mut cache = service.balance_cache.lock();
            let entry = cache.get_mut(&1).unwrap();
            entry.valid_until = None;
            entry.data.next_reset_at = Some((now - 10) as f64);
        }
        let (ok, err) = service.refresh_all_balances().await;
        assert_eq!((ok, err), (0, 0));
        if let Ok(alerts) = service.quota_alerts() {
            let overview = alerts.response().overview;
            assert_eq!(overview.enabled_accounts, 0);
            assert_eq!(overview.quota_exceeded_accounts, 0);
            assert!(!overview.complete);
        }
    }
}
