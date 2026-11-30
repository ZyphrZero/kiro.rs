use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum TlsBackend {
    Rustls,
    NativeTls,
}

impl Default for TlsBackend {
    fn default() -> Self {
        Self::Rustls
    }
}

/// 对话 / MCP 请求使用的上游域名。
///
/// - `Amazonaws`（默认）：`q.{region}.amazonaws.com`
/// - `Kiro`：`runtime.{region}.kiro.dev`，新版 Kiro IDE / Kiro CLI 使用的域名，
///   官方客户端仅内置 us-east-1、eu-central-1 等少数区域
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ApiDomain {
    #[default]
    Amazonaws,
    Kiro,
}

impl ApiDomain {
    /// Management APIs use a separate host from streaming requests on Kiro.
    pub fn management_host(self, region: &str) -> String {
        match self {
            Self::Amazonaws => format!("q.{}.amazonaws.com", region),
            Self::Kiro => format!("management.{}.kiro.dev", region),
        }
    }

    pub fn runtime_host(self, region: &str) -> String {
        match self {
            Self::Amazonaws => format!("q.{}.amazonaws.com", region),
            Self::Kiro => format!("runtime.{}.kiro.dev", region),
        }
    }
}

/// 工具兼容模式。
///
/// - `ClaudeCode`：把 Claude Code 内置工具（Write/Edit/Bash/Read/Glob/Grep/LS/WebSearch）
///   的工具名与入参双向适配为 Kiro 内置工具（fs_write/str_replace/... ），并替换为 Kiro 内置 schema。
/// - `Raw`（默认）：保留客户端工具名、描述和参数，仅做上游要求的名称长度与 schema 规范化。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ToolCompatibilityMode {
    ClaudeCode,
    #[default]
    Raw,
}

/// 自定义模型定义。
///
/// 用户在 `config.json` 的 `customModels` 数组里声明客户端模型别名到 Kiro 后端
/// 模型 ID 的映射及元数据。运行期由 [`crate::model::custom_models`] 全局注册表按
/// `id`（大小写不敏感）精确匹配，优先于内置的模糊映射逻辑——既能新增模型，也能
/// 覆盖内置模型的映射。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomModel {
    /// 客户端请求时使用的模型名（别名）。匹配大小写不敏感。
    pub id: String,

    /// 映射到的 Kiro 后端模型 ID（实际下发给上游）。
    pub backend_id: String,

    /// `/v1/models` 展示名（可选，缺省用 `id`）。
    #[serde(default)]
    pub display_name: Option<String>,

    /// 上下文窗口大小（可选，缺省 200000）。
    #[serde(default)]
    pub context_window: Option<i32>,

    /// 单次响应最大 token 数，用于 `/v1/models` 展示（可选，缺省 64000）。
    #[serde(default)]
    pub max_tokens: Option<i32>,

    /// 是否支持原生 reasoning / `output_config`（可选，缺省 false）。
    /// 命中的自定义模型置 true 时，会按 backend_id 放行 `additionalModelRequestFields`。
    #[serde(default)]
    pub supports_reasoning: Option<bool>,

    /// `/v1/models` 的 `owned_by` 字段（可选，缺省 "custom"）。
    #[serde(default)]
    pub owned_by: Option<String>,
}

