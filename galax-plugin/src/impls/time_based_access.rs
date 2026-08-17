use crate::context::GatewayCtx;
use crate::traits::{
    AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginCreator,
};
use async_trait::async_trait;
use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use pingora::proxy::Session;
use serde::Deserialize;
use std::str::FromStr;
use std::sync::Arc;

fn default_timezone() -> String {
    "Asia/Shanghai".to_string()
}

fn default_403() -> u16 {
    403
}

fn default_reject_msg() -> String {
    "Access denied by time-based access policy".to_string()
}

/// 访问控制策略
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AccessPolicy {
    /// 允许模式（白名单）：命中任一时间规则时放行，未命中时拦截
    #[default]
    Allow,
    /// 拒绝模式（黑名单/维护）：命中任一时间规则时拦截，未命中时放行
    Deny,
}

/// 时间规则类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeRuleType {
    /// 某个时间之后 (例如 2026-10-01 00:00:00 之后)
    After,
    /// 某个时间之前 (例如 2026-10-07 23:59:59 之前)
    Before,
    /// 某个绝对日期时间段 (例如 2026-08-15 02:00:00 ~ 2026-08-15 06:00:00)
    DateRange,
    /// 周期性星期与时段 (例如 每周一至周五 09:00 ~ 18:00)
    Weekly,
    /// 特定某一天的某个时段 (例如 2026-10-01 当天的 08:00 ~ 12:00)
    SpecificDate,
}

/// 单条时间规则配置
#[derive(Debug, Clone, Deserialize)]
pub struct TimeRuleConfig {
    /// 规则类型
    #[serde(rename = "type")]
    pub rule_type: TimeRuleType,

    /// 针对 after / before 模式的具体时间点 ("YYYY-MM-DD HH:MM:SS" 或 "YYYY-MM-DD")
    #[serde(default)]
    pub time: Option<String>,

    /// 针对 date_range / weekly / specific_date 的开始时间
    #[serde(default)]
    pub start_time: Option<String>,

    /// 针对 date_range / weekly / specific_date 的结束时间
    #[serde(default)]
    pub end_time: Option<String>,

    /// 针对 weekly 的星期列表 (1-7，1为周一，7为周日，留空表示每天)
    #[serde(default)]
    pub days_of_week: Vec<u8>,

    /// 针对 specific_date 的具体日期 ("YYYY-MM-DD")
    #[serde(default)]
    pub date: Option<String>,
}

/// 时段访问控制插件配置
#[derive(Debug, Clone, Deserialize)]
pub struct TimeBasedAccessConfig {
    /// 控制策略：allow（允许模式）或 deny（拒绝模式/维护期），默认 allow
    #[serde(default)]
    pub policy: AccessPolicy,

    /// 时间规则列表（多条规则之间为 OR 关系，命中任一规则即为匹配）
    #[serde(default)]
    pub rules: Vec<TimeRuleConfig>,

    /// 时区（例如 "Asia/Shanghai", "UTC", "America/New_York"），默认 "Asia/Shanghai"
    #[serde(default = "default_timezone")]
    pub timezone: String,

    /// 拒绝时的 HTTP 状态码，默认 403
    #[serde(default = "default_403")]
    pub reject_status: u16,

    /// 拒绝时的响应消息
    #[serde(default = "default_reject_msg")]
    pub reject_message: String,
}

/// 预解析的时间规则评估单元
#[derive(Debug, Clone)]
enum ParsedRule {
    After(DateTime<Tz>),
    Before(DateTime<Tz>),
    DateRange {
        start: DateTime<Tz>,
        end: DateTime<Tz>,
    },
    Weekly {
        days_of_week: Vec<u8>,
        start: NaiveTime,
        end: NaiveTime,
    },
    SpecificDate {
        date: NaiveDate,
        start: NaiveTime,
        end: NaiveTime,
    },
}

