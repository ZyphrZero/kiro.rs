//! Admin API 类型定义

use crate::admin::proxy_pool::ProxyHealth;
use crate::kiro::model::credentials::CredentialMetadata;
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCompatibilityConfig {
    pub mode: crate::model::config::ToolCompatibilityMode,
}

// ============ 凭据状态 ============

/// 所有凭据状态响应
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialsStatusResponse {
    /// 凭据总数（无筛选时的全量总数）
    pub total: usize,
    /// 经过搜索/分组/状态筛选后的条目总数（用于前端分页计算）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filtered_total: Option<usize>,
    /// 可用凭据数量（未禁用）
    pub available: usize,
    /// 当前页码（1-based）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<usize>,
    /// 每页数量（0 或未传表示不分页）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_size: Option<usize>,
    /// 优先级模式下的当前优先凭据 ID；均衡模式固定为 0
    pub current_id: u64,
    /// 各状态凭据统计（全量）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_counts: Option<CredentialStateCounts>,
    /// 凭据 metadata 的 JSON Schema
    pub metadata_schema: serde_json::Value,
    /// 各凭据状态列表（当前页数据）
    pub credentials: Vec<CredentialStatusItem>,
}

/// 凭据状态统计
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialStateCounts {
    pub healthy: usize,
    pub throttled: usize,
    pub quota: usize,
    pub dead: usize,
    pub suspended: usize,
    pub total: usize,
}

/// 凭据列表查询参数（支持分页、搜索、分组、状态、排序）
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialsQuery {
    pub page: Option<usize>,
    #[serde(alias = "page_size", alias = "limit")]
    pub page_size: Option<usize>,
    #[serde(alias = "q")]
    pub search: Option<String>,
    pub group: Option<String>,
    pub status: Option<String>,
    pub tier: Option<String>,
    #[serde(alias = "sort_field", alias = "sort_by", alias = "sortBy")]
    pub sort_field: Option<String>,
    #[serde(alias = "sort_dir", alias = "sort_order", alias = "sortOrder")]
    pub sort_dir: Option<String>,
}

impl CredentialsQuery {
    pub fn effective_page(&self) -> usize {
        self.page.unwrap_or(1).max(1)
    }

    pub fn effective_page_size(&self) -> usize {
        self.page_size.unwrap_or(0)
    }

    pub fn effective_search(&self) -> Option<&str> {
        self.search
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
    }

    pub fn effective_group(&self) -> Option<&str> {
        self.group
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
    }

    pub fn effective_status(&self) -> Option<&str> {
        self.status
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
    }

    pub fn effective_tier(&self) -> Option<&str> {
        self.tier
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
    }

    pub fn effective_sort_field(&self) -> Option<&str> {
        self.sort_field
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
    }

    pub fn effective_sort_dir(&self) -> &str {
        self.sort_dir.as_deref().unwrap_or("desc")
    }
}

/// 单个凭据的状态信息
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialStatusItem {
    /// 凭据唯一 ID
    pub id: u64,
    /// 优先级（数字越小优先级越高）
    pub priority: u32,
    /// 负载因子（均衡模式下的调度权重，数值越大调度频次越高，默认为 10）
    pub load_factor: u32,
    /// 是否被禁用
    pub disabled: bool,
    /// 连续失败次数
    pub failure_count: u32,
    /// 累计失败次数（所有失败类型，只增不减，仅手动重置归零）
    pub total_failure_count: u64,
    /// 是否为优先级模式下的当前优先凭据；均衡模式固定为 false
    pub is_current: bool,
    /// Token 过期时间（RFC3339 格式）
    pub expires_at: Option<String>,
    /// 认证方式
    pub auth_method: Option<String>,
    /// 身份提供商（BuilderId / Enterprise / Github / Google / IAM_SSO）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// 是否有 Profile ARN
    pub has_profile_arn: bool,
    /// Profile ARN 原文。上游 prompt cache 按 profile 隔离，同 profile 的账号互相共享缓存；
    /// 前端据此分组，用于判断「换号是否会丢缓存」。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_arn: Option<String>,
    /// refreshToken 的 SHA-256 哈希（仅 OAuth 凭据，用于前端去重）
    pub refresh_token_hash: Option<String>,
    /// kiroApiKey 的 SHA-256 哈希（仅 API Key 凭据，用于前端去重）
    pub api_key_hash: Option<String>,
    /// kiroApiKey 的脱敏展示（仅 API Key 凭据，用于前端显示）
    pub masked_api_key: Option<String>,
    /// 用户邮箱（用于前端显示）
    pub email: Option<String>,
    /// 最近一次查询到的 Kiro 订阅等级；不依赖当前余额缓存。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_title: Option<String>,
    /// API 调用成功次数
    pub success_count: u64,
    /// 最后一次 API 调用时间（RFC3339 格式）
    pub last_used_at: Option<String>,
    /// 是否配置了凭据级代理
    pub has_proxy: bool,
    pub proxy_temporary_direct: bool,
    /// 代理 URL（用于前端展示）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_url: Option<String>,
    /// Token 刷新连续失败次数
    pub refresh_failure_count: u32,
    /// 禁用原因
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
    /// 账号级限流冷却剩余秒数；冷却中且 `> 0` 时返回
    #[serde(skip_serializing_if = "Option::is_none")]
    pub throttled_remaining_secs: Option<u64>,
    /// 端点名称（决定该凭据走哪套 Kiro API，已回退到默认端点）
    pub endpoint: String,
    /// 账号所属分组（可属于多个分组）
    #[serde(default)]
    pub groups: Vec<String>,
    /// 账号来源渠道（纯备注）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_channel: Option<String>,
    /// 凭据 metadata；key 为字段名，值包含显示文案、描述和实际值。
    pub metadata: std::collections::BTreeMap<String, CredentialMetadataDetail>,
    /// 凭据余额（从缓存中读取的最近一次结果，可能为 None）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance: Option<BalanceResponse>,
    /// 余额缓存的更新时间（Unix 秒，仅在 balance 有值时返回）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance_updated_at: Option<f64>,
    /// 凭据添加（创建）时间（RFC3339 格式）；旧凭据缺失时为 None
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// SSO / Auth Region。重新登录时回填 AWS Region。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// SSO Start URL。重新登录时回填。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_url: Option<String>,
}

