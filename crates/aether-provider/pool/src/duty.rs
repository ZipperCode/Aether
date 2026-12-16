//! Pool duty-schedule (daily shift windows) and daily usage percentage cap policy.
//!
//! Operates on `provider.config.pool_advanced.duty_schedule`. Disabled by default so existing
//! providers retain full 24x7 scheduling behavior until explicitly opted in.

use aether_data_contracts::repository::provider_catalog::StoredProviderCatalogKey;
use chrono::{DateTime, NaiveDate, Timelike, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const POOL_DUTY_SCHEDULE_CONFIG_KEY: &str = "duty_schedule";
pub const MAX_POOL_DUTY_SHIFTS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoolOffShiftBehavior {
    #[default]
    HardExclude,
    SoftPenalty,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolDutyShift {
    #[serde(default)]
    pub id: String,
    /// Inclusive start minute of day in `[0, 1439]`.
    pub start_minute: u16,
    /// Exclusive end minute of day in `[0, 1439]`. When `start_minute > end_minute`, the shift
    /// wraps across midnight (e.g. `22:00..06:00` = `1320..360`).
    pub end_minute: u16,
}

impl PoolDutyShift {
    pub fn contains_minute(&self, minute: u16) -> bool {
        if self.start_minute == self.end_minute {
            return true;
        }
        if self.start_minute < self.end_minute {
            minute >= self.start_minute && minute < self.end_minute
        } else {
            minute >= self.start_minute || minute < self.end_minute
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PoolDutyScheduleConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_duty_timezone")]
    pub timezone: String,
    #[serde(default)]
    pub off_shift_behavior: PoolOffShiftBehavior,
    #[serde(default)]
    pub shifts: Vec<PoolDutyShift>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_usage_limit_percent: Option<u8>,
}

fn default_duty_timezone() -> String {
    "UTC".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PoolDutyStatus {
    OnDuty,
    OffShift {
        hard_exclude: bool,
    },
    DailyQuotaReached {
        used_percent: f64,
        limit_percent: u8,
    },
}

impl PoolDutyStatus {
    pub fn hard_excludes_candidate(self) -> bool {
        matches!(
            self,
            Self::OffShift { hard_exclude: true } | Self::DailyQuotaReached { .. }
        )
    }
}

pub fn parse_pool_duty_schedule_config(
    pool_advanced: Option<&Value>,
) -> Option<PoolDutyScheduleConfig> {
    let raw = pool_advanced
        .and_then(Value::as_object)
        .and_then(|obj| obj.get(POOL_DUTY_SCHEDULE_CONFIG_KEY))?;
    if raw.is_null() {
        return None;
    }
    serde_json::from_value::<PoolDutyScheduleConfig>(raw.clone()).ok()
}

pub fn validate_pool_duty_schedule_config(raw: &Value) -> Result<PoolDutyScheduleConfig, String> {
    if !raw.is_object() {
        return Err("pool_advanced.duty_schedule must be a JSON object".to_string());
    }
    let mut parsed: PoolDutyScheduleConfig = serde_json::from_value(raw.clone())
        .map_err(|err| format!("invalid pool_advanced.duty_schedule: {err}"))?;

    let tz = parsed.timezone.trim();
    let tz = if tz.is_empty() { "UTC" } else { tz };
    if tz.parse::<Tz>().is_err() {
        return Err(format!(
            "pool_advanced.duty_schedule.timezone must be a valid IANA timezone: {tz}"
        ));
    }
    parsed.timezone = tz.to_string();

    if parsed.shifts.len() > MAX_POOL_DUTY_SHIFTS {
        return Err(format!(
            "pool_advanced.duty_schedule.shifts cannot exceed {MAX_POOL_DUTY_SHIFTS} entries"
        ));
    }
    for (idx, shift) in parsed.shifts.iter_mut().enumerate() {
        shift.id = shift.id.trim().to_string();
        if shift.id.is_empty() {
            shift.id = format!("shift-{}", idx + 1);
        }
        if shift.start_minute >= 1440 || shift.end_minute >= 1440 {
            return Err(format!(
                "pool_advanced.duty_schedule.shifts[{idx}] start_minute/end_minute must be in 0..1439"
            ));
        }
    }

    if let Some(limit) = parsed.daily_usage_limit_percent {
        if limit == 0 || limit > 100 {
            return Err(
                "pool_advanced.duty_schedule.daily_usage_limit_percent must be between 1 and 100"
                    .to_string(),
            );
        }
    }

    Ok(parsed)
}

pub fn pool_daily_usage_timezone(provider_config: Option<&Value>) -> Option<Tz> {
    let duty = provider_config?.pointer("/pool_advanced/duty_schedule")?;
    if !duty.get("enabled")?.as_bool()? || duty.get("daily_usage_limit_percent")?.as_u64()? == 0 {
        return None;
    }
    duty.get("timezone")
        .and_then(Value::as_str)
        .unwrap_or("UTC")
        .trim()
        .parse()
        .ok()
}

fn daily_used_percent(key: &StoredProviderCatalogKey, today: NaiveDate, now: u64) -> Option<f64> {
    if let Some(progress) = key
        .upstream_metadata
        .as_ref()
        .and_then(|metadata| metadata.pointer("/codex/daily_weekly_progress"))
    {
        let date = progress.get("date")?.as_str()?.parse::<NaiveDate>().ok()?;
        return progress
            .get("used_percent")?
            .as_f64()
            .filter(|_| date == today);
    }

    // Providers with a native daily window report fractions in the materialized snapshot.
    // A rolling 5h window, a weekly total or a model-specific bucket is not a daily reading.
    let quota = key.status_snapshot.as_ref()?.get("quota")?;
    let window = quota
        .get("windows")?
        .as_array()?
        .iter()
        .filter_map(Value::as_object)
        .find(|w| {
            w.get("code").and_then(Value::as_str) == Some("daily")
                && w.get("scope").and_then(Value::as_str) != Some("model")
        })?;
    if crate::quota::provider_pool_reset_deadline_elapsed(
        window,
        crate::quota::provider_pool_timestamp_unix_secs(quota.get("observed_at")),
        now,
    ) {
        return None;
    }
    crate::quota::provider_pool_quota_window_used_ratio(window).map(|ratio| ratio * 100.0)
}

pub fn evaluate_pool_duty_schedule(
    config: &PoolDutyScheduleConfig,
    key: Option<&StoredProviderCatalogKey>,
    now_utc: DateTime<Utc>,
) -> PoolDutyStatus {
    if !config.enabled {
        return PoolDutyStatus::OnDuty;
    }

    let tz: Tz = config.timezone.trim().parse().unwrap_or(chrono_tz::UTC);
    let local = now_utc.with_timezone(&tz);
    if let (Some(limit), Some(key)) = (config.daily_usage_limit_percent, key) {
        if let Some(used) = daily_used_percent(key, local.date_naive(), now_utc.timestamp() as u64)
        {
            if used + 1e-9 >= f64::from(limit) {
                return PoolDutyStatus::DailyQuotaReached {
                    used_percent: used,
                    limit_percent: limit,
                };
            }
        }
    }
    let minute_of_day = (local.hour() * 60 + local.minute()) as u16;

    if !config.shifts.is_empty()
        && !config
            .shifts
            .iter()
            .any(|shift| shift.contains_minute(minute_of_day))
    {
        return PoolDutyStatus::OffShift {
            hard_exclude: matches!(config.off_shift_behavior, PoolOffShiftBehavior::HardExclude),
        };
    }

    PoolDutyStatus::OnDuty
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use serde_json::json;

    use super::*;

    #[test]
    fn duty_schedule_evaluates_day_and_overnight_shifts_with_timezone() {
        let cfg = PoolDutyScheduleConfig {
            enabled: true,
            timezone: "Asia/Shanghai".to_string(),
            off_shift_behavior: PoolOffShiftBehavior::HardExclude,
            shifts: vec![PoolDutyShift {
                id: "day".to_string(),
                start_minute: 9 * 60, // 09:00 CST
                end_minute: 22 * 60,  // 22:00 CST
            }],
            daily_usage_limit_percent: Some(80),
        };

        // 2026-06-01 02:00 UTC = 10:00 Asia/Shanghai (on shift)
        let on_shift = Utc.with_ymd_and_hms(2026, 6, 1, 2, 0, 0).unwrap();
        assert_eq!(
            evaluate_pool_duty_schedule(&cfg, None, on_shift),
            PoolDutyStatus::OnDuty
        );

        // 2026-06-01 16:00 UTC = 00:00 Asia/Shanghai (off shift)
        let off_shift = Utc.with_ymd_and_hms(2026, 6, 1, 16, 0, 0).unwrap();
        let status = evaluate_pool_duty_schedule(&cfg, None, off_shift);
        assert_eq!(status, PoolDutyStatus::OffShift { hard_exclude: true });
        assert!(status.hard_excludes_candidate());

        // Cross-midnight shift: 22:00..06:00 includes 00:00
        let overnight = PoolDutyScheduleConfig {
            shifts: vec![PoolDutyShift {
                id: "night".to_string(),
                start_minute: 22 * 60,
                end_minute: 6 * 60,
            }],
            ..cfg
        };
        assert_eq!(
            evaluate_pool_duty_schedule(&overnight, None, off_shift),
            PoolDutyStatus::OnDuty
        );
    }

    #[test]
    fn validates_timezone_and_daily_cap() {
        assert!(validate_pool_duty_schedule_config(&json!({
            "enabled": true,
            "timezone": "Invalid/Zone"
        }))
        .is_err());
        assert!(validate_pool_duty_schedule_config(&json!({
            "enabled": true,
            "timezone": "UTC",
            "daily_usage_limit_percent": 0
        }))
        .is_err());
    }

    #[test]
    fn daily_cap_overrides_soft_fallback_and_resets_at_local_midnight() {
        let cfg = validate_pool_duty_schedule_config(&json!({
            "enabled": true, "timezone": "Asia/Shanghai", "daily_usage_limit_percent": 20,
            "off_shift_behavior": "soft_penalty", "shifts": [{"start_minute": 540, "end_minute": 900}]
        })).unwrap();
        let mut key = StoredProviderCatalogKey::new(
            "key".into(),
            "provider".into(),
            "test".into(),
            "oauth".into(),
            None,
            true,
        )
        .unwrap();
        let now = Utc.with_ymd_and_hms(2026, 6, 1, 15, 59, 59).unwrap();
        key.status_snapshot = Some(json!({"quota": {"windows": [
            {"code":"5h", "used_ratio":0.95}, {"code":"weekly", "used_ratio":0.90}
        ]}}));
        let fallback = PoolDutyStatus::OffShift {
            hard_exclude: false,
        };
        assert_eq!(evaluate_pool_duty_schedule(&cfg, Some(&key), now), fallback);
        key.upstream_metadata = Some(json!({"codex":{"daily_weekly_progress":{
            "date":"2026-06-01", "used_percent":20.0
        }}}));
        assert!(evaluate_pool_duty_schedule(&cfg, Some(&key), now).hard_excludes_candidate());
        assert_eq!(
            evaluate_pool_duty_schedule(&cfg, Some(&key), now + chrono::Duration::seconds(1)),
            fallback
        );
        key.upstream_metadata = None;
        key.status_snapshot = Some(json!({"quota": {"windows": [
            {"code":"daily", "remaining_ratio":0.8, "reset_at":now.timestamp()+1}
        ]}}));
        assert!(evaluate_pool_duty_schedule(&cfg, Some(&key), now).hard_excludes_candidate());
        assert_eq!(
            evaluate_pool_duty_schedule(&cfg, Some(&key), now + chrono::Duration::seconds(1)),
            fallback
        );
    }
}