impl ParsedRule {
    fn matches(&self, now: DateTime<Tz>) -> bool {
        match self {
            ParsedRule::After(t) => now >= *t,
            ParsedRule::Before(t) => now <= *t,
            ParsedRule::DateRange { start, end } => now >= *start && now <= *end,
            ParsedRule::Weekly {
                days_of_week,
                start,
                end,
            } => {
                let cur_time = NaiveTime::from_hms_opt(now.hour(), now.minute(), now.second())
                    .unwrap_or(NaiveTime::MIN);
                let day = now.weekday().number_from_monday() as u8;

                if start <= end {
                    // 同一天内时间段
                    if !days_of_week.is_empty() && !days_of_week.contains(&day) {
                        return false;
                    }
                    cur_time >= *start && cur_time <= *end
                } else {
                    // 跨午夜时间段 (BUG-3)
                    // 1. 若在午夜前段 (cur_time >= start)，属于当天发起的时段，以当天星期判定
                    if cur_time >= *start {
                        if !days_of_week.is_empty() && !days_of_week.contains(&day) {
                            return false;
                        }
                        true
                    } else if cur_time <= *end {
                        // 2. 若在午夜后段 (cur_time <= end)，属于前一天跨入的时段，以前一天星期判定
                        let prev_day = if day == 1 { 7 } else { day - 1 };
                        if !days_of_week.is_empty() && !days_of_week.contains(&prev_day) {
                            return false;
                        }
                        true
                    } else {
                        false
                    }
                }
            }
            ParsedRule::SpecificDate { date, start, end } => {
                let cur_date = now.date_naive();
                let cur_time = now.time();
                if start <= end {
                    cur_date == *date && cur_time >= *start && cur_time <= *end
                } else {
                    // 跨午夜特定日期：当天夜间段 (cur_time >= start) 或次日凌晨段 (cur_time <= end) (问题 8)
                    let next_date = date.succ_opt().unwrap_or(*date);
                    (cur_date == *date && cur_time >= *start)
                        || (cur_date == next_date && cur_time <= *end)
                }
            }
        }
    }
}

fn parse_time(s: &str) -> anyhow::Result<NaiveTime> {
    let s = s.trim();
    if let Ok(t) = NaiveTime::parse_from_str(s, "%H:%M:%S") {
        return Ok(t);
    }
    if let Ok(t) = NaiveTime::parse_from_str(s, "%H:%M") {
        return Ok(t);
    }
    anyhow::bail!("无法解析时刻字符串: '{}', 期望格式为 HH:MM 或 HH:MM:SS", s)
}

fn parse_datetime_in_tz(s: &str, tz: Tz, is_end_of_day: bool) -> anyhow::Result<DateTime<Tz>> {
    let s = s.trim();
    if let Ok(dt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
        return tz
            .from_local_datetime(&dt)
            .single()
            .ok_or_else(|| anyhow::anyhow!("本地时间 '{}' 在时区 '{:?}' 中存在歧义", s, tz));
    }
    if let Ok(dt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M") {
        return tz
            .from_local_datetime(&dt)
            .single()
            .ok_or_else(|| anyhow::anyhow!("本地时间 '{}' 在时区 '{:?}' 中存在歧义", s, tz));
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        let t = if is_end_of_day {
            NaiveTime::from_hms_opt(23, 59, 59).unwrap()
        } else {
            NaiveTime::from_hms_opt(0, 0, 0).unwrap()
        };
        let dt = d.and_time(t);
        return tz
            .from_local_datetime(&dt)
            .single()
            .ok_or_else(|| anyhow::anyhow!("本地日期 '{}' 在时区 '{:?}' 中存在歧义", s, tz));
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&tz));
    }
    anyhow::bail!(
        "无法解析日期时间字符串: '{}', 期望格式为 YYYY-MM-DD HH:MM:SS 或 YYYY-MM-DD",
        s
    )
}

/// 时段访问控制插件：支持允许/拒绝策略，以及在特定时间之前、之后、绝对时间段、周期性星期/时段、特定日期等多维规则匹配。
pub struct TimeBasedAccessPlugin {
    policy: AccessPolicy,
    rules: Vec<ParsedRule>,
    tz: Tz,
    reject_status: u16,
    reject_body: bytes::Bytes,
}