/// 单个凭据 metadata 字段的可展示信息。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialMetadataDetail {
    /// 面向用户的字段名称；没有 Schema 定义时回退为 key。
    pub title: String,
    /// Schema 字段描述；未定义扩展字段时为 None。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// 凭据上的实际值；旧凭据缺失时可回退到 Schema 默认值。
    pub value: serde_json::Value,
    /// Schema oneOf 中匹配 value 的显示名（如 "normal" → "正常号"）。
    /// 未命中 oneOf 或该字段无 oneOf 时为 None，前端可回退显示 value。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_label: Option<String>,
}

// ============ 操作请求 ============

/// 启用/禁用凭据请求
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetDisabledRequest {
    /// 是否禁用
    pub disabled: bool,
}

/// 修改优先级请求
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetPriorityRequest {
    /// 新优先级值
    pub priority: u32,
}

/// 修改负载因子请求
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetLoadFactorRequest {
    /// 新负载因子值（>= 1）
    #[serde(alias = "weight")]
    pub load_factor: u32,
}

/// 添加凭据请求
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddCredentialRequest {
    /// 刷新令牌（OAuth 凭据必填，API Key 凭据不需要）
    pub refresh_token: Option<String>,

    /// 访问令牌（可选，导入/导出时保留）
    #[serde(default)]
    pub access_token: Option<String>,

    /// Profile ARN（可选，缺失时部分上游接口会拒绝请求）
    #[serde(default)]
    pub profile_arn: Option<String>,

    /// Token 过期时间（可选，RFC3339 格式）
    #[serde(default)]
    pub expires_at: Option<String>,

    /// 认证方式（可选，默认 social）
    #[serde(default = "default_auth_method")]
    pub auth_method: String,

    /// 身份提供商
    #[serde(default)]
    pub provider: Option<String>,

    /// OIDC Client ID（IdC 认证需要）
    pub client_id: Option<String>,

    /// OIDC Client Secret（IdC 认证需要）
    pub client_secret: Option<String>,

    /// SSO Start URL（Enterprise / IAM Identity Center 账号专用）
    #[serde(default)]
    pub start_url: Option<String>,

    /// 企业 SSO (external_idp) 的 OAuth2 Token 端点（刷新用，external_idp 必填）
    #[serde(default)]
    pub token_endpoint: Option<String>,

    /// 企业 SSO 的 OIDC Issuer URL（可选，纯记录）
    #[serde(default)]
    pub issuer_url: Option<String>,

    /// 企业 SSO 授予的 scopes（空格分隔，可选）
    #[serde(default)]
    pub scopes: Option<String>,

    /// 优先级（可选，默认 0）
    #[serde(default)]
    pub priority: u32,

    /// 负载因子（均衡模式下的调度权重，可选，默认 10）
    #[serde(default = "default_load_factor")]
    #[serde(alias = "weight")]
    pub load_factor: u32,

    /// 凭据级 Region 配置（用于 OIDC token 刷新）
    /// 未配置时回退到 config.json 的全局 region
    pub region: Option<String>,

    /// 凭据级 Auth Region（用于 Token 刷新）
    pub auth_region: Option<String>,

    /// 凭据级 API Region（用于 API 请求）
    pub api_region: Option<String>,

    /// 凭据级 Machine ID（可选，64 位字符串）
    /// 未配置时回退到 config.json 的 machineId
    pub machine_id: Option<String>,

    /// 用户邮箱（可选，用于前端显示）
    pub email: Option<String>,

    /// 凭据级代理 URL（可选，特殊值 "direct" 表示不使用代理）
    pub proxy_url: Option<String>,

    /// 凭据级代理认证用户名（可选）
    pub proxy_username: Option<String>,

    /// 凭据级代理认证密码（可选）
    pub proxy_password: Option<String>,

    /// Kiro API Key（API Key 凭据必填，格式: ksk_xxxxxxxx）
    /// 设置后直接作为 Bearer Token 使用，无需 refreshToken
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kiro_api_key: Option<String>,

    /// 端点名称（可选，未配置时使用 config.defaultEndpoint）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,

    /// 账号所属分组（可属于多个分组，可选）
    #[serde(default)]
    pub groups: Vec<String>,
    /// 账号来源渠道（纯备注，可选）
    #[serde(default)]
    pub source_channel: Option<String>,
    /// 凭据扩展元数据（默认账号类型为 normal）
    #[serde(default)]
    pub metadata: CredentialMetadata,
}

fn default_auth_method() -> String {
    "social".to_string()
}

fn default_load_factor() -> u32 {
    10
}

/// 更新 refreshToken 请求
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateRefreshTokenRequest {
    /// 新的刷新令牌
    pub refresh_token: String,
    /// 可选：同时更新 accessToken（避免强制清空后立即需要刷新）
    #[serde(default)]
    pub access_token: Option<String>,
    /// 可选：同时更新 expiresAt（与 accessToken 配套）
    #[serde(default)]
    pub expires_at: Option<String>,
}

/// 更新凭据请求（仅可编辑字段，None 表示不修改，Some("") 表示清除）
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCredentialRequest {
    /// 用户邮箱（用于前端显示）
    pub email: Option<String>,
    /// 凭据级代理 URL（空字符串表示清除）
    pub proxy_url: Option<String>,
    /// 凭据级代理认证用户名
    pub proxy_username: Option<String>,
    /// 凭据级代理认证密码
    pub proxy_password: Option<String>,
    /// 账号所属分组（None 表示不修改，Some 表示整体替换）
    #[serde(default)]
    pub groups: Option<Vec<String>>,
    /// 账号来源渠道（None 表示不修改，空串表示清除）
    #[serde(default)]
    pub source_channel: Option<String>,
    /// 凭据扩展元数据（None 表示不修改）
    #[serde(default)]
    pub metadata: Option<CredentialMetadata>,
    /// 负载因子（均衡模式下的调度权重，>= 1，None 表示不修改）
    #[serde(default)]
    #[serde(alias = "weight")]
    pub load_factor: Option<u32>,
}

