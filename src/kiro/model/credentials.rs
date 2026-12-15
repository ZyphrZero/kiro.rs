//! Kiro OAuth 凭证数据模型
//!
//! 支持从 Kiro IDE 的凭证文件加载，使用 Social 认证方式
//! 支持单凭据和多凭据配置格式

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::http_client::ProxyConfig;
use crate::model::config::Config;

pub const BUILDER_ID_PROFILE_ARN: &str =
    "arn:aws:codewhisperer:us-east-1:638616132270:profile/AAAACCCCXXXX";
pub const SOCIAL_PROFILE_ARN: &str =
    "arn:aws:codewhisperer:us-east-1:699475941385:profile/EHGA3GRVQMUK";

/// 凭据账号类型，仅用于运营标记，不参与调度。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CredentialType {
    /// 正常账号
    #[default]
    Normal,
    /// 炸弹账号
    Boom,
}

/// 凭据账号在售状态，仅用于运营管理，不参与调度。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSaleStatus {
    /// 非卖品
    #[default]
    NotForSale,
    /// 在售
    ForSale,
    /// 已售
    Sold,
}

/// 凭据扩展元数据。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CredentialMetadata {
    /// 账号类型；旧凭据缺少该字段时默认为 normal。
    #[serde(default, rename = "type")]
    pub kind: CredentialType,

    /// 账号在售状态；旧凭据缺少该字段时默认为 not_for_sale。
    #[serde(default)]
    pub sale_status: CredentialSaleStatus,

    /// 预留扩展字段。未知键在读取、修改和持久化过程中原样保留。
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// 返回凭据 metadata 的标准 JSON Schema。
///
/// `additionalProperties: true` 保证 metadata 可扩展；已登记字段则由 properties
/// 描述 key、值类型、默认值、可选值和 UI 文案。
pub fn credential_metadata_schema() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://kiro.rs/schemas/credential-metadata.json",
        "title": "凭据元数据",
        "type": "object",
        "properties": {
            "type": {
                "title": "账号类型",
                "description": "账号运营分类，仅用于标记，不参与调度。",
                "type": "string",
                "default": "normal",
                "oneOf": [
                    { "const": "normal", "title": "正常号" },
                    { "const": "boom", "title": "炸弹号" }
                ]
            },
            "saleStatus": {
                "title": "在售状态",
                "description": "账号运营销售状态，仅用于标记，不参与调度。",
                "type": "string",
                "default": "not_for_sale",
                "oneOf": [
                    { "const": "not_for_sale", "title": "非卖品" },
                    { "const": "for_sale", "title": "在售" },
                    { "const": "sold", "title": "已售" }
                ]
            },
            "salePrice": {
                "title": "销售价格（CNY）",
                "description": "账号销售价格，单位为人民币；未设置时不在卡片显示。",
                "type": "number",
                "minimum": 0
            }
        },
        "required": ["type", "saleStatus"],
        "additionalProperties": true
    })
}

/// 给旧版自定义 Schema 补齐新增的内置字段，同时保留用户定义的扩展字段和样式。
pub fn normalize_credential_metadata_schema(mut schema: serde_json::Value) -> serde_json::Value {
    let builtin = credential_metadata_schema();
    let Some(object) = schema.as_object_mut() else {
        return schema;
    };
    if let Some(properties) = object.get_mut("properties").and_then(|v| v.as_object_mut()) {
        let builtin_properties = builtin["properties"]
            .as_object()
            .expect("内置 metadata schema properties 必须是对象");
        for key in ["type", "saleStatus", "salePrice"] {
            if !properties.contains_key(key) {
                properties.insert(key.to_string(), builtin_properties[key].clone());
            }
        }
    }
    if let Some(required) = object.get_mut("required").and_then(|v| v.as_array_mut()) {
        for key in ["type", "saleStatus"] {
            if !required.iter().any(|value| value.as_str() == Some(key)) {
                required.push(serde_json::Value::String(key.to_string()));
            }
        }
    }
    schema
}

/// 校验 JSON Schema 字段上的 `x-css` UI 扩展。
///
/// 允许普通内联声明，但拒绝外链、脚本表达式以及可能让内容脱离卡片边界的布局属性。
fn validate_metadata_field_css(key: &str, field: &serde_json::Value) -> anyhow::Result<()> {
    let Some(css) = field.get("x-css") else {
        return Ok(());
    };
    let css = css
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("metadata.{} 的 x-css 必须是字符串", key))?
        .trim();
    if css.len() > 1000 {
        anyhow::bail!("metadata.{} 的 x-css 不能超过 1000 个字符", key);
    }
    let lower = css.to_ascii_lowercase();
    if ["url", "@import", "expression", "javascript", "<", ">"]
        .iter()
        .any(|token| lower.contains(token))
    {
        anyhow::bail!("metadata.{} 的 x-css 包含不安全内容", key);
    }

    const BLOCKED_PROPERTIES: &[&str] = &[
        "position",
        "z-index",
        "inset",
        "top",
        "right",
        "bottom",
        "left",
        "content",
        "display",
        "visibility",
        "pointer-events",
        "transform",
        "animation",
        "transition",
    ];
    for declaration in css.split(';').map(str::trim).filter(|item| !item.is_empty()) {
        let (property, value) = declaration
            .split_once(':')
            .ok_or_else(|| anyhow::anyhow!("metadata.{} 的 x-css 声明格式不正确", key))?;
        let property = property.trim().to_ascii_lowercase();
        if value.trim().is_empty() {
            anyhow::bail!("metadata.{} 的 x-css 声明缺少值", key);
        }
        let property_body = property.trim_start_matches('-');
        if property_body.is_empty()
            || !property_body
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphabetic())
            || !property
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
        {
            anyhow::bail!("metadata.{} 的 x-css 属性名不正确", key);
        }
        if BLOCKED_PROPERTIES.contains(&property.as_str()) {
            anyhow::bail!(
                "metadata.{} 的 x-css 不允许使用布局属性 {}",
                key,
                property
            );
        }
    }
    Ok(())
}

/// 校验设置页提交的凭据 metadata schema。
pub fn validate_credential_metadata_schema(schema: &serde_json::Value) -> anyhow::Result<()> {
    let object = schema
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("metadata schema 必须是 JSON 对象"))?;
    if object.get("type").and_then(|v| v.as_str()) != Some("object") {
        anyhow::bail!("metadata schema 的 type 必须是 object");
    }
    if object.get("additionalProperties").and_then(|v| v.as_bool()) != Some(true) {
        anyhow::bail!("metadata schema 必须允许 additionalProperties");
    }
    let properties = object
        .get("properties")
        .and_then(|v| v.as_object())
        .ok_or_else(|| anyhow::anyhow!("metadata schema 缺少 properties 对象"))?;
    if properties.len() > 100 {
        anyhow::bail!("metadata schema 最多允许 100 个字段");
    }
    let type_field = properties
        .get("type")
        .and_then(|v| v.as_object())
        .ok_or_else(|| anyhow::anyhow!("metadata schema 必须包含 type 字段"))?;
    if type_field.get("type").and_then(|v| v.as_str()) != Some("string")
        || type_field.get("default").and_then(|v| v.as_str()) != Some("normal")
    {
        anyhow::bail!("metadata.type 必须是 string，默认值必须是 normal");
    }
    let type_values: Vec<&str> = type_field
        .get("oneOf")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("const").and_then(|v| v.as_str()))
        .collect();
    if type_values.len() != 2
        || !type_values.contains(&"normal")
        || !type_values.contains(&"boom")
    {
        anyhow::bail!("metadata.type 只能描述 normal 和 boom 两个可选值");
    }
    let sale_status_field = properties
        .get("saleStatus")
        .and_then(|v| v.as_object())
        .ok_or_else(|| anyhow::anyhow!("metadata schema 必须包含 saleStatus 字段"))?;
    if sale_status_field.get("type").and_then(|v| v.as_str()) != Some("string")
        || sale_status_field.get("default").and_then(|v| v.as_str()) != Some("not_for_sale")
    {
        anyhow::bail!("metadata.saleStatus 必须是 string，默认值必须是 not_for_sale");
    }
    let sale_status_values: Vec<&str> = sale_status_field
        .get("oneOf")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("const").and_then(|v| v.as_str()))
        .collect();
    if sale_status_values.len() != 3
        || !sale_status_values.contains(&"not_for_sale")
        || !sale_status_values.contains(&"for_sale")
        || !sale_status_values.contains(&"sold")
    {
        anyhow::bail!(
            "metadata.saleStatus 只能描述 not_for_sale、for_sale 和 sold 三个可选值"
        );
    }
    let sale_price_field = properties
        .get("salePrice")
        .and_then(|v| v.as_object())
        .ok_or_else(|| anyhow::anyhow!("metadata schema 必须包含 salePrice 字段"))?;
    if sale_price_field.get("type").and_then(|v| v.as_str()) != Some("number")
        || sale_price_field.get("minimum").and_then(|v| v.as_f64()) != Some(0.0)
        || sale_price_field.contains_key("default")
    {
        anyhow::bail!("metadata.salePrice 必须是无默认值且最小值为 0 的 number");
    }
    let required = object
        .get("required")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow::anyhow!("metadata schema 缺少 required 数组"))?;
    for key in ["type", "saleStatus"] {
        if !required.iter().any(|value| value.as_str() == Some(key)) {
            anyhow::bail!("metadata schema 的 required 必须包含 {}", key);
        }
    }
    if required
        .iter()
        .any(|value| value.as_str() == Some("salePrice"))
    {
        anyhow::bail!("metadata.salePrice 必须是可选字段");
    }
    for (key, field) in properties {
        validate_metadata_field_css(key, field)?;
        if key.trim().is_empty() || key.len() > 64 {
            anyhow::bail!("metadata 字段 key 不能为空且不能超过 64 字符");
        }
        let value_type = field.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if !matches!(value_type, "string" | "number" | "integer" | "boolean") {
            anyhow::bail!("metadata.{} 使用了不支持的值类型", key);
        }
        if field
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .is_none()
        {
            anyhow::bail!("metadata.{} 缺少显示名称 title", key);
        }
        let value_matches_type = |value: &serde_json::Value| match value_type {
            "string" => value.is_string(),
            "number" => value.is_number(),
            "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
            "boolean" => value.is_boolean(),
            _ => false,
        };
        if let Some(default) = field.get("default") {
            if !value_matches_type(default) {
                anyhow::bail!("metadata.{} 的默认值类型不正确", key);
            }
        }
        if let Some(options) = field.get("oneOf") {
            let options = options
                .as_array()
                .filter(|options| !options.is_empty() && options.len() <= 100)
                .ok_or_else(|| anyhow::anyhow!("metadata.{} 的 oneOf 必须是 1 到 100 项", key))?;
            let mut seen = std::collections::HashSet::new();
            for option in options {
                let constant = option
                    .get("const")
                    .ok_or_else(|| anyhow::anyhow!("metadata.{} 的枚举项缺少 const", key))?;
                if !value_matches_type(constant) {
                    anyhow::bail!("metadata.{} 的枚举值类型不正确", key);
                }
                if option
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|title| !title.is_empty())
                    .is_none()
                {
                    anyhow::bail!("metadata.{} 的枚举项缺少 title", key);
                }
                if !seen.insert(constant.to_string()) {
                    anyhow::bail!("metadata.{} 存在重复枚举值", key);
                }
            }
            if let Some(default) = field.get("default") {
                if !options.iter().any(|option| option.get("const") == Some(default)) {
                    anyhow::bail!("metadata.{} 的默认值不在 oneOf 中", key);
                }
            }
        }
    }
    Ok(())
}