impl TimeBasedAccessPlugin {
    pub fn new(config: TimeBasedAccessConfig) -> anyhow::Result<Self> {
        let tz = Tz::from_str(&config.timezone)
            .map_err(|_| anyhow::anyhow!("无效的时区名称: '{}'", config.timezone))?;

        if !(400..=599).contains(&config.reject_status) {
            anyhow::bail!("reject_status 必须在 400..=599 之间");
        }

        // 白名单模式下 rules 不能为空，防止配置事故导致歧义
        if config.policy == AccessPolicy::Allow && config.rules.is_empty() {
            anyhow::bail!(
                "TimeBasedAccess 配置无效: allow 白名单策略下 rules 不能为空列表（否则会拒绝所有请求）"
            );
        }

        let mut parsed_rules = Vec::new();
        for r in &config.rules {
            match r.rule_type {
                TimeRuleType::After => {
                    let time_str = r
                        .time
                        .as_deref()
                        .or(r.start_time.as_deref())
                        .ok_or_else(|| anyhow::anyhow!("after 规则必须指定 time 或 start_time"))?;
                    let dt = parse_datetime_in_tz(time_str, tz, false)?;
                    parsed_rules.push(ParsedRule::After(dt));
                }
                TimeRuleType::Before => {
                    let time_str =
                        r.time.as_deref().or(r.end_time.as_deref()).ok_or_else(|| {
                            anyhow::anyhow!("before 规则必须指定 time 或 end_time")
                        })?;
                    let dt = parse_datetime_in_tz(time_str, tz, true)?;
                    parsed_rules.push(ParsedRule::Before(dt));
                }
                TimeRuleType::DateRange => {
                    let start_str = r
                        .start_time
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("date_range 规则必须指定 start_time"))?;
                    let end_str = r
                        .end_time
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("date_range 规则必须指定 end_time"))?;
                    let start = parse_datetime_in_tz(start_str, tz, false)?;
                    let end = parse_datetime_in_tz(end_str, tz, true)?;
                    if start > end {
                        anyhow::bail!("date_range 规则的 start_time 不能晚于 end_time");
                    }
                    parsed_rules.push(ParsedRule::DateRange { start, end });
                }
                TimeRuleType::Weekly => {
                    let start_str = r
                        .start_time
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("weekly 规则必须指定 start_time"))?;
                    let end_str = r
                        .end_time
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("weekly 规则必须指定 end_time"))?;
                    let start = parse_time(start_str)?;
                    let end = parse_time(end_str)?;

                    let days = if r.days_of_week.is_empty() {
                        vec![1, 2, 3, 4, 5, 6, 7]
                    } else {
                        for d in &r.days_of_week {
                            if !(1..=7).contains(d) {
                                anyhow::bail!("days_of_week 必须在 1..=7 之间，当前存在: {}", d);
                            }
                        }
                        r.days_of_week.clone()
                    };
                    parsed_rules.push(ParsedRule::Weekly {
                        days_of_week: days,
                        start,
                        end,
                    });
                }
                TimeRuleType::SpecificDate => {
                    let date_str = r
                        .date
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("specific_date 规则必须指定 date"))?;
                    let date = NaiveDate::parse_from_str(date_str, "%Y-%m-%d")
                        .map_err(|e| anyhow::anyhow!("无效的日期格式 [{}]: {}", date_str, e))?;
                    let start_str = r
                        .start_time
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("specific_date 规则必须指定 start_time"))?;
                    let end_str = r
                        .end_time
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("specific_date 规则必须指定 end_time"))?;
                    let start = parse_time(start_str)?;
                    let end = parse_time(end_str)?;
                    parsed_rules.push(ParsedRule::SpecificDate { date, start, end });
                }
            }
        }

        let reject_json = serde_json::json!({
            "code": config.reject_status,
            "message": config.reject_message,
        });
        let reject_body = bytes::Bytes::from(reject_json.to_string());

        Ok(Self {
            policy: config.policy,
            rules: parsed_rules,
            tz,
            reject_status: config.reject_status,
            reject_body,
        })
    }

    /// 判定当前时间是否命中任一配置的时间规则
    pub fn matches_any_rule(&self, now: DateTime<Tz>) -> bool {
        self.rules.iter().any(|r| r.matches(now))
    }

    /// 结合策略模式评估是否允许放行（Fail-Closed 原则）
    pub fn is_allowed(&self, now: DateTime<Tz>) -> bool {
        if self.rules.is_empty() {
            return match self.policy {
                AccessPolicy::Allow => false, // 白名单为空时拒绝所有（Fail-Closed）
                AccessPolicy::Deny => true,   // 黑名单为空时允许所有
            };
        }
        let matched = self.matches_any_rule(now);
        match self.policy {
            AccessPolicy::Allow => matched,
            AccessPolicy::Deny => !matched,
        }
    }
}