/// 添加凭据成功响应
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddCredentialResponse {
    pub success: bool,
    pub message: String,
    /// 新添加的凭据 ID
    pub credential_id: u64,
    /// 用户邮箱（如果获取成功）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

// ============ 批量导入（SSE） ============

/// 批量导入请求。服务端按 `concurrency`（缺省 8，夹取到 [1,16]）有界并发地
/// 逐条处理，结果通过 SSE 流逐条推送。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchImportRequest {
    /// 待导入凭据（复用单条添加的富类型）
    pub credentials: Vec<AddCredentialRequest>,
    /// 并发度，缺省 8，服务端 clamp 到 [1, 16]
    #[serde(default)]
    pub concurrency: Option<u8>,
    /// 是否验活。`true`（缺省）：add 后取余额校验，失败回滚；
    /// `false`：仅 add 落库（"直接导入"），不取余额、不回滚。
    #[serde(default = "default_batch_verify")]
    pub verify: bool,
}

fn default_batch_verify() -> bool {
    true
}

/// 批量导入 SSE 事件。每条凭据完成时发一条 `index` 事件；全部完成后发一条
/// `status == "summary"` 的汇总事件（此时 `index` 为 None）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchImportEvent {
    /// 对应请求数组下标；summary 事件为 None
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    /// "verified" | "duplicate" | "failed" | "summary"
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// "current/limit" 用量字符串，verified 时填
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// failed 且已回滚（删除）时为 true
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rolled_back: Option<bool>,
    /// 仅 summary 事件填充
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<BatchImportSummary>,
}

/// 批量导入汇总（末尾事件）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchImportSummary {
    pub total: usize,
    /// 直接导入（未验活）成功数
    pub imported: usize,
    pub verified: usize,
    pub duplicate: usize,
    pub failed: usize,
    pub rolled_back: usize,
}

// ============ 余额查询 ============

/// 余额查询响应
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BalanceResponse {
    /// 凭据 ID
    pub id: u64,
    /// 订阅类型
    pub subscription_title: Option<String>,
    /// 当前使用量
    pub current_usage: f64,
    /// 使用限额
    pub usage_limit: f64,
    /// 剩余额度
    pub remaining: f64,
    /// 使用百分比
    pub usage_percentage: f64,
    /// 下次重置时间（Unix 时间戳）
    pub next_reset_at: Option<f64>,
    /// 用户当前是否开启了超额
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overage_enabled: Option<bool>,
    /// 账号是否能开启超额（FREE 等订阅通常为 false）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overage_capable: Option<bool>,
    /// 上游 `overageCapability` 原始字符串（用于排查"未知"状态）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overage_capability_raw: Option<String>,
}

// ============ 可用模型查询 ============

/// 某个凭据当前可用的模型列表响应
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailableModelsResponse {
    /// 凭据 ID
    pub id: u64,
    /// 本次模型列表使用的凭据选择方式
    pub selection_mode: ModelSelectionMode,
    /// 该凭据（按订阅等级）当前可用的模型
    pub models: Vec<AvailableModelItem>,
}

/// 模型列表所用凭据的选择方式。
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ModelSelectionMode {
    Specified,
    Priority,
    Balanced,
}

/// 单个可用模型
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailableModelItem {
    /// 模型 ID
    pub model_id: String,
    /// 模型展示名
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    /// 模型描述
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// 最大输入 Token 数
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<i64>,
    /// 最大输出 Token 数
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<i64>,
    /// 计费倍率（上游 `rateMultiplier`）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_multiplier: Option<f64>,
    /// 计费单位（上游 `rateUnit`，如 "Credit"）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_unit: Option<String>,
    /// 上游声明可用的 effort 档位；未声明时省略
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub supported_efforts: Vec<String>,
}

/// 真实模型请求测试参数。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelTestRequest {
    pub model_id: String,
}

/// 真实模型请求测试结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelTestResponse {
    pub model_id: String,
    pub credential_id: u64,
    pub latency_ms: u64,
    pub response_text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credit_usage: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credit_unit: Option<String>,
}

// ============ 一键超额 ============

/// 一键超额禁用结果
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaExceededResult {
    /// 已被禁用的凭据 ID 列表
    pub disabled_ids: Vec<u64>,
    /// 跳过的凭据 ID 列表（如禁用失败、缓存缺失等）
    pub skipped_ids: Vec<u64>,
}

/// 设置单个凭据的超额开关
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetOverageRequest {
    /// true 开启超额；false 关闭
    pub enabled: bool,
}

/// 一键开启超额结果
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnableOverageAllResult {
    /// 成功开启的凭据 ID 列表
    pub enabled_ids: Vec<u64>,
    /// 跳过（不可开启 / 已开启 / 缓存缺失）
    pub skipped_ids: Vec<u64>,
    /// 调用失败的凭据 ID 列表
    pub failed_ids: Vec<u64>,
    /// 失败原因（与 failed_ids 一一对应）
    pub failure_messages: Vec<String>,
}

// ============ 封号治理排查 ============

/// 历史日志封号排查请求
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AuditSuspendedRequest {
    /// 是否仅排查已禁用的凭据（默认为 true，若为 false 则排查全量凭据）
    #[serde(default)]
    pub only_disabled: Option<bool>,
    /// 指定排查的凭据 ID 列表（可选，空则根据 only_disabled 规则排查）
    #[serde(default)]
    pub credential_ids: Option<Vec<u64>>,
}

/// 历史日志封号排查结果
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditSuspendedResponse {
    /// 扫描的凭据总数
    pub scanned_count: usize,
    /// 匹配到封号特征的凭据数
    pub banned_count: usize,
    /// 本次新更新为「账号封禁」的凭据数
    pub updated_count: usize,
    /// 本次新更新的凭据 ID 列表
    pub updated_ids: Vec<u64>,
    /// 匹配到封号特征的全部凭据 ID 列表
    #[serde(default)]
    pub banned_ids: Vec<u64>,
}

// ============ 负载均衡配置 ============

/// 负载均衡模式响应
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadBalancingModeResponse {
    /// 当前模式（"priority" 或 "balanced"）
    pub mode: String,
    /// 优先级反转开关（默认 false：数字小的优先；true：数字大的优先）
    #[serde(default)]
    pub invert_priority: bool,
}

/// 设置负载均衡模式请求
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetLoadBalancingModeRequest {
    /// 模式（"priority" 或 "balanced"，可选）
    #[serde(default)]
    pub mode: Option<String>,
    /// 优先级反转开关（可选）
    #[serde(default)]
    pub invert_priority: Option<bool>,
}