/// 按当前 schema 校验 metadata 中已登记字段；额外字段由 additionalProperties 放行。
pub fn validate_credential_metadata(
    metadata: &CredentialMetadata,
    schema: &serde_json::Value,
) -> anyhow::Result<()> {
    validate_credential_metadata_schema(schema)?;
    let value = serde_json::to_value(metadata)?;
    let values = value.as_object().expect("CredentialMetadata 必须序列化为对象");
    let properties = schema["properties"]
        .as_object()
        .expect("schema 已完成 properties 校验");
    for key in schema["required"].as_array().into_iter().flatten() {
        if let Some(key) = key.as_str() {
            if !values.contains_key(key) {
                anyhow::bail!("metadata 缺少必填字段 {}", key);
            }
        }
    }
    for (key, field) in properties {
        let Some(actual) = values.get(key) else { continue };
        let valid_type = match field.get("type").and_then(|v| v.as_str()) {
            Some("string") => actual.is_string(),
            Some("number") => actual.is_number(),
            Some("integer") => actual.as_i64().is_some() || actual.as_u64().is_some(),
            Some("boolean") => actual.is_boolean(),
            _ => false,
        };
        if !valid_type {
            anyhow::bail!("metadata.{} 的值类型不符合 schema", key);
        }
        if let Some(minimum) = field.get("minimum").and_then(|value| value.as_f64()) {
            if actual
                .as_f64()
                .is_some_and(|value| value < minimum)
            {
                anyhow::bail!("metadata.{} 的值不能小于 {}", key, minimum);
            }
        }
        if let Some(options) = field.get("oneOf").and_then(|v| v.as_array()) {
            let matches = options
                .iter()
                .filter_map(|option| option.get("const"))
                .any(|expected| expected == actual);
            if !matches {
                anyhow::bail!("metadata.{} 的值不在 schema 可选项中", key);
            }
        }
    }
    Ok(())
}

/// Kiro OAuth 凭证
///
/// `Debug` 输出经过脱敏处理：access_token / refresh_token / client_secret /
/// kiro_api_key / proxy_password 等敏感字段只显示长度，不会泄露明文。
#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct KiroCredentials {
    /// 凭据唯一标识符（自增 ID）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,

    /// 访问令牌
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,

    /// 刷新令牌
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,

    /// Profile ARN
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_arn: Option<String>,

    /// 过期时间 (RFC3339 格式)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,

    /// 认证方式 (social / idc)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,

    /// 身份提供商（BuilderId / Enterprise / Github / Google / IAM_SSO）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,

    /// OIDC Client ID (IdC 认证需要)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,

    /// OIDC Client Secret (IdC 认证需要)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,

    /// SSO Start URL（Enterprise / IAM Identity Center 账号专用）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_url: Option<String>,

    /// 企业 SSO (external_idp, 如 Microsoft 365 / Entra ID / Azure AD) 的 OAuth2 Token 端点。
    ///
    /// 当 `auth_method == "external_idp"` 时，Token 通过 refresh_token grant 打到该端点刷新
    /// （public client，无 client_secret），而非 AWS SSO OIDC 端点。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_endpoint: Option<String>,

    /// 企业 SSO 的 OIDC Issuer URL（端点的发现来源，纯记录用途）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issuer_url: Option<String>,

    /// 企业 SSO 授予的 scopes（空格分隔）。刷新时作为 `scope` 参数回传，
    /// 其中的 `offline_access` 是拿到 refresh_token 的前提。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scopes: Option<String>,

    /// 凭据优先级（数字越小优先级越高，默认为 0）
    #[serde(default)]
    #[serde(skip_serializing_if = "is_zero")]
    pub priority: u32,

    /// 凭据负载因子（均衡模式下的调度权重，数值越大调度频次越高，默认为 10）
    #[serde(default = "default_load_factor")]
    #[serde(skip_serializing_if = "is_default_load_factor")]
    #[serde(alias = "weight", alias = "loadFactor")]
    pub load_factor: u32,

    /// 凭据级默认 Region，作为 auth_region 和 api_region 的共同回退
    /// 未配置时分别使用 config.json 的全局 Auth / API Region
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,

    /// 凭据级 Auth Region（用于 Token 刷新）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_region: Option<String>,

    /// 凭据级 API Region（用于 API 请求）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_region: Option<String>,

    /// 凭据级 Machine ID 配置（可选）
    /// 未配置时回退到 config.json 的 machineId；都未配置时由 refreshToken 派生
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,

    /// 用户邮箱（从 Anthropic API 获取）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,

    /// 订阅等级（KIRO PRO+ / KIRO FREE 等）
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(default)]
    pub subscription_title: Option<String>,

    /// 凭据级代理 URL（可选）
    /// 支持 http/https/socks5 协议
    /// 特殊值 "direct" 表示显式不使用代理（即使全局配置了代理）
    /// 未配置时回退到全局代理配置
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_url: Option<String>,

    /// 凭据级代理认证用户名（可选）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_username: Option<String>,

    /// 凭据级代理认证密码（可选）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_password: Option<String>,

    /// 当前 `proxy_url` 是否由代理自动轮换写入。
    ///
    /// 仅在代理不可用触发自动轮换时置位：轮换到其它代理或回退直连都会标记，
    /// 便于池内恢复出可用代理后把凭据改回代理。用户手动改代理会清除该标记，
    /// 此后自动轮换不再覆盖该凭据的手动配置，直到其代理再次被判定不可用。
    #[serde(default, skip_serializing_if = "is_false")]
    pub proxy_auto_assigned: bool,

    #[serde(default, skip_serializing_if = "is_false")]
    pub proxy_temporary_direct: bool,

    /// 凭据是否被禁用（默认为 false）
    #[serde(default)]
    pub disabled: bool,

    /// 禁用原因。与 `disabled` 一起持久化，避免重启后把自动禁用误判为手动禁用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,

    /// 最近一次因额度耗尽被标记为 `QuotaExceeded` 的时间（RFC3339）。
    /// 用于跨重启判定其耗尽所属计费周期以及余额快照是否为禁用后采样。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_exceeded_at: Option<String>,

    /// 当前凭据连续执行自愈的轮数。成功调用后清零。
    #[serde(default, skip_serializing_if = "is_zero")]
    pub self_heal_consecutive_rounds: u32,

    /// 当前凭据累计被自愈恢复的次数，仅用于观测。
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub self_heal_total_count: u64,

    /// 最近一次自愈时间（RFC3339）。用于让冷却窗口跨进程重启生效。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_self_heal_at: Option<String>,

    /// 触发当前连续自愈轮次的模型。`None` 表示 MCP/无模型请求。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_heal_model: Option<String>,

    /// Kiro API Key（headless 模式）
    /// 格式: ksk_xxxxxxxx
    /// 设置后直接作为 Bearer Token 使用，无需 refreshToken
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kiro_api_key: Option<String>,

    /// 端点名称（可选）
    ///
    /// 决定该凭据走哪套 Kiro API。未配置时回退到 `config.defaultEndpoint`（默认 "ide"）。
    /// 端点名必须在启动时注册的端点 registry 中存在。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,

    /// 账号所属分组（可属于多个分组）
    ///
    /// 客户端 Key 绑定某个分组后，用该 Key 发起的请求只会调度到 groups 包含该分组名的账号。
    /// 空数组表示该账号不属于任何分组（仅未绑定分组的 Key / master apiKey 可使用）。
    #[serde(default)]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,

    /// 账号来源渠道（纯备注）
    ///
    /// 标记该账号的购买来源/渠道，便于运营追踪。不参与调度、导出或筛选。
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_channel: Option<String>,

    /// 凭据扩展元数据。旧配置缺失时自动补为 `{ "type": "normal" }`。
    #[serde(default)]
    pub metadata: CredentialMetadata,

    /// 凭据添加（创建）时间（RFC3339 格式）
    ///
    /// 由 `add_credential` 在首次入库时写入，此后随凭据一起持久化。
    /// 旧配置文件缺失该字段时为 `None`，前端展示为"未知"。
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
}

