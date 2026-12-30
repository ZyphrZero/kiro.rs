//! Anthropic API Handler 函数

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::time::Instant;

use crate::admin::client_keys::SharedClientKeyManager;
use crate::admin::trace_db::{
    SharedTraceStore, TraceAttempt, TraceKeySource, TraceRecord, TraceRoute, TraceSink, outcome,
    usage_source,
};
use crate::admin::usage_stats::{SharedAggregator, SharedRecorder, UsageRecord};
use crate::kiro::error::NoAvailableCredentialsError;
use crate::kiro::model::available_models::{TokenLimits, UpstreamModel};
use crate::kiro::model::events::{Event, TokenUsage};
use crate::kiro::model::requests::kiro::KiroRequest;
use crate::kiro::parser::decoder::EventStreamDecoder;
use crate::kiro::token_manager::ModelDiscoveryError;
use crate::token;
use anyhow::Error;
use axum::{
    Json as JsonExtractor,
    body::Body,
    extract::{Extension, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Json, Response},
};
use bytes::Bytes;
use chrono::Utc;
use futures::{Stream, StreamExt, stream};
use serde_json::json;
use std::time::Duration;
use tokio::time::interval;
use uuid::Uuid;

use super::converter::{ConversionError, convert_request_with_mode, get_context_window_size};
use super::middleware::{AppState, KeyContext};
use super::stream::{SseEvent, StreamContext};
use super::structured_rewrite::{
    StructuredCollector, append_schema_instruction, inject_system_instruction,
    rewrite_message_json, split_initial_events,
};
use super::types::{
    CountTokensRequest, CountTokensResponse, ErrorResponse, MessagesRequest, Model, ModelsResponse,
    OutputConfig, Thinking,
};
use super::websearch;

/// 请求结束时记录用量的钩子
///
/// 在 handler 入口构造，调用 [`Self::record`] 时把当次请求的 input/output token、
/// 命中的上游凭据 ID、状态写入：
/// - `usage_log.YYYY-MM-DD.jsonl`（持久化历史）
/// - 内存聚合器（仪表盘趋势）
/// - 客户端 Key 计数（按 Key 累计）
#[derive(Clone)]
pub(crate) struct UsageRecordHook {
    pub recorder: Option<SharedRecorder>,
    pub aggregator: Option<SharedAggregator>,
    pub client_keys: Option<SharedClientKeyManager>,
    pub key_id: u64,
    pub model: String,
    pub started_at: Instant,
    pub count_call: bool,
}

impl UsageRecordHook {
    pub fn from_state(state: &AppState, key_id: u64, model: String) -> Self {
        Self {
            recorder: state.usage_recorder.clone(),
            aggregator: state.usage_aggregator.clone(),
            client_keys: state.client_keys.clone(),
            key_id,
            model,
            started_at: Instant::now(),
            count_call: true,
        }
    }

    pub fn record(
        &self,
        credential_id: u64,
        input_tokens: i32,
        output_tokens: i32,
        cache_creation_tokens: i32,
        cache_read_tokens: i32,
        credits: f64,
        status: &str,
    ) {
        let rec = UsageRecord {
            ts: Utc::now().to_rfc3339(),
            key_id: self.key_id,
            credential_id,
            model: self.model.clone(),
            input_tokens: input_tokens.max(0) as u64,
            output_tokens: output_tokens.max(0) as u64,
            cache_creation_tokens: cache_creation_tokens.max(0) as u64,
            cache_read_tokens: cache_read_tokens.max(0) as u64,
            credits: if credits.is_finite() && credits > 0.0 {
                credits
            } else {
                0.0
            },
            duration_ms: self.started_at.elapsed().as_millis() as u64,
            status: status.to_string(),
        };
        if let Some(r) = &self.recorder {
            r.record(&rec);
        }
        if let Some(a) = &self.aggregator {
            a.ingest(&rec);
        }
        if status == "success" {
            if let Some(m) = &self.client_keys {
                m.record_usage(&rec, self.count_call);
            }
        }
    }
}

/// 单次请求的链路追踪器
///
/// 在 handler 入口构造，作为 [`TraceSink`] 传入 provider；provider 在重试循环里
/// 每跳调用 [`on_attempt`](TraceSink::on_attempt) 累积一条 [`TraceAttempt`]。
/// 请求结束时调用 [`Self::finalize`] 组装 [`TraceRecord`] 并写入 SQLite。
///
/// `store` 为 None（未启用 Admin / trace）时所有方法都是空操作，零开销。
pub(crate) struct RequestTracer {
    store: Option<SharedTraceStore>,
    trace_id: String,
    ts: String,
    key_id: u64,
    key_source: TraceKeySource,
    client_ip: Option<String>,
    model: String,
    is_stream: bool,
    started_at: Instant,
    /// 首个上游 chunk 到达时刻（仅流式标记；取第一次）
    first_token_at: parking_lot::Mutex<Option<Instant>>,
    attempts: parking_lot::Mutex<Vec<TraceAttempt>>,
    /// 首次选号的路由决策。web_search 一条 trace 内多次 provider 调用，
    /// 「是否沿用了上一轮账号」只看第一次。
    route: parking_lot::Mutex<Option<TraceRoute>>,
    /// 客户端原始思考配置（规范化前）
    client_effort: parking_lot::Mutex<Option<String>>,
    /// 实际发给上游的思考控制
    upstream_effort: parking_lot::Mutex<Option<String>>,
    /// 上游实际返回的思考形式与字符数
    returned_thinking: parking_lot::Mutex<Option<(&'static str, u64)>>,
    /// 最终终止原因（end_turn / tool_use / refusal / max_tokens 等）
    stop_reason: parking_lot::Mutex<Option<String>>,
    /// 若触发了拒答自动回退或会话粘性回退，记录实际执行请求的回退目标模型
    fallback_model: parking_lot::Mutex<Option<String>>,
    /// 上游内容过滤拒答的原始说明（如 `CYBER: ...` / `CONTENT_FILTERED` / `sticky_session_fallback`）
    refusal_detail: parking_lot::Mutex<Option<String>>,
    /// 是否已落库。[`finalize`](Self::finalize) 首次进入即置位，保证同一条 trace
    /// 只写一行；[`Drop`] 兜底时据此判断「本请求从未正常收尾」。
    finalized: std::sync::atomic::AtomicBool,
    /// provider 成功返回 `reqwest::Response`，即已收到上游 HTTP 响应头。
    /// 不能用「尚未 finalize」代替这个状态：下游可能在读取 body 前取消。
    upstream_headers_received: std::sync::atomic::AtomicBool,
}

/// usage 三项的来源，落到 trace 行便于区分「上游真值」与「本地估算」。
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) enum UsageSource {
    /// 错误早退等无用量场景
    #[default]
    Unknown,
    /// 上游 metadataEvent.tokenUsage
    Provider,
    /// 本地 CacheMeter 按断点估算
    Simulated,
    /// 无断点 / 计量关闭
    None,
}

impl UsageSource {
    fn as_db(self) -> Option<&'static str> {
        match self {
            Self::Unknown => Option::None,
            Self::Provider => Some(usage_source::PROVIDER),
            Self::Simulated => Some(usage_source::SIMULATED),
            Self::None => Some(usage_source::NONE),
        }
    }

    /// 由「上游是否给了精确用量」与「本地模拟是否覆盖到前缀」推断来源。
    pub fn resolve(has_provider_usage: bool, cache_usage: &super::cache_metering::CacheUsage) -> Self {
        if has_provider_usage {
            Self::Provider
        } else if cache_usage.cache_covered_est > 0 {
            Self::Simulated
        } else {
            Self::None
        }
    }
}

/// 本次请求的用量快照（落入 trace 行，与 usage_log 同源）
#[derive(Clone, Copy, Default)]
pub(crate) struct TraceUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub credits: f64,
    pub source: UsageSource,
}

impl TraceUsage {
    /// 错误早退等无用量场景
    pub fn zero() -> Self {
        Self::default()
    }
}

struct RequestTraceOptions {
    key_ctx: KeyContext,
    model: String,
    is_stream: bool,
    started_at: Instant,
}

impl RequestTracer {
    fn new(state: &AppState, options: RequestTraceOptions) -> Self {
        Self {
            store: state.trace_store.clone(),
            trace_id: Uuid::new_v4().to_string(),
            ts: Utc::now().to_rfc3339(),
            key_id: options.key_ctx.key_id,
            key_source: options.key_ctx.key_source,
            client_ip: options.key_ctx.client_ip,
            model: options.model,
            is_stream: options.is_stream,
            started_at: options.started_at,
            first_token_at: parking_lot::Mutex::new(None),
            attempts: parking_lot::Mutex::new(Vec::new()),
            route: parking_lot::Mutex::new(None),
            client_effort: parking_lot::Mutex::new(None),
            upstream_effort: parking_lot::Mutex::new(None),
            returned_thinking: parking_lot::Mutex::new(None),
            stop_reason: parking_lot::Mutex::new(None),
            fallback_model: parking_lot::Mutex::new(None),
            refusal_detail: parking_lot::Mutex::new(None),
            finalized: std::sync::atomic::AtomicBool::new(false),
            upstream_headers_received: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// 记录客户端原始思考配置与实际下发给上游的思考控制。
    pub(crate) fn set_thinking_request(&self, client: String, upstream: String) {
        *self.client_effort.lock() = Some(client);
        *self.upstream_effort.lock() = Some(upstream);
    }

    /// 仅更新实际下发给上游的思考控制（用于触发拒答自动回退后同步目标模型的下发配置）。
    pub(crate) fn set_upstream_effort(&self, upstream: String) {
        *self.upstream_effort.lock() = Some(upstream);
    }

    /// 清空已记录的上游思考控制（用于 web_search 循环触发拒答回退重跑前重置）。
    pub(crate) fn clear_upstream_effort(&self) {
        *self.upstream_effort.lock() = None;
    }

    /// 仅记录客户端原始思考配置（用于 web_search 多轮循环在首轮转换前设置）。
    pub(crate) fn set_client_effort(&self, client: String) {
        *self.client_effort.lock() = Some(client);
    }

    /// 仅在尚未设置时记录实际下发给上游的思考控制（多轮循环取首轮）。
    pub(crate) fn set_upstream_effort_if_unset(&self, upstream: String) {
        let mut slot = self.upstream_effort.lock();
        if slot.is_none() {
            *slot = Some(upstream);
        }
    }

    /// 记录上游实际返回的思考形式与字符数。
    pub(crate) fn set_returned_thinking(&self, mode: &'static str, chars: u64) {
        *self.returned_thinking.lock() = Some((mode, chars));
    }

    /// 记录最终终止原因（stop_reason）。
    pub(crate) fn set_stop_reason(&self, reason: impl Into<String>) {
        *self.stop_reason.lock() = Some(reason.into());
    }

    /// 记录上游内容过滤拒答的说明详情（仅在尚未记录回退原因时写入）。
    pub(crate) fn set_refusal_detail(&self, detail: impl Into<String>) {
        let mut slot = self.refusal_detail.lock();
        if slot.is_none() {
            *slot = Some(detail.into());
        }
    }

    /// 记录本次请求触发了拒答自动回退（含目标模型与原始拒答详情）。
    pub(crate) fn record_refusal_fallback(
        &self,
        target_model: impl Into<String>,
        detail: impl Into<String>,
    ) {
        *self.fallback_model.lock() = Some(target_model.into());
        *self.refusal_detail.lock() = Some(detail.into());
    }

    /// 记录本次请求命中会话粘性回退，直接路由至回退模型。
    pub(crate) fn record_sticky_fallback(&self, target_model: impl Into<String>) {
        *self.fallback_model.lock() = Some(target_model.into());
        *self.refusal_detail.lock() = Some("sticky_session_fallback".to_string());
    }

    /// 标记 provider 已成功返回响应头。应在取得 `reqwest::Response` 后立刻调用，
    /// 在创建/轮询下游 response body 之前完成。
    pub(super) fn mark_upstream_headers_received(&self) {
        self.upstream_headers_received
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// 标记首个可发送的内容到达（幂等，仅记录第一次）。
    pub fn mark_first_token(&self) {
        if !self.is_stream {
            return;
        }
        let mut slot = self.first_token_at.lock();
        if slot.is_none() {
            *slot = Some(Instant::now());
        }
    }

    /// 构造自定义响应头插值上下文。
    pub fn header_context<'a>(
        &'a self,
        credential_id: Option<u64>,
        group: Option<&'a str>,
    ) -> crate::model::custom_headers::HeaderInterpolationContext<'a> {
        crate::model::custom_headers::HeaderInterpolationContext {
            trace_id: &self.trace_id,
            model: &self.model,
            key_id: Some(self.key_id),
            group,
            credential_id,
            client_ip: self.client_ip.as_deref(),
        }
    }

    fn mark_first_content(&self, events: &[SseEvent]) {
        if events.iter().any(|event| match event.event.as_str() {
            "content_block_start" => {
                event.data.pointer("/content_block/type")
                    .and_then(serde_json::Value::as_str) == Some("tool_use")
            }
            "content_block_delta" => ["text", "thinking", "partial_json"].iter().any(|field| {
                event.data.get("delta")
                    .and_then(|delta| delta.get(*field))
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|value| !value.is_empty())
            }),
            _ => false,
        }) {
            self.mark_first_token();
        }
    }

    pub(crate) fn discard(&self) {
        self.finalized.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// 组装并落库一条完整链路。store 为 None 时不做任何事。
    pub fn finalize(
        &self,
        final_status: &str,
        error_type: Option<&str>,
        error_message: Option<&str>,
        interrupted_after_bytes: Option<u64>,
        usage: TraceUsage,
    ) {
        // 幂等：首次进入置位，防止显式收尾后 Drop 兜底再写一次（insert 按 trace_id 覆盖）。
        if self
            .finalized
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let Some(store) = &self.store else { return };
        let attempts = std::mem::take(&mut *self.attempts.lock());
        // 最终凭据：最后一跳的命中凭据（成功跳即命中凭据，失败跳即最后尝试的凭据）
        let final_credential_id = attempts.last().map(|a| a.credential_id).unwrap_or(0);
        let first_token_ms = self
            .first_token_at
            .lock()
            .map(|t| t.duration_since(self.started_at).as_millis() as u64);
        let route = self.route.lock().take();
        let client_effort = self.client_effort.lock().clone();
        let upstream_effort = self.upstream_effort.lock().clone();
        let (returned_thinking_mode, returned_thinking_chars) = match *self.returned_thinking.lock() {
            Some((mode, chars)) => (Some(mode.to_string()), Some(chars)),
            None if final_status == "success" => (
                Some(crate::admin::trace_db::returned_thinking_mode::NONE.to_string()),
                Some(0),
            ),
            None => (None, None),
        };
        let thinking_match = super::converter::compute_thinking_match(
            client_effort.as_deref(),
            upstream_effort.as_deref(),
            returned_thinking_mode.as_deref(),
            returned_thinking_chars.unwrap_or(0),
            final_status,
        )
        .map(|s| s.to_string());
        let stop_reason = self.stop_reason.lock().clone();
        let fallback_model = self.fallback_model.lock().clone();
        let refusal_detail = self.refusal_detail.lock().clone();
        let rec = TraceRecord {
            trace_id: self.trace_id.clone(),
            ts: self.ts.clone(),
            key_id: self.key_id,
            key_source: self.key_source,
            model: self.model.clone(),
            is_stream: self.is_stream,
            final_status: final_status.to_string(),
            final_credential_id,
            error_type: error_type.map(|s| s.to_string()),
            error_message: error_message.map(|s| s.to_string()),
            total_attempts: attempts.len() as u32,
            duration_ms: self.started_at.elapsed().as_millis() as u64,
            interrupted_after_bytes,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_creation_tokens: usage.cache_creation_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            credits: usage.credits,
            first_token_ms,
            session_id: route.as_ref().and_then(|r| r.session_id.clone()),
            sticky_outcome: route.as_ref().map(|r| r.sticky_outcome.to_string()),
            previous_credential_id: route.as_ref().and_then(|r| r.previous_credential_id),
            usage_source: usage.source.as_db().map(|s| s.to_string()),
            client_ip: self.client_ip.clone(),
            client_effort,
            upstream_effort,
            returned_thinking_mode,
            returned_thinking_chars,
            thinking_match,
            stop_reason,
            fallback_model,
            refusal_detail,
            attempts,
        };
        store.insert(&rec);
    }
}

/// 兜底落库：请求被取消、走不到任何显式 finalize 时补一行。
///
/// `upstream_headers_received=false` 才表示请求仍在等待上游响应头；若 headers 已到
/// 但 body 尚未被读取/收尾，则应归为流中断，不能误报为等头超时。
///
/// 只记录可观测到的事实（头未到达即被取消），不推断原因：此处无法区分前置 SLB 等头超时、
/// 客户端读超时、用户主动中断、客户端进程退出等——它们在这一层长得完全一样。原因需结合
/// `duration_ms`（如贴近 SLB 的等头超时值）与下游日志判断。
///
/// 已正常收尾的请求已置位 `finalized`，幂等守卫使此处成为空操作，不会双写或覆盖。
impl Drop for RequestTracer {
    fn drop(&mut self) {
        let headers_received = self
            .upstream_headers_received
            .load(std::sync::atomic::Ordering::SeqCst);
        let (error_type, message) = if headers_received {
            (
                outcome::STREAM_INTERRUPTED,
                "request was cancelled after upstream response headers arrived",
            )
        } else {
            (
                outcome::ABANDONED_BEFORE_HEADERS,
                "request was cancelled while awaiting upstream response headers",
            )
        };
        // final_status 复用 "interrupted"（前端归入「中断」徽章），靠 error_type 区分具体类型。
        self.finalize(
            "interrupted",
            Some(error_type),
            Some(message),
            None,
            TraceUsage::zero(),
        );
    }
}

impl TraceSink for RequestTracer {
    fn request_id(&self) -> Option<&str> { Some(&self.trace_id) }

    fn on_attempt(&self, mut attempt: TraceAttempt) {
        let mut attempts = self.attempts.lock();
        // Each provider call numbers retries from zero. A web-search request can make
        // several provider calls under one trace, so assign a request-wide sequence
        // before persisting to the (trace_id, attempt) primary key.
        attempt.attempt = attempts.len() as u32;
        attempts.push(attempt);
    }

    fn on_route(&self, route: TraceRoute) {
        let mut slot = self.route.lock();
        if slot.is_none() {
            *slot = Some(route);
        }
    }
}

/// 取追踪器里最后一跳的 outcome（用于把 provider 的失败分类提升到 record.error_type）。
/// 返回 'static str（outcome 常量），无 attempt 时返回 None。
pub(crate) fn last_attempt_outcome(tracer: &RequestTracer) -> Option<&'static str> {
    let last = tracer.attempts.lock().last()?.outcome.clone();
    Some(canonical_attempt_outcome(&last))
}

fn canonical_attempt_outcome(value: &str) -> &'static str {
    match value {
        outcome::QUOTA_EXHAUSTED => outcome::QUOTA_EXHAUSTED,
        outcome::ACCOUNT_THROTTLED => outcome::ACCOUNT_THROTTLED,
        outcome::ACCOUNT_SUSPENDED => outcome::ACCOUNT_SUSPENDED,
        outcome::AUTH_FAILED => outcome::AUTH_FAILED,
        outcome::TRANSIENT => outcome::TRANSIENT,
        outcome::LOCAL_RATE_LIMITED => outcome::LOCAL_RATE_LIMITED,
        outcome::NETWORK_ERROR => outcome::NETWORK_ERROR,
        outcome::BAD_REQUEST => outcome::BAD_REQUEST,
        _ => outcome::UNKNOWN,
    }
}

/// Image-budget warning threshold (in raw base64 chars, not decoded bytes).
/// Emits a warning when the total base64 char count of all image content in one request exceeds this threshold.
/// The threshold does not reject the request (the upstream makes the final call); it only gives operators more precise diagnostics.
const IMAGE_BUDGET_WARN_BYTES: usize = 800 * 1024;

/// Budget statistics for the image content in one inbound request.
struct ImageBudget {
    count: usize,
    total_b64_bytes: usize,
    largest_b64_bytes: usize,
}