/// 上游域名配置（GET 响应 / PUT 请求共用）
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiDomainConfig {
    /// "amazonaws" 或 "kiro"
    pub domain: crate::model::config::ApiDomain,
}

/// 账号级 429 限流故障转移配置响应
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountThrottleConfigResponse {
    /// 是否在账号级 429 时冷却并切换凭据
    pub failover: bool,
    /// 冷却时长（秒）
    pub cooldown_secs: u64,
    /// 窗口内累计多少次账号级 429 才冷却
    pub min_hits: u32,
    /// 未达阈值时重试前的退避毫秒数
    pub retry_delay_ms: u64,
    /// 账号级 429 命中计数的滑动窗口（秒）
    pub hit_window_secs: u64,
}

/// 更新账号级 429 限流故障转移配置
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetAccountThrottleConfigRequest {
    /// 是否按需切换凭据；缺省表示不修改
    #[serde(default)]
    pub failover: Option<bool>,
    /// 冷却时长（秒）；缺省表示不修改，1..=86400
    #[serde(default)]
    pub cooldown_secs: Option<u64>,
    /// 窗口内累计多少次 429 才冷却；缺省表示不修改，1..=100
    #[serde(default)]
    pub min_hits: Option<u32>,
    /// 未达阈值时重试前的退避毫秒数；缺省表示不修改，0..=60000
    #[serde(default)]
    pub retry_delay_ms: Option<u64>,
    /// 429 命中计数窗口（秒）；缺省表示不修改，1..=3600
    #[serde(default)]
    pub hit_window_secs: Option<u64>,
}

/// 普通模型 API 429 自动重试配置响应
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelApiRetryConfigResponse {
    /// 是否由中转自动重试无需切换凭据的普通 429
    pub enabled: bool,
}

/// 更新普通模型 API 429 自动重试配置
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetModelApiRetryConfigRequest {
    pub enabled: bool,
}

/// 单账号 RPM 限流配置响应
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountRpmLimitConfigResponse {
    /// 是否启用单账号 RPM 主动限流
    pub enabled: bool,
    /// 每账号每分钟请求次数上限
    pub limit: u32,
}

/// 更新单账号 RPM 限流配置
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetAccountRpmLimitConfigRequest {
    /// 是否启用限流；缺省表示不修改
    #[serde(default)]
    pub enabled: Option<bool>,
    /// 每分钟上限；缺省表示不修改，1..=100000
    #[serde(default)]
    pub limit: Option<u32>,
}

/// 月度额度重置后自动恢复配置响应。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaResetRecoveryConfigResponse {
    /// 到 nextResetAt 后确认余额恢复时，是否自动恢复 QuotaExceeded 凭据。
    pub enabled: bool,
}

/// 更新月度额度重置后自动恢复配置。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetQuotaResetRecoveryConfigRequest {
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// 自愈治理配置响应
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SelfHealConfigResponse {
    /// 是否识别封禁文案并立即禁用凭据
    pub suspended_detection_enabled: bool,
    /// 自定义封禁文案关键词（大小写不敏感匹配）
    pub suspended_ban_keywords: Vec<String>,
    /// 是否启用全账号自愈
    pub enabled: bool,
    /// 两次自愈的最小冷却间隔（秒）
    pub min_interval_secs: u64,
    /// 连续自愈最大轮数（0=不限）
    pub max_consecutive_rounds: u32,
    /// 所有凭据中的最大连续自愈轮数（只读观测，同一凭据成功后清零）
    pub consecutive_rounds: u32,
    /// 累计恢复凭据次数（只读观测，只增）
    pub total_count: u64,
}

/// 更新自愈治理配置
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetSelfHealConfigRequest {
    /// 是否识别封禁文案；缺省表示不修改
    #[serde(default)]
    pub suspended_detection_enabled: Option<bool>,
    /// 自定义封禁关键词；缺省表示不修改，传空数组清空
    #[serde(default)]
    pub suspended_ban_keywords: Option<Vec<String>>,
    /// 是否启用自愈；缺省表示不修改
    #[serde(default)]
    pub enabled: Option<bool>,
    /// 自愈冷却间隔（秒）；缺省不修改，0..=86400
    #[serde(default)]
    pub min_interval_secs: Option<u64>,
    /// 连续自愈上限；缺省不修改，0..=1000（0=不限）
    #[serde(default)]
    pub max_consecutive_rounds: Option<u32>,
}

/// 日志治理配置响应
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogGovernanceConfigResponse {
    /// 是否启用请求链路追踪写入
    pub trace_enabled: bool,
    /// trace 记录保留天数
    pub trace_retention_days: u32,
    /// 用量日志保留天数
    pub usage_log_retention_days: u32,
}

/// 更新日志治理配置（字段缺省表示不修改）
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetLogGovernanceConfigRequest {
    #[serde(default)]
    pub trace_enabled: Option<bool>,
    /// trace 保留天数，1..=365
    #[serde(default)]
    pub trace_retention_days: Option<u32>,
    /// 用量日志保留天数，1..=365
    #[serde(default)]
    pub usage_log_retention_days: Option<u32>,
}

/// prompt cache 本地计量模拟的运行计数器（进程累计值）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheMeteringStatsResponse {
    /// 当前表内条目数（瞬时值）
    pub entries_len: usize,
    pub hits: u64,
    pub misses: u64,
    pub miss_no_entry: u64,
    pub miss_expired: u64,
    pub miss_evicted: u64,
    pub miss_no_breakpoint: u64,
    pub miss_no_seed: u64,
    pub evicted_total: u64,
    pub expired_total: u64,
    pub tombstone_clears: u64,
}

/// prompt cache 本地计量模拟配置响应。
///
/// 除 `enabled` 外均为**只读**：容量、落盘开关、落盘间隔、miss 诊断开关
/// 启动时固定，改这些等于改 `config.json` + 重启。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheMeteringConfigResponse {
    /// 计量模拟是否启用
    pub enabled: bool,
    /// 生效条目上限
    pub capacity: usize,
    /// 是否落盘快照
    pub persist_enabled: bool,
    /// 落盘间隔（秒）
    pub flush_interval_secs: u64,
    /// miss 归因是否开启
    pub miss_diagnostics: bool,
    /// 运行计数器；运行时句柄缺失时为 `null`
    pub stats: Option<CacheMeteringStatsResponse>,
}

