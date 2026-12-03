use std::time::Duration;

use chrono::Datelike as _;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::model::ProviderKind;

const HTTP_QUOTA_POLL_INTERVAL: Duration = Duration::from_secs(300);
const CLI_QUOTA_POLL_INTERVAL: Duration = Duration::from_secs(600);

/// Providers whose quota check spawns an external CLI process rather than
/// querying an HTTP endpoint directly. They run on a wider background cadence.
pub fn is_cli_quota_provider(provider: ProviderKind) -> bool {
    matches!(
        provider,
        ProviderKind::Grok | ProviderKind::Amp | ProviderKind::OhMyPi | ProviderKind::Antigravity
    )
}

pub fn quota_poll_interval(provider: ProviderKind) -> Duration {
    if is_cli_quota_provider(provider) {
        CLI_QUOTA_POLL_INTERVAL
    } else {
        HTTP_QUOTA_POLL_INTERVAL
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PlanUsage {
    pub plan_label: Option<String>,
    pub windows: Vec<PlanWindow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub balances: Vec<PlanBalance>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub banked_resets: Vec<BankedResets>,
}

impl PlanUsage {
    pub fn has_quota(&self) -> bool {
        !self.windows.is_empty() || !self.balances.is_empty() || !self.banked_resets.is_empty()
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct BankedResets {
    pub source: String,
    pub count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usable_now: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<ResetGrant>,
}

/// Only display metadata, never provider identifiers or redemption handles.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ResetGrant {
    pub count: u32,
    pub title: Option<String>,
    pub description: Option<String>,
    pub granted_at: Option<i64>,
    pub starts_at: Option<i64>,
    pub expires_at: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PlanWindowPeriod {
    Hours { count: u64 },
    Days { count: u64 },
    Daily,
    Weekly,
    Monthly,
    UsageLimit,
}

impl PlanWindowPeriod {
    pub fn from_minutes(minutes: Option<i64>) -> Self {
        let Some(minutes) = minutes.filter(|&minutes| minutes > 0) else {
            return Self::UsageLimit;
        };
        if minutes < 24 * 60 {
            Self::Hours {
                count: ((minutes + 59) / 60) as u64,
            }
        } else if minutes == 7 * 24 * 60 {
            Self::Weekly
        } else {
            Self::Days {
                count: ((minutes + 24 * 60 - 1) / (24 * 60)) as u64,
            }
        }
    }

    pub fn display_label(&self) -> String {
        match self {
            Self::Hours { count } => tr!("usage.hour_limit", count = count),
            Self::Days { count } => tr!("usage.day_limit", count = count),
            Self::Daily => tr!("usage.daily_limit"),
            Self::Weekly => tr!("usage.weekly_limit"),
            Self::Monthly => tr!("usage.monthly_limit"),
            Self::UsageLimit => tr!("usage.usage_limit"),
        }
    }

    pub fn english_fallback(&self) -> String {
        match self {
            Self::Hours { count } => format!("{count}-hour limit"),
            Self::Days { count } => format!("{count}-day limit"),
            Self::Daily => "Daily limit".into(),
            Self::Weekly => "Weekly limit".into(),
            Self::Monthly => "Monthly limit".into(),
            Self::UsageLimit => "Usage limit".into(),
        }
    }
}

/// Locale-independent window descriptor so multi-language clients connected to
/// one daemon render window names in each client's own locale.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PlanWindowLabel {
    Period {
        period: PlanWindowPeriod,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        scope: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        prefix: Option<String>,
    },
    MonthlyCode,
    WeeklyAllModels {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        prefix: Option<String>,
    },
    WeeklyModel {
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        prefix: Option<String>,
    },
    ExtraUsage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        prefix: Option<String>,
    },
}

impl PlanWindowLabel {
    pub fn with_prefix(self, prefix: impl Into<String>) -> Self {
        let prefix = Some(prefix.into());
        match self {
            Self::Period { period, scope, .. } => Self::Period {
                period,
                scope,
                prefix,
            },
            Self::MonthlyCode => Self::MonthlyCode,
            Self::WeeklyAllModels { .. } => Self::WeeklyAllModels { prefix },
            Self::WeeklyModel { model, .. } => Self::WeeklyModel { model, prefix },
            Self::ExtraUsage { .. } => Self::ExtraUsage { prefix },
        }
    }

    pub fn display_label(&self) -> String {
        let (prefix, base) = match self {
            Self::Period {
                period,
                scope,
                prefix,
            } => {
                let base = period.display_label();
                let body = match scope {
                    Some(name) => {
                        let suffix = tr!("usage.limit_suffix");
                        let trimmed = base.strip_suffix(&suffix).unwrap_or(&base);
                        tr!("usage.scoped_limit", period = trimmed, name = name)
                    }
                    None => base,
                };
                (prefix.as_deref(), body)
            }
            Self::MonthlyCode => (None, tr!("quota.monthly_code")),
            Self::WeeklyAllModels { prefix } => (prefix.as_deref(), tr!("usage.weekly_all_models")),
            Self::WeeklyModel { model, prefix } => (
                prefix.as_deref(),
                tr!("usage.weekly_model", model = model.as_str()),
            ),
            Self::ExtraUsage { prefix } => (prefix.as_deref(), tr!("quota.extra_usage")),
        };
        match prefix {
            Some(prefix) => format!("{prefix} · {base}"),
            None => base,
        }
    }

    pub fn english_fallback(&self) -> String {
        let (prefix, base) = match self {
            Self::Period {
                period,
                scope,
                prefix,
            } => {
                let base = period.english_fallback();
                let body = match scope {
                    Some(name) => {
                        let trimmed = base.strip_suffix(" limit").unwrap_or(&base);
                        format!("{trimmed} · {name}")
                    }
                    None => base,
                };
                (prefix.as_deref(), body)
            }
            Self::MonthlyCode => (None, "Monthly coding limit".into()),
            Self::WeeklyAllModels { prefix } => (prefix.as_deref(), "Weekly · all models".into()),
            Self::WeeklyModel { model, prefix } => (prefix.as_deref(), format!("Weekly · {model}")),
            Self::ExtraUsage { prefix } => (prefix.as_deref(), "Extra usage".into()),
        };
        match prefix {
            Some(prefix) => format!("{prefix} · {base}"),
            None => base,
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PlanWindow {
    /// Locale-independent identity for history. Older daemons send only a label.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub label_kind: Option<PlanWindowLabel>,
    pub percent: f64,
    pub resets_at: Option<i64>,
}

impl PlanWindow {
    pub fn with_label_kind(
        id: impl Into<String>,
        label_kind: PlanWindowLabel,
        percent: f64,
        resets_at: Option<i64>,
    ) -> Self {
        let label = label_kind.english_fallback();
        Self {
            id: id.into(),
            label,
            label_kind: Some(label_kind),
            percent: percent.clamp(0.0, 100.0),
            resets_at,
        }
    }

    pub fn display_label(&self) -> String {
        match &self.label_kind {
            Some(kind) => kind.display_label(),
            None => self.label.clone(),
        }
    }

    /// Stable history identifier shared by Codex's HTTP usage probe and
    /// app-server live rate-limit snapshots.
    pub fn codex_id(window_key: &str, duration_mins: Option<i64>, scope: Option<&str>) -> String {
        let key = if window_key.ends_with("_window") {
            window_key.to_owned()
        } else {
            format!("{window_key}_window")
        };
        let minutes = duration_mins.unwrap_or_default();
        match scope {
            Some(scope) if !scope.is_empty() => format!("{key}:{minutes}:{scope}"),
            _ => format!("{key}:{minutes}"),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct PlanBalance {
    pub label: String,
    pub currency: String,
    pub remaining: f64,
}

impl PlanBalance {
    /// Store stable identifiers so a locale change keeps the same history series.
    pub fn credits(remaining: f64) -> Self {
        Self {
            label: "Credit balance".into(),
            currency: "credits".into(),
            remaining,
        }
    }

    pub fn display_label(&self) -> String {
        match (self.currency.as_str(), self.label.as_str()) {
            ("credits", "Credit balance") => tr!("quota.credit_balance"),
            ("USD", "Cloud credits") => tr!("quota.cloud_credits"),
            (_, "Granted balance") => tr!("quota.granted_balance"),
            (_, "Topped-up balance") => tr!("quota.topped_up_balance"),
            _ => self.label.clone(),
        }
    }

    pub fn display_unit(&self) -> String {
        if self.currency == "credits" {
            tr!("quota.credit_unit")
        } else {
            self.currency.clone()
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct QuotaSample {
    pub at: i64,
    /// Missing on a failed or unconfigured probe, breaking the measured line.
    pub usage: Option<PlanUsage>,
}

pub fn format_tokens(tokens: u64) -> String {
    if tokens >= 999_500 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

pub fn reset_label(resets_at: i64, now: i64) -> String {
    let delta = resets_at - now;
    if delta <= 0 {
        return tr!("usage.resets_soon");
    }
    let minutes = (delta + 59) / 60;
    if minutes < 60 {
        return tr!("usage.resets_in_minutes", count = minutes);
    }
    if minutes < 24 * 60 {
        let hours = minutes / 60;
        return match minutes % 60 {
            0 => tr!("usage.resets_in_hours", count = hours),
            remainder => tr!(
                "usage.resets_in_hours_minutes",
                hours = hours,
                minutes = remainder
            ),
        };
    }
    use chrono::TimeZone as _;
    match chrono::Local.timestamp_opt(resets_at, 0) {
        chrono::LocalResult::Single(date) if crate::i18n::uses_east_asian_date_format() => tr!(
            "usage.resets_date",
            date = format!(
                "{}月{}日 {}",
                date.month(),
                date.day(),
                date.format("%H:%M")
            )
        ),
        chrono::LocalResult::Single(date) => tr!(
            "usage.resets_date",
            date = date.format("%a %-I:%M %p").to_string()
        ),
        _ => tr!("usage.resets_soon"),
    }
}