/// 判断是否为零（用于跳过序列化）
fn is_zero(value: &u32) -> bool {
    *value == 0
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn default_load_factor() -> u32 {
    10
}

fn is_default_load_factor(value: &u32) -> bool {
    *value == 10 || *value == 0
}

/// 仅显示长度，不暴露明文。例如 `Some(42 chars)` 或 `None`。
fn fmt_redacted(value: &Option<String>) -> String {
    match value {
        Some(s) if !s.is_empty() => format!("Some({} chars)", s.chars().count()),
        Some(_) => "Some(<empty>)".to_string(),
        None => "None".to_string(),
    }
}

impl std::fmt::Debug for KiroCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 单独脱敏所有可能含密钥/Token 的字段，其他元数据正常打印
        f.debug_struct("KiroCredentials")
            .field("id", &self.id)
            .field("access_token", &fmt_redacted(&self.access_token))
            .field("refresh_token", &fmt_redacted(&self.refresh_token))
            .field("profile_arn", &self.profile_arn)
            .field("expires_at", &self.expires_at)
            .field("auth_method", &self.auth_method)
            .field("provider", &self.provider)
            .field("client_id", &fmt_redacted(&self.client_id))
            .field("client_secret", &fmt_redacted(&self.client_secret))
            .field("start_url", &self.start_url)
            .field("token_endpoint", &self.token_endpoint)
            .field("issuer_url", &self.issuer_url)
            .field("scopes", &self.scopes)
            .field("priority", &self.priority)
            .field("region", &self.region)
            .field("auth_region", &self.auth_region)
            .field("api_region", &self.api_region)
            .field("machine_id", &fmt_redacted(&self.machine_id))
            .field("email", &self.email)
            .field("subscription_title", &self.subscription_title)
            .field("proxy_url", &self.proxy_url)
            .field("proxy_username", &self.proxy_username)
            .field("proxy_password", &fmt_redacted(&self.proxy_password))
            .field("proxy_auto_assigned", &self.proxy_auto_assigned)
            .field("disabled", &self.disabled)
            .field("disabled_reason", &self.disabled_reason)
            .field("quota_exceeded_at", &self.quota_exceeded_at)
            .field(
                "self_heal_consecutive_rounds",
                &self.self_heal_consecutive_rounds,
            )
            .field("self_heal_total_count", &self.self_heal_total_count)
            .field("last_self_heal_at", &self.last_self_heal_at)
            .field("self_heal_model", &self.self_heal_model)
            .field("kiro_api_key", &fmt_redacted(&self.kiro_api_key))
            .field("endpoint", &self.endpoint)
            .field("groups", &self.groups)
            .field("source_channel", &self.source_channel)
            .field("metadata", &self.metadata)
            .field("created_at", &self.created_at)
            .finish()
    }
}

/// 企业 SSO (external_idp) 的 auth_method 别名。凭据来源多样（Kiro 导出、Azure 门户、
/// 手工），统一归一到规范值 `external_idp`。
const EXTERNAL_IDP_ALIASES: &[&str] = &[
    "external_idp",
    "azuread",
    "azure",
    "entra",
    "entra-id",
    "microsoft",
    "m365",
    "office365",
    "external",
];

pub(crate) fn canonicalize_auth_method_value(value: &str) -> &str {
    if value.eq_ignore_ascii_case("builder-id") || value.eq_ignore_ascii_case("iam") {
        "idc"
    } else if value.eq_ignore_ascii_case("api_key") || value.eq_ignore_ascii_case("apikey") {
        "api_key"
    } else if EXTERNAL_IDP_ALIASES
        .iter()
        .any(|a| value.eq_ignore_ascii_case(a))
    {
        "external_idp"
    } else {
        value
    }
}

/// 导入路径的 auth_method 归一化。
///
/// 在别名规范化之外，额外做一步推断：若显式声明的方式不是企业 SSO，但携带了
/// `tokenEndpoint`（social/idc 均无此字段），则判定为 `external_idp`。这样即便粘贴的
/// JSON 未写 authMethod，只要带 tokenEndpoint 就能被正确识别。
pub(crate) fn normalize_import_auth_method(raw: &str, token_endpoint: Option<&str>) -> String {
    let canonical = canonicalize_auth_method_value(raw.trim());
    if canonical.eq_ignore_ascii_case("external_idp") {
        return "external_idp".to_string();
    }
    if token_endpoint.is_some_and(|e| !e.trim().is_empty()) {
        return "external_idp".to_string();
    }
    canonical.to_string()
}

/// 企业 SSO IdP 端点允许列表（后缀锚定）。
///
/// `tokenEndpoint` 是外发 refreshToken 的目标，属新的信任边界；导入的凭据可能来自不可信
/// 来源（如共享账号包），若指向内网/攻击者控制的主机会导致 refreshToken 泄露。故限制到
/// 已知企业 IdP 主机（Microsoft Entra / Azure AD、Okta）。前导点锚定到真实子域边界，
/// `evil-microsoftonline.com` 无法命中。新增其它 IdP 时扩展此列表。
pub const ALLOWED_EXTERNAL_IDP_SUFFIXES: &[&str] = &[
    ".microsoftonline.com",
    ".microsoftonline.us",
    ".microsoftonline.cn",
    ".okta.com",
    ".oktapreview.com",
    ".okta-emea.com",
];

/// 返回外部 IdP URL 所属的允许家族（`"microsoft"` / `"okta"`），同时执行完整的安全校验。
///
/// 要求：可解析、必须 https、host 非 IP 字面量、host 命中 [`ALLOWED_EXTERNAL_IDP_SUFFIXES`]。
/// OIDC discovery 会额外比对 issuer 与 discovered endpoint 属于同一家族，防止跨 IdP 重定向。
pub fn external_idp_endpoint_family(raw_url: &str) -> Result<&'static str, String> {
    let url =
        reqwest::Url::parse(raw_url.trim()).map_err(|e| format!("IdP 端点 URL 无法解析: {}", e))?;

    if !url.scheme().eq_ignore_ascii_case("https") {
        return Err("IdP 端点 URL 必须为 https".to_string());
    }

    let host = match url.host_str() {
        Some(h) if !h.is_empty() => h.to_ascii_lowercase(),
        _ => return Err("IdP 端点 URL 缺少 host".to_string()),
    };

    // 拒绝 IP 字面量（含 IPv6，url 的 host_str 对 IPv6 返回不带方括号的形式）
    if host.parse::<std::net::IpAddr>().is_ok() {
        return Err("IdP 端点 host 不能是 IP 字面量".to_string());
    }

    if let Some(suffix) = ALLOWED_EXTERNAL_IDP_SUFFIXES
        .iter()
        .find(|suffix| host.ends_with(*suffix))
    {
        if suffix.contains("microsoftonline") {
            Ok("microsoft")
        } else {
            Ok("okta")
        }
    } else {
        Err(format!("IdP 端点 host {:?} 不在允许列表内", host))
    }
}

/// 校验企业 SSO IdP 端点 URL 是否可安全外发。
///
/// 要求：可解析、必须 https、host 非 IP 字面量、host 命中 [`ALLOWED_EXTERNAL_IDP_SUFFIXES`]。
/// 用于 Token 刷新（外发 refreshToken 前）、导入校验与 OIDC discovery 三处，防 SSRF / 凭据外泄。
pub fn validate_external_idp_endpoint(raw_url: &str) -> Result<(), String> {
    external_idp_endpoint_family(raw_url).map(|_| ())
}

/// 凭据配置（支持单对象或数组格式）
///
/// 自动识别配置文件格式：
/// - 单对象格式（旧格式，向后兼容）
/// - 数组格式（新格式，支持多凭据）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CredentialsConfig {
    /// 单个凭据（旧格式）
    Single(KiroCredentials),
    /// 多凭据数组（新格式）
    Multiple(Vec<KiroCredentials>),
}

impl CredentialsConfig {
    /// 从文件加载凭据配置
    ///
    /// - 如果文件不存在，返回空数组
    /// - 如果文件内容为空，返回空数组
    /// - 支持单对象或数组格式
    pub fn load<P: AsRef<Path>>(path: P) -> anyhow::Result<Self> {
        let path = path.as_ref();

        // 文件不存在时返回空数组
        if !path.exists() {
            return Ok(CredentialsConfig::Multiple(vec![]));
        }

        let content = fs::read_to_string(path)?;

        // 文件为空时返回空数组
        if content.trim().is_empty() {
            return Ok(CredentialsConfig::Multiple(vec![]));
        }

        let config = serde_json::from_str(&content)?;
        Ok(config)
    }