/// prompt cache 本地计量模拟配置更新请求。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetCacheMeteringConfigRequest {
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// 会话粘性路由配置 + 运行时统计响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionAffinityConfigResponse {
    pub enabled: bool,
    pub ttl_secs: u64,
    /// 进程启动以来粘性命中次数
    pub hits: u64,
    /// 进程启动以来粘性未命中次数（首轮 + 绑定不可用；关闭期间不计）
    pub misses: u64,
    /// 当前未过期的会话绑定数
    pub active_bindings: usize,
}

/// 会话粘性路由配置更新请求。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetSessionAffinityConfigRequest {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub ttl_secs: Option<u64>,
}

/// 凭据 metadata schema 配置响应/更新请求。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialMetadataSchemaConfig {
    pub schema: serde_json::Value,
}

// ============ 代理池 ============

/// 代理池条目
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyPoolEntry {
    /// 唯一 ID（自增）
    pub id: u64,
    /// 代理 URL（如 socks5://user:pass@host:port）
    pub url: String,
    /// 备注标签（可选）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// 是否启用
    pub enabled: bool,
    /// 使用此代理的凭据数量
    pub credential_count: u32,
    /// 健康状态
    pub health: ProxyHealth,
    /// 最近一次成功探测的延迟（毫秒）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u32>,
    /// 最近一次探测时间（RFC3339）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<String>,
    /// 连续探测失败计数
    pub consecutive_failures: u32,
    /// 是否由健康检查自动禁用
    pub auto_disabled: bool,
    /// 是否由自动检测登记（凭据或全局配置在用、但此前未登记到池内）
    pub auto_detected: bool,
}

/// 代理池列表响应
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyPoolResponse {
    pub total: usize,
    pub proxies: Vec<ProxyPoolEntry>,
}

/// 单个代理健康检查响应
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyCheckResponse {
    pub id: u64,
    pub health: ProxyHealth,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<String>,
    pub enabled: bool,
    pub auto_disabled: bool,
}

/// 全量健康检查响应
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyCheckAllResponse {
    pub healthy: usize,
    pub unhealthy: usize,
    pub auto_disabled: usize,
    /// 从自动禁用状态恢复启用的代理数
    pub auto_recovered: usize,
    /// 本轮自动检测新登记进池的代理数
    pub detected: usize,
    /// 本轮代理自动轮换结果
    pub rotation: ProxyRotationResponse,
}

/// 代理自动轮换结果
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyRotationResponse {
    /// 从不可用代理轮换到其它可用代理的凭据数
    pub rotated: usize,
    /// 因无可用代理而回退直连的凭据数
    pub switched_to_direct: usize,
    /// 已恢复可用代理、从直连改回代理的凭据数
    pub restored_to_proxy: usize,
    /// 代理不可用但无处可换、保持原配置的凭据数
    pub unresolved: usize,
}

/// 代理故障转移配置响应
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyFailoverConfigResponse {
    /// 是否启用凭据代理的自动检测与轮换
    pub auto_rotate_enabled: bool,
    /// 无可用代理时是否允许凭据回退直连
    pub direct_fallback_enabled: bool,
}

/// 设置代理故障转移配置请求
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetProxyFailoverConfigRequest {
    #[serde(default)]
    pub auto_rotate_enabled: Option<bool>,
    #[serde(default)]
    pub direct_fallback_enabled: Option<bool>,
}

/// 轮询批量分配请求
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssignRoundRobinRequest {
    /// 目标凭据 ID 列表；为空或缺省表示对全部凭据分配
    #[serde(default)]
    pub credential_ids: Option<Vec<u64>>,
}

/// 轮询批量分配响应
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssignRoundRobinResponse {
    /// 成功分配的凭据数
    pub assigned: usize,
    /// 参与轮询的可用代理数
    pub proxy_count: usize,
}

/// 添加代理请求
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddProxyRequest {
    pub url: String,
    #[serde(default)]
    pub label: Option<String>,
}

/// 批量导入代理请求
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchAddProxyRequest {
    /// 代理 URL 列表（每行一个）
    pub urls: Vec<String>,
}

/// 分配代理给凭据请求
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssignProxyRequest {
    /// 代理池中的代理 ID；null 表示清除代理
    #[serde(default)]
    pub proxy_id: Option<u64>,
}

// ============ 全局代理配置 ============

/// 全局代理配置响应
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobalProxyResponse {
    /// 当前全局代理 URL（null 表示未配置）
    pub proxy_url: Option<String>,
    /// 代理认证用户名
    pub proxy_username: Option<String>,
    /// 是否已配置代理认证密码；不回显密码本身。
    pub proxy_password_set: bool,
}

/// 设置全局代理请求
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetGlobalProxyRequest {
    /// 代理 URL，null 表示清除全局代理
    pub proxy_url: Option<String>,
    /// 代理认证用户名（仅 proxy_url 不为 null 时有效）
    #[serde(default)]
    pub proxy_username: Option<String>,
    /// 代理认证密码（仅 proxy_url 不为 null 时有效）。省略表示保留现有密码，
    /// 显式 null 表示清除密码。
    #[serde(default)]
    pub proxy_password: Option<Option<String>>,
}

// ============ 在线更新配置 ============

/// 在线更新配置响应
///
/// 在线更新走"下载 GitHub Releases 二进制 + 进程退出由 docker restart policy 接管"
/// 的方案，只暴露与版本相关的元信息。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateConfigResponse {
    /// 上一次成功更新前正在运行的版本号（带 `v` 前缀），存在时前端可显示「回退」按钮。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_version: Option<String>,
    /// 上一次成功完成在线更新的时间（RFC3339）；用于前端显示「上次更新于 …」。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_applied_at: Option<String>,
    /// 是否已配置 GitHub Token（仅返回布尔，不回明文，避免前端泄露）。
    pub github_token_set: bool,
    /// 是否开启无人值守自动更新
    pub auto_apply: bool,
    /// 自动更新触发时间（本地时区，HH:MM 24 小时制）
    pub auto_apply_time: String,
}