/// Counts the total number of images in the payload and their base64 byte size.
/// Looks only at inline base64 (image source.type == "base64"), skipping url-mode images (which do not
/// go directly into a Bedrock single message body). This is a lightweight O(N) scan that does not decode base64.
fn count_image_budget(payload: &super::types::MessagesRequest) -> ImageBudget {
    let mut count = 0usize;
    let mut total = 0usize;
    let mut largest = 0usize;
    for msg in &payload.messages {
        if let serde_json::Value::Array(arr) = &msg.content {
            for item in arr {
                if item.get("type").and_then(|v| v.as_str()) != Some("image") {
                    continue;
                }
                let Some(src) = item.get("source") else {
                    continue;
                };
                if src.get("type").and_then(|v| v.as_str()) != Some("base64") {
                    continue;
                }
                let n = src
                    .get("data")
                    .and_then(|v| v.as_str())
                    .map(|s| s.len())
                    .unwrap_or(0);
                count += 1;
                total += n;
                if n > largest {
                    largest = n;
                }
            }
        }
    }
    ImageBudget {
        count,
        total_b64_bytes: total,
        largest_b64_bytes: largest,
    }
}

pub(super) fn is_no_available_credentials_error(err: &Error) -> bool {
    if err.downcast_ref::<NoAvailableCredentialsError>().is_some() {
        return true;
    }
    let s = err.to_string();
    s.contains("所有凭据均已禁用")
        || s.contains("所有凭据均无法获取有效 Token")
        || s.contains("所有凭据已用尽")
        || s.contains("No available credentials")
}

fn request_has_no_credentials(
    provider: &crate::kiro::provider::KiroProvider,
    payload: &MessagesRequest,
    group: Option<&str>,
) -> bool {
    if websearch::has_web_search_tool(payload) {
        return !provider.token_manager().has_available_credentials(None, group);
    }
    super::converter::map_model(&payload.model).is_some_and(|model| {
        !provider.token_manager().has_available_credentials(Some(&model), group)
    })
}

/// 构造没有 `RequestTracer` 时的插值上下文（早退错误、WebSearch 等路径）。
///
/// 这些路径不会落 trace，`trace_id` 仅作为本次响应的请求 ID 下发。
pub(crate) fn early_header_context<'a>(
    trace_id: &'a str,
    model: &'a str,
    key_ctx: &'a KeyContext,
    credential_id: Option<u64>,
) -> crate::model::custom_headers::HeaderInterpolationContext<'a> {
    crate::model::custom_headers::HeaderInterpolationContext {
        trace_id,
        model,
        key_id: Some(key_ctx.key_id),
        group: key_ctx.group.as_deref(),
        credential_id,
        client_ip: key_ctx.client_ip.as_deref(),
    }
}

/// 向响应头追加自定义响应头（供下游 NewAPI / OneAPI 提取 upstream_request_id，及用户自定义头部）
pub(crate) fn attach_custom_headers(
    resp: &mut Response,
    custom_headers: Option<&crate::model::custom_headers::CustomHeadersManager>,
    ctx: &crate::model::custom_headers::HeaderInterpolationContext,
) {
    if let Some(mgr) = custom_headers {
        mgr.attach_to_response(resp, ctx);
    } else {
        attach_trace_headers(resp, ctx.trace_id);
    }
}

/// 向响应头追加 Trace ID 追踪头（供下游 NewAPI / OneAPI 提取 upstream_request_id）
pub(crate) fn attach_trace_headers(resp: &mut Response, trace_id: &str) {
    if let Ok(val) = header::HeaderValue::from_str(trace_id) {
        resp.headers_mut().insert(
            header::HeaderName::from_static("x-oneapi-request-id"),
            val.clone(),
        );
        resp.headers_mut()
            .insert(header::HeaderName::from_static("x-request-id"), val);
    }
}

/// 将 KiroProvider 错误映射为 HTTP 响应
pub(super) fn map_provider_error(err: Error) -> Response {
    if is_no_available_credentials_error(&err) {
        tracing::warn!(error = %err, "无可用凭据（映射为 401）");
        return (
            StatusCode::UNAUTHORIZED,
            Json(ErrorResponse::new(
                "authentication_error",
                "No available credentials for this request",
            )),
        )
            .into_response();
    }

    if err
        .downcast_ref::<crate::kiro::error::UpstreamTimeoutError>()
        .is_some()
    {
        return (
            StatusCode::GATEWAY_TIMEOUT,
            Json(ErrorResponse::new(
                "api_error",
                "Upstream timed out before returning a response.",
            )),
        )
            .into_response();
    }
    if let Some(unavailable) =
        err.downcast_ref::<crate::kiro::error::UpstreamModelUnavailableError>()
    {
        let mut response = (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse::new(
                "overloaded_error",
                "Upstream model is temporarily overloaded. Retry later.",
            )),
        )
            .into_response();
        if let Ok(value) = unavailable.retry_after.parse() {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        return response;
    }
    if err
        .downcast_ref::<crate::kiro::error::UpstreamContextOverflowError>()
        .is_some()
    {
        tracing::warn!(error = %err, "上游拒绝请求：上下文窗口已满（不应重试）");
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::new(
                "invalid_request_error",
                "Context window is full. Reduce conversation history, system prompt, or tools.",
            )),
        )
            .into_response();
    }

    if let Some(rate_limit) = err.downcast_ref::<crate::kiro::error::UpstreamRateLimitError>() {
        let message = if rate_limit.is_local() {
            tracing::warn!(error = %err, "本地单账号 RPM 限流（映射为 429）");
            "Gateway per-account rate limit reached. Retry later."
        } else {
            tracing::warn!(error = %err, "上游限流（映射为 429）");
            "Upstream rate limit exceeded. Retry later."
        };
        let mut response = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(ErrorResponse::new("rate_limit_error", message)),
        )
            .into_response();
        if let Some(value) = rate_limit
            .retry_after()
            .and_then(|value| value.parse::<header::HeaderValue>().ok())
        {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        return response;
    }

    let err_str = err.to_string();

    // 上下文窗口满了（对话历史累积超出模型上下文窗口限制）
    if err_str.contains("CONTENT_LENGTH_EXCEEDS_THRESHOLD") {
        tracing::warn!(error = %err, "上游拒绝请求：上下文窗口已满（不应重试）");
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::new(
                "invalid_request_error",
                "Context window is full. Reduce conversation history, system prompt, or tools.",
            )),
        )
            .into_response();
    }

    // 单次输入太长（请求体本身超出上游限制）
    if err_str.contains("Input is too long") {
        tracing::warn!(error = %err, "上游拒绝请求：输入过长（不应重试）");
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::new(
                "invalid_request_error",
                "Input is too long. Reduce the size of your messages.",
            )),
        )
            .into_response();
    }

    // Bedrock client-side validation errors (tool_use <-> tool_result mismatch, invalid message sequence, etc.)
    // The root cause is the client's own messages array, not an upstream failure, so it must not map to 5xx
    // otherwise it triggers an upstream cooldown that amplifies one client error into a 30+ burst of 503s.
    // Detection is centralized in the endpoint layer (single source of truth for the markers); the provider
    // already bails out without retry on these, and this mapping is the client-facing safety net.
    if crate::kiro::endpoint::default_is_client_validation_error(&err_str) {
        tracing::warn!(
            error = %err,
            "client messages array violates the protocol (Bedrock validation; mapped to 400 to avoid a false cooldown)"
        );
        // Return a stable, client-facing message and avoid echoing the raw upstream
        // error string (which can carry request IDs or internal validation details).
        // The full error is already logged above for diagnostics.
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse::new(
                "invalid_request_error",
                "Invalid message sequence: tool_use and tool_result blocks must be correctly paired and ordered.".to_string(),
            )),
        )
            .into_response();
    }

    tracing::error!("Kiro API 调用失败: {}", err);
    (
        StatusCode::BAD_GATEWAY,
        Json(ErrorResponse::new(
            "api_error",
            "Upstream API request failed.",
        )),
    )
        .into_response()
}

/// 解析普通非流式响应的最终 Anthropic usage。
///
/// 返回 `(uncached_input, output, cache_write, cache_read)`。精确 provider 快照优先；
/// 缺失时才使用 contextUsage/输入估算和本地 CacheMeter 分摊。
fn resolve_non_stream_usage(
    fallback_total_input_tokens: i32,
    context_total_input_tokens: Option<i32>,
    fallback_output_tokens: i32,
    cache_usage: super::cache_metering::CacheUsage,
    provider_usage: Option<TokenUsage>,
) -> (i32, i32, i32, i32) {
    if let Some(usage) = provider_usage {
        let usage = usage.sanitized();
        return (
            usage.uncached_input_tokens,
            usage.output_tokens,
            usage.cache_write_input_tokens,
            usage.cache_read_input_tokens,
        );
    }

    // contextUsage 覆盖生成结束后的整个上下文（含本轮输出），分摊前先扣掉输出。
    let total_input = token::input_tokens_excluding_output(
        context_total_input_tokens,
        fallback_total_input_tokens,
        fallback_output_tokens,
    );
    let (input, cache_write, cache_read) = cache_usage.split_against_total(total_input);
    (
        input,
        fallback_output_tokens.max(0),
        cache_write,
        cache_read,
    )
}

fn validate_max_tokens(max_tokens: i32) -> Result<(), ErrorResponse> {
    if max_tokens <= 0 {
        Err(ErrorResponse::new(
            "invalid_request_error",
            "max_tokens must be greater than 0",
        ))
    } else {
        Ok(())
    }
}

fn merge_token_limits(target: &mut Option<TokenLimits>, incoming: Option<TokenLimits>) {
    let Some(incoming) = incoming else {
        return;
    };
    match target {
        Some(target) => {
            target.max_input_tokens = target.max_input_tokens.max(incoming.max_input_tokens);
            target.max_output_tokens = target.max_output_tokens.max(incoming.max_output_tokens);
        }
        None => *target = Some(incoming),
    }
}

/// 合并多个凭据返回的同一模型计费信息：倍率取最大值（与 token 限额的合并口径一致），
/// 单位取第一个非空值。
fn merge_rate(target: &mut UpstreamModel, incoming: &UpstreamModel) {
    target.rate_multiplier = match (target.rate_multiplier, incoming.rate_multiplier) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    if target.rate_unit.is_none() {
        target.rate_unit = incoming.rate_unit.clone();
    }
}

fn infer_model_owner(model_id: &str) -> &'static str {
    let id = model_id.to_ascii_lowercase();
    if id.starts_with("claude-") {
        "anthropic"
    } else if id.starts_with("gpt-")
        || id.starts_with("chatgpt-")
        || id.starts_with("o1-")
        || id.starts_with("o3-")
        || id.starts_with("o4-")
    {
        "openai"
    } else {
        "kiro"
    }
}

fn context_window_from_upstream(model_id: &str, token_limits: Option<&TokenLimits>) -> i32 {
    token_limits
        .and_then(|limits| limits.max_input_tokens)
        .and_then(|limit| i32::try_from(limit).ok())
        .filter(|limit| *limit > 0)
        .unwrap_or_else(|| get_context_window_size(model_id))
}

fn model_from_upstream(upstream: UpstreamModel) -> Model {
    let max_tokens = upstream
        .token_limits
        .as_ref()
        .and_then(|limits| limits.max_output_tokens)
        .and_then(|limit| i32::try_from(limit).ok())
        .filter(|limit| *limit > 0)
        .unwrap_or(64_000);
    let context_window =
        context_window_from_upstream(&upstream.model_id, upstream.token_limits.as_ref());
    let supported_efforts = upstream.supported_efforts();
    Model {
        rate_multiplier: upstream.rate_multiplier,
        rate_unit: upstream.rate_unit.clone(),
        supported_efforts,
        display_name: upstream
            .model_name
            .clone()
            .unwrap_or_else(|| upstream.model_id.clone()),
        owned_by: infer_model_owner(&upstream.model_id).to_string(),
        id: upstream.model_id,
        object: "model".to_string(),
        created: 0,
        model_type: "chat".to_string(),
        context_window,
        max_tokens,
    }
}

fn aggregate_available_models_with_custom(
    upstream_models: Vec<UpstreamModel>,
    custom_models: &[crate::model::config::CustomModel],
) -> Vec<Model> {
    let mut merged_upstream: BTreeMap<String, UpstreamModel> = BTreeMap::new();
    for incoming in upstream_models {
        match merged_upstream.get_mut(&incoming.model_id) {
            Some(existing) => {
                // merge_rate 需要整体借用 incoming，必须排在下面各字段 move 之前。
                merge_rate(existing, &incoming);
                if existing.model_name.is_none() {
                    existing.model_name = incoming.model_name;
                }
                if existing.description.is_none() {
                    existing.description = incoming.description;
                }
                if existing.additional_model_request_fields_schema.is_none() {
                    existing.additional_model_request_fields_schema =
                        incoming.additional_model_request_fields_schema;
                }
                merge_token_limits(&mut existing.token_limits, incoming.token_limits);
            }
            None => {
                merged_upstream.insert(incoming.model_id.clone(), incoming);
            }
        }
    }

    let mut models: BTreeMap<String, Model> = BTreeMap::new();
    for upstream in merged_upstream.into_values() {
        let model = model_from_upstream(upstream);
        models.insert(model.id.clone(), model);
    }

    // 自定义别名最后写入，同名时其展示元数据优先于动态条目。
    for custom in custom_models {
        let model = Model {
            id: custom.id.clone(),
            object: "model".to_string(),
            created: 0,
            owned_by: custom
                .owned_by
                .clone()
                .unwrap_or_else(|| "custom".to_string()),
            display_name: custom
                .display_name
                .clone()
                .unwrap_or_else(|| custom.id.clone()),
            model_type: "chat".to_string(),
            context_window: custom
                .context_window
                .unwrap_or_else(|| get_context_window_size(&custom.id)),
            max_tokens: custom.max_tokens.unwrap_or(64_000),
            rate_multiplier: None,
            rate_unit: None,
            supported_efforts: Vec::new(),
        };
        models.insert(model.id.clone(), model);
    }

    models.into_values().collect()
}

fn aggregate_available_models(upstream_models: Vec<UpstreamModel>) -> Vec<Model> {
    aggregate_available_models_with_custom(upstream_models, &crate::model::custom_models::all())
}

/// GET /v1/models
///
/// 返回可用的模型列表
pub async fn get_models(
    State(state): State<AppState>,
    Extension(key_ctx): Extension<KeyContext>,
) -> Response {
    tracing::info!("Received GET /v1/models request");

    let Some(provider) = &state.kiro_provider else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse::new(
                "service_unavailable",
                "Kiro API provider not configured",
            )),
        )
            .into_response();
    };

    let upstream = match provider
        .token_manager()
        .discover_models_for_group(key_ctx.group.as_deref())
        .await
    {
        Ok(models) => models,
        Err(ModelDiscoveryError::NoAvailableCredentials) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(ErrorResponse::new(
                    "authentication_error",
                    "No available credentials for this API key",
                )),
            )
                .into_response();
        }
        Err(error @ ModelDiscoveryError::ColdStartFailed { .. }) => {
            tracing::warn!("动态模型列表加载失败: {}", error);
            return (
                StatusCode::BAD_GATEWAY,
                Json(ErrorResponse::new(
                    "api_error",
                    "Unable to load available models from upstream",
                )),
            )
                .into_response();
        }
    };

    let models = aggregate_available_models(upstream);

    Json(ModelsResponse {
        object: "list".to_string(),
        data: models,
    })
    .into_response()
}

/// 请求入口处对拒答回退策略的预判定结果
enum RefusalFallbackResolution {
    None,
    /// 命中会话级粘性回退：请求已直接改写为回退目标模型
    Sticky { target_model: String },
    /// 按原模型发起请求，若触发符合条件的 CONTENT_FILTERED 则自动回退至 target_model
    Armed {
        manager: crate::model::refusal_fallback::RefusalFallbackManager,
        original_model: String,
        target_model: String,
        conversation_id: String,
    },
}

/// 持有原始请求的回退计划（按移动语义接管 `MessagesRequest`，正常路径零克隆）。
struct RefusalFallbackPlan {
    manager: crate::model::refusal_fallback::RefusalFallbackManager,
    original_model: String,
    target_model: String,
    conversation_id: String,
    payload: MessagesRequest,
    tool_compatibility_mode: crate::model::config::ToolCompatibilityMode,
}

struct PreparedFallbackRequest {
    request_body: String,
    tool_name_map: std::collections::HashMap<String, String>,
    known_tool_names: std::collections::HashSet<String>,
    invoke_tool_schemas: super::stream::InvokeToolSchemas,
    upstream_thinking: String,
}

impl RefusalFallbackPlan {
    fn prepare(&mut self) -> Result<PreparedFallbackRequest, String> {
        self.payload.model = self.target_model.clone();
        let conversion = convert_request_with_mode(&self.payload, self.tool_compatibility_mode)
            .map_err(|e| format!("回退模型转换请求失败: {e}"))?;
        let invoke_tool_schemas = super::stream::invoke_tool_schemas_from_state(
            &conversion.conversation_state,
            &conversion.known_tool_names,
        );
        let upstream_thinking = conversion.upstream_thinking;
        let kiro_request = KiroRequest {
            conversation_state: conversion.conversation_state,
            profile_arn: None,
            additional_model_request_fields: conversion.additional_model_request_fields,
        };
        let request_body = serde_json::to_string(&kiro_request)
            .map_err(|e| format!("回退模型序列化请求失败: {e}"))?;
        Ok(PreparedFallbackRequest {
            request_body,
            tool_name_map: conversion.tool_name_map,
            known_tool_names: conversion.known_tool_names,
            invoke_tool_schemas,
            upstream_thinking,
        })
    }
}

/// 解析本次请求的拒答回退策略：若命中会话粘性则直接改写 `payload.model` 并返回 `Sticky`；
/// 否则若配置了回退映射则返回 `Armed`。
fn resolve_refusal_fallback(
    state: &AppState,
    payload: &mut MessagesRequest,
    original_model: &str,
) -> RefusalFallbackResolution {
    let Some(mgr) = state.refusal_fallback.as_ref() else {
        return RefusalFallbackResolution::None;
    };
    let Some(target_model) = mgr.lookup_target_model(original_model) else {
        return RefusalFallbackResolution::None;
    };
    let conversation_id = super::converter::resolve_conversation_id(payload);
    if let Some(sticky_target) = mgr.lookup_sticky_session(&conversation_id, original_model) {
        tracing::info!(
            original_model = %original_model,
            fallback_model = %sticky_target,
            conversation_id = %conversation_id,
            "命中会话粘性拒答回退，直接路由至回退模型"
        );
        payload.model = sticky_target.clone();
        return RefusalFallbackResolution::Sticky {
            target_model: sticky_target,
        };
    }
    RefusalFallbackResolution::Armed {
        manager: mgr.clone(),
        original_model: original_model.to_string(),
        target_model,
        conversation_id,
    }
}

/// POST /v1/messages
///
/// 创建消息（对话）
pub async fn post_messages(
    State(state): State<AppState>,
    Extension(key_ctx): Extension<KeyContext>,
    JsonExtractor(payload): JsonExtractor<MessagesRequest>,
) -> Response {
    post_messages_with_native_reasoning(State(state), Extension(key_ctx), JsonExtractor(payload), false).await
}