/// KNA 应用配置
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    #[serde(default = "default_host")]
    pub host: String,

    #[serde(default = "default_port")]
    pub port: u16,

    #[serde(default = "default_region")]
    pub region: String,

    /// Auth Region（用于 Token 刷新），未配置时回退到 region
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_region: Option<String>,

    /// API Region（用于 API 请求），未配置时回退到 region
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_region: Option<String>,

    #[serde(default = "default_kiro_version")]
    pub kiro_version: String,

    #[serde(default)]
    pub machine_id: Option<String>,

    #[serde(default)]
    pub api_key: Option<String>,

    #[serde(default = "default_system_version")]
    pub system_version: String,

    #[serde(default = "default_node_version")]
    pub node_version: String,

    #[serde(default = "default_tls_backend")]
    pub tls_backend: TlsBackend,

    /// Deadline for establishing an upstream API connection.
    #[serde(default = "default_upstream_connect_timeout_secs")]
    pub upstream_connect_timeout_secs: u64,

    /// Maximum silence while waiting for headers or the next upstream body read.
    #[serde(default = "default_upstream_read_timeout_secs")]
    pub upstream_read_timeout_secs: u64,

    /// Deadline for a whole upstream API request, body included. An active
    /// stream cannot reset it, so it also caps how long an answer may be.
    /// Defaults to 0 (disabled): a stream that is still delivering tokens is
    /// never cut mid-answer, and stalled upstreams are cut by
    /// `upstream_read_timeout_secs`. Set a positive value to cap request time.
    #[serde(default = "default_upstream_total_timeout_secs")]
    pub upstream_total_timeout_secs: u64,

    /// 外部 count_tokens API 地址（可选）
    #[serde(default)]
    pub count_tokens_api_url: Option<String>,

    /// count_tokens API 密钥（可选）
    #[serde(default)]
    pub count_tokens_api_key: Option<String>,

    /// count_tokens API 认证类型（可选，"x-api-key" 或 "bearer"，默认 "x-api-key"）
    #[serde(default = "default_count_tokens_auth_type")]
    pub count_tokens_auth_type: String,

    /// HTTP 代理地址（可选）
    /// 支持格式: http://host:port, https://host:port, socks5://host:port
    #[serde(default)]
    pub proxy_url: Option<String>,

    /// 代理认证用户名（可选）
    #[serde(default)]
    pub proxy_username: Option<String>,

    /// 代理认证密码（可选）
    #[serde(default)]
    pub proxy_password: Option<String>,

    /// Admin API 密钥（可选，启用 Admin API 功能）
    #[serde(default)]
    pub admin_api_key: Option<String>,

    /// 后台余额刷新完成后的等待秒数；0 表示不启动后台刷新。
    /// 优先级：配置文件 > KIRO_RS_BALANCE_REFRESH_INTERVAL_SECS > 300。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance_refresh_interval_secs: Option<u64>,

    /// 上一次成功更新前正在运行的版本号，用于在前端展示「回退到 vX.Y.Z」按钮。
    /// 实际回退动作通过 `<exe>.backup` 文件完成，无需访问网络。
    #[serde(default)]
    pub update_previous_version: Option<String>,

    /// GitHub Personal Access Token（可选）。设置后 GitHub Releases 接口会带上
    /// `Authorization: Bearer <token>`，把限流从匿名 60/h 提到认证 5000/h。
    /// 仅需 `public_repo` 读取权限即可。
    #[serde(default)]
    pub github_token: Option<String>,

    /// 上一次成功完成在线更新的时间（RFC3339）。前端用于显示「上次更新于 …」。
    #[serde(default)]
    pub update_last_applied_at: Option<String>,

    /// 是否启用无人值守自动更新。开启后服务会在每天的 `update_auto_apply_time`
    /// 时刻检查 GitHub Releases，发现新版本即自动下载二进制并替换重启。
    #[serde(default)]
    pub update_auto_apply: bool,

    /// 自动更新的每日触发时间（本地时区，`HH:MM` 24 小时制）。
    /// 默认 03:00 凌晨执行，对在线服务影响最小。
    #[serde(default = "default_update_auto_apply_time")]
    pub update_auto_apply_time: String,

    /// 负载均衡模式（"priority" 或 "balanced"）
    #[serde(default = "default_load_balancing_mode")]
    pub load_balancing_mode: String,

    /// 优先级反转开关（默认 false：数字小的优先；true：数字大的优先）
    #[serde(default = "default_invert_priority")]
    pub invert_priority: bool,

    /// 会话粘性路由开关（默认 true）。
    ///
    /// 开启后同一 `conversationId` 的后续轮次优先沿用上一轮成功的凭据；该凭据不可用
    /// （禁用 / 冷却 / RPM 打满 / 不支持模型 / 不在分组）时才回落到 `load_balancing_mode`。
    /// 注意：Kiro 上游 prompt cache 按 profile 隔离而非按账号，同 profile 的账号之间换号
    /// 不会丢缓存；粘性主要在多 profile 部署下保住缓存，单 profile 下作用是会话可追溯。
    /// 注意：粘性优先于 priority 模式的「高优先级恢复后立即回切」，代价是
    /// 会话在 TTL 内不会主动迁回高优先级凭据。
    #[serde(default = "default_session_affinity_enabled")]
    pub session_affinity_enabled: bool,

    /// 会话绑定的有效期（秒，默认 3600）。每次成功请求都会续期。
    #[serde(default = "default_session_affinity_ttl_secs")]
    pub session_affinity_ttl_secs: u64,

    /// 账号级 429 限流触发时是否冷却当前凭据并故障转移（默认 true）。
    ///
    /// 适用于 USER_REQUEST_RATE_EXCEEDED、CREDIT_CONSUMPTION_RATE_EXCEEDED
    /// 和 suspicious activity 等明确绑定账号的 429。关闭后直接返回客户端，不会由
    /// `model_api_429_retry_enabled` 在原账号上继续重试。
    #[serde(default = "default_account_throttle_failover")]
    pub account_throttle_failover: bool,

    /// 账号级 429 限流冷却时长（秒，默认 1800 = 30 分钟）。
    #[serde(default = "default_account_throttle_cooldown_secs")]
    pub account_throttle_cooldown_secs: u64,

    /// 同一凭据在 `account_throttle_hit_window_secs` 窗口内累计多少次账号级 429
    /// 才进入冷却（默认 1 = 首次命中即冷却，保持原有行为）。
    ///
    /// 设为 2 以上时，前几次账号级 429 不会冷却凭据，而是退避
    /// `account_throttle_retry_delay_ms` 后继续重试；任意一次成功或窗口过期都会
    /// 清零计数。用于吸收上游偶发的短时限流，避免单个 429 就把账号踢出调度。
    #[serde(default = "default_account_throttle_min_hits")]
    pub account_throttle_min_hits: u32,

    /// 未达到 `account_throttle_min_hits` 时，同一请求重试前的退避毫秒数
    /// （默认 800）。范围 0..=60000。
    #[serde(default = "default_account_throttle_retry_delay_ms")]
    pub account_throttle_retry_delay_ms: u64,

    /// 账号级 429 命中计数的滑动窗口（秒，默认 60）。范围 1..=3600。
    #[serde(default = "default_account_throttle_hit_window_secs")]
    pub account_throttle_hit_window_secs: u64,

    /// 普通模型 API 429 是否由中转侧自动重试（默认 true）。
    ///
    /// 仅控制不需要切换凭据的容量类 429（如 `INSUFFICIENT_MODEL_CAPACITY`）。
    /// 关闭后首个普通 429 立即返回客户端；账号级故障转移不受影响。
    #[serde(default = "default_model_api_429_retry_enabled")]
    pub model_api_429_retry_enabled: bool,

    /// 是否启用单账号每分钟请求次数（RPM）主动限流（默认 false）。
    ///
    /// 开启后：每个凭据独立维护最近 60 秒的滑动窗口计数，达到 `account_rpm_limit`
    /// 上限时，该凭据在窗口内被临时排除出候选，请求自动故障转移到下一个可用凭据；
    /// 所有凭据都超限时返回 429。窗口计数不持久化，进程重启后清空。
    /// 关闭时（默认）完全不计数、不影响调度，存量用户无感知。
    #[serde(default = "default_account_rpm_limit_enabled")]
    pub account_rpm_limit_enabled: bool,

    /// 单账号每分钟请求次数上限（默认 60）。仅在 `account_rpm_limit_enabled` 为 true 时生效。
    #[serde(default = "default_account_rpm_limit")]
    pub account_rpm_limit: u32,

    /// 是否识别账号封禁响应并立即禁用凭据（默认 true）。
    ///
    /// 开启后：某凭据收到的响应体命中内置封禁检测（JSON `reason` 为
    /// `TEMPORARILY_SUSPENDED`，或同时含 "suspended" 与 "locked" 等文案）
    /// 或命中 `suspended_ban_keywords` 中任一自定义关键词时，立即标记为
    /// `Suspended` 并禁用。**不限 HTTP 状态码**（403、429 等均可触发）。
    /// 被封禁的凭据**不参与自愈**，需人工核实后手动重置。
    ///
    /// 关闭后：完全回退旧行为，封禁响应按普通错误处理。
    #[serde(default = "default_suspended_detection_enabled")]
    pub suspended_detection_enabled: bool,

    /// 自定义封禁文案关键词列表（默认空）。
    ///
    /// 响应体中包含列表中任一关键词（大小写不敏感）时，视为账号被封禁，
    /// 立即禁用凭据。与内置检测（`TEMPORARILY_SUSPENDED` reason 等）叠加生效。
    /// 例如 `["temporarily suspended", "account has been locked"]`。
    #[serde(default)]
    pub suspended_ban_keywords: Vec<String>,

    /// 是否启用凭据自愈（默认 true）。
    ///
    /// 当前请求的 model/group 作用域没有可用凭据时，只恢复该作用域内因
    /// `TooManyFailures` 被自动禁用且仍满足冷却/上限的凭据。
    #[serde(default = "default_self_heal_enabled")]
    pub self_heal_enabled: bool,

    /// 同一凭据两次自愈之间的最小冷却间隔（秒，默认 300 = 5 分钟）。
    ///
    /// 冷却窗口内即使再次全灭也不触发自愈。这是打断 issue #51「全禁 → 自愈 →
    /// 403 → 再禁」死循环的关键：持续故障时自愈频率被限到每 5 分钟一次，
    /// 而非每个请求都重置刷屏并无效打上游。
    #[serde(default = "default_self_heal_min_interval_secs")]
    pub self_heal_min_interval_secs: u64,

    /// 连续自愈的最大轮数（默认 5，`0` 表示不限）。
    ///
    /// 同一凭据连续自愈达到此值且同一模型期间没有成功调用时，停止自愈并记录
    /// 错误日志提示人工介入。其它凭据、分组或模型的成功不会清零该计数。
    #[serde(default = "default_self_heal_max_consecutive_rounds")]
    pub self_heal_max_consecutive_rounds: u32,

    /// 是否在上游月度额度重置后自动恢复 `QuotaExceeded` 凭据（默认 false）。
    ///
    /// 开启后，后台余额任务仅在该凭据的 `nextResetAt` 到期时复查它自己；确认
    /// `remaining > 0` 后才恢复调度。关闭时，`QuotaExceeded` 凭据保持禁用，
    /// 需管理员手动恢复。
    #[serde(default)]
    pub quota_reset_recovery_enabled: bool,

    /// 是否启用凭据代理的自动检测与轮换（默认 true）。
    ///
    /// 开启后，代理池健康检查会把凭据实际在用的代理（含全局代理、凭据级代理中
    /// 未登记到池内的地址）纳入探测范围；探测判定不可用的代理会被标记，使用该
    /// 代理的凭据自动轮换到池内其它可用代理。
    #[serde(default = "default_proxy_auto_rotate_enabled")]
    pub proxy_auto_rotate_enabled: bool,

    /// 无可用代理时是否允许凭据回退直连（默认 false）。
    ///
    /// 关闭时，代理全部不可用的凭据保持原代理配置不变，请求继续失败直至代理恢复，
    /// 避免真实出口 IP 意外暴露；开启时这些凭据临时改为 `direct`，并在池内重新出现
    /// 可用代理后自动改回代理。
    #[serde(default)]
    pub proxy_direct_fallback_enabled: bool,

    /// 按凭据缓存上游可用模型列表的 TTL（秒，默认 3600）。
    #[serde(default = "default_model_cache_ttl_secs")]
    pub model_cache_ttl_secs: u64,

    /// 是否开启非流式响应的 thinking 块提取（默认 true）
    ///
    /// 启用后，非流式响应中的 `<thinking>...</thinking>` 标签会被解析为
    /// 独立的 `{"type": "thinking", ...}` 内容块,与流式响应行为一致。
    #[serde(default = "default_extract_thinking")]
    pub extract_thinking: bool,

    /// 工具兼容模式。默认 `raw` 保留客户端工具定义与参数；`claude-code` 显式启用旧映射。
    #[serde(default = "default_tool_compatibility_mode")]
    pub tool_compatibility_mode: ToolCompatibilityMode,

    /// 默认端点名称（凭据未显式指定 endpoint 时使用，默认 "ide"）
    #[serde(default = "default_endpoint")]
    pub default_endpoint: String,

    /// 对话 / MCP 请求的上游域名：`amazonaws`（默认）或 `kiro`。
    /// 仅影响 ide / cli 端点的 generateAssistantResponse 与 mcp，不影响 token 刷新和用量查询
    #[serde(default)]
    pub api_domain: ApiDomain,

    /// 是否启用中转层 prompt cache 本地计量模拟。未设置时回落到
    /// `KIRO_RS_CACHE_METERING` 环境变量，再回落到默认开启。
    ///
    /// 关闭后：不查不写任何缓存态，usage 全量计入 `input_tokens`、
    /// `cache_creation_input_tokens` / `cache_read_input_tokens` 恒为 0。
    /// 上游若下发真实 `metadataEvent.tokenUsage`，仍按真值上报，不受此开关影响。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_metering_enabled: Option<bool>,

    /// prompt cache 计量模拟的条目上限。未设置时回落到 `KIRO_RS_CACHE_CAPACITY`
    /// 环境变量，再回落到内置默认 262144。
    ///
    /// 选型公式：`C >= peak_req_per_sec * entries_per_req * TTL_secs`。
    /// 生效值钳到 `[1024, 8388608]`。启动时固定，运行时不可改。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_metering_capacity: Option<usize>,

    /// 是否把 prompt cache 计量快照落到 `cache_metering.json`。未设置时回落到
    /// `KIRO_RS_CACHE_PERSIST` 环境变量，再回落到默认**关闭**。
    ///
    /// 关闭后启动不读该文件、运行与退出都不写该文件，也不会删除已有文件。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_metering_persist_enabled: Option<bool>,

    /// prompt cache 计量快照的落盘间隔（秒）。未设置时回落到
    /// `KIRO_RS_CACHE_FLUSH_INTERVAL_SECS` 环境变量，再回落到默认 300。
    /// 生效值钳到 `[10, 3600]`。仅在落盘开启时有意义。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_metering_flush_interval_secs: Option<u64>,

    /// 是否开启 miss 归因（墓碑表，用于区分 `miss_evicted` / `miss_expired`）。
    /// 未设置时回落到 `KIRO_RS_CACHE_MISS_DIAGNOSTICS` 环境变量，再回落到默认开启。
    ///
    /// 关闭后不建墓碑表（内存归零），`miss_evicted` 退化为 `miss_no_entry`，
    /// 其余计数器与 `entries_len` 仍然输出。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_metering_miss_diagnostics: Option<bool>,

    /// 是否启用请求链路追踪（写 traces.db）。默认 true。
    ///
    /// 关闭后：不再写入 trace 记录、不走 TraceSink，但 `GET /api/admin/traces`
    /// 仍可查询历史已存记录。适合隐私敏感或磁盘紧张的场景。
    #[serde(default = "default_trace_enabled")]
    pub trace_enabled: bool,

    /// 采集上游用量并启用独立的账号成本账本。
    #[serde(default)]
    pub cost_tracking_enabled: bool,

    /// 请求链路追踪记录保留天数（默认 7）。后台任务每天清理超期记录。
    #[serde(default = "default_trace_retention_days")]
    pub trace_retention_days: u32,

    /// 请求用量日志（usage_log.*.jsonl + 聚合桶）保留天数（默认 31）。
    #[serde(default = "default_usage_log_retention_days")]
    pub usage_log_retention_days: u32,

    /// 端点特定的配置
    ///
    /// 键为端点名（如 "ide" / "cli"），值为该端点自由定义的参数对象。
    /// 未在此表出现的端点沿用实现内置默认值。
    #[serde(default)]
    pub endpoints: HashMap<String, serde_json::Value>,

    /// 自定义模型映射表。
    ///
    /// 每条把一个客户端模型别名映射到 Kiro 后端模型 ID 并附带元数据。默认空数组
    /// （完全向后兼容）。启动时装入 [`crate::model::custom_models`] 全局注册表，
    /// 供 `map_model` / `get_context_window_size` / `/v1/models` 查询。
    #[serde(default)]
    pub custom_models: Vec<CustomModel>,

    /// 凭据 metadata 的 JSON Schema。未配置时使用程序内置 schema。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_metadata_schema: Option<serde_json::Value>,

    /// 自定义响应头规则列表。
    ///
    /// 允许用户在 UI / config.json 配置下发给客户端的自定义响应头。
    /// 键（header name）完全自定义；值（header value）支持变量插值（如 `{trace_id}`, `{model}` 等）。
    #[serde(default = "crate::model::custom_headers::default_custom_headers")]
    pub custom_headers: Vec<crate::model::custom_headers::CustomHeaderRule>,

    /// 上游内容过滤拒答（CONTENT_FILTERED）自动回退配置（默认关闭，可选开启）。
    ///
    /// 开启后，当映射中的源模型（默认预置 `claude-opus-5.5 -> claude-opus-4.8`）在尚未输出
    /// 正文/工具调用前收到 `CONTENT_FILTERED`（空类别或 `CYBER`）时，自动回退到目标模型重试一次，
    /// 并可按 `sessionTtlSecs` 为同一会话建立短 TTL 粘性回退。
    #[serde(default)]
    pub refusal_fallback: crate::model::refusal_fallback::RefusalFallbackConfig,

    /// 配置文件路径（运行时元数据，不写入 JSON）
    #[serde(skip)]
    config_path: Option<PathBuf>,
}