/// 更新在线更新配置
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetUpdateConfigRequest {
    /// GitHub Personal Access Token；空字符串表示清除，未传则保持原值。
    pub github_token: Option<String>,
    /// 是否开启无人值守自动更新；不传则保持原值
    pub auto_apply: Option<bool>,
    /// 自动更新触发时间（HH:MM）；不传则保持原值
    pub auto_apply_time: Option<String>,
}

/// 在线更新操作结果
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageUpdateResponse {
    pub success: bool,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    pub applied: bool,
    pub need_restart: bool,
}

/// GitHub API 限流状态（含 token 验证结果）
///
/// 调用 `GET https://api.github.com/rate_limit`：该端点本身不消耗限流配额，
/// 用来给前端展示「当前 token 是否有效 / 剩余次数 / 重置时间」。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitHubRateLimitInfo {
    /// 提供的 token 是否有效（无 token 时为 false 但仍能查到匿名限额）
    pub valid: bool,
    /// 是否带 token 调用（false = 匿名查询）
    pub authenticated: bool,
    /// 限流上限（匿名 60，认证 5000）
    pub limit: u64,
    /// 剩余可用次数
    pub remaining: u64,
    /// 已用次数
    pub used: u64,
    /// 限流窗口重置时间（Unix 秒）
    pub reset: u64,
    /// token 对应的用户名（仅 token 有效且属于个人时返回）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    /// 失败时的提示信息
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

/// 测试 GitHub Token 有效性的请求体；空字段或缺失视为"使用已保存的 token"
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckRateLimitRequest {
    /// 待测试的 token；缺省或空时使用 `config.github_token`，再缺省则匿名查询
    #[serde(default)]
    pub github_token: Option<String>,
}

/// "检查更新"接口返回结果
///
/// 当 has_update=true 时，前端可在工具栏图标上显示红点提醒。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckInfo {
    /// 当前运行版本（取自 Cargo.toml）
    pub current_version: String,
    /// GitHub Release 上的最新版本号（去除前缀 v）；查询失败时为空字符串
    pub latest_version: String,
    /// 是否存在新版本
    pub has_update: bool,
    /// 构建类型；目前固定为 "binary"，前端展示用
    pub build_type: String,
    /// Release 标题（如有）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_name: Option<String>,
    /// Release 说明
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_notes: Option<String>,
    /// Release 页面 URL
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_url: Option<String>,
    /// Release 发布时间（RFC 3339）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    /// 检查时间（RFC 3339）
    pub checked_at: String,
    /// 是否来自缓存
    pub cached: bool,
    /// 查询失败时的告警信息（仍会带上缓存的旧结果）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

// ============ 登录API密钥修改 ============

/// 修改登录API密钥（管理面板登录用 adminApiKey）请求
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateAdminKeyRequest {
    /// 新的登录API密钥
    pub new_key: String,
}

// ============ 客户端 API Key 分发 ============

/// 客户端 Key 列表项（脱敏展示）
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientKeyItem {
    pub id: u64,
    /// 脱敏后的 Key 展示（如 sk-abcde...mnop）
    pub masked_key: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub disabled: bool,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<String>,
    pub total_calls: u64,
    pub total_successful_calls: u64,
    pub billing_mode: super::client_keys::BillingMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_calls: Option<u64>,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cache_creation_tokens: u64,
    pub total_cache_read_tokens: u64,
    /// 累计 credit 使用量（用于与上限比较）
    pub total_credits: f64,
    /// 积分使用上限（None 表示不限制）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_credits: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// 是否系统密钥（由 config.json apiKey 同步，不可删除、可轮换）
    #[serde(default)]
    pub is_system: bool,
}

/// 客户端 Key 列表响应
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientKeysResponse {
    pub total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filtered_total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_size: Option<usize>,
    pub keys: Vec<ClientKeyItem>,
}

/// 客户端 Key 列表查询参数
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientKeysQuery {
    pub page: Option<usize>,
    #[serde(alias = "page_size", alias = "limit")]
    pub page_size: Option<usize>,
    #[serde(alias = "q")]
    pub search: Option<String>,
    pub status: Option<String>,
    pub group: Option<String>,
    #[serde(alias = "sortBy", alias = "sort_field", alias = "sortField")]
    pub sort_by: Option<String>,
    #[serde(alias = "sortDir", alias = "sortOrder", alias = "sort_order")]
    pub sort_dir: Option<String>,
}

impl ClientKeysQuery {
    pub fn effective_page(&self) -> usize {
        self.page.unwrap_or(1).max(1)
    }

    pub fn effective_page_size(&self) -> usize {
        self.page_size.unwrap_or(0)
    }

    pub fn effective_search(&self) -> Option<&str> {
        self.search
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
    }

    pub fn effective_status(&self) -> Option<&str> {
        self.status
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
    }

    pub fn effective_group(&self) -> Option<&str> {
        self.group
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
    }

    pub fn effective_sort_by(&self) -> Option<&str> {
        self.sort_by
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
    }

    pub fn effective_sort_dir(&self) -> &str {
        self.sort_dir.as_deref().unwrap_or("desc")
    }
}

/// 创建客户端 Key 请求
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateClientKeyRequest {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
    /// 积分使用上限（可选；None / 省略表示不限制）
    #[serde(default)]
    pub max_credits: Option<f64>,
    #[serde(default)]
    pub billing_mode: super::client_keys::BillingMode,
    #[serde(default)]
    pub max_calls: Option<u64>,
}

/// 创建客户端 Key 响应（明文 Key 仅在此处返回一次）
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateClientKeyResponse {
    pub id: u64,
    pub key: String,
    pub name: String,
    pub created_at: String,
}

/// 更新客户端 Key 元数据
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateClientKeyRequest {
    pub name: Option<String>,
    pub description: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
    pub billing_mode: Option<super::client_keys::BillingMode>,
    pub max_calls: Option<u64>,
}

/// 设置客户端 Key 的积分使用上限
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetClientKeyMaxCreditsRequest {
    /// 积分上限；null 或省略表示取消限制
    #[serde(default)]
    pub max_credits: Option<f64>,
}

// ============ IdC 设备授权登录 ============

/// 发起 IdC 设备授权请求
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartIdcLoginRequest {
    pub region: String,
    #[serde(default)]
    pub start_url: Option<String>,
    #[serde(default)]
    pub priority: u32,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub proxy_url: Option<String>,
}