/// 内部通用消息创建入口：允许调用方（如 OpenAI Chat Completions 流式适配）
/// 在未显式启用 thinking 时也实时透传上游原生 reasoningContentEvent。
pub(super) async fn post_messages_with_native_reasoning(
    State(state): State<AppState>,
    Extension(key_ctx): Extension<KeyContext>,
    JsonExtractor(mut payload): JsonExtractor<MessagesRequest>,
    stream_native_reasoning: bool,
) -> Response {
    let request_started = Instant::now();
    let client_effort = super::converter::describe_client_effort(&payload);
    let state = state.snapshot_tool_compatibility_mode();
    // Count the image budget on inbound to provide precise diagnostics for later context-window-full errors
    let img_stats = count_image_budget(&payload);
    tracing::info!(
        model = %payload.model,
        max_tokens = %payload.max_tokens,
        stream = %payload.stream,
        message_count = %payload.messages.len(),
        image_count = %img_stats.count,
        image_total_b64_kb = %(img_stats.total_b64_bytes / 1024),
        image_largest_b64_kb = %(img_stats.largest_b64_bytes / 1024),
        "Received POST /v1/messages request"
    );
    if let Err(error) = validate_max_tokens(payload.max_tokens) {
        return (StatusCode::BAD_REQUEST, Json(error)).into_response();
    }
    if img_stats.total_b64_bytes > IMAGE_BUDGET_WARN_BYTES {
        tracing::warn!(
            image_count = %img_stats.count,
            image_total_b64_kb = %(img_stats.total_b64_bytes / 1024),
            "incoming image payload is large; if upstream rejects with CONTENT_LENGTH_EXCEEDS_THRESHOLD, reduce image count or use lower-resolution screenshots"
        );
    }
    let original_model = payload.model.clone();
    let hook = UsageRecordHook::from_state(&state, key_ctx.key_id, original_model.clone());
    // 检查 KiroProvider 是否可用
    let provider = match &state.kiro_provider {
        Some(p) => p.clone(),
        None => {
            tracing::error!("KiroProvider 未配置");
            hook.record(0, 0, 0, 0, 0, 0.0, "error");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorResponse::new(
                    "service_unavailable",
                    "Kiro API provider not configured",
                )),
            )
                .into_response();
        }
    };

    // 检测模型名是否包含 "thinking" 后缀，若包含则覆写 thinking 配置（须在粘性回退改写 model 之前执行）
    override_thinking_from_model_name(&mut payload);
    let fallback_resolution = resolve_refusal_fallback(&state, &mut payload, &original_model);

    // 检查是否有可用凭据（无可用账号直接返回 401，避免创建 tracer 和写入日志）
    if request_has_no_credentials(&provider, &payload, key_ctx.group.as_deref()) {
        tracing::warn!(
            model = %payload.model,
            group = ?key_ctx.group,
            "无可用凭据，直接返回 401"
        );
        let mut resp = (
            StatusCode::UNAUTHORIZED,
            Json(ErrorResponse::new(
                "authentication_error",
                "No available credentials for this request",
            )),
        ).into_response();
        let trace_id = Uuid::new_v4().to_string();
        attach_custom_headers(&mut resp, state.custom_headers.as_ref(), &early_header_context(&trace_id, &original_model, &key_ctx, None));
        return resp;
    }

    warn_structured_output_with_web_search(&payload);

    // 检查是否为 WebSearch 请求
    if websearch::has_web_search_tool(&payload) {
        tracing::info!("检测到 WebSearch 工具，路由到 WebSearch 处理");

        // 估算输入 tokens
        let input_tokens = token::count_all_tokens_ref(
            &payload.model,
            payload.system.as_deref(),
            &payload.messages,
            payload.tools.as_deref(),
        ) as i32;

        let mut resp = websearch::handle_websearch_request(
            provider,
            &payload,
            input_tokens,
            key_ctx.group.as_deref(),
        )
        .await;
        // WebSearch 路径走 MCP 端点，没有 credential_id 上下文，统一记 0
        let status = if resp.status().is_success() {
            "success"
        } else {
            "error"
        };
        if resp.status() != StatusCode::UNAUTHORIZED {
            hook.record(0, input_tokens, 0, 0, 0, 0.0, status);
        }
        let trace_id = Uuid::new_v4().to_string();
        attach_custom_headers(
            &mut resp,
            state.custom_headers.as_ref(),
            &early_header_context(&trace_id, &original_model, &key_ctx, None),
        );
        return resp;
    }

    let payload_stream = payload.stream;
    // Mixed-tools (web_search + exec...) case: web_search coexists with other tools and falls onto the normal chat path,
    // where the upstream may return a tool_use with name=web_search. Take the internal agentic loop: search internally and feed the results back.
    if websearch::has_web_search_among_tools(&payload) {
        tracing::info!(
            "detected mixed tools containing web_search, entering the web_search agentic loop"
        );
        let tracer = std::sync::Arc::new(RequestTracer::new(
            &state,
            RequestTraceOptions {
                key_ctx: key_ctx.clone(),
                model: original_model.clone(),
                is_stream: payload_stream,
                started_at: request_started,
            },
        ));
        tracer.set_client_effort(client_effort);
        let ws_fallback = match fallback_resolution {
            RefusalFallbackResolution::Sticky { target_model } => {
                tracer.record_sticky_fallback(target_model);
                None
            }
            RefusalFallbackResolution::Armed {
                manager,
                original_model,
                target_model,
                conversation_id,
            } => Some(super::websearch_loop::WebSearchRefusalFallback {
                manager,
                original_model,
                target_model,
                conversation_id,
            }),
            RefusalFallbackResolution::None => None,
        };
        return super::websearch_loop::run_web_search_loop(
            provider,
            payload,
            hook,
            tracer,
            payload_stream,
            key_ctx.group.clone(),
            state.tool_compatibility_mode,
            state.cache_meter.clone(),
            key_ctx.key_id,
            state.custom_headers.clone(),
            ws_fallback,
        )
        .await;
    }

    // output_config.format=json_schema：Kiro 无原生字段，注入 schema 指令，响应侧再提取改写。
    let structured_schema = inject_system_instruction(&mut payload);

    // 转换请求
    let conversion_result = match convert_request_with_mode(&payload, state.tool_compatibility_mode)
    {
        Ok(result) => result,
        Err(e) => {
            let (error_type, message) = match &e {
                ConversionError::InvalidModel(reason) => {
                    ("invalid_request_error", format!("无效模型 ID: {}", reason))
                }
                ConversionError::EmptyMessages => {
                    ("invalid_request_error", "消息列表为空".to_string())
                }
                ConversionError::InvalidMessageSequence(reason) => (
                    "invalid_request_error",
                    format!("消息序列无效: {}", reason),
                ),
                ConversionError::UnsupportedToolMapping(reason) => (
                    "invalid_request_error",
                    format!("工具映射不支持: {}", reason),
                ),
            };
            tracing::warn!("请求转换失败: {}", e);
            hook.record(0, 0, 0, 0, 0, 0.0, "error");
            let mut resp = (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::new(error_type, message)),
            )
                .into_response();
            let trace_id = Uuid::new_v4().to_string();
            attach_custom_headers(
                &mut resp,
                state.custom_headers.as_ref(),
                &early_header_context(&trace_id, &payload.model, &key_ctx, None),
            );
            return resp;
        }
    };

    // Build the Kiro request. profile_arn is injected by the provider layer from the actual
    // credentials; additional_model_request_fields is already filtered by converter model support.
    // H2：发给上游的工具 schema，用于 `<invoke>` 文本合成校验（conversation_state 随后被移走）。
    let invoke_tool_schemas = super::stream::invoke_tool_schemas_from_state(
        &conversion_result.conversation_state,
        &conversion_result.known_tool_names,
    );
    let upstream_thinking = conversion_result.upstream_thinking;
    let kiro_request = KiroRequest {
        conversation_state: conversion_result.conversation_state,
        profile_arn: None,
        additional_model_request_fields: conversion_result.additional_model_request_fields,
    };

    let request_body = match serde_json::to_string(&kiro_request) {
        Ok(body) => body,
        Err(e) => {
            tracing::error!("序列化请求失败: {}", e);
            hook.record(0, 0, 0, 0, 0, 0.0, "error");
            let mut resp = (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse::new(
                    "internal_error",
                    format!("序列化请求失败: {}", e),
                )),
            )
                .into_response();
            let trace_id = Uuid::new_v4().to_string();
            attach_custom_headers(
                &mut resp,
                state.custom_headers.as_ref(),
                &early_header_context(&trace_id, &payload.model, &key_ctx, None),
            );
            return resp;
        }
    };

    tracing::debug!("Kiro request body: {}", request_body);

    // 估算输入 tokens
    let total_input_tokens = token::count_all_tokens_ref(
        &payload.model,
        payload.system.as_deref(),
        &payload.messages,
        payload.tools.as_deref(),
    ) as i32;

    // 检查是否启用了thinking
    let thinking_enabled = payload
        .thinking
        .as_ref()
        .map(|t| t.is_enabled())
        .unwrap_or(false);

    let tool_name_map = conversion_result.tool_name_map;
    let known_tool_names = conversion_result.known_tool_names;

    // CacheMeter：根据 cache_control 断点查 / 写中转层提示词缓存。
    // 返回 estimate 口径的覆盖量；真实 input/cache 互斥分摊在拿到 total 真值时进行。
    let cache_usage = match state.cache_meter.as_ref() {
        Some(cache) => {
            super::cache_metering::compute_cache_usage(cache, &payload, key_ctx.key_id).await
        }
        None => super::cache_metering::CacheUsage::default(),
    };

    let tracer = std::sync::Arc::new(RequestTracer::new(
        &state,
        RequestTraceOptions {
            key_ctx: key_ctx.clone(),
            model: original_model.clone(),
            is_stream: payload.stream,
            started_at: request_started,
        },
    ));
    tracer.set_thinking_request(client_effort, upstream_thinking);

    // Responses reasoning requests must expose native reasoning even when the
    // global Anthropic compatibility flag is disabled; the Responses adapter
    // explicitly opted into it via `thinking`/`output_config`.
    let extract_thinking =
        (state.extract_thinking || payload.output_config.is_some()) && thinking_enabled;
    let effective_model = payload.model.clone();
    let is_stream = payload.stream;
    let refusal_fallback = match fallback_resolution {
        RefusalFallbackResolution::Sticky { target_model } => {
            tracer.record_sticky_fallback(target_model);
            None
        }
        RefusalFallbackResolution::Armed {
            manager,
            original_model,
            target_model,
            conversation_id,
        } => Some(RefusalFallbackPlan {
            manager,
            original_model,
            target_model,
            conversation_id,
            payload,
            tool_compatibility_mode: state.tool_compatibility_mode,
        }),
        RefusalFallbackResolution::None => None,
    };

    if is_stream {
        // 流式响应
        handle_stream_request(
            provider,
            &request_body,
            &effective_model,
            total_input_tokens,
            // L7：流式与非流式一致，遵守 extractThinking 配置。
            extract_thinking,
            stream_native_reasoning,
            tool_name_map,
            known_tool_names,
            invoke_tool_schemas,
            hook,
            cache_usage,
            tracer,
            key_ctx.group.clone(),
            structured_schema.clone(),
            state.custom_headers.clone(),
            refusal_fallback,
        )
        .await
    } else {
        handle_non_stream_request(
            provider,
            &request_body,
            &effective_model,
            total_input_tokens,
            extract_thinking,
            tool_name_map,
            known_tool_names,
            invoke_tool_schemas,
            hook,
            cache_usage,
            tracer,
            key_ctx.group.clone(),
            structured_schema.clone(),
            state.custom_headers.clone(),
            refusal_fallback,
        )
        .await
    }
}

/// 处理流式请求
#[allow(clippy::too_many_arguments)]
async fn handle_stream_request(
    provider: std::sync::Arc<crate::kiro::provider::KiroProvider>,
    request_body: &str,
    model: &str,
    input_tokens: i32,
    thinking_enabled: bool,
    stream_native_reasoning: bool,
    tool_name_map: std::collections::HashMap<String, String>,
    known_tool_names: std::collections::HashSet<String>,
    invoke_tool_schemas: super::stream::InvokeToolSchemas,
    hook: UsageRecordHook,
    cache_usage: super::cache_metering::CacheUsage,
    tracer: std::sync::Arc<RequestTracer>,
    group: Option<String>,
    structured_schema: Option<serde_json::Value>,
    custom_headers: Option<crate::model::custom_headers::CustomHeadersManager>,
    refusal_fallback: Option<RefusalFallbackPlan>,
) -> Response {
    // 调用 Kiro API（支持多凭据故障转移）
    let call_result = match provider
        .call_api_stream(request_body, Some(tracer.as_ref()), group.as_deref())
        .await
    {
        Ok(resp) => resp,
        Err(e) => {
            if is_no_available_credentials_error(&e) {
                tracer.discard();
            } else {
                hook.record(0, input_tokens, 0, 0, 0, 0.0, "error");
                // 重试链路全部失败、未开始返回内容：error_type 取最后一跳分类
                tracer.finalize(
                    "error",
                    last_attempt_outcome(&tracer),
                    Some(&format!("{e:#}")),
                    None,
                    TraceUsage::zero(),
                );
            }
            let mut resp = map_provider_error(e);
            attach_custom_headers(
                &mut resp,
                custom_headers.as_ref(),
                &tracer.header_context(None, group.as_deref()),
            );
            return resp;
        }
    };
    tracer.mark_upstream_headers_received();
    let credential_id = call_result.credential_id;

    // 创建流处理上下文
    let mut ctx = StreamContext::new_with_thinking(
        model,
        input_tokens,
        thinking_enabled,
        tool_name_map,
        known_tool_names,
    );
    ctx.set_stream_native_reasoning(stream_native_reasoning);
    ctx.set_invoke_tool_schemas(invoke_tool_schemas);
    ctx.cache_usage = cache_usage;

    // 生成初始事件
    let initial_events = ctx.generate_initial_events();

    // 创建 SSE 流
    let stream = create_sse_stream(
        call_result,
        ctx,
        initial_events,
        hook,
        tracer.clone(),
        structured_schema.map(|schema| StructuredCollector::new(schema, model)),
        provider,
        group.clone(),
        refusal_fallback,
    );

    // 返回 SSE 响应
    // `x-accel-buffering: no` 让前置 nginx 对本次响应关闭 proxy_buffering。
    // 若反代开启了响应缓冲，SSE 分片会先攒在缓冲区再转发，拉长增量到达延迟；
    // 该头只作用于当前响应，无需在反代侧改全局配置。
    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .header(header::CONNECTION, "keep-alive")
        .body(Body::from_stream(stream))
        .unwrap();
    attach_custom_headers(
        &mut resp,
        custom_headers.as_ref(),
        &tracer.header_context(Some(credential_id), group.as_deref()),
    );
    resp
}

/// Ping 事件间隔（25秒）
const PING_INTERVAL_SECS: u64 = 25;

/// 创建 ping 事件的 SSE 字符串
fn create_ping_sse() -> Bytes {
    Bytes::from("event: ping\ndata: {\"type\": \"ping\"}\n\n")
}

/// HTTP 2xx 已跳过 provider 的错误响应检测。只检查上游拒答字段，
/// 避免用户可控的正文、工具参数或合成的默认拒答文案触发封禁。
pub(super) fn check_refusal_ban_keywords(
    provider: &crate::kiro::provider::KiroProvider,
    credential_id: u64,
    model: &str,
    group: Option<&str>,
    refusal: &crate::kiro::model::events::Refusal,
) {
    let manager = provider.token_manager();
    if manager.get_suspended_detection_enabled()
        && [refusal.category.as_deref(), refusal.explanation.as_deref()]
            .into_iter()
            .flatten()
            .any(|value| manager.matches_suspended_ban_keywords(value))
    {
        let upstream_model = super::converter::map_model(model);
        manager.report_suspended_for_request(credential_id, upstream_model.as_deref(), group);
    }
}

