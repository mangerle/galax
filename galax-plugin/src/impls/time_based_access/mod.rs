use crate::context::PluginCtx;
use crate::impls::default_403;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use pingora::proxy::Session;
use serde::Deserialize;
use std::borrow::Cow;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

fn default_timezone() -> String {
    "Asia/Shanghai".to_string()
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
                        days_of_week.is_empty() || days_of_week.contains(&day)
                    } else if cur_time <= *end {
                        // 2. 若在午夜后段 (cur_time <= end)，属于前一天跨入的时段，以前一天星期判定
                        let prev_day = if day == 1 { 7 } else { day - 1 };
                        days_of_week.is_empty() || days_of_week.contains(&prev_day)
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
            NaiveTime::from_hms_opt(23, 59, 59).expect("23:59:59 恒为合法时间")
        } else {
            NaiveTime::MIN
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
    /// 秒级决策原子缓存：编码为 `(unix_secs << 1) | (allowed as u64)`，0 表示未初始化。
    /// 所有时间规则精度均为秒级，200k QPS 下将 `chrono_tz` 时区查表与规则遍历降频为 1 次/秒。
    cached_decision: AtomicU64,
}

impl TimeBasedAccessPlugin {
    /// 校验时区、状态码、策略及解析各时间窗口规则，供构建与预检共用。
    fn validate_and_parse(config: &TimeBasedAccessConfig) -> anyhow::Result<(Tz, Vec<ParsedRule>)> {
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
        Ok((tz, parsed_rules))
    }

    pub fn new(config: TimeBasedAccessConfig) -> anyhow::Result<Self> {
        let (tz, parsed_rules) = Self::validate_and_parse(&config)?;

        let reject_body = PluginAction::reject_json_bytes("Forbidden", &config.reject_message);

        Ok(Self {
            policy: config.policy,
            rules: parsed_rules,
            tz,
            reject_status: config.reject_status,
            reject_body,
            cached_decision: AtomicU64::new(0),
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
impl GatewayPlugin for TimeBasedAccessPlugin {
    fn name(&self) -> &'static str {
        "TimeBasedAccess"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        _session: &'a mut Session,
        _ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready({
            let now_utc = Utc::now();
            let unix_secs = now_utc.timestamp();
            let allowed = if unix_secs > 0 {
                let sec_u64 = unix_secs as u64;
                let cached = self.cached_decision.load(Ordering::Relaxed);
                if cached != 0 && (cached >> 1) == sec_u64 {
                    (cached & 1) == 1
                } else {
                    let allowed = self.is_allowed(now_utc.with_timezone(&self.tz));
                    self.cached_decision
                        .store((sec_u64 << 1) | u64::from(allowed), Ordering::Relaxed);
                    allowed
                }
            } else {
                self.is_allowed(now_utc.with_timezone(&self.tz))
            };

            if allowed {
                Ok(PluginAction::Continue)
            } else {
                let now_in_tz = now_utc.with_timezone(&self.tz);
                log::debug!(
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
                    reason: Some(Cow::Owned(reason)),
                })
            }
        })
    }
}

impl GatewayPluginWithConfig for TimeBasedAccessPlugin {
    type Config = TimeBasedAccessConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        let _ = Self::validate_and_parse(&config)?;
        Ok(())
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

crate::register_plugin!(
    TimeBasedAccessPlugin,
    "TimeBasedAccess",
    "时段访问控制 (TimeBasedAccess)",
    "按指定时区和星期几控制路由的时间访问窗口，实现业务维护期阻断或仅在工作时间开放接口。",
    "security"
);

#[cfg(test)]
mod tests;