/// 发起 IdC 设备授权响应
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartIdcLoginResponse {
    pub session_id: String,
    pub user_code: String,
    pub verification_uri: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_uri_complete: Option<String>,
    pub expires_at: String,
    pub poll_interval: i64,
}

/// 轮询 IdC / Portal 登录状态响应
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase", tag = "status")]
pub enum PollIdcLoginResponse {
    #[serde(rename = "pending")]
    Pending,
    #[serde(rename = "success")]
    Success { credential_id: u64 },
    #[serde(rename = "expired")]
    Expired,
    /// 远程手动完成场景：Organization 第一段回调解析完成后，需要用户继续打开 IdP 授权页
    #[serde(rename = "redirect")]
    Redirect {
        #[serde(rename = "authorizeUrl")]
        authorize_url: String,
    },
}

// ============ Social 登录（Portal PKCE OAuth） ============

/// 发起 Social 登录请求
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartSocialLoginRequest {
    /// 优先级（默认 0）
    #[serde(default)]
    pub priority: u32,
    /// 用户邮箱（可选）
    #[serde(default)]
    pub email: Option<String>,
    /// 代理 URL（可选）
    #[serde(default)]
    pub proxy_url: Option<String>,
    /// Kiro auth endpoint（留空用默认）
    #[serde(default)]
    pub auth_endpoint: Option<String>,
}

/// 发起 Social 登录响应
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartSocialLoginResponse {
    /// 会话 ID
    pub session_id: String,
    /// 在浏览器打开的 portal URL
    pub portal_url: String,
    /// 会话过期时间（RFC3339）
    pub expires_at: String,
}

/// 手动完成 Social / Organization 登录请求（远程访问场景：从浏览器地址栏复制回调 URL）
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompleteSocialLoginRequest {
    /// 原始回调 URL（推荐，同时支持 Social 与 Organization 两段式回调）
    #[serde(default)]
    pub callback_url: Option<String>,
    /// OAuth 授权码（旧客户端兼容字段，从回调 URL 的 code 参数提取）
    #[serde(default)]
    pub code: String,
    /// OAuth state（旧客户端兼容字段，从回调 URL 的 state 参数提取，用于 CSRF 校验）
    #[serde(default)]
    pub state: String,
    /// 登录选项（旧客户端兼容字段，从回调 URL 的 login_option 参数提取，可为空）
    #[serde(default)]
    pub login_option: String,
    /// 回调 URL 的路径（如 /oauth/callback）
    #[serde(default = "default_oauth_path")]
    pub path: String,
}

fn default_oauth_path() -> String {
    "/oauth/callback".to_string()
}

// ============ 通用响应 ============

// ============ 账号导出 ============

/// 账号导出文件中单个账号的认证凭证（嵌套 `credentials` 对象）
///
/// `expiresAt` 为毫秒时间戳，`authMethod` 取 `"IdC"` / `"social"`，
/// `accessToken` / `csrfToken` 为必填字段（无值时输出空串）。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedCredentials {
    pub access_token: String,
    pub csrf_token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issuer_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scopes: Option<String>,
    pub expires_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

/// 账号导出文件中的单个账号（嵌套 `Account` 结构）
///
/// 账号字段位于顶层，凭据收进嵌套 `credentials` 对象，便于第三方账号管理工具直接导入。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedAccount {
    pub id: String,
    pub email: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
    pub idp: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_arn: Option<String>,
    pub credentials: ExportedCredentials,
    /// 订阅信息（最小可用结构：type + title）
    pub subscription: serde_json::Value,
    /// 使用量信息（最小可用结构：归零）
    pub usage: serde_json::Value,
    pub tags: Vec<String>,
    pub status: String,
    pub created_at: i64,
    pub last_used_at: i64,
}

/// 账号导出响应（含顶层 `groups` / `tags` 数组，便于第三方导入器直接消费）
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialsExportResponse {
    /// 导出格式版本号
    pub version: String,
    /// 导出时间（毫秒时间戳）
    pub exported_at: i64,
    /// 账号列表（嵌套 Account 格式）
    pub accounts: Vec<ExportedAccount>,
    /// 分组（导出不含分组，固定空数组）
    pub groups: Vec<serde_json::Value>,
    /// 标签（导出不含标签，固定空数组）
    pub tags: Vec<serde_json::Value>,
}

/// 操作成功响应
#[derive(Debug, Serialize)]
pub struct SuccessResponse {
    pub success: bool,
    pub message: String,
}

impl SuccessResponse {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            success: true,
            message: message.into(),
        }
    }
}

/// 错误响应
#[derive(Debug, Serialize)]
pub struct AdminErrorResponse {
    pub error: AdminError,
}

#[derive(Debug, Serialize)]
pub struct AdminError {
    #[serde(rename = "type")]
    pub error_type: String,
    pub message: String,
}

impl AdminErrorResponse {
    pub fn new(error_type: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error: AdminError {
                error_type: error_type.into(),
                message: message.into(),
            },
        }
    }

    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new("invalid_request", message)
    }

    pub fn authentication_error() -> Self {
        Self::new("authentication_error", "Invalid or missing admin API key")
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("not_found", message)
    }

    pub fn api_error(message: impl Into<String>) -> Self {
        Self::new("api_error", message)
    }

    pub fn rate_limit(message: impl Into<String>) -> Self {
        Self::new("rate_limit_error", message)
    }

    pub fn internal_error(message: impl Into<String>) -> Self {
        Self::new("internal_error", message)
    }
}

// ============ 账号分组（独立实体）============

/// 单条分组（列表项）
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupItem {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub created_at: String,
    /// 引用计数：有多少个凭据带这个分组（前端展示 / 删除前提醒）
    pub credential_count: usize,
    /// 引用计数：有多少把客户端 Key 绑定这个分组
    pub client_key_count: usize,
    /// 负载均衡模式（None 表示继承全局配置）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub load_balancing_mode: Option<String>,
    /// 优先级反转（None 表示继承全局配置）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invert_priority: Option<bool>,
}

/// 分组列表响应
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupsResponse {
    pub total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filtered_total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_size: Option<usize>,
    pub groups: Vec<GroupItem>,
}

/// 分组列表查询参数
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupsQuery {
    pub page: Option<usize>,
    #[serde(alias = "page_size", alias = "limit")]
    pub page_size: Option<usize>,
    #[serde(alias = "q")]
    pub search: Option<String>,
}