/// 创建 SSE 事件流
#[allow(clippy::too_many_arguments)]
fn create_sse_stream(
    call: crate::kiro::provider::KiroCallResult,
    ctx: StreamContext,
    initial_events: Vec<SseEvent>,
    hook: UsageRecordHook,
    tracer: std::sync::Arc<RequestTracer>,
    mut structured: Option<StructuredCollector>,
    provider: std::sync::Arc<crate::kiro::provider::KiroProvider>,
    group: Option<String>,
    refusal_fallback: Option<RefusalFallbackPlan>,
) -> impl Stream<Item = Result<Bytes, Infallible>> {
    // 结构化输出模式：只先发 message_start，其余初始事件与后续内容缓冲到流结束再改写发出。
    let initial_events = match structured.as_mut() {
        Some(collector) => {
            let (sent, held) = split_initial_events(initial_events);
            collector.hold(held);
            sent
        }
        None => initial_events,
    };
    // 先发送初始事件
    let initial_stream = stream::iter(
        initial_events
            .into_iter()
            .map(|e| Ok(Bytes::from(e.to_sse_string()))),
    );

    // 然后处理 Kiro 响应流，同时每25秒发送 ping 保活
    let body_stream = call.response.bytes_stream();
    let decoder = EventStreamDecoder::new().with_cost_meter(call.cost_meter);
    let mut settlement = StreamSettlement::new(hook, call.credential_id, tracer, &ctx, call._in_flight);
    settlement.structured = structured;

    let processing_stream = stream::unfold(
        (
            body_stream,
            ctx,
            decoder,
            false,
            interval(Duration::from_secs(PING_INTERVAL_SECS)),
            settlement,
            0u64,
            0u64,
            provider,
            group,
            refusal_fallback,
        ),
        |(
            mut body_stream,
            mut ctx,
            mut decoder,
            finished,
            mut ping_interval,
            mut settlement,
            mut sent_bytes,
            mut attempt_bytes,
            provider,
            group,
            mut refusal_fallback,
        )| async move {
            if finished {
                return None;
            }

            // 使用 select! 同时等待数据和 ping 定时器
            tokio::select! {
                // 处理数据流
                chunk_result = body_stream.next() => {
                    match chunk_result {
                        Some(Ok(chunk)) => {
                            let len = chunk.len() as u64;
                            sent_bytes += len;
                            attempt_bytes += len;
                            // 解码事件
                            if let Err(e) = decoder.feed(&chunk) {
                                let bytes = settlement.interrupt(&mut ctx, Vec::new(), &StreamFailure::interrupted("malformed event frame from upstream"), &e.to_string(), sent_bytes);
                                return Some((stream::iter(bytes), (body_stream, ctx, decoder, true, ping_interval, settlement, sent_bytes, attempt_bytes, provider, group, refusal_fallback)));
                            }

                            let mut events = Vec::new();
                            for result in decoder.decode_iter() {
                                match result {
                                    Ok(frame) => {
                                        match Event::from_frame(frame) {
                                            Ok(event) => {
                                                if let Some((error, failure)) = upstream_event_error(&event) {
                                                    let bytes = settlement.interrupt(&mut ctx, events, &failure, &error, sent_bytes);
                                                    return Some((stream::iter(bytes), (body_stream, ctx, decoder, true, ping_interval, settlement, sent_bytes, attempt_bytes, provider, group, refusal_fallback)));
                                                }
                                                if let Event::Metadata(metadata) = &event
                                                    && let Some(info) = metadata.content_filter_refusal_info()
                                                {
                                                    check_refusal_ban_keywords(
                                                        &provider, settlement.credential_id, &ctx.model,
                                                        group.as_deref(), &info,
                                                    );
                                                }
                                                let generated = ctx.process_kiro_event(&event);
                                                // 结构化模式下内容被缓冲，首字时间在流末真正发出时再记
                                                if settlement.structured.is_none() {
                                                    settlement.tracer.mark_first_content(&generated);
                                                }
                                                events.extend(generated);
                                            }
                                            Err(error) => {
                                                let bytes = settlement.interrupt(&mut ctx, events, &StreamFailure::interrupted("malformed event frame from upstream"), &error.to_string(), sent_bytes);
                                                return Some((stream::iter(bytes), (body_stream, ctx, decoder, true, ping_interval, settlement, sent_bytes, attempt_bytes, provider, group, refusal_fallback)));
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        let bytes = settlement.interrupt(&mut ctx, events, &StreamFailure::interrupted("malformed event frame from upstream"), &e.to_string(), sent_bytes);
                                        return Some((stream::iter(bytes), (body_stream, ctx, decoder, true, ping_interval, settlement, sent_bytes, attempt_bytes, provider, group, refusal_fallback)));
                                    }
                                }
                            }

                            let events = settlement.hold_if_structured(events);
                            // 转换为 SSE 字节流
                            let bytes: Vec<Result<Bytes, Infallible>> = events
                                .into_iter()
                                .map(|e| Ok(Bytes::from(e.to_sse_string())))
                                .collect();
                            settlement.update(&ctx, sent_bytes);

                            Some((stream::iter(bytes), (body_stream, ctx, decoder, false, ping_interval, settlement, sent_bytes, attempt_bytes, provider, group, refusal_fallback)))
                        }
                        Some(Err(e)) => {
                            let failure = body_read_failure(&e);
                            let bytes = settlement.interrupt(&mut ctx, Vec::new(), &failure, &format!("{:#}", anyhow::Error::new(e)), sent_bytes);
                            Some((stream::iter(bytes), (body_stream, ctx, decoder, true, ping_interval, settlement, sent_bytes, attempt_bytes, provider, group, refusal_fallback)))
                        }
                        None => {
                            if attempt_bytes == 0 {
                                let bytes = settlement.interrupt(&mut ctx, Vec::new(), &StreamFailure::interrupted("upstream returned an empty event stream"), "Upstream returned an empty event stream", sent_bytes);
                                return Some((stream::iter(bytes), (body_stream, ctx, decoder, true, ping_interval, settlement, sent_bytes, attempt_bytes, provider, group, refusal_fallback)));
                            }
                            if decoder.has_pending_data() {
                                let bytes = settlement.interrupt(&mut ctx, Vec::new(), &StreamFailure::interrupted("upstream ended with an incomplete event frame"), "Upstream ended with an incomplete event frame", sent_bytes);
                                return Some((stream::iter(bytes), (body_stream, ctx, decoder, true, ping_interval, settlement, sent_bytes, attempt_bytes, provider, group, refusal_fallback)));
                            }
                            // 命中 CONTENT_FILTERED 且尚未输出可见正文/工具调用时，按配置无缝回退到目标模型。
                            if ctx.can_refusal_fallback() {
                                if let Some(mut plan) = refusal_fallback.take() {
                                    let refusal_text = ctx.refusal_detail().unwrap_or_else(|| {
                                        crate::kiro::model::events::CONTENT_FILTERED_STOP_REASON.to_string()
                                    });
                                    match plan.prepare() {
                                        Ok(prepared) => {
                                            tracing::warn!(
                                                original_model = %plan.original_model,
                                                fallback_model = %plan.target_model,
                                                refusal = %refusal_text,
                                                "流式请求命中内容过滤拒答（未输出可见正文），自动回退至目标模型"
                                            );
                                            match provider
                                                .call_api_stream(
                                                    &prepared.request_body,
                                                    Some(settlement.tracer.as_ref()),
                                                    group.as_deref(),
                                                )
                                                .await
                                            {
                                                Ok(fb_call) => {
                                                    decoder.finish_cost(true).await;
                                                    plan.manager.record_session_fallback(
                                                        &plan.conversation_id,
                                                        &plan.original_model,
                                                        &plan.target_model,
                                                    );
                                                    settlement.credential_id = fb_call.credential_id;
                                                    settlement._in_flight = fb_call._in_flight;
                                                    settlement.tracer.record_refusal_fallback(
                                                        &plan.target_model,
                                                        refusal_text,
                                                    );
                                                    settlement.tracer.set_upstream_effort(
                                                        prepared.upstream_thinking,
                                                    );
                                                    let close_events = ctx.prepare_for_refusal_fallback(
                                                        plan.target_model,
                                                        prepared.tool_name_map,
                                                        prepared.known_tool_names,
                                                        prepared.invoke_tool_schemas,
                                                    );
                                                    let close_events = settlement.hold_if_structured(close_events);
                                                    let bytes: Vec<Result<Bytes, Infallible>> = close_events
                                                        .into_iter()
                                                        .map(|e| Ok(Bytes::from(e.to_sse_string())))
                                                        .collect();
                                                    body_stream = fb_call.response.bytes_stream();
                                                    decoder = EventStreamDecoder::new()
                                                        .with_cost_meter(fb_call.cost_meter);
                                                    attempt_bytes = 0;
                                                    return Some((
                                                        stream::iter(bytes),
                                                        (
                                                            body_stream,
                                                            ctx,
                                                            decoder,
                                                            false,
                                                            ping_interval,
                                                            settlement,
                                                            sent_bytes,
                                                            attempt_bytes,
                                                            provider,
                                                            group,
                                                            refusal_fallback,
                                                        ),
                                                    ));
                                                }
                                                Err(err) => {
                                                    tracing::warn!(
                                                        fallback_model = %plan.target_model,
                                                        error = %err,
                                                        "拒答自动回退调用上游失败，保留原始拒答响应"
                                                    );
                                                }
                                            }
                                        }
                                        Err(err) => {
                                            tracing::warn!(
                                                fallback_model = %plan.target_model,
                                                error = %err,
                                                "拒答自动回退构造请求失败，保留原始拒答响应"
                                            );
                                        }
                                    }
                                }
                            }
                            if let Some(detail) = ctx.refusal_detail() {
                                settlement.tracer.set_refusal_detail(detail);
                            }
                            // 流结束，发送最终事件（generate_final_events 内部会 finish()
                            // 累积器，据此判定是否有半截 / 非法工具调用 JSON）。
                            decoder.finish_cost(true).await;
                            let final_events = ctx.generate_final_events();
                            let final_events = settlement.finish_structured(final_events);
                            settlement.tracer.mark_first_content(&final_events);
                            settlement.update(&ctx, sent_bytes);
                            if ctx.is_model_access_restricted() {
                                if let Some(model) = super::converter::map_model(&ctx.model) {
                                    provider.token_manager().report_model_access_restricted(settlement.credential_id, &model);
                                }
                                settlement.finish("error", "error", Some(outcome::MODEL_ACCESS_RESTRICTED), ctx.refusal_detail().as_deref(), None);
                            } else if let Some(message) = ctx.tool_stream_refusal_message() {
                                settlement.finish(
                                    "error", "interrupted", Some("upstream_refusal"), Some(message), None,
                                );
                            } else if let Some(message) = ctx.tool_json_error_message() {
                                // 工具调用 JSON 半截 / 非法：实时流已回 200，无法改状态码，
                                // 只能记 error 并让 generate_final_events 补发的 `error` 事件透传给客户端。
                                settlement.finish(
                                    "error",
                                    "error",
                                    Some(outcome::BAD_REQUEST),
                                    Some(&message),
                                    None,
                                );
                            } else if let Some(message) = ctx.repeat_guard_error_message() {
                                settlement.finish(
                                    "error",
                                    "error",
                                    Some(outcome::STREAM_INTERRUPTED),
                                    Some(message),
                                    None,
                                );
                            } else {
                                settlement.finish("success", "success", None, None, None);
                            }
                            let bytes: Vec<Result<Bytes, Infallible>> = final_events
                                .into_iter()
                                .map(|e| Ok(Bytes::from(e.to_sse_string())))
                                .collect();
                            Some((stream::iter(bytes), (body_stream, ctx, decoder, true, ping_interval, settlement, sent_bytes, attempt_bytes, provider, group, refusal_fallback)))
                        }
                    }
                }
                // 发送 ping 保活
                _ = ping_interval.tick() => {
                    tracing::trace!("发送 ping 保活事件");
                    let bytes: Vec<Result<Bytes, Infallible>> = vec![Ok(create_ping_sse())];
                    Some((stream::iter(bytes), (body_stream, ctx, decoder, false, ping_interval, settlement, sent_bytes, attempt_bytes, provider, group, refusal_fallback)))
                }
            }
        },
    )
    .flatten();

    initial_stream.chain(processing_stream)
}

/// Exactly-once settlement for a live Messages stream.
///
/// Responses consumes this stream as an inner body. If the outer client goes
/// away, dropping that body also drops the in-flight unfold future; `Drop`
/// records the latest usage snapshot and closes the trace instead of losing
/// already incurred provider usage.
struct StreamSettlement {
    hook: UsageRecordHook,
    credential_id: u64,
    tracer: std::sync::Arc<RequestTracer>,
    usage: TraceUsage,
    sent_bytes: u64,
    settled: bool,
    /// 结构化输出模式下的事件缓冲；None 表示按原样实时转发。
    structured: Option<StructuredCollector>,
    /// 在途请求守卫：随流处理上下文存活，流结束 / 中断后自动递减并发计数
    _in_flight: Option<std::sync::Arc<crate::kiro::token_manager::InFlightGuard>>,
}

impl StreamSettlement {
    /// 结构化模式下缓冲事件（返回空）；否则原样返回。
    fn hold_if_structured(&mut self, events: Vec<SseEvent>) -> Vec<SseEvent> {
        match self.structured.as_mut() {
            Some(collector) => {
                collector.hold(events);
                Vec::new()
            }
            None => events,
        }
    }

    /// 流正常结束：结构化模式下把缓冲 + 结尾事件改写后一次性返回。
    fn finish_structured(&mut self, final_events: Vec<SseEvent>) -> Vec<SseEvent> {
        match self.structured.as_mut() {
            Some(collector) => collector.finish(final_events),
            None => final_events,
        }
    }

    fn interrupt(
        &mut self,
        ctx: &mut StreamContext,
        mut events: Vec<SseEvent>,
        failure: &StreamFailure,
        error: &str,
        bytes: u64,
    ) -> Vec<Result<Bytes, Infallible>> {
        if let Some(collector) = self.structured.as_mut() {
            // 流被中断：已缓冲的事件按原顺序放在 error 事件之前，不做改写。
            let mut held = collector.take_unchanged();
            held.extend(events);
            events = held;
        }
        tracing::error!(error, error_type = failure.error_type, "Upstream response stream was interrupted");
        // M3：把上游原因归类后告诉客户端（限流 / 过载 / 输入过长 / 权限 / 可重试中断）。
        events.extend(ctx.generate_error_events(failure.error_type, &failure.message));
        self.update(ctx, bytes);
        self.finish(
            "error",
            "interrupted",
            Some(outcome::STREAM_INTERRUPTED),
            Some(error),
            Some(bytes),
        );
        events
            .into_iter()
            .map(|event| Ok(Bytes::from(event.to_sse_string())))
            .collect()
    }

    fn new(
        hook: UsageRecordHook,
        credential_id: u64,
        tracer: std::sync::Arc<RequestTracer>,
        ctx: &StreamContext,
        in_flight: Option<std::sync::Arc<crate::kiro::token_manager::InFlightGuard>>,
    ) -> Self {
        Self {
            hook,
            credential_id,
            tracer,
            usage: stream_trace_usage(ctx),
            sent_bytes: 0,
            settled: false,
            structured: None,
            _in_flight: in_flight,
        }
    }

    fn update(&mut self, ctx: &StreamContext, sent_bytes: u64) {
        self.usage = stream_trace_usage(ctx);
        self.sent_bytes = sent_bytes;
        let (mode, chars) = ctx.returned_thinking();
        self.tracer.set_returned_thinking(mode, chars);
        self.tracer.set_stop_reason(ctx.final_stop_reason());
    }

    fn finish(
        &mut self,
        usage_status: &str,
        trace_status: &str,
        error_type: Option<&str>,
        error_message: Option<&str>,
        interrupted_after_bytes: Option<u64>,
    ) {
        if self.settled {
            return;
        }
        self.record_usage(usage_status);
        self.tracer.finalize(
            trace_status,
            error_type,
            error_message,
            interrupted_after_bytes,
            self.usage,
        );
        self.settled = true;
    }

    fn record_usage(&self, status: &str) {
        self.hook.record(
            self.credential_id,
            self.usage.input_tokens.min(i32::MAX as u64) as i32,
            self.usage.output_tokens.min(i32::MAX as u64) as i32,
            self.usage.cache_creation_tokens.min(i32::MAX as u64) as i32,
            self.usage.cache_read_tokens.min(i32::MAX as u64) as i32,
            self.usage.credits,
            status,
        );
    }
}

impl Drop for StreamSettlement {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        self.record_usage("error");
        self.tracer.finalize(
            "interrupted",
            Some(outcome::STREAM_INTERRUPTED),
            Some("response stream was cancelled before completion"),
            Some(self.sent_bytes),
            self.usage,
        );
        self.settled = true;
    }
}

/// 从 StreamContext 提取用量，转成 trace 行用量（与 record_stream_usage 同源）
fn stream_trace_usage(ctx: &StreamContext) -> TraceUsage {
    let (input, cache_creation, cache_read) = ctx.resolved_usage();
    TraceUsage {
        input_tokens: input.max(0) as u64,
        output_tokens: ctx.resolved_output_tokens() as u64,
        cache_creation_tokens: cache_creation.max(0) as u64,
        cache_read_tokens: cache_read.max(0) as u64,
        source: UsageSource::resolve(ctx.provider_token_usage.is_some(), &ctx.cache_usage),
        credits: if ctx.credits.is_finite() && ctx.credits > 0.0 {
            ctx.credits
        } else {
            0.0
        },
    }
}

pub(crate) enum NonStreamExecutionError {
    Provider(Error),
    Response(Response),
}

pub(crate) fn new_non_stream_request_tracer(
    state: &AppState,
    key_ctx: KeyContext,
    model: String,
) -> std::sync::Arc<RequestTracer> {
    std::sync::Arc::new(RequestTracer::new(
        state,
        RequestTraceOptions {
            key_ctx,
            model,
            is_stream: false,
            started_at: Instant::now(),
        },
    ))
}

/// 处理非流式请求
#[allow(clippy::too_many_arguments)]
async fn handle_non_stream_request(
    provider: std::sync::Arc<crate::kiro::provider::KiroProvider>,
    request_body: &str,
    model: &str,
    input_tokens: i32,
    thinking_enabled: bool,
    tool_name_map: std::collections::HashMap<String, String>,
    // 非流式路径直接处理结构化 Event::ToolUse，不经过 <invoke> 文本嗅探，
    // 因此这里不需要工具表校验；保留参数以对齐调用方签名。
    _known_tool_names: std::collections::HashSet<String>,
    invoke_tool_schemas: super::stream::InvokeToolSchemas,
    hook: UsageRecordHook,
    cache_usage: super::cache_metering::CacheUsage,
    tracer: std::sync::Arc<RequestTracer>,
    group: Option<String>,
    structured_schema: Option<serde_json::Value>,
    custom_headers: Option<crate::model::custom_headers::CustomHeadersManager>,
    refusal_fallback: Option<RefusalFallbackPlan>,
) -> Response {
    let (mut resp, credential_id) = match execute_non_stream_request_inner(
        provider,
        request_body,
        model,
        input_tokens,
        thinking_enabled,
        tool_name_map,
        invoke_tool_schemas,
        hook,
        cache_usage,
        tracer.clone(),
        group.clone(),
        refusal_fallback,
    )
    .await
    {
        Ok((mut response_body, credential_id, reclaim_name_map, effective_invoke_schemas, effective_model)) => {
            reclaim_trailing_invoke_text(&mut response_body, &effective_invoke_schemas, &reclaim_name_map);
            if let Some(schema) = &structured_schema {
                rewrite_message_json(&mut response_body, schema, &effective_model);
            }
            ((StatusCode::OK, Json(response_body)).into_response(), Some(credential_id))
        }
        Err(NonStreamExecutionError::Provider(error)) => (map_provider_error(error), None),
        Err(NonStreamExecutionError::Response(response)) => (response, None),
    };
    attach_custom_headers(
        &mut resp,
        custom_headers.as_ref(),
        &tracer.header_context(credential_id, group.as_deref()),
    );
    resp
}

/// 非流式响应：本轮没有原生 tool_use 时，把末尾文本块里合格的 `<invoke>` 合成为 tool_use（H2 / L11）。
/// 规则与流式完全相同（见 `stream::InvokeSniffer`）；拒答等非正常终止不处理。
fn reclaim_trailing_invoke_text(
    response_body: &mut serde_json::Value,
    schemas: &super::stream::InvokeToolSchemas,
    tool_name_map: &std::collections::HashMap<String, String>,
) {
    if schemas.is_empty() {
        return;
    }
    let stop_reason = response_body.get("stop_reason").and_then(|v| v.as_str());
    if stop_reason != Some("end_turn") {
        return;
    }
    let Some(content) = response_body.get_mut("content").and_then(|v| v.as_array_mut()) else {
        return;
    };
    if content.iter().any(|b| b["type"] == "tool_use") {
        return;
    }
    let Some(text) = content
        .last()
        .filter(|b| b["type"] == "text")
        .and_then(|b| b["text"].as_str())
        .map(str::to_string)
    else {
        return;
    };
    let blocks = super::stream::extract_invoke_content_blocks(&text, schemas, tool_name_map);
    if !blocks.iter().any(|b| b["type"] == "tool_use") {
        return;
    }
    content.pop();
    content.extend(
        blocks
            .into_iter()
            .filter(|b| b["type"] != "text" || b["text"].as_str().is_some_and(|t| !t.trim().is_empty())),
    );
    response_body["stop_reason"] = json!("tool_use");
}

/// 上游流中断时返回给客户端的错误（M3）：Anthropic 错误类型 + 脱敏后的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
struct StreamFailure {
    error_type: &'static str,
    message: String,
}

impl StreamFailure {
    /// 传输或帧层面的中断：可重试。
    fn interrupted(reason: &str) -> Self {
        Self {
            error_type: "api_error",
            message: format!("Upstream response stream was interrupted: {reason}. Retry the request."),
        }
    }

    /// 非流式路径的 HTTP 状态码，与 Anthropic 错误类型对应。
    fn status(&self) -> StatusCode {
        match self.error_type {
            "rate_limit_error" => StatusCode::TOO_MANY_REQUESTS,
            "overloaded_error" => StatusCode::SERVICE_UNAVAILABLE,
            "invalid_request_error" => StatusCode::BAD_REQUEST,
            "permission_error" => StatusCode::FORBIDDEN,
            _ => StatusCode::BAD_GATEWAY,
        }
    }
}

/// 只保留异常类型名（去掉 `com.amazon...#` 之类前缀，限制字符和长度），不回传上游原文。
fn sanitize_upstream_code(code: &str) -> String {
    let short = code.rsplit(['#', '.', ':']).next().unwrap_or(code);
    short
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .take(64)
        .collect()
}

/// 按上游 error / exception 帧的类型和说明归类（M3）。说明只用于归类，不出现在返回给客户端的消息里。
fn classify_upstream_failure(code: &str, message: &str) -> StreamFailure {
    let name = sanitize_upstream_code(code);
    let label = if name.is_empty() { "unknown upstream error".to_string() } else { name };
    let code_lower = code.to_ascii_lowercase();
    let lower = format!("{code_lower} {}", message.to_ascii_lowercase());
    let has = |needles: &[&str]| needles.iter().any(|n| lower.contains(n));
    let failure = |error_type: &'static str, message: String| StreamFailure { error_type, message };
    if has(&["throttl", "rate exceeded", "rate limit", "too many requests", "toomanyrequests"]) {
        return failure("rate_limit_error", format!("Upstream rate limit reached ({label}). Retry after a short wait."));
    }
    if has(&["serviceunavailable", "service unavailable", "overloaded", "high load", "insufficient capacity", "temporarily unavailable", "temporarily_unavailable"]) {
        return failure("overloaded_error", format!("Upstream model is overloaded ({label}). Retry later."));
    }
    if has(&["input is too long", "prompt is too long", "too many tokens", "context window", "context length", "exceeds the maximum"]) {
        return failure("invalid_request_error", format!("prompt is too long: the upstream rejected the input as exceeding the model context ({label})."));
    }
    if has(&["accessdenied", "access denied", "unauthorized", "forbidden"]) {
        return failure("permission_error", format!("Upstream denied access ({label})."));
    }
    if code_lower.contains("validation") {
        return failure("invalid_request_error", format!("Upstream rejected the request ({label})."));
    }
    StreamFailure::interrupted(&format!("upstream reported {label}"))
}

/// body 读取失败（连接断开或读超时）。
fn body_read_failure(error: &reqwest::Error) -> StreamFailure {
    if error.is_timeout() {
        StreamFailure::interrupted("no data arrived from upstream before the read deadline")
    } else {
        StreamFailure::interrupted("the connection to upstream was lost")
    }
}

/// 上游 error / exception 帧：返回 (日志用的完整原因, 返回给客户端的分类错误)。
fn upstream_event_error(event: &Event) -> Option<(String, StreamFailure)> {
    match event {
        Event::Error {
            error_code,
            error_message,
        } => Some((
            format!("{error_code}: {error_message}"),
            classify_upstream_failure(error_code, error_message),
        )),
        Event::Exception {
            exception_type,
            message,
        } if exception_type != "ContentLengthExceededException" => Some((
            format!("{exception_type}: {message}"),
            classify_upstream_failure(exception_type, message),
        )),
        _ => None,
    }
}

fn non_stream_read_failure(
    hook: &UsageRecordHook,
    tracer: &RequestTracer,
    credential_id: u64,
    input_tokens: i32,
    error: &str,
    failure: StreamFailure,
) -> NonStreamExecutionError {
    hook.record(credential_id, input_tokens, 0, 0, 0, 0.0, "error");
    tracer.finalize(
        "interrupted",
        Some(outcome::STREAM_INTERRUPTED),
        Some(error),
        None,
        TraceUsage::zero(),
    );
    NonStreamExecutionError::Response(
        (
            failure.status(),
            Json(ErrorResponse::new(failure.error_type, failure.message)),
        )
            .into_response(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_non_stream_request(
    provider: std::sync::Arc<crate::kiro::provider::KiroProvider>,
    request_body: &str,
    model: &str,
    input_tokens: i32,
    thinking_enabled: bool,
    tool_name_map: std::collections::HashMap<String, String>,
    hook: UsageRecordHook,
    cache_usage: super::cache_metering::CacheUsage,
    tracer: std::sync::Arc<RequestTracer>,
    group: Option<String>,
) -> Result<(serde_json::Value, u64), NonStreamExecutionError> {
    execute_non_stream_request_inner(
        provider,
        request_body,
        model,
        input_tokens,
        thinking_enabled,
        tool_name_map,
        super::stream::InvokeToolSchemas::new(),
        hook,
        cache_usage,
        tracer,
        group,
        None,
    )
    .await
    .map(|(body, cred_id, _, _, _)| (body, cred_id))
}

#[allow(clippy::too_many_arguments)]
async fn execute_non_stream_request_inner(
    provider: std::sync::Arc<crate::kiro::provider::KiroProvider>,
    initial_request_body: &str,
    initial_model: &str,
    input_tokens: i32,
    thinking_enabled: bool,
    initial_tool_name_map: std::collections::HashMap<String, String>,
    initial_invoke_tool_schemas: super::stream::InvokeToolSchemas,
    hook: UsageRecordHook,
    cache_usage: super::cache_metering::CacheUsage,
    tracer: std::sync::Arc<RequestTracer>,
    group: Option<String>,
    mut refusal_fallback: Option<RefusalFallbackPlan>,
) -> Result<
    (
        serde_json::Value,
        u64,
        std::collections::HashMap<String, String>,
        super::stream::InvokeToolSchemas,
        String,
    ),
    NonStreamExecutionError,
> {
    let mut current_body = initial_request_body.to_string();
    let mut current_model = initial_model.to_string();
    let mut current_tool_name_map = initial_tool_name_map;
    let mut current_invoke_tool_schemas = initial_invoke_tool_schemas;
    let mut accumulated_credits: f64 = 0.0;

    loop {
        let request_body = current_body.as_str();
        let model = current_model.as_str();
        let tool_name_map = &current_tool_name_map;
        // 调用 Kiro API（支持多凭据故障转移）
        let call_result = match provider
            .call_api(request_body, Some(tracer.as_ref()), group.as_deref())
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                if is_no_available_credentials_error(&e) {
                    tracer.discard();
                } else {
                    hook.record(0, input_tokens, 0, 0, 0, 0.0, "error");
                    tracer.finalize(
                        "error",
                        last_attempt_outcome(&tracer),
                        Some(&format!("{e:#}")),
                        None,
                        TraceUsage::zero(),
                    );
                }
                return Err(NonStreamExecutionError::Provider(e));
            }
        };
        tracer.mark_upstream_headers_received();
        let response = call_result.response;
        let credential_id = call_result.credential_id;

        let mut body_stream = response.bytes_stream();
        let mut decoder = EventStreamDecoder::new().with_cost_meter(call_result.cost_meter);
        let mut received_data = false;

        let mut text_content = String::new();
        let mut native_thinking = String::new();
        let mut native_thinking_signature: Option<String> = None;
        let mut native_redacted_thinking: Vec<String> = Vec::new();
        let mut tool_uses: Vec<serde_json::Value> = Vec::new();
        let mut has_tool_use = false;
        let mut stop_reason = "end_turn".to_string();
        let mut native_stop_reason: Option<String> = None;
        let mut context_window_full = false;
        let mut context_input_tokens: Option<i32> = None;
        let mut provider_token_usage: Option<TokenUsage> = None;
        let mut credits: f64 = accumulated_credits;
        let mut metering: Option<crate::kiro::model::events::MeteringEvent> = None;

        let mut tool_accumulator = super::stream::ToolJsonAccumulator::new();
        let mut tool_json_error: Option<super::stream::ToolJsonAccumulatorError> = None;
        let mut refusal_info: Option<crate::kiro::model::events::Refusal> = None;

        while let Some(chunk) = body_stream.next().await {
            let body_bytes = match chunk {
                Ok(bytes) => bytes,
                Err(e) => {
                    let failure = body_read_failure(&e);
                    return Err(non_stream_read_failure(
                        &hook,
                        &tracer,
                        credential_id,
                        input_tokens,
                        &format!("{:#}", anyhow::Error::new(e)),
                        failure,
                    ));
                }
            };
            received_data |= !body_bytes.is_empty();
            if let Err(e) = decoder.feed(&body_bytes) {
                return Err(non_stream_read_failure(
                    &hook,
                    &tracer,
                    credential_id,
                    input_tokens,
                    &e.to_string(),
                    StreamFailure::interrupted("malformed event frame from upstream"),
                ));
            }
            for result in decoder.decode_iter() {
                match result {
                    Ok(frame) => {
                        let event = match Event::from_frame(frame) {
                            Ok(event) => event,
                            Err(e) => {
                                return Err(non_stream_read_failure(
                                    &hook,
                                    &tracer,
                                    credential_id,
                                    input_tokens,
                                    &e.to_string(),
                                    StreamFailure::interrupted("malformed event frame from upstream"),
                                ));
                            }
                        };
                        if let Some((error, failure)) = upstream_event_error(&event) {
                            return Err(non_stream_read_failure(
                                &hook,
                                &tracer,
                                credential_id,
                                input_tokens,
                                &error,
                                failure,
                            ));
                        }
                        match event {
                            Event::AssistantResponse(resp) => {
                                text_content.push_str(&resp.content);
                            }
                            Event::ReasoningContent(reasoning) => {
                                if let Some(text) = reasoning.text
                                    && !text.is_empty()
                                {
                                    native_thinking.push_str(&text);
                                }
                                if let Some(signature) = reasoning.signature
                                    && !signature.is_empty()
                                {
                                    native_thinking_signature = Some(signature);
                                }
                                if let Some(redacted) = reasoning.redacted_content
                                    && !redacted.is_empty()
                                {
                                    native_redacted_thinking.push(redacted);
                                }
                            }
                            Event::ToolUse(tool_use) => {
                                has_tool_use = true;
                                match tool_accumulator.push(&tool_use, tool_name_map) {
                                    Ok(Some(completed)) => {
                                        tool_uses.push(completed.to_anthropic_block());
                                    }
                                    Ok(None) => {}
                                    Err(e) => {
                                        tracing::error!("{}", e);
                                        tool_json_error = Some(e);
                                    }
                                }
                            }
                            Event::Metadata(metadata) => {
                                if let Some(reason) = metadata.stop_reason.as_ref() {
                                    native_stop_reason = Some(reason.to_ascii_uppercase());
                                }
                                if let Some(usage) = metadata.token_usage {
                                    let usage = usage.sanitized();
                                    tracing::debug!(
                                        uncached_input_tokens = usage.uncached_input_tokens,
                                        cache_write_input_tokens = usage.cache_write_input_tokens,
                                        cache_read_input_tokens = usage.cache_read_input_tokens,
                                        output_tokens = usage.output_tokens,
                                        "收到 metadataEvent.tokenUsage 精确用量"
                                    );
                                    provider_token_usage = Some(usage);
                                }
                                if let Some(info) = metadata.content_filter_refusal_info() {
                                    tracing::warn!(
                                        "上游内容过滤拒答: {}",
                                        crate::kiro::model::events::MetadataEvent::format_refusal_detail(&info)
                                    );
                                    check_refusal_ban_keywords(
                                        &provider, credential_id, model, group.as_deref(), &info,
                                    );
                                    refusal_info = Some(info);
                                }
                            }
                            Event::ContextUsage(context_usage) => {
                                let window_size = get_context_window_size(model);
                                let actual_input_tokens =
                                    (context_usage.context_usage_percentage * (window_size as f64)
                                        / 100.0) as i32;
                                context_input_tokens = Some(actual_input_tokens);
                                if context_usage.context_usage_percentage >= 100.0 {
                                    context_window_full = true;
                                }
                                tracing::debug!(
                                    "收到 contextUsageEvent: {}%, 计算 input_tokens: {}",
                                    context_usage.context_usage_percentage,
                                    actual_input_tokens
                                );
                            }
                            Event::Metering(event_metering) => {
                                credits += event_metering.usage;
                                tracing::debug!(
                                    usage = event_metering.usage,
                                    unit = %event_metering.unit,
                                    unit_plural = %event_metering.unit_plural,
                                    "metering credits +{:.6}", event_metering.usage
                                );
                                metering = Some(event_metering);
                            }
                            Event::Exception { exception_type, .. } => {
                                if exception_type == "ContentLengthExceededException" {
                                    stop_reason = "max_tokens".to_string();
                                }
                            }
                            _ => {}
                        }
                    }
                    Err(e) => {
                        return Err(non_stream_read_failure(
                            &hook,
                            &tracer,
                            credential_id,
                            input_tokens,
                            &e.to_string(),
                            StreamFailure::interrupted("malformed event frame from upstream"),
                        ));
                    }
                }
            }
        }

        if !received_data || decoder.has_pending_data() {
            return Err(non_stream_read_failure(
                &hook,
                &tracer,
                credential_id,
                input_tokens,
                if received_data {
                    "Upstream ended with an incomplete event frame"
                } else {
                    "Upstream returned an empty event stream"
                },
                StreamFailure::interrupted(if received_data {
                    "upstream ended with an incomplete event frame"
                } else {
                    "upstream returned an empty event stream"
                }),
            ));
        }

        decoder.finish_cost(true).await;
        let refused = refusal_info.is_some();
        let restriction = refusal_info.as_ref().filter(|r| r.is_model_access_restricted());
        if restriction.is_some() && let Some(upstream) = super::converter::map_model(model) {
            provider.token_manager().report_model_access_restricted(credential_id, &upstream);
        }

        // 非流式路径尚未向客户端发送任何字节：若命中允许回退的 CONTENT_FILTERED 且未产出可见正文/工具，
        // 自动切换目标模型重跑一次。
        if refused && restriction.is_none() && text_content.trim().is_empty() && !has_tool_use {
            let category = refusal_info
                .as_ref()
                .and_then(|r| r.category.as_deref());
            if crate::model::refusal_fallback::RefusalFallbackManager::is_fallback_eligible_category(category) {
                if let Some(mut plan) = refusal_fallback.take() {
                    let refusal_text = refusal_info
                        .as_ref()
                        .map(crate::kiro::model::events::MetadataEvent::format_refusal_detail)
                        .unwrap_or_else(|| {
                            crate::kiro::model::events::CONTENT_FILTERED_STOP_REASON.to_string()
                        });
                    match plan.prepare() {
                        Ok(prepared) => {
                            tracing::warn!(
                                original_model = %plan.original_model,
                                fallback_model = %plan.target_model,
                                refusal = %refusal_text,
                                "非流式请求命中内容过滤拒答，自动回退至目标模型重试"
                            );
                            plan.manager.record_session_fallback(
                                &plan.conversation_id,
                                &plan.original_model,
                                &plan.target_model,
                            );
                            tracer.record_refusal_fallback(&plan.target_model, refusal_text);
                            tracer.set_upstream_effort(prepared.upstream_thinking);
                            accumulated_credits = credits;
                            current_body = prepared.request_body;
                            current_model = plan.target_model;
                            current_tool_name_map = prepared.tool_name_map;
                            current_invoke_tool_schemas = prepared.invoke_tool_schemas;
                            continue;
                        }
                        Err(err) => {
                            tracing::warn!(
                                fallback_model = %plan.target_model,
                                error = %err,
                                "非流式拒答回退构造请求失败，保留原始拒答响应"
                            );
                        }
                    }
                }
            }
        }

        if refused {
            tool_json_error = None;
        } else if tool_json_error.is_none() {
            match tool_accumulator.finish(tool_name_map) {
                Ok(recovered) => {
                    for completed in recovered {
                        tool_uses.push(completed.to_anthropic_block());
                    }
                }
                Err(e) => {
                    tracing::error!("{}", e);
                    tool_json_error = Some(e);
                }
            }
        }

        if let Some(err) = tool_json_error {
            let message = err.message();
            if let Some(usage) = provider_token_usage {
                let usage = usage.sanitized();
                let trace_usage = TraceUsage {
                    input_tokens: usage.uncached_input_tokens as u64,
                    output_tokens: usage.output_tokens as u64,
                    cache_creation_tokens: usage.cache_write_input_tokens as u64,
                    cache_read_tokens: usage.cache_read_input_tokens as u64,
                    credits: if credits.is_finite() && credits > 0.0 {
                        credits
                    } else {
                        0.0
                    },
                    source: UsageSource::Provider,
                };
                hook.record(
                    credential_id,
                    usage.uncached_input_tokens,
                    usage.output_tokens,
                    usage.cache_write_input_tokens,
                    usage.cache_read_input_tokens,
                    credits,
                    "error",
                );
                tracer.finalize(
                    "error",
                    Some(outcome::BAD_REQUEST),
                    Some(&message),
                    None,
                    trace_usage,
                );
            } else {
                hook.record(credential_id, input_tokens, 0, 0, 0, 0.0, "error");
                tracer.finalize(
                    "error",
                    Some(outcome::BAD_REQUEST),
                    Some(&message),
                    None,
                    TraceUsage::zero(),
                );
            }
            return Err(NonStreamExecutionError::Response(
                (
                    StatusCode::BAD_GATEWAY,
                    Json(ErrorResponse::new("upstream_tool_json_error", message)),
                )
                    .into_response(),
            ));
        }

        // 确定 stop_reason：拒答是终态，优先于同流内的 max_tokens / 上下文溢出 / tool_use。
        if refused {
            stop_reason = super::stream::REFUSAL_STOP_REASON.to_string();
        } else {
            match native_stop_reason.as_deref() {
                Some("MAX_TOKENS") => stop_reason = "max_tokens".to_string(),
                Some("MODEL_CONTEXT_WINDOW_EXCEEDED") => {
                    stop_reason = "model_context_window_exceeded".to_string()
                }
                Some("STOP_SEQUENCE") => stop_reason = "stop_sequence".to_string(),
                None if context_window_full && stop_reason == "end_turn" => {
                    stop_reason = "model_context_window_exceeded".to_string();
                }
                _ => {}
            }
            if has_tool_use && stop_reason == "end_turn" {
                stop_reason = "tool_use".to_string();
            }
        }

        // 剥离混入文本的字面 <tool_use> XML 泄漏（非流式：整段文本已就绪，一次性剥离）。
        let text_content = crate::kiro::model::events::strip_tool_use_xml_leaks(&text_content);

        let native_thinking_chars = native_thinking.chars().count() as u64;
        let native_redacted_chars: u64 = native_redacted_thinking
            .iter()
            .map(|s| s.chars().count() as u64)
            .sum();

        // 构建响应内容
        let mut content = build_non_stream_content(
            thinking_enabled,
            text_content,
            native_thinking,
            native_thinking_signature,
            native_redacted_thinking,
        );
        let (returned_thinking_mode, returned_thinking_chars) = {
            use crate::admin::trace_db::returned_thinking_mode as rtm;
            if thinking_enabled {
                if native_thinking_chars > 0 {
                    (rtm::NATIVE, native_thinking_chars + native_redacted_chars)
                } else if native_redacted_chars > 0 {
                    let tag_chars: u64 = content
                        .iter()
                        .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some("thinking"))
                        .filter_map(|b| b.get("thinking").and_then(|v| v.as_str()))
                        .map(|s| s.chars().count() as u64)
                        .sum();
                    (rtm::REDACTED, native_redacted_chars + tag_chars)
                } else {
                    let tag_chars: u64 = content
                        .iter()
                        .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some("thinking"))
                        .filter_map(|b| b.get("thinking").and_then(|v| v.as_str()))
                        .map(|s| s.chars().count() as u64)
                        .sum();
                    if tag_chars > 0 {
                        (rtm::TAG, tag_chars)
                    } else {
                        (rtm::NONE, 0)
                    }
                }
            } else if native_thinking_chars > 0 || native_redacted_chars > 0 {
                (rtm::SUPPRESSED, native_thinking_chars + native_redacted_chars)
            } else {
                (rtm::NONE, 0)
            }
        };
        content.extend(tool_uses);

        let fallback_output_tokens = token::estimate_output_tokens(&content);
        let (final_input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens) =
            resolve_non_stream_usage(
                input_tokens,
                context_input_tokens,
                fallback_output_tokens,
                cache_usage,
                provider_token_usage,
            );

        let mut usage_json = json!({
            "input_tokens": final_input_tokens,
            "output_tokens": output_tokens,
            "cache_creation_input_tokens": cache_creation_tokens,
            "cache_read_input_tokens": cache_read_tokens
        });
        if let Some(m) = &metering {
            usage_json["credit_usage"] = json!(m.usage);
            usage_json["credit_unit"] = json!(m.unit);
            usage_json["credit_unit_plural"] = json!(m.unit_plural);
        }
        let mut response_body = json!({
            "id": format!("msg_{}", Uuid::new_v4().to_string().replace('-', "")),
            "type": "message",
            "role": "assistant",
            "content": content,
            "model": model,
            "stop_reason": stop_reason,
            "stop_sequence": null,
            "usage": usage_json
        });
        if let Some(ref info) = refusal_info {
            tracer.set_refusal_detail(
                crate::kiro::model::events::MetadataEvent::format_refusal_detail(info),
            );
            if let Some(details) =
                crate::kiro::model::events::MetadataEvent::anthropic_stop_details(info)
            {
                response_body["stop_details"] = details;
            }
        }

        let status = if restriction.is_some() { "error" } else { "success" };
        hook.record(
            credential_id,
            final_input_tokens,
            output_tokens,
            cache_creation_tokens,
            cache_read_tokens,
            credits,
            status,
        );
        tracer.set_returned_thinking(returned_thinking_mode, returned_thinking_chars);
        tracer.set_stop_reason(&stop_reason);
        tracer.finalize(
            status,
            restriction.map(|_| outcome::MODEL_ACCESS_RESTRICTED),
            restriction.and_then(|r| r.explanation.as_deref()),
            None,
            TraceUsage {
                input_tokens: final_input_tokens.max(0) as u64,
                output_tokens: output_tokens.max(0) as u64,
                cache_creation_tokens: cache_creation_tokens.max(0) as u64,
                cache_read_tokens: cache_read_tokens.max(0) as u64,
                credits: if credits.is_finite() && credits > 0.0 {
                    credits
                } else {
                    0.0
                },
                source: UsageSource::resolve(provider_token_usage.is_some(), &cache_usage),
            },
        );
        return Ok((
            response_body,
            credential_id,
            current_tool_name_map,
            current_invoke_tool_schemas,
            current_model,
        ));
    }
}