fn default_host() -> String {
    "127.0.0.1".to_string()
}

fn default_port() -> u16 {
    8080
}

fn default_region() -> String {
    "us-east-1".to_string()
}

fn default_kiro_version() -> String {
    "2.3.0".to_string()
}

fn default_system_version() -> String {
    "macos".to_string()
}

fn default_node_version() -> String {
    "22.22.0".to_string()
}

fn default_count_tokens_auth_type() -> String {
    "x-api-key".to_string()
}

fn default_tls_backend() -> TlsBackend {
    TlsBackend::Rustls
}

fn default_upstream_connect_timeout_secs() -> u64 {
    15
}
fn default_upstream_read_timeout_secs() -> u64 {
    120
}
fn default_upstream_total_timeout_secs() -> u64 {
    // M6：不设整请求截止时间，静默由 read timeout（默认 120 秒）负责。
    0
}

fn default_load_balancing_mode() -> String {
    "priority".to_string()
}

fn default_invert_priority() -> bool {
    false
}

fn default_session_affinity_enabled() -> bool {
    true
}

fn default_session_affinity_ttl_secs() -> u64 {
    3600
}

fn default_account_throttle_failover() -> bool {
    true
}

fn default_account_throttle_cooldown_secs() -> u64 {
    30 * 60
}