    /// 转换为按优先级排序的凭据列表
    pub fn into_sorted_credentials(self) -> Vec<KiroCredentials> {
        match self {
            CredentialsConfig::Single(mut cred) => {
                cred.canonicalize_auth_method();
                vec![cred]
            }
            CredentialsConfig::Multiple(mut creds) => {
                // 与运行时调度保持一致：优先级越小越靠前，同优先级按 ID 升序。
                // 没有 ID 的旧格式凭据保持在已有 ID 之后，后续由管理器统一分配。
                creds.sort_by_key(|c| (c.priority, c.id.unwrap_or(u64::MAX)));
                for cred in &mut creds {
                    cred.canonicalize_auth_method();
                }
                creds
            }
        }
    }

    /// 判断是否为多凭据格式（数组格式）
    pub fn is_multiple(&self) -> bool {
        matches!(self, CredentialsConfig::Multiple(_))
    }
}

impl KiroCredentials {
    /// 特殊值：显式不使用代理
    pub const PROXY_DIRECT: &'static str = "direct";

    /// 获取默认凭证文件路径
    pub fn default_credentials_path() -> &'static str {
        "credentials.json"
    }

    /// 获取有效的负载因子（默认 10，最小为 1）
    pub fn effective_load_factor(&self) -> u32 {
        if self.load_factor == 0 {
            10
        } else {
            self.load_factor
        }
    }

    /// 获取有效的 Auth Region（用于 Token 刷新）
    /// 优先级：凭据.auth_region > 凭据.region > config.auth_region > config.region
    pub fn effective_auth_region<'a>(&'a self, config: &'a Config) -> &'a str {
        self.auth_region
            .as_deref()
            .or(self.region.as_deref())
            .unwrap_or(config.effective_auth_region())
    }

    /// 获取真实 profileArn 中声明的 Region。
    ///
    /// Enterprise / IdC 的数据面请求必须访问与 profile 所属 Region 一致的端点；
    /// profileArn 缺失、为 BuilderID 占位符或格式异常时不参与 Region 推断。
    fn profile_arn_region(&self) -> Option<&str> {
        let arn = self.effective_profile_arn()?;
        let mut parts = arn.split(':');
        let (Some("arn"), Some(partition), Some(service), Some(region), Some(account), Some(resource)) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return None;
        };

        if parts.next().is_some()
            || partition.is_empty()
            || service != "codewhisperer"
            || region.is_empty()
            || account.is_empty()
            || !resource.starts_with("profile/")
            || resource.len() == "profile/".len()
        {
            return None;
        }

        Some(region)
    }

    /// 获取有效的 API Region（用于 API 请求）
    /// 优先级：显式凭据.api_region > 真实 profileArn Region > 凭据.region >
    /// config.api_region > config.region
    pub fn effective_api_region<'a>(&'a self, config: &'a Config) -> &'a str {
        self.api_region
            .as_deref()
            .or_else(|| self.profile_arn_region())
            .or(self.region.as_deref())
            .unwrap_or(config.effective_api_region())
    }

    /// 获取有效的代理配置
    /// 优先级：凭据代理 > 全局代理 > 无代理
    /// 特殊值 "direct" 表示显式不使用代理（即使全局配置了代理）
    pub fn effective_proxy(&self, global_proxy: Option<&ProxyConfig>) -> Option<ProxyConfig> {
        if self.proxy_temporary_direct {
            return None;
        }
        self.configured_proxy(global_proxy)
    }

    pub fn configured_proxy(&self, global_proxy: Option<&ProxyConfig>) -> Option<ProxyConfig> {
        match self.proxy_url.as_deref() {
            Some(url) if url.eq_ignore_ascii_case(Self::PROXY_DIRECT) => None,
            Some(url) if url.trim().is_empty() => global_proxy.cloned(),
            Some(url) => {
                let mut proxy = ProxyConfig::new(url);
                if let (Some(username), Some(password)) =
                    (&self.proxy_username, &self.proxy_password)
                {
                    proxy = proxy.with_auth(username, password);
                }
                Some(proxy)
            }
            None => global_proxy.cloned(),
        }
    }

    /// 判断凭据是否显式配置为直连（`proxy_url == "direct"`）。
    pub fn is_explicit_direct(&self) -> bool {
        self.proxy_url
            .as_deref()
            .map(|url| url.eq_ignore_ascii_case(Self::PROXY_DIRECT))
            .unwrap_or(false)
    }

    pub fn canonicalize_auth_method(&mut self) {
        let auth_method = match &self.auth_method {
            Some(m) => m,
            None => return,
        };

        let canonical = canonicalize_auth_method_value(auth_method);
        if canonical != auth_method {
            self.auth_method = Some(canonical.to_string());
        }
    }

    pub fn fill_default_profile_arn(&mut self) -> bool {
        if self.profile_arn.is_some() || self.is_api_key_credential() {
            return false;
        }

        self.profile_arn = Some(self.default_profile_arn().to_string());
        true
    }

    /// 是否为 Social 登录（Github / Google）。
    fn is_social_login(&self) -> bool {
        self.auth_method
            .as_deref()
            .map(|m| m.eq_ignore_ascii_case("social"))
            .unwrap_or(false)
            || self
                .provider
                .as_deref()
                .map(|p| p.eq_ignore_ascii_case("github") || p.eq_ignore_ascii_case("google"))
                .unwrap_or(false)
    }

    /// 凭据缺少显式 profileArn 时应使用的默认 ARN：
    /// Social 登录用共享 Social ARN，其余（BuilderID 等）用 BuilderID 占位符。
    fn default_profile_arn(&self) -> &'static str {
        if self.is_social_login() {
            SOCIAL_PROFILE_ARN
        } else {
            BUILDER_ID_PROFILE_ARN
        }
    }

    /// 检查是否为 API Key 凭据
    ///
    /// API Key 凭据直接使用 kiro_api_key 作为 Bearer Token，无需 refreshToken
    pub fn is_api_key_credential(&self) -> bool {
        self.kiro_api_key.is_some()
            || self
                .auth_method
                .as_deref()
                .map(|m| m.eq_ignore_ascii_case("api_key") || m.eq_ignore_ascii_case("apikey"))
                .unwrap_or(false)
    }

    /// 是否为企业 SSO (external_idp) 凭据。
    ///
    /// 容忍未规范化的别名（azuread/entra/... ），统一按规范值判断。
    pub fn is_external_idp_credential(&self) -> bool {
        self.auth_method
            .as_deref()
            .map(|m| canonicalize_auth_method_value(m).eq_ignore_ascii_case("external_idp"))
            .unwrap_or(false)
    }

    /// 返回该凭据在 CodeWhisperer 调用上应携带的 `tokentype` 头值（无则 None）。
    ///
    /// - API Key 凭据 → `"API_KEY"`
    /// - 企业 SSO 凭据 → `"EXTERNAL_IDP"`（缺此头上游会静默返回空 profile 列表并拒绝数据面调用）
    /// - social / idc → None
    pub fn token_type_header(&self) -> Option<&'static str> {
        if self.is_api_key_credential() {
            Some("API_KEY")
        } else if self.is_external_idp_credential() {
            Some("EXTERNAL_IDP")
        } else {
            None
        }
    }

    /// 返回「可发送给上游」的真实 profileArn（跳过 BuilderID 占位符）。
    ///
    /// - 真实 ARN（含 Social 共享 ARN）→ 原样返回；
    /// - [`BUILDER_ID_PROFILE_ARN`] 占位符 → 返回 `None`（非流式/头部类调用不应发送
    ///   BuilderID 占位符；流式请求请使用 [`Self::streaming_profile_arn`]）。
    pub fn effective_profile_arn(&self) -> Option<&str> {
        match self.profile_arn.as_deref() {
            Some(arn) if !is_placeholder_profile_arn(arn) => Some(arn),
            _ => None,
        }
    }

    /// 返回流式聊天端点（`generateAssistantResponse` / `SendMessageStreaming`）
    /// 应发送的 profileArn。
    ///
    /// 新版上游对流式端点强制要求 `profileArn`，缺失会返回
    /// `400 {"message":"profileArn is required for this request."}`。Enterprise/IdC
    /// 账号的真实 ARN 会先由 `resolve_profile_arn_for` 回填；纯 BuilderID 账号没有
    /// 可解析的真实 profile，按官方 IDE 行为发送 BuilderID 占位符。
    ///
    /// - 已有显式 profileArn（真实 ARN / Social ARN / BuilderID 占位符）→ 原样返回；
    /// - 尚未填充 → 按登录方式推断默认 ARN（Social → Social ARN，其余 → BuilderID）；
    /// - API Key 凭据无 profileArn 概念 → 返回 `None`。
    pub fn streaming_profile_arn(&self) -> Option<String> {
        if self.is_api_key_credential() {
            return None;
        }
        Some(
            self.profile_arn
                .clone()
                .unwrap_or_else(|| self.default_profile_arn().to_string()),
        )
    }
}

/// 判断给定 profileArn 是否为 BuilderID 占位符（非真实可用的 profile）。
pub fn is_placeholder_profile_arn(arn: &str) -> bool {
    arn == BUILDER_ID_PROFILE_ARN
}