fn build_non_stream_content(
    thinking_enabled: bool,
    text_content: String,
    native_thinking: String,
    native_thinking_signature: Option<String>,
    native_redacted_thinking: Vec<String>,
) -> Vec<serde_json::Value> {
    let mut content = Vec::new();
    let has_native_thinking = !native_thinking.is_empty();

    if thinking_enabled {
        if has_native_thinking {
            content.push(json!({
                "type": "thinking",
                "thinking": native_thinking.clone(),
                "signature": native_thinking_signature
                    .unwrap_or_else(|| super::stream::THINKING_SIGNATURE_PLACEHOLDER.to_string()),
            }));
        } else {
            // 从完整文本中提取 thinking 块，兼容旧的 <thinking> 文本路径。
            let (thinking, remaining_text) =
                super::stream::extract_thinking_from_complete_text(&text_content);

            if let Some(thinking_text) = thinking {
                content.push(json!({
                    "type": "thinking",
                    "thinking": thinking_text,
                    "signature": super::stream::THINKING_SIGNATURE_PLACEHOLDER,
                }));
            }

            if !remaining_text.trim().is_empty() {
                content.push(json!({
                    "type": "text",
                    "text": remaining_text
                }));
            }
        }

        for redacted in native_redacted_thinking {
            content.push(json!({
                "type": "redacted_thinking",
                "data": redacted
            }));
        }

        if has_native_thinking && !text_content.trim().is_empty() {
            content.push(json!({
                "type": "text",
                "text": text_content
            }));
        }
    } else if !text_content.trim().is_empty() {
        content.push(json!({
            "type": "text",
            "text": text_content
        }));
    }
    // Native reasoning must never be relabeled as ordinary text. When thinking
    // is disabled and there is no visible output, preserve the empty content
    // response (tool blocks are appended by the caller).
    content
}

/// 检测模型名是否包含 "thinking" 后缀，若包含则覆写 thinking 配置
///
/// 支持原生推理的模型使用 adaptive；保留客户端 budget 和显式 effort。
fn override_thinking_from_model_name(payload: &mut MessagesRequest) {
    let model_lower = payload.model.to_lowercase();
    if !model_lower.contains("thinking") {
        return;
    }

    let mapped = super::converter::map_model(&payload.model)
        .unwrap_or_else(|| payload.model.clone())
        .to_ascii_lowercase();
    let supports_adaptive = super::converter::model_supports_native_reasoning(&mapped);

    let thinking_type = if supports_adaptive { "adaptive" } else { "enabled" };
    let budget_tokens = payload
        .thinking
        .as_ref()
        .map(|t| t.budget_tokens)
        .filter(|b| *b > 0)
        .unwrap_or(20000);

    tracing::info!(
        model = %payload.model,
        mapped_model = %mapped,
        thinking_type = thinking_type,
        "模型名包含 thinking 后缀，覆写 thinking 配置"
    );

    payload.thinking = Some(Thinking {
        thinking_type: thinking_type.to_string(),
        budget_tokens,
    });

    if supports_adaptive && payload.output_config.is_none() {
        payload.output_config = Some(OutputConfig {
            effort: super::converter::effort_from_budget_tokens(budget_tokens).to_string(),
            format: None,
        });
    }
}