fn default_account_throttle_min_hits() -> u32 {
    1
}

fn default_account_throttle_retry_delay_ms() -> u64 {
    800
}

fn default_account_throttle_hit_window_secs() -> u64 {
    60
}

fn default_model_api_429_retry_enabled() -> bool {
    true
}

fn default_account_rpm_limit_enabled() -> bool {
    false
}

fn default_account_rpm_limit() -> u32 {
    60
}

fn default_suspended_detection_enabled() -> bool {
    true
}

fn default_self_heal_enabled() -> bool {
    true
}

fn default_self_heal_min_interval_secs() -> u64 {
    5 * 60
}

fn default_self_heal_max_consecutive_rounds() -> u32 {
    5
}

fn default_proxy_auto_rotate_enabled() -> bool {
    true
}

fn default_model_cache_ttl_secs() -> u64 {
    60 * 60
}

fn default_update_auto_apply_time() -> String {
    "03:00".to_string()
}

fn default_extract_thinking() -> bool {
    true
}

fn default_tool_compatibility_mode() -> ToolCompatibilityMode {
    ToolCompatibilityMode::Raw
}

fn default_endpoint() -> String {
    crate::kiro::endpoint::ide::IDE_ENDPOINT_NAME.to_string()
}

fn default_trace_enabled() -> bool {
    true
}

