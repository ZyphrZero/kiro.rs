//! 可用模型查询数据模型
//!
//! 包含 ListAvailableModels API 的响应类型定义。
//!
//! 上游接口：`GET https://q.{api_region}.amazonaws.com/ListAvailableModels?origin=AI_EDITOR`
//! 返回该凭据（按订阅等级）当前真实可用的模型列表。

use serde::Deserialize;

/// ListAvailableModels API 响应
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListAvailableModelsResponse {
    /// 可用模型列表
    #[serde(default, deserialize_with = "super::null_vec")]
    pub models: Vec<UpstreamModel>,
}

/// 单个上游模型
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamModel {
    /// 模型 ID（如 "claude-sonnet-4.5"）
    pub model_id: String,

    /// 模型展示名（可能不存在）
    #[serde(default)]
    pub model_name: Option<String>,

    /// 模型描述（可能不存在）
    #[serde(default)]
    pub description: Option<String>,

    /// Token 限额信息（可能不存在）
    #[serde(default)]
    pub token_limits: Option<TokenLimits>,

    /// 计费倍率（上游 `rateMultiplier`，可能不存在）
    #[serde(default)]
    pub rate_multiplier: Option<f64>,

    /// 计费单位（上游 `rateUnit`，如 "Credit"，可能不存在）
    #[serde(default)]
    pub rate_unit: Option<String>,

    /// 模型请求字段 JSON Schema（上游 `additionalModelRequestFieldsSchema`）。
    ///
    /// 仅用于提取 `output_config.effort` 的可选档位，见 [`UpstreamModel::supported_efforts`]。
    #[serde(default)]
    pub additional_model_request_fields_schema: Option<serde_json::Value>,
}

impl UpstreamModel {
    /// 上游声明该模型接受的 `output_config.effort` 档位，保持上游给出的顺序。
    ///
    /// Schema 缺失或没有声明 effort 枚举（如 `auto`、GPT 系列）时返回空。
    pub fn supported_efforts(&self) -> Vec<String> {
        self.additional_model_request_fields_schema
            .as_ref()
            .and_then(|schema| {
                schema
                    .pointer("/properties/output_config/properties/effort/enum")
                    .and_then(|value| value.as_array())
            })
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// 模型 Token 限额
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenLimits {
    /// 最大输入 Token 数
    #[serde(default)]
    pub max_input_tokens: Option<i64>,

    /// 最大输出 Token 数。部分上游响应不提供该字段。
    #[serde(default)]
    pub max_output_tokens: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_deserialize_full_response() {
        let json = r#"{
            "models": [
                {
                    "modelId": "claude-sonnet-4.5",
                    "modelName": "Claude Sonnet 4.5",
                    "description": "balanced model",
                    "tokenLimits": {
                        "maxInputTokens": 200000,
                        "maxOutputTokens": 64000
                    }
                },
                {
                    "modelId": "claude-opus-4.6"
                }
            ]
        }"#;
        let resp: ListAvailableModelsResponse = serde_json::from_str(json).unwrap();
        assert_eq!(resp.models.len(), 2);

        let first = &resp.models[0];
        assert_eq!(first.model_id, "claude-sonnet-4.5");
        assert_eq!(first.model_name.as_deref(), Some("Claude Sonnet 4.5"));
        assert_eq!(
            first.token_limits.as_ref().unwrap().max_input_tokens,
            Some(200000)
        );
        assert_eq!(
            first.token_limits.as_ref().unwrap().max_output_tokens,
            Some(64000)
        );

        // 仅 modelId 的最小对象：其余字段缺省为 None
        let second = &resp.models[1];
        assert_eq!(second.model_id, "claude-opus-4.6");
        assert!(second.model_name.is_none());
        assert!(second.token_limits.is_none());
    }

    #[test]
    fn test_deserialize_empty_models() {
        let resp: ListAvailableModelsResponse =
            serde_json::from_str(r#"{"models":[]}"#).unwrap();
        assert!(resp.models.is_empty());
    }

    #[test]
    fn test_deserialize_missing_models_field() {
        // 缺少 models 字段时回退为空数组
        let resp: ListAvailableModelsResponse = serde_json::from_str(r#"{}"#).unwrap();
        assert!(resp.models.is_empty());
    }

    #[test]
    fn test_deserialize_rate_and_effort_schema() {
        let json = r#"{
            "models": [
                {
                    "modelId": "claude-sonnet-5.5",
                    "rateMultiplier": 1.3,
                    "rateUnit": "Credit",
                    "additionalModelRequestFieldsSchema": {
                        "type": "object",
                        "properties": {
                            "output_config": {
                                "type": "object",
                                "properties": {
                                    "effort": {
                                        "type": "string",
                                        "enum": ["low", "medium", "high", "xhigh", "max"]
                                    }
                                }
                            }
                        }
                    }
                },
                {
                    "modelId": "auto",
                    "rateMultiplier": 1.0,
                    "rateUnit": "Credit",
                    "additionalModelRequestFieldsSchema": null
                },
                { "modelId": "plain" }
            ]
        }"#;
        let resp: ListAvailableModelsResponse = serde_json::from_str(json).unwrap();

        let sonnet = &resp.models[0];
        assert_eq!(sonnet.rate_multiplier, Some(1.3));
        assert_eq!(sonnet.rate_unit.as_deref(), Some("Credit"));
        assert_eq!(
            sonnet.supported_efforts(),
            vec!["low", "medium", "high", "xhigh", "max"]
        );

        // schema 为 null：有倍率、无 effort
        let auto = &resp.models[1];
        assert_eq!(auto.rate_multiplier, Some(1.0));
        assert!(auto.supported_efforts().is_empty());

        // 全部缺省
        let plain = &resp.models[2];
        assert!(plain.rate_multiplier.is_none());
        assert!(plain.rate_unit.is_none());
        assert!(plain.supported_efforts().is_empty());
    }

    #[test]
    fn test_schema_without_effort_enum_yields_no_efforts() {
        // schema 存在但没有 effort 枚举（结构不符预期时不应 panic）
        let json = r#"{"models":[{"modelId":"x","additionalModelRequestFieldsSchema":{"type":"object","properties":{"thinking":{}}}}]}"#;
        let resp: ListAvailableModelsResponse = serde_json::from_str(json).unwrap();
        assert!(resp.models[0].supported_efforts().is_empty());
    }
}