/// web_search 路径（纯 web_search 与混合工具循环）暂不支持结构化输出：请求按普通方式处理，
/// 这里只记一条 warn，避免调用方拿到自由文本却无从排查。
fn warn_structured_output_with_web_search(payload: &MessagesRequest) {
    let wants_schema = payload
        .output_config
        .as_ref()
        .and_then(|config| config.json_schema())
        .is_some();
    if wants_schema
        && (websearch::has_web_search_tool(payload)
            || websearch::has_web_search_among_tools(payload))
    {
        tracing::warn!(
            model = %payload.model,
            "structured output: output_config.format is not supported together with web_search; the reply is returned unchanged"
        );
    }
}

/// POST /v1/messages/count_tokens
///
/// 计算消息的 token 数量
pub async fn count_tokens(
    Extension(_key_ctx): Extension<KeyContext>,
    JsonExtractor(mut payload): JsonExtractor<CountTokensRequest>,
) -> impl IntoResponse {
    tracing::info!(
        model = %payload.model,
        message_count = %payload.messages.len(),
        "Received POST /v1/messages/count_tokens request"
    );

    // 与 /v1/messages 一致：结构化输出注入的 schema 指令也要计入
    append_schema_instruction(payload.output_config.as_ref(), &mut payload.system);

    let total_tokens = token::count_all_tokens(
        payload.model,
        payload.system,
        payload.messages,
        payload.tools,
    ) as i32;

    Json(CountTokensResponse {
        input_tokens: total_tokens.max(1) as i32,
    })
}

/// POST /cc/v1/messages
///
/// Claude Code 兼容端点，与 /v1/messages 的区别在于：
/// - 流式响应会等待 kiro 端返回 contextUsageEvent 后再发送 message_start
/// - message_start 中的 input_tokens 是从 contextUsageEvent 计算的准确值
pub async fn post_messages_cc(
    State(state): State<AppState>,
    Extension(key_ctx): Extension<KeyContext>,
    JsonExtractor(mut payload): JsonExtractor<MessagesRequest>,
) -> Response {
    let request_started = Instant::now();
    let client_effort = super::converter::describe_client_effort(&payload);
    let state = state.snapshot_tool_compatibility_mode();
    tracing::info!(
        model = %payload.model,
        max_tokens = %payload.max_tokens,
        stream = %payload.stream,
        message_count = %payload.messages.len(),
        "Received POST /cc/v1/messages request"
    );
    if let Err(error) = validate_max_tokens(payload.max_tokens) {
        return (StatusCode::BAD_REQUEST, Json(error)).into_response();
    }
    let original_model = payload.model.clone();
    let hook = UsageRecordHook::from_state(&state, key_ctx.key_id, original_model.clone());

    // 检查 KiroProvider 是否可用
    let provider = match &state.kiro_provider {
        Some(p) => p.clone(),
        None => {
            tracing::error!("KiroProvider 未配置");
            hook.record(0, 0, 0, 0, 0, 0.0, "error");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorResponse::new(
                    "service_unavailable",
                    "Kiro API provider not configured",
                )),
            )
                .into_response();
        }
    };

    // 检测模型名是否包含 "thinking" 后缀，若包含则覆写 thinking 配置（须在粘性回退改写 model 之前执行）
    override_thinking_from_model_name(&mut payload);
    let fallback_resolution = resolve_refusal_fallback(&state, &mut payload, &original_model);

    // 检查是否有可用凭据（无可用账号直接返回 401，避免创建 tracer 和写入日志）
    if request_has_no_credentials(&provider, &payload, key_ctx.group.as_deref()) {
        tracing::warn!(
            model = %payload.model,
            group = ?key_ctx.group,
            "无可用凭据，直接返回 401"
        );
        let mut resp = (
            StatusCode::UNAUTHORIZED,
            Json(ErrorResponse::new(
                "authentication_error",
                "No available credentials for this request",
            )),
        ).into_response();
        let trace_id = Uuid::new_v4().to_string();
        attach_custom_headers(&mut resp, state.custom_headers.as_ref(), &early_header_context(&trace_id, &original_model, &key_ctx, None));
        return resp;
    }

    warn_structured_output_with_web_search(&payload);

    // 检查是否为 WebSearch 请求
    if websearch::has_web_search_tool(&payload) {
        tracing::info!("检测到 WebSearch 工具，路由到 WebSearch 处理");

        // 估算输入 tokens
        let input_tokens = token::count_all_tokens_ref(
            &payload.model,
            payload.system.as_deref(),
            &payload.messages,
            payload.tools.as_deref(),
        ) as i32;

        let mut resp = websearch::handle_websearch_request(
            provider,
            &payload,
            input_tokens,
            key_ctx.group.as_deref(),
        )
        .await;
        let status = if resp.status().is_success() {
            "success"
        } else {
            "error"
        };
        if resp.status() != StatusCode::UNAUTHORIZED {
            hook.record(0, input_tokens, 0, 0, 0, 0.0, status);
        }
        let trace_id = Uuid::new_v4().to_string();
        attach_custom_headers(&mut resp, state.custom_headers.as_ref(), &early_header_context(&trace_id, &original_model, &key_ctx, None));
        return resp;
    }

    let payload_stream = payload.stream;
    // Mixed-tools (web_search + exec...) case: web_search coexists with other tools and falls onto the normal chat path,
    // where the upstream may return a tool_use with name=web_search. Take the internal agentic loop: search internally and feed the results back.
    if websearch::has_web_search_among_tools(&payload) {
        tracing::info!(
            "detected mixed tools containing web_search, entering the web_search agentic loop"
        );
        let tracer = std::sync::Arc::new(RequestTracer::new(
            &state,
            RequestTraceOptions {
                key_ctx: key_ctx.clone(),
                model: original_model.clone(),
                is_stream: payload_stream,
                started_at: request_started,
            },
        ));
        tracer.set_client_effort(client_effort);
        let ws_fallback = match fallback_resolution {
            RefusalFallbackResolution::Sticky { target_model } => {
                tracer.record_sticky_fallback(target_model);
                None
            }
            RefusalFallbackResolution::Armed {
                manager,
                original_model,
                target_model,
                conversation_id,
            } => Some(super::websearch_loop::WebSearchRefusalFallback {
                manager,
                original_model,
                target_model,
                conversation_id,
            }),
            RefusalFallbackResolution::None => None,
        };
        return super::websearch_loop::run_web_search_loop(
            provider,
            payload,
            hook,
            tracer,
            payload_stream,
            key_ctx.group.clone(),
            state.tool_compatibility_mode,
            state.cache_meter.clone(),
            key_ctx.key_id,
            state.custom_headers.clone(),
            ws_fallback,
        )
        .await;
    }

    // output_config.format=json_schema：Kiro 无原生字段，注入 schema 指令，响应侧再提取改写。
    let structured_schema = inject_system_instruction(&mut payload);

    // 转换请求
    let conversion_result = match convert_request_with_mode(&payload, state.tool_compatibility_mode)
    {
        Ok(result) => result,
        Err(e) => {
            let (error_type, message) = match &e {
                ConversionError::InvalidModel(reason) => {
                    ("invalid_request_error", format!("无效模型 ID: {}", reason))
                }
                ConversionError::EmptyMessages => {
                    ("invalid_request_error", "消息列表为空".to_string())
                }
                ConversionError::InvalidMessageSequence(reason) => (
                    "invalid_request_error",
                    format!("消息序列无效: {}", reason),
                ),
                ConversionError::UnsupportedToolMapping(reason) => (
                    "invalid_request_error",
                    format!("工具映射不支持: {}", reason),
                ),
            };
            tracing::warn!("请求转换失败: {}", e);
            hook.record(0, 0, 0, 0, 0, 0.0, "error");
            let mut resp = (
                StatusCode::BAD_REQUEST,
                Json(ErrorResponse::new(error_type, message)),
            )
                .into_response();
            let trace_id = Uuid::new_v4().to_string();
            attach_custom_headers(
                &mut resp,
                state.custom_headers.as_ref(),
                &early_header_context(&trace_id, &payload.model, &key_ctx, None),
            );
            return resp;
        }
    };

    // Build the Kiro request. profile_arn is injected by the provider layer from the actual
    // credentials; additional_model_request_fields is already filtered by converter model support.
    // H2：发给上游的工具 schema，用于 `<invoke>` 文本合成校验（conversation_state 随后被移走）。
    let invoke_tool_schemas = super::stream::invoke_tool_schemas_from_state(
        &conversion_result.conversation_state,
        &conversion_result.known_tool_names,
    );
    let upstream_thinking = conversion_result.upstream_thinking;
    let kiro_request = KiroRequest {
        conversation_state: conversion_result.conversation_state,
        profile_arn: None,
        additional_model_request_fields: conversion_result.additional_model_request_fields,
    };

    let request_body = match serde_json::to_string(&kiro_request) {
        Ok(body) => body,
        Err(e) => {
            tracing::error!("序列化请求失败: {}", e);
            hook.record(0, 0, 0, 0, 0, 0.0, "error");
            let mut resp = (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorResponse::new(
                    "internal_error",
                    format!("序列化请求失败: {}", e),
                )),
            )
                .into_response();
            let trace_id = Uuid::new_v4().to_string();
            attach_custom_headers(
                &mut resp,
                state.custom_headers.as_ref(),
                &early_header_context(&trace_id, &payload.model, &key_ctx, None),
            );
            return resp;
        }
    };

    tracing::debug!("Kiro request body: {}", request_body);

    // 计算总 input tokens
    let total_input_tokens = token::count_all_tokens_ref(
        &payload.model,
        payload.system.as_deref(),
        &payload.messages,
        payload.tools.as_deref(),
    ) as i32;

    // 检查是否启用了thinking
    let thinking_enabled = payload
        .thinking
        .as_ref()
        .map(|t| t.is_enabled())
        .unwrap_or(false);

    let tool_name_map = conversion_result.tool_name_map;
    let known_tool_names = conversion_result.known_tool_names;

    // CacheMeter：根据 cache_control 断点查 / 写中转层提示词缓存（estimate 口径）。
    let cache_usage = match state.cache_meter.as_ref() {
        Some(cache) => {
            super::cache_metering::compute_cache_usage(cache, &payload, key_ctx.key_id).await
        }
        None => super::cache_metering::CacheUsage::default(),
    };

    let tracer = std::sync::Arc::new(RequestTracer::new(
        &state,
        RequestTraceOptions {
            key_ctx: key_ctx.clone(),
            model: original_model.clone(),
            is_stream: payload.stream,
            started_at: request_started,
        },
    ));
    tracer.set_thinking_request(client_effort, upstream_thinking);

    let extract_thinking =
        (state.extract_thinking || payload.output_config.is_some()) && thinking_enabled;
    let effective_model = payload.model.clone();
    let is_stream = payload.stream;
    let refusal_fallback = match fallback_resolution {
        RefusalFallbackResolution::Sticky { target_model } => {
            tracer.record_sticky_fallback(target_model);
            None
        }
        RefusalFallbackResolution::Armed {
            manager,
            original_model,
            target_model,
            conversation_id,
        } => Some(RefusalFallbackPlan {
            manager,
            original_model,
            target_model,
            conversation_id,
            payload,
            tool_compatibility_mode: state.tool_compatibility_mode,
        }),
        RefusalFallbackResolution::None => None,
    };

    if is_stream {
        // Stream content immediately; final usage arrives in message_delta.
        handle_cc_stream_request(
            provider,
            &request_body,
            &effective_model,
            // L7：流式与非流式一致，遵守 extractThinking 配置。
            extract_thinking,
            tool_name_map,
            known_tool_names,
            invoke_tool_schemas,
            hook,
            total_input_tokens,
            cache_usage,
            tracer,
            key_ctx.group.clone(),
            structured_schema.clone(),
            state.custom_headers.clone(),
            refusal_fallback,
        )
        .await
    } else {
        // 非流式响应：仅在配置开启时提取 thinking 块
        handle_non_stream_request(
            provider,
            &request_body,
            &effective_model,
            total_input_tokens,
            extract_thinking,
            tool_name_map,
            known_tool_names,
            invoke_tool_schemas,
            hook,
            cache_usage,
            tracer,
            key_ctx.group.clone(),
            structured_schema.clone(),
            state.custom_headers.clone(),
            refusal_fallback,
        )
        .await
    }
}

/// Claude Code uses the live stream too. Initial usage is an estimate;
/// message_delta carries the final provider usage without delaying content.
#[allow(clippy::too_many_arguments)]
async fn handle_cc_stream_request(
    provider: std::sync::Arc<crate::kiro::provider::KiroProvider>,
    request_body: &str,
    model: &str,
    thinking_enabled: bool,
    tool_name_map: std::collections::HashMap<String, String>,
    known_tool_names: std::collections::HashSet<String>,
    invoke_tool_schemas: super::stream::InvokeToolSchemas,
    hook: UsageRecordHook,
    fallback_input_tokens: i32,
    cache_usage: super::cache_metering::CacheUsage,
    tracer: std::sync::Arc<RequestTracer>,
    group: Option<String>,
    structured_schema: Option<serde_json::Value>,
    custom_headers: Option<crate::model::custom_headers::CustomHeadersManager>,
    refusal_fallback: Option<RefusalFallbackPlan>,
) -> Response {
    handle_stream_request(
        provider,
        request_body,
        model,
        fallback_input_tokens,
        thinking_enabled,
        false,
        tool_name_map,
        known_tool_names,
        invoke_tool_schemas,
        hook,
        cache_usage,
        tracer,
        group,
        structured_schema,
        custom_headers,
        refusal_fallback,
    )
    .await
}

/// 请求体没带 metadata.user_id 时，用会话亲和请求头（x-session-affinity 等）补上。
/// pi-ai 系客户端（例如 DeepSeek Harness）不发 metadata.user_id，只在请求头里带会话 id。不补的话：缓存计量拿不到
/// 会话隔离种子，缓存读写恒为 0；conversationId 每次随机，按会话固定账号的路由不命中。
/// 客户端自己带了 user_id 时不覆盖。
fn fill_session_metadata_from_headers(payload: &mut MessagesRequest, headers: &HeaderMap) {
    let has_user_id = payload
        .metadata
        .as_ref()
        .and_then(|m| m.user_id.as_deref())
        .is_some_and(|s| !s.trim().is_empty());
    if has_user_id {
        return;
    }
    if let Some(metadata) = super::openai::resolve_session_metadata(None, headers) {
        payload.metadata = Some(metadata);
    }
}

/// `POST /v1/messages` 路由入口：先按请求头补会话 metadata，再交给 post_messages。
pub async fn post_messages_route(
    State(state): State<AppState>,
    Extension(key_ctx): Extension<KeyContext>,
    headers: HeaderMap,
    JsonExtractor(mut payload): JsonExtractor<MessagesRequest>,
) -> Response {
    fill_session_metadata_from_headers(&mut payload, &headers);
    post_messages(State(state), Extension(key_ctx), JsonExtractor(payload)).await
}