fn default_trace_retention_days() -> u32 {
    7
}

fn default_usage_log_retention_days() -> u32 {
    31
}

impl Default for Config {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            region: default_region(),
            auth_region: None,
            api_region: None,
            kiro_version: default_kiro_version(),
            machine_id: None,
            api_key: None,
            system_version: default_system_version(),
            node_version: default_node_version(),
            tls_backend: default_tls_backend(),
            upstream_connect_timeout_secs: default_upstream_connect_timeout_secs(),
            upstream_read_timeout_secs: default_upstream_read_timeout_secs(),
            upstream_total_timeout_secs: default_upstream_total_timeout_secs(),
            count_tokens_api_url: None,
            count_tokens_api_key: None,
            count_tokens_auth_type: default_count_tokens_auth_type(),
            proxy_url: None,
            proxy_username: None,
            proxy_password: None,
            admin_api_key: None,
            balance_refresh_interval_secs: None,
            update_previous_version: None,
            github_token: None,
            update_last_applied_at: None,
            update_auto_apply: false,
            update_auto_apply_time: default_update_auto_apply_time(),
            load_balancing_mode: default_load_balancing_mode(),
            invert_priority: default_invert_priority(),
            session_affinity_enabled: default_session_affinity_enabled(),
            session_affinity_ttl_secs: default_session_affinity_ttl_secs(),
            account_throttle_failover: default_account_throttle_failover(),
            account_throttle_cooldown_secs: default_account_throttle_cooldown_secs(),
            account_throttle_min_hits: default_account_throttle_min_hits(),
            account_throttle_retry_delay_ms: default_account_throttle_retry_delay_ms(),
            account_throttle_hit_window_secs: default_account_throttle_hit_window_secs(),
            model_api_429_retry_enabled: default_model_api_429_retry_enabled(),
            account_rpm_limit_enabled: default_account_rpm_limit_enabled(),
            account_rpm_limit: default_account_rpm_limit(),
            suspended_detection_enabled: default_suspended_detection_enabled(),
            suspended_ban_keywords: Vec::new(),
            self_heal_enabled: default_self_heal_enabled(),
            self_heal_min_interval_secs: default_self_heal_min_interval_secs(),
            self_heal_max_consecutive_rounds: default_self_heal_max_consecutive_rounds(),
            quota_reset_recovery_enabled: false,
            proxy_auto_rotate_enabled: default_proxy_auto_rotate_enabled(),
            proxy_direct_fallback_enabled: false,
            model_cache_ttl_secs: default_model_cache_ttl_secs(),
            extract_thinking: default_extract_thinking(),
            tool_compatibility_mode: default_tool_compatibility_mode(),
            default_endpoint: default_endpoint(),
            api_domain: ApiDomain::default(),
            cache_metering_enabled: None,
            cache_metering_capacity: None,
            cache_metering_persist_enabled: None,
            cache_metering_flush_interval_secs: None,
            cache_metering_miss_diagnostics: None,
            trace_enabled: default_trace_enabled(),
            cost_tracking_enabled: false,
            trace_retention_days: default_trace_retention_days(),
            usage_log_retention_days: default_usage_log_retention_days(),
            endpoints: HashMap::new(),
            custom_models: Vec::new(),
            credential_metadata_schema: None,
            custom_headers: crate::model::custom_headers::default_custom_headers(),
            refusal_fallback: crate::model::refusal_fallback::RefusalFallbackConfig::default(),
            config_path: None,
        }
    }
}