/// 创建分组请求
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateGroupRequest {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// 负载均衡模式（priority / balanced；None 表示继承全局）
    #[serde(default)]
    pub load_balancing_mode: Option<String>,
    /// 优先级反转（None 表示继承全局）
    #[serde(default)]
    pub invert_priority: Option<bool>,
}

/// 更新分组请求（改名 / 改备注；两者都可选）
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateGroupRequest {
    /// 新名字；不传或与原名一致则不改名
    #[serde(default)]
    pub new_name: Option<String>,
    /// 新备注；传空字符串清除备注；不传字段则保留
    #[serde(default)]
    pub description: Option<String>,
    /// 负载均衡模式（priority / balanced）
    #[serde(default)]
    pub load_balancing_mode: Option<String>,
    /// 是否重置负载均衡模式为继承全局
    #[serde(default)]
    pub reset_load_balancing_mode: Option<bool>,
    /// 优先级反转开关（true: 数字大优先, false: 数字小优先）
    #[serde(default)]
    pub invert_priority: Option<bool>,
    /// 是否重置优先级反转为继承全局
    #[serde(default)]
    pub reset_invert_priority: Option<bool>,
}

/// 删除分组的可选查询参数
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteGroupQuery {
    /// 强制删除：即使仍有引用也删；同时级联清理凭据 / Key 的引用
    #[serde(default)]
    pub force: bool,
}

// ============ 自定义模型 ============

/// 自定义模型配置响应（列表）。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomModelsConfigResponse {
    pub models: Vec<CustomModelItem>,
}

/// 单条自定义模型条目（与 `config::CustomModel` 字段一一对应，仅用于 Admin API 序列化）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomModelItem {
    /// 客户端请求时使用的模型名（别名）。匹配大小写不敏感。
    pub id: String,
    /// 映射到的 Kiro 后端模型 ID（实际下发给上游）。
    pub backend_id: String,
    /// `/v1/models` 展示名（可选，缺省用 `id`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// 上下文窗口大小（可选，缺省 200000）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<i32>,
    /// 单次响应最大 token 数（可选，缺省 64000）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<i32>,
    /// 是否支持原生 reasoning（可选，缺省 false）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_reasoning: Option<bool>,
    /// `/v1/models` 的 `owned_by` 字段（可选，缺省 "custom"）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owned_by: Option<String>,
}

/// 批量设置自定义模型请求（整体替换 `config.json` 中的 `customModels` 数组）。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetCustomModelsRequest {
    pub models: Vec<CustomModelItem>,
}

// ============ 自定义响应头 ============

/// 自定义响应头配置响应
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomHeadersConfigResponse {
    pub headers: Vec<CustomHeaderItem>,
}

/// 单条自定义响应头条目
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomHeaderItem {
    pub key: String,
    pub value: String,
    pub enabled: bool,
}

impl From<crate::model::custom_headers::CustomHeaderRule> for CustomHeaderItem {
    fn from(r: crate::model::custom_headers::CustomHeaderRule) -> Self {
        Self {
            key: r.key,
            value: r.value,
            enabled: r.enabled,
        }
    }
}

impl From<CustomHeaderItem> for crate::model::custom_headers::CustomHeaderRule {
    fn from(item: CustomHeaderItem) -> Self {
        Self {
            key: item.key,
            value: item.value,
            enabled: item.enabled,
        }
    }
}

/// 批量设置自定义响应头请求
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetCustomHeadersRequest {
    pub headers: Vec<CustomHeaderItem>,
}

/// 内容过滤拒答自动回退配置响应（含运行统计）
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RefusalFallbackConfigResponse {
    /// 是否启用拒答自动回退
    pub enabled: bool,
    /// 源模型 → 回退目标模型映射
    pub models: std::collections::HashMap<String, String>,
    /// 同会话粘性回退时长（秒；0 表示关闭粘性仅单轮回退）
    pub session_ttl_secs: u64,
    /// 已触发拒答自动回退的总次数
    pub fallback_triggered: u64,
    /// 会话粘性命中、直接路由至回退模型的总次数
    pub sticky_hits: u64,
    /// 当前活跃的粘性回退会话数
    pub active_sessions: usize,
}

/// 更新内容过滤拒答自动回退配置请求（部分更新）
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetRefusalFallbackConfigRequest {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub models: Option<std::collections::HashMap<String, String>>,
    #[serde(default)]
    pub session_ttl_secs: Option<u64>,
}
#[cfg(test)]
mod query_tests {
    use super::*;

    #[test]
    fn credentials_query_accepts_camel_and_snake_params() {
        let camel: CredentialsQuery = serde_json::from_value(serde_json::json!({
            "page": 2,
            "pageSize": 20,
            "search": "abc",
            "sortField": "priority",
            "sortDir": "asc"
        }))
        .unwrap();
        assert_eq!(camel.effective_page(), 2);
        assert_eq!(camel.effective_page_size(), 20);
        assert_eq!(camel.effective_search(), Some("abc"));
        assert_eq!(camel.effective_sort_field(), Some("priority"));
        assert_eq!(camel.effective_sort_dir(), "asc");

        let snake: CredentialsQuery = serde_json::from_value(serde_json::json!({
            "page_size": 10,
            "q": "xyz",
            "sort_by": "id",
            "sort_order": "desc"
        }))
        .unwrap();
        assert_eq!(snake.effective_page_size(), 10);
        assert_eq!(snake.effective_search(), Some("xyz"));
        assert_eq!(snake.effective_sort_field(), Some("id"));
        assert_eq!(snake.effective_sort_dir(), "desc");
    }

    #[test]
    fn client_keys_query_accepts_sort_aliases() {
        let camel: ClientKeysQuery = serde_json::from_value(serde_json::json!({
            "sortBy": "name",
            "sortDir": "asc"
        }))
        .unwrap();
        assert_eq!(camel.effective_sort_by(), Some("name"));
        assert_eq!(camel.effective_sort_dir(), "asc");

        let snake: ClientKeysQuery = serde_json::from_value(serde_json::json!({
            "sort_field": "createdAt",
            "sort_order": "desc"
        }))
        .unwrap();
        assert_eq!(snake.effective_sort_by(), Some("createdAt"));
        assert_eq!(snake.effective_sort_dir(), "desc");
    }
}