#[async_trait]
impl GatewayPlugin for TimeBasedAccessPlugin {
    fn name(&self) -> &str {
        "TimeBasedAccess"
    }

    async fn request_filter(
        &self,
        _session: &mut Session,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let now_in_tz = Utc::now().with_timezone(&self.tz);

        if self.is_allowed(now_in_tz) {
            Ok(PluginAction::Continue)
        } else {
            log::warn!(
                "TimeBasedAccess: 当前时间 [{}] 不满足访问策略 ({:?})，拦截请求",
                now_in_tz.to_rfc3339(),
                self.policy
            );
            let reason = format!(
                "当前时间 [{}] 不满足时间访问控制策略 ({:?})",
                now_in_tz.to_rfc3339(),
                self.policy
            );
            Ok(PluginAction::ShortCircuit {
                status: self.reject_status,
                body: self.reject_body.clone(),
                headers: None,
                reason: Some(reason),
            })
        }
    }
}

impl GatewayPluginWithConfig for TimeBasedAccessPlugin {
    type Config = TimeBasedAccessConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

inventory::submit! {
    &AutoPluginCreator::<TimeBasedAccessPlugin>::new("TimeBasedAccess") as &'static dyn PluginCreator
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_time_based_access_config_deserialization() {
        let json = serde_json::json!({
            "policy": "deny",
            "rules": [
                {
                    "type": "date_range",
                    "start_time": "2026-08-15 02:00:00",
                    "end_time": "2026-08-15 06:00:00"
                },
                {
                    "type": "weekly",
                    "days_of_week": [1, 2, 3, 4, 5],
                    "start_time": "09:00",
                    "end_time": "18:00"
                }
            ],
            "timezone": "Asia/Shanghai",
            "reject_status": 503,
            "reject_message": "系统维护中"
        });
        let config: TimeBasedAccessConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.policy, AccessPolicy::Deny);
        assert_eq!(config.rules.len(), 2);
        assert_eq!(config.timezone, "Asia/Shanghai");
        assert_eq!(config.reject_status, 503);

        let plugin = TimeBasedAccessPlugin::new(config);
        assert!(plugin.is_ok());
    }

    #[test]
    fn test_after_and_before_rules() {
        let tz = Tz::Asia__Shanghai;

        // 测试 After 规则（2026-10-01 00:00:00 之后允许）
        let after_rule = ParsedRule::After(tz.with_ymd_and_hms(2026, 10, 1, 0, 0, 0).unwrap());
        let before_time = tz.with_ymd_and_hms(2026, 9, 30, 23, 59, 59).unwrap();
        let after_time = tz.with_ymd_and_hms(2026, 10, 1, 0, 0, 1).unwrap();
        assert!(!after_rule.matches(before_time));
        assert!(after_rule.matches(after_time));

        // 测试 Before 规则（2026-10-07 23:59:59 之前允许）
        let before_rule = ParsedRule::Before(tz.with_ymd_and_hms(2026, 10, 7, 23, 59, 59).unwrap());
        let valid_time = tz.with_ymd_and_hms(2026, 10, 5, 12, 0, 0).unwrap();
        let expired_time = tz.with_ymd_and_hms(2026, 10, 8, 0, 0, 0).unwrap();
        assert!(before_rule.matches(valid_time));
        assert!(!before_rule.matches(expired_time));
    }

    #[test]
    fn test_specific_date_rule() {
        let tz = Tz::Asia__Shanghai;
        let date_rule = ParsedRule::SpecificDate {
            date: NaiveDate::from_ymd_opt(2026, 10, 1).unwrap(),
            start: NaiveTime::from_hms_opt(8, 0, 0).unwrap(),
            end: NaiveTime::from_hms_opt(12, 0, 0).unwrap(),
        };

        // 当天 09:00 -> 匹配
        let match_dt = tz.with_ymd_and_hms(2026, 10, 1, 9, 0, 0).unwrap();
        assert!(date_rule.matches(match_dt));

        // 当天 15:00 -> 不匹配
        let non_match_time = tz.with_ymd_and_hms(2026, 10, 1, 15, 0, 0).unwrap();
        assert!(!date_rule.matches(non_match_time));

        // 次日 09:00 -> 不匹配
        let next_day = tz.with_ymd_and_hms(2026, 10, 2, 9, 0, 0).unwrap();
        assert!(!date_rule.matches(next_day));
    }