impl Config {
    pub fn resolve_balance_refresh_interval(
        &self,
        env_value: Result<String, std::env::VarError>,
    ) -> anyhow::Result<std::time::Duration> {
        let seconds = if let Some(seconds) = self.balance_refresh_interval_secs {
            seconds
        } else {
            match env_value {
                Ok(value) => value.trim().parse::<u64>().context(
                    "KIRO_RS_BALANCE_REFRESH_INTERVAL_SECS 必须是非负整数（秒，0 表示关闭）",
                )?,
                Err(std::env::VarError::NotPresent) => 300,
                Err(std::env::VarError::NotUnicode(_)) => {
                    anyhow::bail!(
                        "KIRO_RS_BALANCE_REFRESH_INTERVAL_SECS 必须是有效的 Unicode 字符串"
                    )
                }
            }
        };
        Ok(std::time::Duration::from_secs(seconds))
    }

    /// 获取默认配置文件路径
    pub fn default_config_path() -> &'static str {
        "config.json"
    }

    /// 获取有效的 Auth Region（用于 Token 刷新）
    /// 优先使用 auth_region，未配置时回退到 region
    pub fn effective_auth_region(&self) -> &str {
        self.auth_region.as_deref().unwrap_or(&self.region)
    }

    /// 获取有效的 API Region（用于 API 请求）
    /// 优先使用 api_region，未配置时回退到 region
    pub fn effective_api_region(&self) -> &str {
        self.api_region.as_deref().unwrap_or(&self.region)
    }

    /// 从文件加载配置
    pub fn load<P: AsRef<Path>>(path: P) -> anyhow::Result<Self> {
        let path = path.as_ref();
        if !path.exists() {
            // 配置文件不存在，返回默认配置
            let mut config = Self::default();
            config.config_path = Some(path.to_path_buf());
            return Ok(config);
        }

        let content = fs::read_to_string(path)?;
        let mut config: Config = serde_json::from_str(&content)?;
        config.config_path = Some(path.to_path_buf());

        // 用户手工把字符串字段清空（如 `"updateAutoApplyTime": ""`）时，serde 默认值不会
        // 介入；这里把"看起来像空"的关键字段回退到默认值，避免后续业务用到
        // 空字符串导致难以诊断的错误。
        if config.update_auto_apply_time.trim().is_empty() {
            config.update_auto_apply_time = default_update_auto_apply_time();
        }

        Ok(config)
    }

    /// 获取配置文件路径（如果有）
    pub fn config_path(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }

    /// 将当前配置写回原始配置文件
    pub fn save(&self) -> anyhow::Result<()> {
        let path = self
            .config_path
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("配置文件路径未知，无法保存配置"))?;

        let content = serde_json::to_string_pretty(self).context("序列化配置失败")?;
        fs::write(path, content)
            .with_context(|| format!("写入配置文件失败: {}", path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Config;

    #[test]
    fn tool_mode_defaults_to_raw_without_overriding_explicit_compatibility() {
        for config in [Config::default(), serde_json::from_str("{}").unwrap()] {
            assert_eq!(config.tool_compatibility_mode, super::ToolCompatibilityMode::Raw);
        }
        assert_eq!(super::ToolCompatibilityMode::default(), super::ToolCompatibilityMode::Raw);
        let explicit: Config = serde_json::from_str(r#"{"toolCompatibilityMode":"claude-code"}"#).unwrap();
        assert_eq!(explicit.tool_compatibility_mode, super::ToolCompatibilityMode::ClaudeCode);
    }

    #[test]
    fn balance_refresh_interval_defaults_for_existing_configs() {
        for config in [Config::default(), serde_json::from_str("{}").unwrap()] {
            assert_eq!(config.balance_refresh_interval_secs, None);
            let interval = config
                .resolve_balance_refresh_interval(Err(std::env::VarError::NotPresent))
                .unwrap();
            assert_eq!(interval.as_secs(), 300);
            let serialized = serde_json::to_value(&config).unwrap();
            assert!(serialized.get("balanceRefreshIntervalSecs").is_none());
        }
    }

    #[test]
    fn balance_refresh_interval_accepts_explicit_values_and_round_trips() {
        for seconds in [0, 1, 300, 1800, 3600] {
            let value = serde_json::json!({"balanceRefreshIntervalSecs": seconds});
            let config: Config = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(config.balance_refresh_interval_secs, Some(seconds));
            assert_eq!(
                config
                    .resolve_balance_refresh_interval(Err(std::env::VarError::NotPresent))
                    .unwrap()
                    .as_secs(),
                seconds
            );
            let serialized = serde_json::to_value(&config).unwrap();
            assert_eq!(
                serialized["balanceRefreshIntervalSecs"],
                value["balanceRefreshIntervalSecs"]
            );
        }
    }

    #[test]
    fn balance_refresh_interval_uses_environment_when_unconfigured() {
        let config = Config::default();
        for (value, seconds) in [("0", 0), ("1800", 1800), (" 3600 ", 3600)] {
            assert_eq!(
                config
                    .resolve_balance_refresh_interval(Ok(value.to_string()))
                    .unwrap()
                    .as_secs(),
                seconds
            );
        }
        assert!(
            serde_json::to_value(&config)
                .unwrap()
                .get("balanceRefreshIntervalSecs")
                .is_none()
        );
    }

    #[test]
    fn balance_refresh_interval_config_takes_precedence_over_environment() {
        for seconds in [0, 1800] {
            let mut config = Config::default();
            config.balance_refresh_interval_secs = Some(seconds);
            for value in ["0", "3600", "invalid"] {
                assert_eq!(
                    config
                        .resolve_balance_refresh_interval(Ok(value.to_string()))
                        .unwrap()
                        .as_secs(),
                    seconds
                );
            }
        }
    }

    #[test]
    fn balance_refresh_interval_rejects_invalid_environment_values() {
        let config = Config::default();
        for value in ["", " ", "-1", "1.5", "invalid", "18446744073709551616"] {
            let error = config
                .resolve_balance_refresh_interval(Ok(value.to_string()))
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("KIRO_RS_BALANCE_REFRESH_INTERVAL_SECS")
            );
        }
        assert!(
            config
                .resolve_balance_refresh_interval(Err(std::env::VarError::NotUnicode(
                    std::ffi::OsString::new()
                )))
                .is_err()
        );
    }

    #[test]
    fn balance_refresh_interval_rejects_invalid_config_values() {
        for value in [
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!("1800"),
            serde_json::json!(true),
        ] {
            assert!(
                serde_json::from_value::<Config>(serde_json::json!({
                    "balanceRefreshIntervalSecs": value
                }))
                .is_err()
            );
        }
    }

    #[test]
    fn upstream_deadlines_default_for_existing_configs() {
        let config: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(config.upstream_connect_timeout_secs, 15);
        assert_eq!(config.upstream_read_timeout_secs, 120);
        assert_eq!(Config::default().upstream_connect_timeout_secs, 15);
        assert_eq!(Config::default().upstream_read_timeout_secs, 120);
    }

    /// M6：默认不设整请求截止时间，仍在输出的长回复不会被切断。
    #[test]
    fn upstream_total_timeout_defaults_to_disabled() {
        let config: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(config.upstream_total_timeout_secs, 0);
        assert_eq!(Config::default().upstream_total_timeout_secs, 0);
    }

    #[test]
    fn upstream_deadlines_accept_explicit_values() {
        let config: Config = serde_json::from_str(
            r#"{"upstreamConnectTimeoutSecs":7,"upstreamReadTimeoutSecs":45}"#,
        )
        .unwrap();
        assert_eq!(config.upstream_connect_timeout_secs, 7);
        assert_eq!(config.upstream_read_timeout_secs, 45);
    }

    #[test]
    fn upstream_total_timeout_accepts_explicit_value() {
        let config: Config = serde_json::from_str(r#"{"upstreamTotalTimeoutSecs":1800}"#).unwrap();
        assert_eq!(config.upstream_total_timeout_secs, 1800);
    }

    /// 0 is a meaningful setting, not a missing one: it turns the overall
    /// deadline off for deployments that would rather let long answers finish.
    #[test]
    fn upstream_total_timeout_accepts_zero_to_disable() {
        let config: Config = serde_json::from_str(r#"{"upstreamTotalTimeoutSecs":0}"#).unwrap();
        assert_eq!(config.upstream_total_timeout_secs, 0);
    }

    #[test]
    fn model_cache_ttl_defaults_for_existing_configs() {
        let config: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(config.model_cache_ttl_secs, 3600);
        assert_eq!(Config::default().model_cache_ttl_secs, 3600);
    }

    #[test]
    fn model_cache_ttl_accepts_explicit_value() {
        let config: Config = serde_json::from_str(r#"{"modelCacheTtlSecs":120}"#).unwrap();
        assert_eq!(config.model_cache_ttl_secs, 120);
    }

    #[test]
    fn self_heal_config_defaults_for_existing_configs() {
        let config: Config = serde_json::from_str("{}").unwrap();
        assert!(config.suspended_detection_enabled);
        assert!(config.self_heal_enabled);
        assert_eq!(config.self_heal_min_interval_secs, 300);
        assert_eq!(config.self_heal_max_consecutive_rounds, 5);

        let default = Config::default();
        assert!(default.suspended_detection_enabled);
        assert!(default.self_heal_enabled);
        assert_eq!(default.self_heal_min_interval_secs, 300);
        assert_eq!(default.self_heal_max_consecutive_rounds, 5);
    }

    #[test]
    fn self_heal_config_accepts_explicit_values() {
        let config: Config = serde_json::from_str(
            r#"{
                "suspendedDetectionEnabled": false,
                "selfHealEnabled": false,
                "selfHealMinIntervalSecs": 60,
                "selfHealMaxConsecutiveRounds": 0
            }"#,
        )
        .unwrap();
        assert!(!config.suspended_detection_enabled);
        assert!(!config.self_heal_enabled);
        assert_eq!(config.self_heal_min_interval_secs, 60);
        assert_eq!(config.self_heal_max_consecutive_rounds, 0);
    }

    #[test]
    fn quota_reset_recovery_defaults_to_disabled() {
        let config: Config = serde_json::from_str("{}").unwrap();
        assert!(!config.quota_reset_recovery_enabled);
        let config: Config = serde_json::from_str(r#"{"quotaResetRecoveryEnabled":true}"#).unwrap();
        assert!(config.quota_reset_recovery_enabled);
    }

    #[test]
    fn account_rpm_limit_defaults_for_existing_configs() {
        let config: Config = serde_json::from_str("{}").unwrap();
        assert!(!config.account_rpm_limit_enabled);
        assert_eq!(config.account_rpm_limit, 60);

        let default = Config::default();
        assert!(!default.account_rpm_limit_enabled);
        assert_eq!(default.account_rpm_limit, 60);
    }

    #[test]
    fn model_api_429_retry_defaults_to_enabled_for_existing_configs() {
        let config: Config = serde_json::from_str("{}").unwrap();
        assert!(config.model_api_429_retry_enabled);
        assert!(Config::default().model_api_429_retry_enabled);
    }

    #[test]
    fn model_api_429_retry_accepts_explicitly_disabled() {
        let config: Config = serde_json::from_str(r#"{"modelApi429RetryEnabled":false}"#).unwrap();
        assert!(!config.model_api_429_retry_enabled);
    }

    #[test]
    fn account_rpm_limit_accepts_explicit_values() {
        let config: Config = serde_json::from_str(
            r#"{
                "accountRpmLimitEnabled": true,
                "accountRpmLimit": 120
            }"#,
        )
        .unwrap();
        assert!(config.account_rpm_limit_enabled);
        assert_eq!(config.account_rpm_limit, 120);
    }

    #[test]
    fn invert_priority_defaults_and_explicit_values() {
        let config: Config = serde_json::from_str("{}").unwrap();
        assert!(!config.invert_priority);

        let default = Config::default();
        assert!(!default.invert_priority);

        let explicit: Config =
            serde_json::from_str(r#"{"invertPriority": true}"#).unwrap();
        assert!(explicit.invert_priority);
    }

    #[test]
    fn account_throttle_hit_policy_defaults_and_explicit_values() {
        let default = Config::default();
        assert_eq!(default.account_throttle_min_hits, 1);
        assert_eq!(default.account_throttle_retry_delay_ms, 800);
        assert_eq!(default.account_throttle_hit_window_secs, 60);

        let config: Config = serde_json::from_str(
            r#"{
                "accountThrottleMinHits": 3,
                "accountThrottleRetryDelayMs": 1500,
                "accountThrottleHitWindowSecs": 120
            }"#,
        )
        .unwrap();
        assert_eq!(config.account_throttle_min_hits, 3);
        assert_eq!(config.account_throttle_retry_delay_ms, 1500);
        assert_eq!(config.account_throttle_hit_window_secs, 120);
    }

    #[test]
    fn refusal_fallback_defaults_and_roundtrips() {
        for config in [Config::default(), serde_json::from_str("{}").unwrap()] {
            assert!(!config.refusal_fallback.enabled);
            assert_eq!(
                config
                    .refusal_fallback
                    .models
                    .get("claude-opus-5.5")
                    .map(String::as_str),
                Some("claude-opus-4.8")
            );
            assert_eq!(config.refusal_fallback.session_ttl_secs, 900);
        }

        let explicit: Config = serde_json::from_str(
            r#"{
                "refusalFallback": {
                    "enabled": true,
                    "models": { "claude-opus-5.5": "claude-opus-5" },
                    "sessionTtlSecs": 300
                }
            }"#,
        )
        .unwrap();
        assert!(explicit.refusal_fallback.enabled);
        assert_eq!(
            explicit
                .refusal_fallback
                .models
                .get("claude-opus-5.5")
                .map(String::as_str),
            Some("claude-opus-5")
        );
        assert_eq!(explicit.refusal_fallback.session_ttl_secs, 300);

        let serialized = serde_json::to_value(&explicit).unwrap();
        assert_eq!(serialized["refusalFallback"]["enabled"], true);
        assert_eq!(
            serialized["refusalFallback"]["models"]["claude-opus-5.5"],
            "claude-opus-5"
        );
        assert_eq!(serialized["refusalFallback"]["sessionTtlSecs"], 300);
    }
}