#[cfg(test)]
impl KiroCredentials {
    fn from_json(json_string: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json_string)
    }

    fn to_pretty_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::config::Config;

    #[test]
    fn test_from_json() {
        let json = r#"{
            "accessToken": "test_token",
            "refreshToken": "test_refresh",
            "profileArn": "arn:aws:test",
            "expiresAt": "2024-01-01T00:00:00Z",
            "authMethod": "social"
        }"#;

        let creds = KiroCredentials::from_json(json).unwrap();
        assert_eq!(creds.access_token, Some("test_token".to_string()));
        assert_eq!(creds.refresh_token, Some("test_refresh".to_string()));
        assert_eq!(creds.profile_arn, Some("arn:aws:test".to_string()));
        assert_eq!(creds.expires_at, Some("2024-01-01T00:00:00Z".to_string()));
        assert_eq!(creds.auth_method, Some("social".to_string()));
    }

    #[test]
    fn test_metadata_defaults_to_normal_for_legacy_credentials() {
        let creds = KiroCredentials::from_json(r#"{ "refreshToken": "legacy" }"#).unwrap();

        assert_eq!(creds.metadata.kind, CredentialType::Normal);
        assert_eq!(creds.metadata.sale_status, CredentialSaleStatus::NotForSale);
        assert!(creds.metadata.extra.is_empty());
        let serialized = creds.to_pretty_json().unwrap();
        assert!(serialized.contains("\"type\": \"normal\""));
        assert!(serialized.contains("\"saleStatus\": \"not_for_sale\""));
    }

    #[test]
    fn test_metadata_boom_and_extension_fields_roundtrip() {
        let json = r#"{
            "refreshToken": "test",
            "metadata": {
                "type": "boom",
                "saleStatus": "for_sale",
                "supplier": "vendor-a",
                "labels": ["risk", "manual"]
            }
        }"#;

        let creds = KiroCredentials::from_json(json).unwrap();
        assert_eq!(creds.metadata.kind, CredentialType::Boom);
        assert_eq!(creds.metadata.sale_status, CredentialSaleStatus::ForSale);
        assert_eq!(
            creds.metadata.extra.get("supplier"),
            Some(&serde_json::Value::String("vendor-a".to_string()))
        );

        let serialized = creds.to_pretty_json().unwrap();
        let reparsed = KiroCredentials::from_json(&serialized).unwrap();
        assert_eq!(reparsed.metadata, creds.metadata);
    }

    #[test]
    fn test_metadata_rejects_unknown_credential_type() {
        let result = KiroCredentials::from_json(
            r#"{ "refreshToken": "test", "metadata": { "type": "other" } }"#,
        );

        assert!(result.is_err());
    }

    #[test]
    fn test_metadata_rejects_unknown_sale_status() {
        let result = KiroCredentials::from_json(
            r#"{ "refreshToken": "test", "metadata": { "type": "normal", "saleStatus": "unknown" } }"#,
        );

        assert!(result.is_err());
    }

    #[test]
    fn test_metadata_schema_describes_type_and_allows_extensions() {
        let schema = credential_metadata_schema();

        assert_eq!(schema["properties"]["type"]["default"], "normal");
        assert_eq!(schema["properties"]["type"]["oneOf"][1]["const"], "boom");
        assert_eq!(
            schema["properties"]["saleStatus"]["default"],
            "not_for_sale"
        );
        assert_eq!(
            schema["properties"]["saleStatus"]["oneOf"][1]["const"],
            "for_sale"
        );
        assert_eq!(schema["properties"]["salePrice"]["type"], "number");
        assert_eq!(schema["properties"]["salePrice"]["minimum"], 0);
        assert_eq!(schema["additionalProperties"], true);
    }

    #[test]
    fn test_old_metadata_schema_is_normalized_without_losing_extensions() {
        let mut schema = credential_metadata_schema();
        schema["properties"]
            .as_object_mut()
            .unwrap()
            .remove("saleStatus");
        schema["properties"]
            .as_object_mut()
            .unwrap()
            .remove("salePrice");
        schema["required"] = serde_json::json!(["type"]);
        schema["properties"]["supplier"] = serde_json::json!({
            "title": "供应商",
            "type": "string",
            "x-css": "color: #b45309"
        });

        let normalized = normalize_credential_metadata_schema(schema);

        assert_eq!(
            normalized["properties"]["saleStatus"]["default"],
            "not_for_sale"
        );
        assert_eq!(normalized["properties"]["salePrice"]["minimum"], 0);
        assert_eq!(
            normalized["properties"]["supplier"]["x-css"],
            "color: #b45309"
        );
        assert!(normalized["required"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "saleStatus"));
        assert!(validate_credential_metadata_schema(&normalized).is_ok());
    }

    #[test]
    fn test_metadata_schema_validates_safe_custom_css() {
        let mut schema = credential_metadata_schema();
        schema["properties"]["type"]["x-css"] =
            serde_json::json!("color: #b45309; background-color: #fffbeb; font-weight: 600");
        assert!(validate_credential_metadata_schema(&schema).is_ok());

        schema["properties"]["type"]["x-css"] =
            serde_json::json!("background-image: url(https://example.com/track)");
        assert!(validate_credential_metadata_schema(&schema).is_err());

        schema["properties"]["type"]["x-css"] = serde_json::json!("position: fixed");
        assert!(validate_credential_metadata_schema(&schema).is_err());
    }

    #[test]
    fn test_metadata_values_are_validated_by_schema() {
        let mut metadata = CredentialMetadata::default();
        metadata.extra.insert("score".to_string(), serde_json::json!(3));
        let mut schema = credential_metadata_schema();
        schema["properties"]["score"] = serde_json::json!({
            "title": "评分",
            "type": "integer"
        });
        assert!(validate_credential_metadata(&metadata, &schema).is_ok());

        metadata.extra.insert("score".to_string(), serde_json::json!("3"));
        assert!(validate_credential_metadata(&metadata, &schema).is_err());

        metadata.extra.remove("score");
        metadata
            .extra
            .insert("salePrice".to_string(), serde_json::json!(-0.01));
        assert!(validate_credential_metadata(&metadata, &schema).is_err());
    }

    #[test]
    fn test_from_json_with_unknown_keys() {
        let json = r#"{
            "accessToken": "test_token",
            "unknownField": "should be ignored"
        }"#;

        let creds = KiroCredentials::from_json(json).unwrap();
        assert_eq!(creds.access_token, Some("test_token".to_string()));
    }

    #[test]
    fn test_to_json() {
        let creds = KiroCredentials {
            id: None,
            access_token: Some("token".to_string()),
            refresh_token: None,
            profile_arn: None,
            expires_at: None,
            auth_method: Some("social".to_string()),
            provider: None,
            client_id: None,
            client_secret: None,
            start_url: None,
            token_endpoint: None,
            issuer_url: None,
            scopes: None,
            priority: 0,
            load_factor: 10,
            region: None,
            auth_region: None,
            api_region: None,
            machine_id: None,
            email: None,
            subscription_title: None,
            proxy_url: None,
            proxy_username: None,
            proxy_password: None,
            proxy_auto_assigned: false,
            proxy_temporary_direct: false,
            disabled: false,
            disabled_reason: None,
            quota_exceeded_at: None,
            self_heal_consecutive_rounds: 0,
            self_heal_total_count: 0,
            last_self_heal_at: None,
            self_heal_model: None,
            kiro_api_key: None,
            endpoint: None,
            groups: vec![],
            source_channel: None,
            metadata: CredentialMetadata::default(),
            created_at: None,
        };

        let json = creds.to_pretty_json().unwrap();
        assert!(json.contains("accessToken"));
        assert!(json.contains("authMethod"));
        assert!(!json.contains("refreshToken"));
        // priority 为 0 时不序列化
        assert!(!json.contains("priority"));
        assert!(json.contains("\"type\": \"normal\""));
    }

    #[test]
    fn test_self_heal_runtime_state_roundtrip() {
        let credentials = KiroCredentials {
            disabled: true,
            disabled_reason: Some("TooManyFailures".to_string()),
            self_heal_consecutive_rounds: 3,
            self_heal_total_count: 8,
            last_self_heal_at: Some("2026-07-29T00:00:00Z".to_string()),
            self_heal_model: Some("claude-sonnet-4.8".to_string()),
            ..KiroCredentials::default()
        };

        let json = credentials.to_pretty_json().unwrap();
        let parsed = KiroCredentials::from_json(&json).unwrap();
        assert!(parsed.disabled);
        assert_eq!(parsed.disabled_reason.as_deref(), Some("TooManyFailures"));
        assert_eq!(parsed.self_heal_consecutive_rounds, 3);
        assert_eq!(parsed.self_heal_total_count, 8);
        assert_eq!(
            parsed.last_self_heal_at.as_deref(),
            Some("2026-07-29T00:00:00Z")
        );
        assert_eq!(parsed.self_heal_model.as_deref(), Some("claude-sonnet-4.8"));
    }

    #[test]
    fn test_default_credentials_path() {
        assert_eq!(
            KiroCredentials::default_credentials_path(),
            "credentials.json"
        );
    }

    #[test]
    fn test_is_placeholder_profile_arn() {
        assert!(is_placeholder_profile_arn(BUILDER_ID_PROFILE_ARN));
        assert!(!is_placeholder_profile_arn(SOCIAL_PROFILE_ARN));
        assert!(!is_placeholder_profile_arn(
            "arn:aws:codewhisperer:us-east-1:123456789012:profile/REAL123"
        ));
    }

    #[test]
    fn test_effective_profile_arn_skips_placeholder() {
        // BuilderID 占位符 → None（不发送给上游）
        let mut cred = KiroCredentials::default();
        cred.profile_arn = Some(BUILDER_ID_PROFILE_ARN.to_string());
        assert_eq!(cred.effective_profile_arn(), None);

        // Social 共享 ARN → 原样返回
        cred.profile_arn = Some(SOCIAL_PROFILE_ARN.to_string());
        assert_eq!(cred.effective_profile_arn(), Some(SOCIAL_PROFILE_ARN));

        // 真实 Enterprise ARN → 原样返回
        let real = "arn:aws:codewhisperer:us-east-1:123456789012:profile/REAL123";
        cred.profile_arn = Some(real.to_string());
        assert_eq!(cred.effective_profile_arn(), Some(real));

        // 无 ARN → None
        cred.profile_arn = None;
        assert_eq!(cred.effective_profile_arn(), None);
    }

    #[test]
    fn test_effective_api_region_prefers_real_profile_arn_region() {
        let cred: KiroCredentials = serde_json::from_str(
            r#"{
                "region": "eu-west-1",
                "profileArn": "arn:aws:codewhisperer:us-east-1:123456789012:profile/REAL123"
            }"#,
        )
        .unwrap();
        let config = Config::default();

        assert_eq!(cred.effective_api_region(&config), "us-east-1");
    }

    #[test]
    fn test_effective_api_region_ignores_malformed_profile_arn() {
        for profile_arn in [
            "arn:aws:other-service:us-east-1:123456789012:profile/REAL123",
            "arn:aws:codewhisperer:us-east-1:123456789012:resource/REAL123",
            "arn:aws:codewhisperer::123456789012:profile/REAL123",
            "arn:aws:codewhisperer:us-east-1:123456789012:profile/",
        ] {
            let cred: KiroCredentials = serde_json::from_value(serde_json::json!({
                "region": "eu-west-1",
                "profileArn": profile_arn,
            }))
            .unwrap();

            assert_eq!(cred.effective_api_region(&Config::default()), "eu-west-1");
        }
    }

    #[test]
    fn test_streaming_profile_arn_includes_placeholder() {
        // 流式端点：显式 BuilderID 占位符原样发送，缺失会被上游以 400 拒绝
        let mut cred = KiroCredentials::default();
        cred.profile_arn = Some(BUILDER_ID_PROFILE_ARN.to_string());
        assert_eq!(
            cred.streaming_profile_arn().as_deref(),
            Some(BUILDER_ID_PROFILE_ARN)
        );

        // 真实 ARN 原样发送
        let real = "arn:aws:codewhisperer:us-east-1:123456789012:profile/REAL123";
        cred.profile_arn = Some(real.to_string());
        assert_eq!(cred.streaming_profile_arn().as_deref(), Some(real));

        // 未填充 + 非 social（BuilderID 账号）→ 回退 BuilderID 占位符
        let mut builder = KiroCredentials::default();
        builder.profile_arn = None;
        builder.refresh_token = Some("r".to_string());
        assert_eq!(
            builder.streaming_profile_arn().as_deref(),
            Some(BUILDER_ID_PROFILE_ARN)
        );

        // 未填充 + social → 回退 Social 共享 ARN（非占位符，原样发送）
        let mut social = KiroCredentials::default();
        social.profile_arn = None;
        social.auth_method = Some("social".to_string());
        assert_eq!(
            social.streaming_profile_arn().as_deref(),
            Some(SOCIAL_PROFILE_ARN)
        );

        // API Key 凭据无 profileArn 概念 → None
        let mut api = KiroCredentials::default();
        api.kiro_api_key = Some("ksk_xxx".to_string());
        assert_eq!(api.streaming_profile_arn(), None);
    }

    #[test]
    fn test_priority_default() {
        let json = r#"{"refreshToken": "test"}"#;
        let creds = KiroCredentials::from_json(json).unwrap();
        assert_eq!(creds.priority, 0);
    }

    #[test]
    fn test_priority_explicit() {
        let json = r#"{"refreshToken": "test", "priority": 5}"#;
        let creds = KiroCredentials::from_json(json).unwrap();
        assert_eq!(creds.priority, 5);
    }

    #[test]
    fn test_credentials_config_single() {
        let json = r#"{"refreshToken": "test", "expiresAt": "2025-12-31T00:00:00Z"}"#;
        let config: CredentialsConfig = serde_json::from_str(json).unwrap();
        assert!(matches!(config, CredentialsConfig::Single(_)));
    }

    #[test]
    fn test_credentials_config_multiple() {
        let json = r#"[
            {"refreshToken": "test1", "priority": 1},
            {"refreshToken": "test2", "priority": 0}
        ]"#;
        let config: CredentialsConfig = serde_json::from_str(json).unwrap();
        assert!(matches!(config, CredentialsConfig::Multiple(_)));
        assert_eq!(config.into_sorted_credentials().len(), 2);
    }

    #[test]
    fn test_credentials_config_priority_sorting() {
        let json = r#"[
            {"refreshToken": "t1", "priority": 2},
            {"refreshToken": "t2", "priority": 0},
            {"refreshToken": "t3", "priority": 1}
        ]"#;
        let config: CredentialsConfig = serde_json::from_str(json).unwrap();
        let list = config.into_sorted_credentials();

        // 验证按优先级排序
        assert_eq!(list[0].refresh_token, Some("t2".to_string())); // priority 0
        assert_eq!(list[1].refresh_token, Some("t3".to_string())); // priority 1
        assert_eq!(list[2].refresh_token, Some("t1".to_string())); // priority 2
    }

    #[test]
    fn test_credentials_config_equal_priority_sorting_uses_id() {
        let json = r#"[
            {"id": 3, "refreshToken": "t3", "priority": 0},
            {"id": 1, "refreshToken": "t1", "priority": 0},
            {"id": 2, "refreshToken": "t2", "priority": 0}
        ]"#;
        let config: CredentialsConfig = serde_json::from_str(json).unwrap();
        let list = config.into_sorted_credentials();

        assert_eq!(
            list.iter()
                .filter_map(|credential| credential.id)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
    }

    // ============ Region 字段测试 ============

    #[test]
    fn test_region_field_parsing() {
        // 测试解析包含 region 字段的 JSON
        let json = r#"{
            "refreshToken": "test_refresh",
            "region": "us-east-1"
        }"#;

        let creds = KiroCredentials::from_json(json).unwrap();
        assert_eq!(creds.refresh_token, Some("test_refresh".to_string()));
        assert_eq!(creds.region, Some("us-east-1".to_string()));
    }

    #[test]
    fn test_region_field_missing_backward_compat() {
        // 测试向后兼容：不包含 region 字段的旧格式 JSON
        let json = r#"{
            "refreshToken": "test_refresh",
            "authMethod": "social"
        }"#;

        let creds = KiroCredentials::from_json(json).unwrap();
        assert_eq!(creds.refresh_token, Some("test_refresh".to_string()));
        assert_eq!(creds.region, None);
    }

    #[test]
    fn test_region_field_serialization() {
        let creds = KiroCredentials {
            id: None,
            access_token: None,
            refresh_token: Some("test".to_string()),
            profile_arn: None,
            expires_at: None,
            auth_method: None,
            provider: None,
            client_id: None,
            client_secret: None,
            start_url: None,
            token_endpoint: None,
            issuer_url: None,
            scopes: None,
            priority: 0,
            load_factor: 10,
            region: Some("eu-west-1".to_string()),
            auth_region: None,
            api_region: None,
            machine_id: None,
            email: None,
            subscription_title: None,
            proxy_url: None,
            proxy_username: None,
            proxy_password: None,
            proxy_auto_assigned: false,
            proxy_temporary_direct: false,
            disabled: false,
            disabled_reason: None,
            quota_exceeded_at: None,
            self_heal_consecutive_rounds: 0,
            self_heal_total_count: 0,
            last_self_heal_at: None,
            self_heal_model: None,
            kiro_api_key: None,
            endpoint: None,
            groups: vec![],
            source_channel: None,
            metadata: CredentialMetadata::default(),
            created_at: None,
        };

        let json = creds.to_pretty_json().unwrap();
        assert!(json.contains("region"));
        assert!(json.contains("eu-west-1"));
    }

    #[test]
    fn test_region_field_none_not_serialized() {
        let creds = KiroCredentials {
            id: None,
            access_token: None,
            refresh_token: Some("test".to_string()),
            profile_arn: None,
            expires_at: None,
            auth_method: None,
            provider: None,
            client_id: None,
            client_secret: None,
            start_url: None,
            token_endpoint: None,
            issuer_url: None,
            scopes: None,
            priority: 0,
            load_factor: 10,
            region: None,
            auth_region: None,
            api_region: None,
            machine_id: None,
            email: None,
            subscription_title: None,
            proxy_url: None,
            proxy_username: None,
            proxy_password: None,
            proxy_auto_assigned: false,
            proxy_temporary_direct: false,
            disabled: false,
            disabled_reason: None,
            quota_exceeded_at: None,
            self_heal_consecutive_rounds: 0,
            self_heal_total_count: 0,
            last_self_heal_at: None,
            self_heal_model: None,
            kiro_api_key: None,
            endpoint: None,
            groups: vec![],
            source_channel: None,
            metadata: CredentialMetadata::default(),
            created_at: None,
        };

        let json = creds.to_pretty_json().unwrap();
        assert!(!json.contains("region"));
    }

    // ============ MachineId 字段测试 ============

    #[test]
    fn test_machine_id_field_parsing() {
        let machine_id = "a".repeat(64);
        let json = format!(
            r#"{{
                "refreshToken": "test_refresh",
                "machineId": "{machine_id}"
            }}"#
        );

        let creds = KiroCredentials::from_json(&json).unwrap();
        assert_eq!(creds.refresh_token, Some("test_refresh".to_string()));
        assert_eq!(creds.machine_id, Some(machine_id));
    }

    #[test]
    fn test_machine_id_field_serialization() {
        let mut creds = KiroCredentials::default();
        creds.refresh_token = Some("test".to_string());
        creds.machine_id = Some("b".repeat(64));

        let json = creds.to_pretty_json().unwrap();
        assert!(json.contains("machineId"));
    }

    #[test]
    fn test_machine_id_field_none_not_serialized() {
        let mut creds = KiroCredentials::default();
        creds.refresh_token = Some("test".to_string());
        creds.machine_id = None;

        let json = creds.to_pretty_json().unwrap();
        assert!(!json.contains("machineId"));
    }

    #[test]
    fn test_multiple_credentials_with_different_regions() {
        // 测试多凭据场景下不同凭据使用各自的 region
        let json = r#"[
            {"refreshToken": "t1", "region": "us-east-1"},
            {"refreshToken": "t2", "region": "eu-west-1"},
            {"refreshToken": "t3"}
        ]"#;

        let config: CredentialsConfig = serde_json::from_str(json).unwrap();
        let list = config.into_sorted_credentials();

        assert_eq!(list[0].region, Some("us-east-1".to_string()));
        assert_eq!(list[1].region, Some("eu-west-1".to_string()));
        assert_eq!(list[2].region, None);
    }

    #[test]
    fn test_region_field_with_all_fields() {
        // 测试包含所有字段的完整 JSON
        let json = r#"{
            "id": 1,
            "accessToken": "access",
            "refreshToken": "refresh",
            "profileArn": "arn:aws:test",
            "expiresAt": "2025-12-31T00:00:00Z",
            "authMethod": "idc",
            "clientId": "client123",
            "clientSecret": "secret456",
            "priority": 5,
            "region": "ap-northeast-1"
        }"#;

        let creds = KiroCredentials::from_json(json).unwrap();
        assert_eq!(creds.id, Some(1));
        assert_eq!(creds.access_token, Some("access".to_string()));
        assert_eq!(creds.refresh_token, Some("refresh".to_string()));
        assert_eq!(creds.profile_arn, Some("arn:aws:test".to_string()));
        assert_eq!(creds.expires_at, Some("2025-12-31T00:00:00Z".to_string()));
        assert_eq!(creds.auth_method, Some("idc".to_string()));
        assert_eq!(creds.client_id, Some("client123".to_string()));
        assert_eq!(creds.client_secret, Some("secret456".to_string()));
        assert_eq!(creds.priority, 5);
        assert_eq!(creds.region, Some("ap-northeast-1".to_string()));
    }

    #[test]
    fn test_region_roundtrip() {
        // 测试序列化和反序列化的往返一致性
        let original = KiroCredentials {
            id: Some(42),
            access_token: Some("token".to_string()),
            refresh_token: Some("refresh".to_string()),
            profile_arn: None,
            expires_at: None,
            auth_method: Some("social".to_string()),
            provider: None,
            client_id: None,
            client_secret: None,
            start_url: None,
            token_endpoint: None,
            issuer_url: None,
            scopes: None,
            priority: 3,
            load_factor: 10,
            region: Some("us-west-2".to_string()),
            auth_region: None,
            api_region: None,
            machine_id: Some("c".repeat(64)),
            email: None,
            subscription_title: None,
            proxy_url: None,
            proxy_username: None,
            proxy_password: None,
            proxy_auto_assigned: false,
            proxy_temporary_direct: false,
            disabled: false,
            disabled_reason: None,
            quota_exceeded_at: None,
            self_heal_consecutive_rounds: 0,
            self_heal_total_count: 0,
            last_self_heal_at: None,
            self_heal_model: None,
            kiro_api_key: None,
            endpoint: None,
            groups: vec![],
            source_channel: None,
            metadata: CredentialMetadata::default(),
            created_at: None,
        };

        let json = original.to_pretty_json().unwrap();
        let parsed = KiroCredentials::from_json(&json).unwrap();

        assert_eq!(parsed.id, original.id);
        assert_eq!(parsed.access_token, original.access_token);
        assert_eq!(parsed.refresh_token, original.refresh_token);
        assert_eq!(parsed.priority, original.priority);
        assert_eq!(parsed.region, original.region);
        assert_eq!(parsed.machine_id, original.machine_id);
    }

    // ============ auth_region / api_region 字段测试 ============

    #[test]
    fn test_auth_region_field_parsing() {
        let json = r#"{
            "refreshToken": "test_refresh",
            "authRegion": "eu-central-1"
        }"#;
        let creds = KiroCredentials::from_json(json).unwrap();
        assert_eq!(creds.auth_region, Some("eu-central-1".to_string()));
        assert_eq!(creds.api_region, None);
    }

    #[test]
    fn test_api_region_field_parsing() {
        let json = r#"{
            "refreshToken": "test_refresh",
            "apiRegion": "ap-southeast-1"
        }"#;
        let creds = KiroCredentials::from_json(json).unwrap();
        assert_eq!(creds.api_region, Some("ap-southeast-1".to_string()));
        assert_eq!(creds.auth_region, None);
    }

    #[test]
    fn test_auth_api_region_serialization() {
        let mut creds = KiroCredentials::default();
        creds.refresh_token = Some("test".to_string());
        creds.auth_region = Some("eu-west-1".to_string());
        creds.api_region = Some("us-west-2".to_string());

        let json = creds.to_pretty_json().unwrap();
        assert!(json.contains("authRegion"));
        assert!(json.contains("eu-west-1"));
        assert!(json.contains("apiRegion"));
        assert!(json.contains("us-west-2"));
    }

    #[test]
    fn test_auth_api_region_none_not_serialized() {
        let mut creds = KiroCredentials::default();
        creds.refresh_token = Some("test".to_string());
        creds.auth_region = None;
        creds.api_region = None;

        let json = creds.to_pretty_json().unwrap();
        assert!(!json.contains("authRegion"));
        assert!(!json.contains("apiRegion"));
    }

    #[test]
    fn test_auth_api_region_roundtrip() {
        let mut original = KiroCredentials::default();
        original.refresh_token = Some("refresh".to_string());
        original.region = Some("us-east-1".to_string());
        original.auth_region = Some("eu-west-1".to_string());
        original.api_region = Some("ap-northeast-1".to_string());

        let json = original.to_pretty_json().unwrap();
        let parsed = KiroCredentials::from_json(&json).unwrap();

        assert_eq!(parsed.region, original.region);
        assert_eq!(parsed.auth_region, original.auth_region);
        assert_eq!(parsed.api_region, original.api_region);
    }

    #[test]
    fn test_backward_compat_no_auth_api_region() {
        // 旧格式 JSON 不包含 authRegion/apiRegion，应正常解析
        let json = r#"{
            "refreshToken": "test_refresh",
            "region": "us-east-1"
        }"#;
        let creds = KiroCredentials::from_json(json).unwrap();
        assert_eq!(creds.region, Some("us-east-1".to_string()));
        assert_eq!(creds.auth_region, None);
        assert_eq!(creds.api_region, None);
    }

    // ============ effective_auth_region / effective_api_region 优先级测试 ============

    #[test]
    fn test_effective_auth_region_credential_auth_region_highest() {
        // 凭据.auth_region > 凭据.region > config.auth_region > config.region
        let mut config = Config::default();
        config.region = "config-region".to_string();
        config.auth_region = Some("config-auth-region".to_string());

        let mut creds = KiroCredentials::default();
        creds.region = Some("cred-region".to_string());
        creds.auth_region = Some("cred-auth-region".to_string());

        assert_eq!(creds.effective_auth_region(&config), "cred-auth-region");
    }

    #[test]
    fn test_effective_auth_region_fallback_to_credential_region() {
        let mut config = Config::default();
        config.region = "config-region".to_string();
        config.auth_region = Some("config-auth-region".to_string());

        let mut creds = KiroCredentials::default();
        creds.region = Some("cred-region".to_string());
        // auth_region 未设置

        assert_eq!(creds.effective_auth_region(&config), "cred-region");
    }

    #[test]
    fn test_effective_auth_region_fallback_to_config_auth_region() {
        let mut config = Config::default();
        config.region = "config-region".to_string();
        config.auth_region = Some("config-auth-region".to_string());

        let creds = KiroCredentials::default();
        // auth_region 和 region 均未设置

        assert_eq!(creds.effective_auth_region(&config), "config-auth-region");
    }

    #[test]
    fn test_effective_auth_region_fallback_to_config_region() {
        let mut config = Config::default();
        config.region = "config-region".to_string();
        // config.auth_region 未设置

        let creds = KiroCredentials::default();

        assert_eq!(creds.effective_auth_region(&config), "config-region");
    }

    #[test]
    fn test_effective_api_region_credential_api_region_highest() {
        // 凭据.api_region > 凭据.region > config.api_region > config.region
        let mut config = Config::default();
        config.region = "config-region".to_string();
        config.api_region = Some("config-api-region".to_string());

        let mut creds = KiroCredentials::default();
        creds.region = Some("cred-region".to_string());
        creds.api_region = Some("cred-api-region".to_string());

        assert_eq!(creds.effective_api_region(&config), "cred-api-region");
    }

    #[test]
    fn test_effective_api_region_fallback_to_config_api_region() {
        let mut config = Config::default();
        config.region = "config-region".to_string();
        config.api_region = Some("config-api-region".to_string());

        let creds = KiroCredentials::default();

        assert_eq!(creds.effective_api_region(&config), "config-api-region");
    }

    #[test]
    fn test_effective_api_region_fallback_to_config_region() {
        let mut config = Config::default();
        config.region = "config-region".to_string();

        let creds = KiroCredentials::default();

        assert_eq!(creds.effective_api_region(&config), "config-region");
    }

    #[test]
    fn test_effective_api_region_fallback_to_credential_region() {
        let mut config = Config::default();
        config.region = "config-region".to_string();
        config.api_region = Some("config-api-region".to_string());

        let mut creds = KiroCredentials::default();
        creds.region = Some("cred-region".to_string());

        assert_eq!(creds.effective_api_region(&config), "cred-region");
    }

    #[test]
    fn test_effective_api_region_does_not_use_auth_region() {
        let mut config = Config::default();
        config.auth_region = Some("config-auth-region".to_string());
        let creds = KiroCredentials {
            auth_region: Some("cred-auth-region".to_string()),
            ..KiroCredentials::default()
        };

        assert_eq!(creds.effective_auth_region(&config), "cred-auth-region");
        assert_eq!(creds.effective_api_region(&config), "us-east-1");
    }

    #[test]
    fn test_auth_and_api_region_independent() {
        // auth_region 和 api_region 互不影响
        let mut config = Config::default();
        config.region = "default".to_string();

        let mut creds = KiroCredentials::default();
        creds.auth_region = Some("auth-only".to_string());
        creds.api_region = Some("api-only".to_string());

        assert_eq!(creds.effective_auth_region(&config), "auth-only");
        assert_eq!(creds.effective_api_region(&config), "api-only");
    }

    // ============ 凭据级代理优先级测试 ============

    #[test]
    fn test_effective_proxy_credential_overrides_global() {
        let global = ProxyConfig::new("http://global:8080");
        let mut creds = KiroCredentials::default();
        creds.proxy_url = Some("socks5://cred:1080".to_string());

        let result = creds.effective_proxy(Some(&global));
        assert_eq!(result, Some(ProxyConfig::new("socks5://cred:1080")));
    }

    #[test]
    fn test_effective_proxy_credential_with_auth() {
        let global = ProxyConfig::new("http://global:8080");
        let mut creds = KiroCredentials::default();
        creds.proxy_url = Some("http://proxy:3128".to_string());
        creds.proxy_username = Some("user".to_string());
        creds.proxy_password = Some("pass".to_string());

        let result = creds.effective_proxy(Some(&global));
        let expected = ProxyConfig::new("http://proxy:3128").with_auth("user", "pass");
        assert_eq!(result, Some(expected));
    }

    #[test]
    fn test_effective_proxy_direct_bypasses_global() {
        let global = ProxyConfig::new("http://global:8080");
        let mut creds = KiroCredentials::default();
        creds.proxy_url = Some("direct".to_string());

        let result = creds.effective_proxy(Some(&global));
        assert_eq!(result, None);
    }

    #[test]
    fn test_effective_proxy_direct_case_insensitive() {
        let global = ProxyConfig::new("http://global:8080");
        let mut creds = KiroCredentials::default();
        creds.proxy_url = Some("DIRECT".to_string());

        let result = creds.effective_proxy(Some(&global));
        assert_eq!(result, None);
    }

    #[test]
    fn test_effective_proxy_fallback_to_global() {
        let global = ProxyConfig::new("http://global:8080");
        let creds = KiroCredentials::default();

        let result = creds.effective_proxy(Some(&global));
        assert_eq!(result, Some(ProxyConfig::new("http://global:8080")));
    }

    #[test]
    fn test_effective_proxy_none_when_no_proxy() {
        let creds = KiroCredentials::default();
        let result = creds.effective_proxy(None);
        assert_eq!(result, None);
    }

    // ============ 企业 SSO (external_idp) 测试 ============

    #[test]
    fn test_canonicalize_external_idp_aliases() {
        for alias in [
            "external_idp",
            "AzureAD",
            "azure",
            "Entra",
            "entra-id",
            "microsoft",
            "M365",
            "office365",
            "external",
        ] {
            assert_eq!(
                canonicalize_auth_method_value(alias),
                "external_idp",
                "别名 {:?} 应规范化为 external_idp",
                alias
            );
        }
        // 不误伤其它方式
        assert_eq!(canonicalize_auth_method_value("social"), "social");
        assert_eq!(canonicalize_auth_method_value("builder-id"), "idc");
        assert_eq!(canonicalize_auth_method_value("apikey"), "api_key");
    }

    #[test]
    fn test_normalize_import_auth_method_inference() {
        // 显式别名 → external_idp
        assert_eq!(
            normalize_import_auth_method("azuread", None),
            "external_idp"
        );
        // 带 tokenEndpoint 但未声明（默认 social）→ 推断 external_idp
        assert_eq!(
            normalize_import_auth_method(
                "social",
                Some("https://login.microsoftonline.com/t/oauth2/v2.0/token")
            ),
            "external_idp"
        );
        // 空 tokenEndpoint 不触发推断
        assert_eq!(
            normalize_import_auth_method("social", Some("   ")),
            "social"
        );
        assert_eq!(normalize_import_auth_method("social", None), "social");
        // idc 保持
        assert_eq!(normalize_import_auth_method("idc", None), "idc");
    }

    #[test]
    fn test_validate_external_idp_endpoint() {
        // 合法 Microsoft 主机
        assert!(
            validate_external_idp_endpoint(
                "https://login.microsoftonline.com/tenant/oauth2/v2.0/token"
            )
            .is_ok()
        );
        assert!(validate_external_idp_endpoint("https://login.microsoftonline.us/t/token").is_ok());
        // 非 https 拒绝
        assert!(validate_external_idp_endpoint("http://login.microsoftonline.com/t").is_err());
        // IP 字面量拒绝
        assert!(validate_external_idp_endpoint("https://127.0.0.1/token").is_err());
        assert!(validate_external_idp_endpoint("https://[::1]/token").is_err());
        // 允许列表外拒绝
        assert!(validate_external_idp_endpoint("https://evil.example.com/token").is_err());
        // 前导点锚定：evil-microsoftonline.com 不应命中
        assert!(validate_external_idp_endpoint("https://evil-microsoftonline.com/token").is_err());
        // 裸域（无子域）不应命中 .microsoftonline.com 后缀
        assert!(validate_external_idp_endpoint("https://microsoftonline.com/token").is_err());
    }

    #[test]
    fn test_is_external_idp_and_token_type_header() {
        let mut cred = KiroCredentials {
            auth_method: Some("azuread".to_string()), // 别名也应识别
            ..Default::default()
        };
        assert!(cred.is_external_idp_credential());
        assert_eq!(cred.token_type_header(), Some("EXTERNAL_IDP"));

        cred.auth_method = Some("social".to_string());
        assert!(!cred.is_external_idp_credential());
        assert_eq!(cred.token_type_header(), None);

        cred.auth_method = Some("api_key".to_string());
        assert_eq!(cred.token_type_header(), Some("API_KEY"));
    }

    #[test]
    fn test_external_idp_credentials_serde_roundtrip() {
        let json = r#"{
            "authMethod": "external_idp",
            "refreshToken": "rt",
            "clientId": "fa6d79bf-xxxx",
            "tokenEndpoint": "https://login.microsoftonline.com/t/oauth2/v2.0/token",
            "issuerUrl": "https://login.microsoftonline.com/t/v2.0",
            "scopes": "openid profile offline_access",
            "region": "eu-central-1"
        }"#;
        let cred = KiroCredentials::from_json(json).unwrap();
        assert_eq!(cred.auth_method.as_deref(), Some("external_idp"));
        assert_eq!(
            cred.token_endpoint.as_deref(),
            Some("https://login.microsoftonline.com/t/oauth2/v2.0/token")
        );
        assert_eq!(
            cred.scopes.as_deref(),
            Some("openid profile offline_access")
        );

        // 序列化后应保留新字段（camelCase）
        let serialized = cred.to_pretty_json().unwrap();
        assert!(serialized.contains("\"tokenEndpoint\""));
        assert!(serialized.contains("\"issuerUrl\""));
        assert!(serialized.contains("\"scopes\""));

        // 空字段不应出现在序列化结果中
        let empty = KiroCredentials::default();
        let empty_json = empty.to_pretty_json().unwrap();
        assert!(!empty_json.contains("tokenEndpoint"));
    }
}
