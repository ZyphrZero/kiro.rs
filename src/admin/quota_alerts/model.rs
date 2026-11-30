use std::collections::BTreeMap;

use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};

use crate::admin::types::BalanceResponse;
use crate::kiro::token_manager::CredentialEntrySnapshot;

/// 旧版本持久化凭据缺少 `quotaExceededAt` 字段时的兼容占位标识。
pub const LEGACY_QUOTA_EXCEEDED_EPISODE: &str = "legacy";

/// 无 `nextResetAt` 元数据的 `QuotaExceeded` 凭据在池统计中的最长保留窗口（31 天，覆盖完整月度周期）。
pub const UNKNOWN_CYCLE_QUOTA_EXCEEDED_MAX_SECS: f64 = 31.0 * 86_400.0;

/// 过滤合法的上游 `nextResetAt` 时间戳（Unix 秒）。
pub fn valid_reset_timestamp(reset_at: Option<f64>) -> Option<f64> {
    reset_at.filter(|reset| reset.is_finite() && *reset > 0.0 && *reset < 253_402_300_800.0)
}

/// 若凭据当前因 `QuotaExceeded` 被暂停调度，返回本次耗尽周期的唯一标识。
pub fn quota_exceeded_episode(entry: &CredentialEntrySnapshot) -> Option<String> {
    if entry.disabled && entry.disabled_reason.as_deref() == Some("QuotaExceeded") {
        Some(
            entry
                .quota_exceeded_at
                .clone()
                .unwrap_or_else(|| LEGACY_QUOTA_EXCEEDED_EPISODE.to_string()),
        )
    } else {
        None
    }
}