/// `POST /cc/v1/messages` 路由入口：先按请求头补会话 metadata，再交给 post_messages_cc。
pub async fn post_messages_cc_route(
    State(state): State<AppState>,
    Extension(key_ctx): Extension<KeyContext>,
    headers: HeaderMap,
    JsonExtractor(mut payload): JsonExtractor<MessagesRequest>,
) -> Response {
    fill_session_metadata_from_headers(&mut payload, &headers);
    post_messages_cc(State(state), Extension(key_ctx), JsonExtractor(payload)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kiro::model::available_models::ListAvailableModelsResponse;

    #[test]
    fn session_affinity_header_scopes_cache_metering() {
        use crate::anthropic::cache_metering::{CacheMeter, compute_cache_usage_sync};
        use crate::anthropic::types::{CacheControl, Message as AMessage, Metadata};
        let body = "conversation prefix that stays stable ".repeat(20);
        let make = |headers: &HeaderMap| {
            let mut req = MessagesRequest {
                model: "claude-opus-4-8".to_string(),
                max_tokens: 64,
                messages: vec![
                    AMessage { role: "user".into(), content: serde_json::json!([{"type": "text", "text": body}]) },
                    AMessage { role: "assistant".into(), content: serde_json::json!([{"type": "text", "text": body}]) },
                    AMessage { role: "user".into(), content: serde_json::json!([{"type": "text", "text": body}]) },
                ],
                stream: false,
                system: None,
                tools: None,
                tool_choice: None,
                thinking: None,
                output_config: None,
                metadata: None,
                cache_control: Some(CacheControl { cache_type: "ephemeral".to_string(), ttl: None }),
            };
            fill_session_metadata_from_headers(&mut req, headers);
            req
        };
        let dsh = |uuid: &str| {
            let mut h = HeaderMap::new();
            h.insert("x-session-affinity", format!("session-{uuid}").parse().unwrap());
            h
        };
        let a = dsh("0b4445e1-f5be-49e1-87ce-62bbc28ad705");
        let b = dsh("67e55044-10b1-426f-9247-bb680e5fe0c8");
        let none = HeaderMap::new();
        let cache = CacheMeter::new(None);
        assert_eq!(compute_cache_usage_sync(&cache, &make(&a), 0).cache_read, 0, "首轮只写不读");
        assert_eq!(compute_cache_usage_sync(&cache, &make(&b), 0).cache_read, 0, "不同会话不串");
        assert!(compute_cache_usage_sync(&cache, &make(&a), 0).cache_read > 0, "同一会话第二轮应如实上报命中");
        assert_eq!(compute_cache_usage_sync(&cache, &make(&none), 0).cache_read, 0, "没有会话头时仍不模拟跨用户命中");

        let mut own = make(&none);
        own.metadata = Some(Metadata { user_id: Some("user_x_account__session_123e4567-e89b-12d3-a456-426614174000".into()) });
        fill_session_metadata_from_headers(&mut own, &a);
        assert_eq!(
            own.metadata.unwrap().user_id.as_deref(),
            Some("user_x_account__session_123e4567-e89b-12d3-a456-426614174000"),
            "客户端自带的 user_id 不被请求头覆盖"
        );
    }
    use crate::model::config::ToolCompatibilityMode;

    #[test]
    fn count_tokens_includes_structured_output_instruction() {
        let request = |output_config: serde_json::Value| -> CountTokensRequest {
            serde_json::from_value(json!({
                "model": "claude-sonnet-4-6",
                "messages": [{"role": "user", "content": "Is the goal done?"}],
                "output_config": output_config
            }))
            .unwrap()
        };
        let schema = json!({"type": "object", "properties": {"ok": {"type": "boolean"}}, "required": ["ok"]});
        let mut with_format = request(json!({"format": {"type": "json_schema", "schema": schema}}));
        assert!(append_schema_instruction(with_format.output_config.as_ref(), &mut with_format.system).is_some());
        let system = with_format.system.as_ref().unwrap();
        assert_eq!(system.len(), 1);
        assert!(system[0].text.contains("\"ok\""));
        // 不带 format：不注入
        let mut plain = request(json!({"effort": "high"}));
        assert!(append_schema_instruction(plain.output_config.as_ref(), &mut plain.system).is_none());
        assert!(plain.system.is_none());
        // output_config 不会被转发给外部 count_tokens API
        assert!(serde_json::to_value(&with_format).unwrap().get("output_config").is_none());
    }

    #[test]
    fn opus_4_6_thinking_override_keeps_output_format() {
        let mut payload: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-opus-4-6-thinking",
            "messages": [{"role": "user", "content": "hi"}],
            "output_config": {"format": {"type": "json_schema", "schema": {"type": "object"}}}
        }))
        .unwrap();
        override_thinking_from_model_name(&mut payload);
        let config = payload.output_config.as_ref().unwrap();
        assert_eq!(config.effort, "high");
        assert!(config.json_schema().is_some());
        assert!(inject_system_instruction(&mut payload).is_some());
    }

    #[test]
    fn thinking_suffix_preserves_budget_and_explicit_effort() {
        for (model, effort) in [("claude-sonnet-5.5-thinking", "low"), ("gpt-5.6-sol-thinking", "low")] {
            let mut payload: MessagesRequest = serde_json::from_value(json!({
                "model": model,
                "messages": [{"role": "user", "content": "hello"}],
                "thinking": {"type": "enabled", "budget_tokens": 3000}
            })).unwrap();
            override_thinking_from_model_name(&mut payload);
            assert_eq!(payload.thinking.as_ref().unwrap().thinking_type, "adaptive");
            let conversion = convert_request_with_mode(&payload, ToolCompatibilityMode::ClaudeCode).unwrap();
            let fields = conversion.additional_model_request_fields.unwrap();
            let actual = if model.starts_with("gpt-") {
                fields.reasoning.unwrap().effort
            } else {
                fields.output_config.unwrap().effort
            };
            assert_eq!(actual, effort);
        }

        let mut payload: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-opus-4-6-thinking",
            "messages": [{"role": "user", "content": "hello"}],
            "thinking": {"type": "enabled", "budget_tokens": 3000},
            "output_config": {"effort": "medium", "format": {"type": "json_schema", "schema": {"type": "object"}}}
        })).unwrap();
        override_thinking_from_model_name(&mut payload);
        let output = payload.output_config.unwrap();
        assert_eq!(output.effort, "medium");
        assert!(output.json_schema().is_some());
    }

    #[test]
    fn dropped_stream_settles_latest_usage_exactly_once() {
        let aggregator = std::sync::Arc::new(crate::admin::usage_stats::UsageAggregator::new());
        let state = AppState::new(false, ToolCompatibilityMode::Raw).with_usage(
            None,
            None,
            Some(aggregator.clone()),
        );
        let hook = UsageRecordHook::from_state(&state, 0, "test-model".to_string());
        let tracer = std::sync::Arc::new(RequestTracer::new(
            &state,
            RequestTraceOptions {
                key_ctx: KeyContext {
                    key_id: 0,
                    group: None,
                    key_source: TraceKeySource::MasterApiKey,
                    client_ip: None,
                },
                model: "test-model".to_string(),
                is_stream: true,
                started_at: Instant::now(),
            },
        ));
        let mut ctx = StreamContext::new_with_thinking(
            "test-model",
            11,
            false,
            std::collections::HashMap::new(),
            std::collections::HashSet::new(),
        );
        ctx.output_tokens = 7;
        ctx.credits = 0.5;

        let mut settlement = StreamSettlement::new(hook, 42, tracer, &ctx, None);
        settlement.update(&ctx, 123);
        drop(settlement);

        let overview = aggregator.overview();
        assert_eq!(overview.today_calls, 1);
        assert_eq!(overview.today_errors, 1);
        assert_eq!(overview.today_input_tokens, 11);
        assert_eq!(overview.today_output_tokens, 7);
        assert_eq!(overview.today_credits, 0.5);
    }

    /// CC 实时流在客户端断开时：Drop 必须记账 + 落 trace，
    /// 且已产生的用量不能丢（与 /v1 的 StreamSettlement 行为一致）。
    #[test]
    fn dropped_cc_live_stream_settles_usage_and_trace() {
        use crate::admin::trace_db::{TraceQuery, TraceStore};

        let store = std::sync::Arc::new(TraceStore::open_in_memory().unwrap());
        let aggregator = std::sync::Arc::new(crate::admin::usage_stats::UsageAggregator::new());
        let state = AppState::new(false, ToolCompatibilityMode::Raw)
            .with_usage(None, None, Some(aggregator.clone()))
            .with_trace_store(Some(store.clone()));
        let hook = UsageRecordHook::from_state(&state, 0, "test-model".to_string());
        let tracer = std::sync::Arc::new(RequestTracer::new(
            &state,
            RequestTraceOptions {
                key_ctx: KeyContext {
                    key_id: 0,
                    group: None,
                    key_source: TraceKeySource::MasterApiKey,
                    client_ip: None,
                },
                model: "test-model".to_string(),
                is_stream: true,
                started_at: Instant::now(),
            },
        ));
        let mut ctx = StreamContext::new_with_thinking(
            "test-model",
            11,
            false,
            std::collections::HashMap::new(),
            std::collections::HashSet::new(),
        );
        ctx.cache_usage = super::super::cache_metering::CacheUsage::default();

        let mut settlement = StreamSettlement::new(hook, 42, tracer, &ctx, None);
        settlement.update(&ctx, 456);
        drop(settlement);

        // 用量必须落账（不能因取消而丢失）
        let overview = aggregator.overview();
        assert_eq!(overview.today_calls, 1);
        assert_eq!(overview.today_errors, 1);

        // trace 必须留痕，且归类为流中断（而非 abandoned_before_headers）
        let (records, total) = store.query_paged(&TraceQuery {
            limit: 10,
            ..Default::default()
        });
        assert_eq!(total, 1);
        assert_eq!(records[0].final_status, "interrupted");
        assert_eq!(
            records[0].error_type.as_deref(),
            Some(outcome::STREAM_INTERRUPTED)
        );
        assert_eq!(records[0].interrupted_after_bytes, Some(456));
    }

    #[test]
    fn tracer_renumbers_attempts_across_provider_rounds_before_persisting() {
        use crate::admin::trace_db::{TraceQuery, TraceStore};

        let store = std::sync::Arc::new(TraceStore::open_in_memory().unwrap());
        let tracer = RequestTracer {
            store: Some(store.clone()),
            trace_id: "gpt-websearch-trace".to_string(),
            ts: Utc::now().to_rfc3339(),
            key_id: 7,
            key_source: TraceKeySource::ClientKey,
            client_ip: None,
            model: "gpt-5.6-luna".to_string(),
            is_stream: false,
            started_at: Instant::now(),
            first_token_at: parking_lot::Mutex::new(None),
            attempts: parking_lot::Mutex::new(Vec::new()),
            route: parking_lot::Mutex::new(None),
            client_effort: parking_lot::Mutex::new(None),
            upstream_effort: parking_lot::Mutex::new(None),
            returned_thinking: parking_lot::Mutex::new(None),
            stop_reason: parking_lot::Mutex::new(None),
            fallback_model: parking_lot::Mutex::new(None),
            refusal_detail: parking_lot::Mutex::new(None),
            finalized: std::sync::atomic::AtomicBool::new(false),
            upstream_headers_received: std::sync::atomic::AtomicBool::new(false),
        };

        let attempt = |attempt, credential_id, outcome: &str| TraceAttempt {
            attempt,
            credential_id,
            endpoint: "ide".to_string(),
            http_status: Some(200),
            outcome: outcome.to_string(),
            error_snippet: None,
            duration_ms: 10,
        };

        // First provider round reports local attempts 0,1; the next round starts at 0 again.
        tracer.on_attempt(attempt(0, 11, outcome::TRANSIENT));
        tracer.on_attempt(attempt(1, 12, outcome::SUCCESS));
        tracer.on_attempt(attempt(0, 13, outcome::SUCCESS));
        tracer.finalize(
            "success",
            None,
            None,
            None,
            TraceUsage {
                input_tokens: 101,
                output_tokens: 23,
                cache_creation_tokens: 7,
                cache_read_tokens: 89,
                credits: 0.25,
                source: UsageSource::Simulated,
            },
        );

        let (records, total) = store.query_paged(&TraceQuery {
            model: Some("gpt-5.6-luna".to_string()),
            limit: 10,
            ..Default::default()
        });
        assert_eq!(total, 1);
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.final_credential_id, 13);
        assert_eq!(record.total_attempts, 3);
        assert_eq!(
            record
                .attempts
                .iter()
                .map(|a| a.attempt)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert_eq!(record.input_tokens, 101);
        assert_eq!(record.output_tokens, 23);
        assert_eq!(record.cache_creation_tokens, 7);
        assert_eq!(record.cache_read_tokens, 89);
        assert_eq!(record.credits, 0.25);
    }

    #[test]
    fn tracer_only_marks_first_token_for_streaming_requests() {
        let mut tracer = RequestTracer {
            store: None,
            trace_id: "first-token-trace".to_string(),
            ts: Utc::now().to_rfc3339(),
            key_id: 0,
            key_source: TraceKeySource::MasterApiKey,
            client_ip: None,
            model: "claude-sonnet-4".to_string(),
            is_stream: false,
            started_at: Instant::now(),
            first_token_at: parking_lot::Mutex::new(None),
            attempts: parking_lot::Mutex::new(Vec::new()),
            route: parking_lot::Mutex::new(None),
            client_effort: parking_lot::Mutex::new(None),
            upstream_effort: parking_lot::Mutex::new(None),
            returned_thinking: parking_lot::Mutex::new(None),
            stop_reason: parking_lot::Mutex::new(None),
            fallback_model: parking_lot::Mutex::new(None),
            refusal_detail: parking_lot::Mutex::new(None),
            finalized: std::sync::atomic::AtomicBool::new(false),
            upstream_headers_received: std::sync::atomic::AtomicBool::new(false),
        };

        tracer.mark_first_token();
        assert!(tracer.first_token_at.lock().is_none());

        tracer.is_stream = true;
        tracer.mark_first_token();
        let first = *tracer.first_token_at.lock();
        assert!(first.is_some());

        tracer.mark_first_token();
        assert_eq!(*tracer.first_token_at.lock(), first);
    }

    #[test]
    fn tracer_uses_terminal_mcp_attempt_for_failure_fields() {
        use crate::admin::trace_db::{TraceQuery, TraceStore};

        let store = std::sync::Arc::new(TraceStore::open_in_memory().unwrap());
        let tracer = RequestTracer {
            store: Some(store.clone()),
            trace_id: "mcp-failure-trace".to_string(),
            ts: Utc::now().to_rfc3339(),
            key_id: 0,
            key_source: TraceKeySource::MasterApiKey,
            client_ip: None,
            model: "claude-sonnet-4".to_string(),
            is_stream: true,
            started_at: Instant::now(),
            first_token_at: parking_lot::Mutex::new(None),
            attempts: parking_lot::Mutex::new(Vec::new()),
            route: parking_lot::Mutex::new(None),
            client_effort: parking_lot::Mutex::new(None),
            upstream_effort: parking_lot::Mutex::new(None),
            returned_thinking: parking_lot::Mutex::new(None),
            stop_reason: parking_lot::Mutex::new(None),
            fallback_model: parking_lot::Mutex::new(None),
            refusal_detail: parking_lot::Mutex::new(None),
            finalized: std::sync::atomic::AtomicBool::new(false),
            upstream_headers_received: std::sync::atomic::AtomicBool::new(false),
        };
        let attempt = |credential_id, endpoint: &str, status, attempt_outcome: &str| TraceAttempt {
            attempt: 0,
            credential_id,
            endpoint: endpoint.to_string(),
            http_status: Some(status),
            outcome: attempt_outcome.to_string(),
            error_snippet: None,
            duration_ms: 10,
        };

        tracer.on_attempt(attempt(11, "ide", 200, outcome::SUCCESS));
        tracer.on_attempt(attempt(29, "cli", 503, outcome::TRANSIENT));
        tracer.finalize(
            "error",
            last_attempt_outcome(&tracer),
            Some("MCP request failed"),
            None,
            TraceUsage::zero(),
        );

        let (records, total) = store.query_paged(&TraceQuery {
            limit: 10,
            ..Default::default()
        });
        assert_eq!(total, 1);
        let record = &records[0];
        assert_eq!(record.final_credential_id, 29);
        assert_eq!(record.error_type.as_deref(), Some(outcome::TRANSIENT));
        assert_eq!(record.total_attempts, 2);
        assert_eq!(record.attempts[0].endpoint, "ide");
        assert_eq!(record.attempts[1].endpoint, "cli");
    }

    /// 从未显式 finalize → Drop 兜底补一条 abandoned 记录（attempts=0 / first_token=None）。
    #[test]
    fn tracer_drop_records_abandoned_when_never_finalized() {
        use crate::admin::trace_db::{TraceQuery, TraceStore};

        let store = std::sync::Arc::new(TraceStore::open_in_memory().unwrap());
        {
            let _tracer = RequestTracer {
                store: Some(store.clone()),
                trace_id: "abandoned-trace".to_string(),
                ts: Utc::now().to_rfc3339(),
                key_id: 0,
                key_source: TraceKeySource::MasterApiKey,
                model: "claude-sonnet-5".to_string(),
                is_stream: true,
                started_at: Instant::now(),
                first_token_at: parking_lot::Mutex::new(None),
                attempts: parking_lot::Mutex::new(Vec::new()),
                client_ip: None,
                route: parking_lot::Mutex::new(None),
                client_effort: parking_lot::Mutex::new(None),
                upstream_effort: parking_lot::Mutex::new(None),
                returned_thinking: parking_lot::Mutex::new(None),
                stop_reason: parking_lot::Mutex::new(None),
                fallback_model: parking_lot::Mutex::new(None),
                refusal_detail: parking_lot::Mutex::new(None),
                finalized: std::sync::atomic::AtomicBool::new(false),
                upstream_headers_received: std::sync::atomic::AtomicBool::new(false),
            };
            // 不调用任何 finalize，直接离开作用域触发 Drop
        }

        let (records, total) = store.query_paged(&TraceQuery {
            limit: 10,
            ..Default::default()
        });
        assert_eq!(total, 1, "Drop 应兜底落一行");
        let record = &records[0];
        assert_eq!(record.final_status, "interrupted");
        assert_eq!(
            record.error_type.as_deref(),
            Some(outcome::ABANDONED_BEFORE_HEADERS)
        );
        assert_eq!(record.total_attempts, 0);
        assert_eq!(record.first_token_ms, None);
        assert_eq!(record.interrupted_after_bytes, None);
    }

    /// provider 已返回 response headers 后、body 收尾前请求被取消：不能误报为等头阶段
    /// 中断。这个覆盖非流式 body 读取，以及未来忘记安装 stream settlement 的新路径。
    #[test]
    fn tracer_drop_records_stream_interrupted_after_headers_arrive() {
        use crate::admin::trace_db::{TraceQuery, TraceStore};

        let store = std::sync::Arc::new(TraceStore::open_in_memory().unwrap());
        {
            let tracer = RequestTracer {
                store: Some(store.clone()),
                trace_id: "headers-arrived-trace".to_string(),
                ts: Utc::now().to_rfc3339(),
                key_id: 0,
                key_source: TraceKeySource::MasterApiKey,
                model: "claude-sonnet-5".to_string(),
                is_stream: true,
                started_at: Instant::now(),
                first_token_at: parking_lot::Mutex::new(None),
                attempts: parking_lot::Mutex::new(Vec::new()),
                client_ip: None,
                route: parking_lot::Mutex::new(None),
                client_effort: parking_lot::Mutex::new(None),
                upstream_effort: parking_lot::Mutex::new(None),
                returned_thinking: parking_lot::Mutex::new(None),
                stop_reason: parking_lot::Mutex::new(None),
                fallback_model: parking_lot::Mutex::new(None),
                refusal_detail: parking_lot::Mutex::new(None),
                finalized: std::sync::atomic::AtomicBool::new(false),
                upstream_headers_received: std::sync::atomic::AtomicBool::new(false),
            };
            tracer.mark_upstream_headers_received();
            // 不调用 finalize，直接离开作用域模拟 headers 已到后 handler/body 被取消。
        }

        let (records, total) = store.query_paged(&TraceQuery {
            limit: 10,
            ..Default::default()
        });
        assert_eq!(total, 1, "Drop 应兜底落一行");
        assert_eq!(records[0].final_status, "interrupted");
        assert_eq!(
            records[0].error_type.as_deref(),
            Some(outcome::STREAM_INTERRUPTED)
        );
        assert_eq!(records[0].first_token_ms, None);
    }

    /// 已显式 finalize 的请求：Drop 走幂等守卫，不得再写第二行、也不得覆盖原记录。
    #[test]
    fn tracer_drop_is_noop_when_already_finalized() {
        use crate::admin::trace_db::{TraceQuery, TraceStore};

        let store = std::sync::Arc::new(TraceStore::open_in_memory().unwrap());
        {
            let tracer = RequestTracer {
                store: Some(store.clone()),
                trace_id: "finalized-trace".to_string(),
                ts: Utc::now().to_rfc3339(),
                key_id: 0,
                key_source: TraceKeySource::MasterApiKey,
                model: "claude-sonnet-5".to_string(),
                is_stream: false,
                started_at: Instant::now(),
                first_token_at: parking_lot::Mutex::new(None),
                attempts: parking_lot::Mutex::new(Vec::new()),
                client_ip: None,
                route: parking_lot::Mutex::new(None),
                client_effort: parking_lot::Mutex::new(None),
                upstream_effort: parking_lot::Mutex::new(None),
                returned_thinking: parking_lot::Mutex::new(None),
                stop_reason: parking_lot::Mutex::new(None),
                fallback_model: parking_lot::Mutex::new(None),
                refusal_detail: parking_lot::Mutex::new(None),
                finalized: std::sync::atomic::AtomicBool::new(false),
                upstream_headers_received: std::sync::atomic::AtomicBool::new(false),
            };
            tracer.finalize("success", None, None, None, TraceUsage::zero());
            // 离开作用域触发 Drop —— 应被幂等守卫拦下
        }

        let (records, total) = store.query_paged(&TraceQuery {
            limit: 10,
            ..Default::default()
        });
        assert_eq!(total, 1, "已 finalize 后 Drop 不得再写一行");
        assert_eq!(records[0].final_status, "success");
        assert_eq!(records[0].error_type, None);
    }

    #[test]
    fn discarded_tracer_does_not_record_cancellation() {
        use crate::admin::trace_db::{TraceQuery, TraceStore};
        let store = std::sync::Arc::new(TraceStore::open_in_memory().unwrap());
        {
            let tracer = RequestTracer {
                store: Some(store.clone()),
                trace_id: "discarded-trace".to_string(),
                ts: Utc::now().to_rfc3339(),
                key_id: 0,
                key_source: TraceKeySource::MasterApiKey,
                client_ip: None,
                model: "test".to_string(),
                is_stream: false,
                started_at: Instant::now(),
                first_token_at: parking_lot::Mutex::new(None),
                attempts: parking_lot::Mutex::new(Vec::new()),
                route: parking_lot::Mutex::new(None),
                client_effort: parking_lot::Mutex::new(None),
                upstream_effort: parking_lot::Mutex::new(None),
                returned_thinking: parking_lot::Mutex::new(None),
                stop_reason: parking_lot::Mutex::new(None),
                fallback_model: parking_lot::Mutex::new(None),
                refusal_detail: parking_lot::Mutex::new(None),
                finalized: std::sync::atomic::AtomicBool::new(false),
                upstream_headers_received: std::sync::atomic::AtomicBool::new(false),
            };
            tracer.discard();
        }
        let (_, total) = store.query_paged(&TraceQuery { limit: 10, ..Default::default() });
        assert_eq!(total, 0);
    }

    #[test]
    fn tracer_persists_thinking_consistency_and_stop_reason() {
        use crate::admin::trace_db::{
            TraceQuery, TraceStore, returned_thinking_mode as rtm, thinking_match as tm,
        };

        let store = std::sync::Arc::new(TraceStore::open_in_memory().unwrap());
        {
            let tracer = RequestTracer {
                store: Some(store.clone()),
                trace_id: "thinking-trace".to_string(),
                ts: Utc::now().to_rfc3339(),
                key_id: 1,
                key_source: TraceKeySource::ClientKey,
                client_ip: None,
                model: "claude-opus-4-6".to_string(),
                is_stream: true,
                started_at: Instant::now(),
                first_token_at: parking_lot::Mutex::new(None),
                attempts: parking_lot::Mutex::new(Vec::new()),
                route: parking_lot::Mutex::new(None),
                client_effort: parking_lot::Mutex::new(None),
                upstream_effort: parking_lot::Mutex::new(None),
                returned_thinking: parking_lot::Mutex::new(None),
                stop_reason: parking_lot::Mutex::new(None),
                fallback_model: parking_lot::Mutex::new(None),
                refusal_detail: parking_lot::Mutex::new(None),
                finalized: std::sync::atomic::AtomicBool::new(false),
                upstream_headers_received: std::sync::atomic::AtomicBool::new(true),
            };
            tracer.set_thinking_request(
                "adaptive:xhigh".to_string(),
                "output_config:high".to_string(),
            );
            tracer.set_returned_thinking(rtm::NATIVE, 650);
            tracer.set_stop_reason("end_turn");
            tracer.finalize("success", None, None, None, TraceUsage::zero());
        }

        let (records, total) = store.query_paged(&TraceQuery {
            only_thinking_mismatch: true,
            limit: 10,
            ..Default::default()
        });
        assert_eq!(total, 1);
        assert_eq!(records[0].client_effort.as_deref(), Some("adaptive:xhigh"));
        assert_eq!(records[0].upstream_effort.as_deref(), Some("output_config:high"));
        assert_eq!(records[0].returned_thinking_mode.as_deref(), Some(rtm::NATIVE));
        assert_eq!(records[0].returned_thinking_chars, Some(650));
        assert_eq!(records[0].thinking_match.as_deref(), Some(tm::DOWNGRADED));
        assert_eq!(records[0].stop_reason.as_deref(), Some("end_turn"));
    }

    #[test]
    fn account_suspended_attempt_is_preserved_as_request_error_type() {
        assert_eq!(
            canonical_attempt_outcome(outcome::ACCOUNT_SUSPENDED),
            outcome::ACCOUNT_SUSPENDED
        );
    }

    #[test]
    fn bedrock_client_validation_errors_map_to_400() {
        // 客户端校验错误必须映射为 400（而非 5xx），否则会被 provider 当作上游
        // 瞬态错误触发冷却，放大成 503 风暴。识别逻辑集中在 endpoint 层。
        for needle in [
            // 精确 reason（provider 错误串里嵌着上游 body）
            "非流式 API 请求失败: 500 {\"reason\":\"TOOL_USE_RESULT_MISMATCH\"}",
            // message 级特异短语（纯文本报文）
            "Expected toolResult blocks but found none",
        ] {
            let resp = map_provider_error(anyhow::anyhow!(needle.to_string()));
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "错误串 `{needle}` 应映射为 400"
            );
        }
    }

    #[test]
    fn generic_upstream_error_still_maps_to_502() {
        // 回归：普通上游错误不应被新分支误伤，仍应是 502 BAD_GATEWAY。
        let resp = map_provider_error(anyhow::anyhow!("connection reset by peer"));
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        // 回归：宽泛的 ValidationException 不再被当作客户端校验错误而误判为 400，
        // 仍按上游错误走 502（避免把可重试故障误杀）。
        let resp = map_provider_error(anyhow::anyhow!(
            "ValidationException: transient backend issue".to_string()
        ));
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    }

    #[test]
    fn upstream_rate_limit_maps_to_429_with_retry_after() {
        let err = crate::kiro::error::UpstreamRateLimitError::new(Some("1800".to_string()));
        let resp = map_provider_error(err.into());

        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(resp.headers().get(header::RETRY_AFTER).unwrap(), "1800");
    }

    #[test]
    fn upstream_rate_limit_drops_invalid_retry_after() {
        let err =
            crate::kiro::error::UpstreamRateLimitError::new(Some("not-a-retry-delay".to_string()));
        let resp = map_provider_error(err.into());

        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(resp.headers().get(header::RETRY_AFTER).is_none());
    }

    #[tokio::test]
    async fn typed_context_overflow_maps_to_stable_400() {
        let resp = map_provider_error(crate::kiro::error::UpstreamContextOverflowError.into());
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Context window is full"));
    }

    #[tokio::test]
    async fn generic_upstream_error_does_not_expose_raw_body() {
        let secret = "aws-account=123456789012 request-id=private-request";
        let resp = map_provider_error(anyhow::anyhow!(secret));
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(!body.contains(secret));
        assert!(body.contains("Upstream API request failed"));
    }

    #[test]
    fn non_stream_native_thinking_precedes_redacted_and_text() {
        let content = build_non_stream_content(
            true,
            "final answer".to_string(),
            "native thinking".to_string(),
            Some("real-signature".to_string()),
            vec!["encrypted-thinking".to_string()],
        );

        assert_eq!(content.len(), 3);
        assert_eq!(content[0]["type"], "thinking");
        assert_eq!(content[0]["thinking"], "native thinking");
        assert_eq!(content[0]["signature"], "real-signature");
        assert_eq!(content[1]["type"], "redacted_thinking");
        assert_eq!(content[1]["data"], "encrypted-thinking");
        assert_eq!(content[2]["type"], "text");
        assert_eq!(content[2]["text"], "final answer");
    }

    #[test]
    fn non_stream_legacy_thinking_extraction_still_works_without_native_reasoning() {
        let content = build_non_stream_content(
            true,
            "<thinking>legacy thinking</thinking>\n\nfinal answer".to_string(),
            String::new(),
            None,
            Vec::new(),
        );

        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "thinking");
        assert_eq!(content[0]["thinking"], "legacy thinking");
        assert_eq!(
            content[0]["signature"],
            crate::anthropic::stream::THINKING_SIGNATURE_PLACEHOLDER
        );
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[1]["text"], "final answer");
    }

    #[test]
    fn non_stream_native_thinking_is_not_text_when_thinking_disabled() {
        let content = build_non_stream_content(
            false,
            String::new(),
            "native thinking fallback".to_string(),
            Some("ignored-signature".to_string()),
            vec!["ignored-redacted".to_string()],
        );

        assert!(content.is_empty());
        // A client replaying these content blocks cannot reintroduce the
        // suppressed reasoning as text on the next turn.
        assert!(!serde_json::to_string(&content).unwrap().contains("native thinking"));
    }

    #[test]
    fn non_stream_disabled_thinking_keeps_only_visible_answer() {
        let content = build_non_stream_content(
            false,
            "answer".into(),
            "private reasoning".into(),
            Some("private-signature".into()),
            vec!["private-redacted".into()],
        );
        assert_eq!(content, vec![json!({"type": "text", "text": "answer"})]);
    }

    #[test]
    fn non_stream_thinking_only_preserves_type_and_signature_when_enabled() {
        let content = build_non_stream_content(
            true,
            String::new(),
            "native reasoning".into(),
            Some("real-signature".into()),
            Vec::new(),
        );
        assert_eq!(content, vec![json!({
            "type": "thinking", "thinking": "native reasoning",
            "signature": "real-signature"
        })]);
    }

    #[test]
    fn dynamic_models_do_not_synthesize_claude_thinking_alias() {
        let models = aggregate_available_models(vec![UpstreamModel {
            model_id: "claude-opus-5".to_string(),
            model_name: Some("Claude Opus 5".to_string()),
            description: None,
            token_limits: None,
            rate_multiplier: None,
            rate_unit: None,
            additional_model_request_fields_schema: None,
        }]);
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();

        assert!(ids.contains(&"claude-opus-5"));
        assert!(!ids.contains(&"claude-opus-5-thinking"));
    }

    #[test]
    fn count_image_budget_handles_empty() {
        let req: super::super::types::MessagesRequest = serde_json::from_str(
            r#"{
            "model": "claude-opus-4-7",
            "max_tokens": 100,
            "messages": []
        }"#,
        )
        .unwrap();
        let stats = count_image_budget(&req);
        assert_eq!(stats.count, 0);
        assert_eq!(stats.total_b64_bytes, 0);
        assert_eq!(stats.largest_b64_bytes, 0);
    }

    #[test]
    fn count_image_budget_counts_inline_base64() {
        let req: super::super::types::MessagesRequest = serde_json::from_str(r#"{
            "model": "claude-opus-4-7",
            "max_tokens": 100,
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "hi"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA1111"}},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "BBBBBBBBBB"}},
                    {"type": "image", "source": {"type": "url", "url": "https://example.com/x.png"}}
                ]
            }]
        }"#).unwrap();
        let stats = count_image_budget(&req);
        assert_eq!(stats.count, 2);
        assert_eq!(stats.total_b64_bytes, 18);
        assert_eq!(stats.largest_b64_bytes, 10);
    }

    #[test]
    fn count_image_budget_skips_url_only_images() {
        let req: super::super::types::MessagesRequest = serde_json::from_str(
            r#"{
            "model": "claude-opus-4-7",
            "max_tokens": 100,
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "image", "source": {"type": "url", "url": "https://example.com/x.png"}}
                ]
            }]
        }"#,
        )
        .unwrap();
        let stats = count_image_budget(&req);
        assert_eq!(stats.count, 0);
    }

    #[test]
    fn dynamic_models_merge_metadata_and_do_not_use_input_limit_as_output_limit() {
        let models = aggregate_available_models(vec![
            UpstreamModel {
                model_id: "glm-5".to_string(),
                model_name: None,
                description: Some("first".to_string()),
                token_limits: Some(TokenLimits {
                    max_input_tokens: Some(200_000),
                    max_output_tokens: None,
                }),
                rate_multiplier: Some(1.0),
                rate_unit: None,
                additional_model_request_fields_schema: None,
            },
            UpstreamModel {
                model_id: "glm-5".to_string(),
                model_name: Some("GLM 5".to_string()),
                description: None,
                token_limits: Some(TokenLimits {
                    max_input_tokens: Some(1_000_000),
                    max_output_tokens: Some(32_000),
                }),
                rate_multiplier: Some(1.5),
                rate_unit: Some("Credit".to_string()),
                additional_model_request_fields_schema: None,
            },
        ]);

        assert_eq!(models.len(), 1);
        assert_eq!(models[0].display_name, "GLM 5");
        assert_eq!(models[0].owned_by, "kiro");
        assert_eq!(models[0].context_window, 1_000_000);
        assert_eq!(models[0].max_tokens, 32_000);
        // 多凭据合并：倍率取最大值，单位取第一个非空值
        assert_eq!(models[0].rate_multiplier, Some(1.5));
        assert_eq!(models[0].rate_unit.as_deref(), Some("Credit"));
    }

    #[test]
    fn dynamic_models_expose_rate_and_supported_efforts() {
        let upstream: ListAvailableModelsResponse = serde_json::from_value(serde_json::json!({
            "models": [
                {
                    "modelId": "claude-sonnet-5.5",
                    "rateMultiplier": 1.3,
                    "rateUnit": "Credit",
                    "additionalModelRequestFieldsSchema": {
                        "properties": { "output_config": { "properties": { "effort": {
                            "enum": ["low", "medium", "high", "xhigh", "max"]
                        }}}}
                    }
                },
                { "modelId": "auto", "rateMultiplier": 1.0, "rateUnit": "Credit" },
                { "modelId": "no-rate" }
            ]
        }))
        .unwrap();
        let models = aggregate_available_models_with_custom(upstream.models, &[]);
        let by_id = |id: &str| models.iter().find(|m| m.id == id).unwrap();

        let sonnet = by_id("claude-sonnet-5.5");
        assert_eq!(sonnet.rate_multiplier, Some(1.3));
        assert_eq!(sonnet.rate_unit.as_deref(), Some("Credit"));
        assert_eq!(
            sonnet.supported_efforts,
            vec!["low", "medium", "high", "xhigh", "max"]
        );

        // JSON 输出：有值时带 camelCase 字段；无值时字段省略，保持对既有客户端兼容
        let value = serde_json::to_value(sonnet).unwrap();
        assert_eq!(value["rate_multiplier"], 1.3);
        let bare = serde_json::to_value(by_id("no-rate")).unwrap();
        assert!(bare.get("rate_multiplier").is_none());
        assert!(bare.get("rate_unit").is_none());
        assert!(bare.get("supported_efforts").is_none());
        assert_eq!(by_id("auto").rate_multiplier, Some(1.0));
    }

    #[test]
    fn custom_model_metadata_overrides_dynamic_collision() {
        let custom = crate::model::config::CustomModel {
            id: "gpt-next".to_string(),
            backend_id: "gpt-next".to_string(),
            display_name: Some("Configured GPT".to_string()),
            context_window: Some(500_000),
            max_tokens: Some(12_345),
            supports_reasoning: Some(true),
            owned_by: Some("configured-owner".to_string()),
        };
        let models = aggregate_available_models_with_custom(
            vec![UpstreamModel {
                model_id: "gpt-next".to_string(),
                model_name: Some("Upstream GPT".to_string()),
                description: None,
                token_limits: Some(TokenLimits {
                    max_input_tokens: Some(300_000),
                    max_output_tokens: Some(64_000),
                }),
                rate_multiplier: Some(2.0),
                rate_unit: Some("Credit".to_string()),
                additional_model_request_fields_schema: None,
            }],
            &[custom],
        );

        assert_eq!(models.len(), 1);
        assert_eq!(models[0].display_name, "Configured GPT");
        assert_eq!(models[0].owned_by, "configured-owner");
        assert_eq!(models[0].context_window, 500_000);
        assert_eq!(models[0].max_tokens, 12_345);
        // 自定义别名整体覆盖上游条目，不继承上游倍率
        assert_eq!(models[0].rate_multiplier, None);
    }

    #[test]
    fn non_stream_usage_prefers_sanitized_provider_snapshot() {
        let fallback_cache = super::super::cache_metering::CacheUsage {
            cache_read: 25,
            cache_covered_est: 50,
            prompt_total_est: 100,
        };
        let provider = TokenUsage {
            uncached_input_tokens: 3,
            output_tokens: 11,
            cache_read_input_tokens: 7,
            cache_write_input_tokens: 4,
        };

        assert_eq!(
            resolve_non_stream_usage(100, Some(80), 9, fallback_cache, Some(provider)),
            (3, 11, 4, 7)
        );
    }

    #[test]
    fn non_stream_usage_falls_back_to_context_and_cache_split() {
        let cache_usage = super::super::cache_metering::CacheUsage {
            cache_read: 25,
            cache_covered_est: 50,
            prompt_total_est: 100,
        };

        // context 80 - output 9 = 71，再按 50/100 分摊：35 / 18 / 18。
        // output_tokens 字段本身不受扣减影响，仍是 9。
        assert_eq!(
            resolve_non_stream_usage(100, Some(80), 9, cache_usage, None),
            (35, 9, 18, 18)
        );
        let (input, _, creation, read) =
            resolve_non_stream_usage(100, Some(80), 9, cache_usage, None);
        assert_eq!(
            input + creation + read,
            71,
            "分摊必须发生在扣减之后，三份之和等于修正后的 total"
        );
        // output 必须取正数：若传 -9，错实现（对 fallback 分支也扣减）因
        // output.max(0) == 0 而照样得到 100，这条断言就失去鉴别力。
        // 取 9 后，错实现会得到 91，与期望的 100 不符，立刻暴露。
        assert_eq!(
            resolve_non_stream_usage(100, None, 9, Default::default(), None),
            (100, 9, 0, 0)
        );
        // 负输出的 clamp 另行单独覆盖（口径与上一条互不干扰）。
        assert_eq!(
            resolve_non_stream_usage(100, None, -9, Default::default(), None),
            (100, 0, 0, 0)
        );
    }

    #[test]
    fn max_tokens_must_be_positive() {
        assert!(validate_max_tokens(1).is_ok());
        assert!(validate_max_tokens(0).is_err());
        assert!(validate_max_tokens(-1).is_err());
    }

    /// 每个 SSE 响应都要带 `x-accel-buffering: no`。
    ///
    /// 走源码扫描而非构造响应：SSE 端点散落在 7 个模块且构造成本高，而风险点
    /// 恰是"新增端点时忘了带"。
    #[test]
    fn every_sse_response_disables_proxy_buffering() {
        const SSE_CONTENT_TYPE: &str = r#".header(header::CONTENT_TYPE, "text/event-stream")"#;
        const NO_BUFFERING: &str = r#".header("x-accel-buffering", "no")"#;

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut checked = 0;
        let mut missing = Vec::new();

        let mut stack = vec![root];
        while let Some(path) = stack.pop() {
            for entry in std::fs::read_dir(&path).expect("read src dir") {
                let entry = entry.expect("dir entry");
                let p = entry.path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                if p.extension().and_then(|e| e.to_str()) != Some("rs") {
                    continue;
                }
                let src = std::fs::read_to_string(&p).expect("read rs file");
                for (idx, _) in src.match_indices(SSE_CONTENT_TYPE) {
                    checked += 1;
                    // 头部块紧邻 content-type；按字符截取，避免切断中文注释的 UTF-8 编码。
                    let tail: String = src[idx..].chars().take(400).collect();
                    if !tail.contains(NO_BUFFERING) {
                        let line = src[..idx].lines().count();
                        missing.push(format!("{}:{}", p.display(), line));
                    }
                }
            }
        }

        assert!(checked > 0, "未扫描到任何 SSE 响应，断言失效");
        assert!(
            missing.is_empty(),
            "以下 SSE 响应缺少 `x-accel-buffering: no`：{missing:?}"
        );
    }

    #[test]
    fn fixresp_l11_non_stream_reclaims_trailing_invoke_like_stream() {
        let mut schemas = super::super::stream::InvokeToolSchemas::new();
        schemas.insert(
            "exec_command".to_string(),
            json!({
                "type": "object",
                "properties": {"cmd": {"type": "string"}, "yield_time_ms": {"type": "integer"}},
                "required": ["cmd"]
            }),
        );
        let text = "我来跑一下：\n<invoke name=\"exec_command\">\n<parameter name=\"cmd\">ls</parameter>\n<parameter name=\"yield_time_ms\">500</parameter>\n</invoke>";
        let mut body = json!({"type": "message", "stop_reason": "end_turn", "content": [{"type": "text", "text": text}]});
        reclaim_trailing_invoke_text(&mut body, &schemas, &std::collections::HashMap::new());
        assert_eq!(body["stop_reason"], json!("tool_use"));
        let content = body["content"].as_array().unwrap();
        assert_eq!(content[0], json!({"type": "text", "text": "我来跑一下：\n"}));
        assert_eq!(content[1]["type"], json!("tool_use"));
        assert_eq!(content[1]["input"], json!({"cmd": "ls", "yield_time_ms": 500}));

        // 末尾还有正文：是示例，不合成。
        let example = format!("{text}\n这是示例。");
        let mut body = json!({"stop_reason": "end_turn", "content": [{"type": "text", "text": example}]});
        let before = body.clone();
        reclaim_trailing_invoke_text(&mut body, &schemas, &std::collections::HashMap::new());
        assert_eq!(body, before);
    }

    #[test]
    fn fixresp_m3_upstream_failures_keep_classified_reason() {
        let exc = |t: &str, m: &str| Event::Exception { exception_type: t.into(), message: m.into() };
        let cases = [
            (exc("ThrottlingException", "Rate exceeded for account 123456789012"), "rate_limit_error", StatusCode::TOO_MANY_REQUESTS),
            (exc("com.amazon.aws.codewhisperer#ServiceUnavailableException", "Encountered unexpectedly high load"), "overloaded_error", StatusCode::SERVICE_UNAVAILABLE),
            (Event::Error { error_code: "ValidationException".into(), error_message: "Input is too long for requested model.".into() }, "invalid_request_error", StatusCode::BAD_REQUEST),
            (exc("AccessDeniedException", "User is not authorized for 123456789012"), "permission_error", StatusCode::FORBIDDEN),
            (exc("InternalServerException", "secret-request-id abc"), "api_error", StatusCode::BAD_GATEWAY),
        ];
        for (event, ty, status) in cases {
            let (detail, failure) = upstream_event_error(&event).expect("error event");
            assert_eq!(failure.error_type, ty, "{detail}");
            assert_eq!(failure.status(), status, "{detail}");
            for secret in ["123456789012", "secret-request-id", "com.amazon"] {
                assert!(!failure.message.contains(secret), "{}", failure.message);
            }
        }
        let (_, too_long) = upstream_event_error(&Event::Error {
            error_code: "ValidationException".into(),
            error_message: "Input is too long for requested model.".into(),
        })
        .unwrap();
        assert!(too_long.message.starts_with("prompt is too long"), "{}", too_long.message);
        assert!(upstream_event_error(&exc("ContentLengthExceededException", "x")).is_none());
    }

    #[tokio::test]
    async fn map_provider_error_returns_401_on_no_available_credentials() {
        use axum::body::to_bytes;

        let err = anyhow::Error::new(NoAvailableCredentialsError::new("所有凭据均已禁用（0/2）"));
        let resp = map_provider_error(err);
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"]["type"], "authentication_error");
        assert_eq!(
            json["error"]["message"],
            "No available credentials for this request"
        );
    }

    #[test]
    fn attach_trace_headers_sets_expected_headers() {
        let mut resp = Response::builder()
            .status(StatusCode::OK)
            .body(Body::empty())
            .unwrap();
        let trace_id = "0fc99995-b8cc-46b9-bf25-c44d0e3b1447";
        attach_trace_headers(&mut resp, trace_id);

        assert_eq!(resp.headers().get("x-oneapi-request-id").unwrap(), trace_id);
        assert_eq!(resp.headers().get("x-request-id").unwrap(), trace_id);
    }
}
