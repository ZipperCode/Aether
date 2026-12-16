//! Pool duty-schedule (daily shift windows) and daily usage percentage cap policy.
//!
//! Operates on `provider.config.pool_advanced.duty_schedule`. Disabled by default so existing
//! providers retain full 24x7 scheduling behavior until explicitly opted in.

use chrono::{DateTime, Timelike, Utc};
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

/// Extract observed primary/daily quota utilization percentage (`0.0..=100.0`) from a stored key's
/// `status_snapshot` when available.
pub fn extract_key_daily_used_percent(status_snapshot: Option<&Value>) -> Option<f64> {
    let snapshot = status_snapshot?.as_object()?;
    let quota = snapshot.get("quota").and_then(Value::as_object)?;

    if let Some(used) = quota
        .get("primary_window")
        .and_then(Value::as_object)
        .and_then(window_used_percent)
    {
        return Some(used);
    }

    if let Some(windows) = quota.get("windows").and_then(Value::as_array) {
        for window in windows {
            let Some(obj) = window.as_object() else {
                continue;
            };
            let is_primary_or_daily = obj
                .get("kind")
                .or_else(|| obj.get("window_key"))
                .or_else(|| obj.get("name"))
                .and_then(Value::as_str)
                .is_some_and(|label| {
                    let lower = label.to_ascii_lowercase();
                    lower.contains("primary")
                        || lower.contains("5h")
                        || lower.contains("five_hour")
                        || lower.contains("daily")
                        || lower.contains("day")
                });
            if is_primary_or_daily {
                if let Some(used) = window_used_percent(obj) {
                    return Some(used);
                }
            }
        }
        if let Some(first_used) = windows
            .first()
            .and_then(Value::as_object)
            .and_then(window_used_percent)
        {
            return Some(first_used);
        }
    }

    window_used_percent(quota)
}

fn window_used_percent(obj: &serde_json::Map<String, Value>) -> Option<f64> {
    if let Some(used) = obj.get("used_percent").and_then(Value::as_f64) {
        if used.is_finite() {
            return Some(used.clamp(0.0, 100.0));
        }
    }
    if let Some(remaining) = obj
        .get("remaining_percent")
        .or_else(|| obj.get("left_percent"))
        .and_then(Value::as_f64)
    {
        if remaining.is_finite() {
            return Some((100.0 - remaining).clamp(0.0, 100.0));
        }
    }
    None
}

pub fn evaluate_pool_duty_schedule(
    config: &PoolDutyScheduleConfig,
    observed_used_percent: Option<f64>,
    now_utc: DateTime<Utc>,
) -> PoolDutyStatus {
    if !config.enabled {
        return PoolDutyStatus::OnDuty;
    }

    let tz: Tz = config.timezone.trim().parse().unwrap_or(chrono_tz::UTC);
    let local = now_utc.with_timezone(&tz);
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

    if let (Some(limit), Some(used)) = (config.daily_usage_limit_percent, observed_used_percent) {
        if used >= f64::from(limit) {
            return PoolDutyStatus::DailyQuotaReached {
                used_percent: used,
                limit_percent: limit,
            };
        }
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
            evaluate_pool_duty_schedule(&cfg, Some(50.0), on_shift),
            PoolDutyStatus::OnDuty
        );
        assert_eq!(
            evaluate_pool_duty_schedule(&cfg, Some(80.0), on_shift),
            PoolDutyStatus::DailyQuotaReached {
                used_percent: 80.0,
                limit_percent: 80
            }
        );

        // 2026-06-01 16:00 UTC = 00:00 Asia/Shanghai (off shift)
        let off_shift = Utc.with_ymd_and_hms(2026, 6, 1, 16, 0, 0).unwrap();
        let status = evaluate_pool_duty_schedule(&cfg, Some(10.0), off_shift);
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
            evaluate_pool_duty_schedule(&overnight, Some(10.0), off_shift),
            PoolDutyStatus::OnDuty
        );
    }

    #[test]
    fn validates_timezone_minutes_and_daily_cap_and_extracts_used_percent() {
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

        let snapshot = json!({
            "quota": {
                "primary_window": { "used_percent": 72.5 }
            }
        });
        assert_eq!(extract_key_daily_used_percent(Some(&snapshot)), Some(72.5));
    }
}