/// 解析 `QuotaExceeded` 发生时间（Unix 秒，保留毫秒精度）；`legacy` 占位返回 `None`。
pub fn parse_quota_exceeded_timestamp(episode: &str) -> Option<f64> {
    DateTime::parse_from_rfc3339(episode)
        .ok()
        .map(|dt| dt.timestamp_millis() as f64 / 1000.0)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AlertMode {
    pub enabled: bool,
    pub thresholds: Vec<u8>,
}

impl Default for AlertMode {
    fn default() -> Self {
        Self {
            enabled: false,
            thresholds: vec![80, 90, 100],
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AlertSettings {
    pub account: AlertMode,
    pub pool: AlertMode,
    pub pool_cooldown_secs: u64,
    pub max_data_age_secs: u64,
}

impl Default for AlertSettings {
    fn default() -> Self {
        Self {
            account: AlertMode::default(),
            pool: AlertMode::default(),
            pool_cooldown_secs: 3600,
            max_data_age_secs: 900,
        }
    }
}

impl AlertSettings {
    pub fn validate(&self) -> Result<(), String> {
        for mode in [&self.account, &self.pool] {
            if mode.thresholds.is_empty()
                || mode.thresholds.len() > 10
                || mode
                    .thresholds
                    .iter()
                    .any(|value| !(1..=100).contains(value))
                || mode.thresholds.windows(2).any(|pair| pair[0] >= pair[1])
            {
                return Err("阈值必须为 1–100 的递增整数，不能重复，最多 10 档".into());
            }
        }
        if !(60..=604_800).contains(&self.pool_cooldown_secs) {
            return Err("账号池冷却时间必须在 60–604800 秒之间".into());
        }
        if !(60..=604_800).contains(&self.max_data_age_secs) {
            return Err("数据有效期必须在 60–604800 秒之间".into());
        }
        Ok(())
    }

    pub fn thresholds(&self) -> Vec<u8> {
        let mut thresholds = self.account.thresholds.clone();
        thresholds.extend(&self.pool.thresholds);
        thresholds.sort_unstable();
        thresholds.dedup();
        thresholds
    }
}

#[derive(Clone, Default)]
pub struct BalanceRound {
    pub completed_at: i64,
    pub balances: BTreeMap<u64, BalanceSample>,
    /// 已确认耗尽所属计费周期已结束、但当前仍处于禁用状态的 `QuotaExceeded` 凭据（value 为确认时的 episode 标识）。
    pub retired_quota_exceeded: BTreeMap<u64, String>,
}

#[derive(Clone)]
pub struct BalanceSample {
    pub queried_at: i64,
    pub balance: Option<BalanceResponse>,
    pub valid_until: Option<f64>,
    pub invalid_quota: bool,
    /// 若该样本是在凭据进入对应 `QuotaExceeded` 状态后确认的封存快照，记录该 episode 标识。
    pub confirmed_quota_exceeded_at: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DataStatus {
    Valid,
    Missing,
    Failed,
    Stale,
    Invalid,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountUsage {
    pub id: u64,
    pub name: String,
    pub quota_exceeded: bool,
    pub status: DataStatus,
    pub queried_at: Option<i64>,
    pub used: Option<f64>,
    pub limit: Option<f64>,
    pub percentage: Option<f64>,
    pub overage_enabled: Option<bool>,
    pub next_reset_at: Option<i64>,
}

impl AccountUsage {
    pub fn from_sample(
        id: u64,
        name: String,
        quota_exceeded_episode: Option<&str>,
        sample: Option<&BalanceSample>,
        now: i64,
        max_age: u64,
    ) -> Self {
        let quota_exceeded = quota_exceeded_episode.is_some();
        let mut account = Self {
            id,
            name,
            quota_exceeded,
            status: DataStatus::Missing,
            queried_at: sample.map(|sample| sample.queried_at),
            used: None,
            limit: None,
            percentage: None,
            overage_enabled: None,
            next_reset_at: None,
        };
        let Some(sample) = sample else { return account };
        // 因 QuotaExceeded 暂停调度的账号：禁用前采集的缓存可能低于真实耗尽值，
        // 必须等待禁用后补采确认（confirmed_quota_exceeded_at 与当前 episode 一致）。
        let frozen_confirmed = match quota_exceeded_episode {
            Some(episode) => {
                if sample.confirmed_quota_exceeded_at.as_deref() != Some(episode) {
                    account.status = DataStatus::Stale;
                    return account;
                }
                true
            }
            None => false,
        };
        let Some(balance) = &sample.balance else {
            account.status = if sample.invalid_quota {
                DataStatus::Invalid
            } else {
                DataStatus::Failed
            };
            return account;
        };
        if sample.queried_at > now
            || (!frozen_confirmed && now - sample.queried_at >= max_age as i64)
            || sample
                .valid_until
                .is_some_and(|expiry| !expiry.is_finite() || expiry <= now as f64)
        {
            account.status = DataStatus::Stale;
            return account;
        }
        account.overage_enabled = balance.overage_enabled;
        account.next_reset_at =
            valid_reset_timestamp(balance.next_reset_at).map(|reset| reset as i64);
        if account.next_reset_at.is_some_and(|reset| reset <= now) {
            account.status = DataStatus::Stale;
            account.overage_enabled = None;
            return account;
        }
        let percentage = balance.current_usage / balance.usage_limit * 100.0;
        if !balance.current_usage.is_finite()
            || balance.current_usage < 0.0
            || !balance.usage_limit.is_finite()
            || balance.usage_limit <= 0.0
            || !percentage.is_finite()
        {
            account.status = DataStatus::Invalid;
            return account;
        }
        account.status = DataStatus::Valid;
        account.used = Some(balance.current_usage);
        account.limit = Some(balance.usage_limit);
        account.percentage = Some(percentage);
        account
    }

    pub fn cycle_key(&self) -> Option<String> {
        self.next_reset_at
            .map(|reset| format!("{}:{reset}", self.id))
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolOverview {
    pub completed_at: Option<i64>,
    pub enabled_accounts: usize,
    pub quota_exceeded_accounts: usize,
    pub valid_accounts: usize,
    pub overage_enabled: usize,
    pub overage_unknown: usize,
    pub missing_accounts: usize,
    pub failed_accounts: usize,
    pub stale_accounts: usize,
    pub invalid_accounts: usize,
    pub unknown_cycle_accounts: usize,
    pub complete: bool,
    pub used: f64,
    pub limit: f64,
    pub percentage: Option<f64>,
    pub threshold_counts: BTreeMap<u8, usize>,
    pub accounts: Vec<AccountUsage>,
}

impl PoolOverview {
    pub fn new(
        accounts: Vec<AccountUsage>,
        settings: &AlertSettings,
        completed_at: Option<i64>,
    ) -> Self {
        let count = |status| {
            accounts
                .iter()
                .filter(|account| account.status == status)
                .count()
        };
        let valid_accounts = count(DataStatus::Valid);
        let used: f64 = accounts.iter().filter_map(|account| account.used).sum();
        let limit: f64 = accounts.iter().filter_map(|account| account.limit).sum();
        let complete = !accounts.is_empty()
            && accounts.len() == valid_accounts
            && used.is_finite()
            && limit.is_finite()
            && limit > 0.0
            && (used / limit * 100.0).is_finite();
        let threshold_counts = settings
            .thresholds()
            .into_iter()
            .map(|threshold| {
                let count = accounts
                    .iter()
                    .filter(|account| {
                        account
                            .percentage
                            .is_some_and(|value| value >= f64::from(threshold))
                    })
                    .count();
                (threshold, count)
            })
            .collect();
        let quota_exceeded_accounts = accounts
            .iter()
            .filter(|account| account.quota_exceeded)
            .count();
        let enabled_accounts = accounts.len() - quota_exceeded_accounts;
        Self {
            completed_at,
            enabled_accounts,
            quota_exceeded_accounts,
            valid_accounts,
            overage_enabled: accounts
                .iter()
                .filter(|account| account.overage_enabled == Some(true))
                .count(),
            overage_unknown: accounts
                .iter()
                .filter(|account| account.overage_enabled.is_none())
                .count(),
            missing_accounts: count(DataStatus::Missing),
            failed_accounts: count(DataStatus::Failed),
            stale_accounts: count(DataStatus::Stale),
            invalid_accounts: count(DataStatus::Invalid),
            unknown_cycle_accounts: accounts
                .iter()
                .filter(|account| {
                    account.status == DataStatus::Valid && account.next_reset_at.is_none()
                })
                .count(),
            complete,
            used: if used.is_finite() { used } else { 0.0 },
            limit: if limit.is_finite() { limit } else { 0.0 },
            percentage: complete.then_some(used / limit * 100.0),
            threshold_counts,
            accounts,
        }
    }

    pub fn message(&self, account: Option<&AccountUsage>, threshold: u8) -> String {
        let mut text = format!("Kiro 账号额度预警 · 已达 {threshold}%\n");
        if let Some(account) = account {
            let overage = match account.overage_enabled {
                Some(true) => "已开启",
                Some(false) => "未开启",
                None => "未知",
            };
            let reset = account
                .next_reset_at
                .and_then(|timestamp| DateTime::from_timestamp(timestamp, 0))
                .map(|date| {
                    date.with_timezone(&FixedOffset::east_opt(8 * 3600).unwrap())
                        .format("%Y-%m-%d %H:%M（UTC+8）")
                        .to_string()
                })
                .unwrap_or_else(|| "未知".into());
            text.push_str(&format!(
                "触发账号：{}（#{}）\n已用额度：{:.2} / {:.2} credits（{:.2}%）\n剩余额度：{:.2} credits\nOverage：{overage}\n下次额度重置：{reset}\n",
                account.name, account.id, account.used.unwrap_or(0.0), account.limit.unwrap_or(0.0),
                account.percentage.unwrap_or(0.0), (account.limit.unwrap_or(0.0) - account.used.unwrap_or(0.0)).max(0.0),
            ));
        } else {
            text.push_str("触发来源：账号池整体\n");
        }
        text.push_str(&self.summary());
        text
    }

    pub fn summary(&self) -> String {
        let mut text = if self.quota_exceeded_accounts > 0 {
            format!(
                "\n账号池概况\n计入账号：{} 个（启用账号：{} 个，本周期耗尽：{} 个），其中开启 overage：{} 个，状态未知：{} 个\n",
                self.accounts.len(),
                self.enabled_accounts,
                self.quota_exceeded_accounts,
                self.overage_enabled,
                self.overage_unknown,
            )
        } else {
            format!(
                "\n账号池概况\n启用账号：{} 个，其中开启 overage：{} 个，状态未知：{} 个\n",
                self.enabled_accounts, self.overage_enabled, self.overage_unknown,
            )
        };
        if let Some(percentage) = self.percentage {
            text.push_str(&format!(
                "整体使用率：{percentage:.2}%（{:.2} / {:.2} credits）\n剩余额度：{:.2} credits\n",
                self.used,
                self.limit,
                (self.limit - self.used).max(0.0)
            ));
        } else {
            text.push_str("整体使用率：不可用（数据不完整或无有效账号，暂停整体阈值判断）\n");
        }
        for (threshold, count) in &self.threshold_counts {
            text.push_str(&format!("≥{threshold}%：{count} 个\n"));
        }
        text.push_str(&format!(
            "数据缺失：{} 个；查询失败：{} 个；过期：{} 个；额度无效：{} 个；额度周期未知：{} 个\n阈值人数为有效数据的累计数量。\n统计不含超额付费额度；达到 100% 的账号若开启 overage，仍可能继续使用。",
            self.missing_accounts, self.failed_accounts, self.stale_accounts, self.invalid_accounts, self.unknown_cycle_accounts,
        ));
        text
    }
}