    #[test]
    fn test_weekly_rule_cross_midnight() {
        let tz = Tz::Asia__Shanghai;
        // 配置周五 (5) 夜间 22:00 至次日凌晨 02:00
        let weekly_rule = ParsedRule::Weekly {
            days_of_week: vec![5],
            start: NaiveTime::from_hms_opt(22, 0, 0).unwrap(),
            end: NaiveTime::from_hms_opt(2, 0, 0).unwrap(),
        };

        // 2026-10-09 为周五，23:00 应匹配
        let fri_night = tz.with_ymd_and_hms(2026, 10, 9, 23, 0, 0).unwrap();
        assert_eq!(fri_night.weekday().number_from_monday(), 5);
        assert!(weekly_rule.matches(fri_night));

        // 2026-10-10 为周六，01:00 应匹配（属于周五夜间跨入）
        let sat_dawn = tz.with_ymd_and_hms(2026, 10, 10, 1, 0, 0).unwrap();
        assert_eq!(sat_dawn.weekday().number_from_monday(), 6);
        assert!(weekly_rule.matches(sat_dawn));

        // 2026-10-10 为周六，03:00 不匹配（已过 02:00）
        let sat_late = tz.with_ymd_and_hms(2026, 10, 10, 3, 0, 0).unwrap();
        assert!(!weekly_rule.matches(sat_late));

        // 2026-10-11 为周日，01:00 不匹配（因为周六未在 days_of_week 中）
        let sun_dawn = tz.with_ymd_and_hms(2026, 10, 11, 1, 0, 0).unwrap();
        assert_eq!(sun_dawn.weekday().number_from_monday(), 7);
        assert!(!weekly_rule.matches(sun_dawn));
    }

    #[test]
    fn test_weekly_rule_cross_sunday_to_monday() {
        let tz = Tz::Asia__Shanghai;
        // 配置周日 (7) 夜间 23:00 至次日周一凌晨 01:00
        let rule = ParsedRule::Weekly {
            days_of_week: vec![7],
            start: NaiveTime::from_hms_opt(23, 0, 0).unwrap(),
            end: NaiveTime::from_hms_opt(1, 0, 0).unwrap(),
        };

        // 2026-10-11 为周日，23:30 应匹配
        let sun_night = tz.with_ymd_and_hms(2026, 10, 11, 23, 30, 0).unwrap();
        assert_eq!(sun_night.weekday().number_from_monday(), 7);
        assert!(rule.matches(sun_night));

        // 2026-10-12 为周一，00:30 应匹配（周日跨入）
        let mon_dawn = tz.with_ymd_and_hms(2026, 10, 12, 0, 30, 0).unwrap();
        assert_eq!(mon_dawn.weekday().number_from_monday(), 1);
        assert!(rule.matches(mon_dawn));
    }

    #[test]
    fn test_specific_date_cross_midnight() {
        let tz = Tz::Asia__Shanghai;
        // 2026-10-01 夜间 22:00 至次日 02:00
        let date_rule = ParsedRule::SpecificDate {
            date: NaiveDate::from_ymd_opt(2026, 10, 1).unwrap(),
            start: NaiveTime::from_hms_opt(22, 0, 0).unwrap(),
            end: NaiveTime::from_hms_opt(2, 0, 0).unwrap(),
        };

        // 2026-10-01 23:00 -> 匹配
        let match_night = tz.with_ymd_and_hms(2026, 10, 1, 23, 0, 0).unwrap();
        assert!(date_rule.matches(match_night));

        // 2026-10-02 01:00 -> 匹配（次日跨天）
        let match_dawn = tz.with_ymd_and_hms(2026, 10, 2, 1, 0, 0).unwrap();
        assert!(date_rule.matches(match_dawn));

        // 2026-10-01 01:00 -> 不匹配（时段未开始）
        let before_start = tz.with_ymd_and_hms(2026, 10, 1, 1, 0, 0).unwrap();
        assert!(!date_rule.matches(before_start));

        // 2026-10-02 03:00 -> 不匹配（时段已结束）
        let after_end = tz.with_ymd_and_hms(2026, 10, 2, 3, 0, 0).unwrap();
        assert!(!date_rule.matches(after_end));
    }
}
