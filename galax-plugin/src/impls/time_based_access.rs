use crate::context::GatewayCtx;
use crate::traits::{
    AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginCreator,
};
use async_trait::async_trait;
use chrono::{Datelike, NaiveTime, Timelike, Utc};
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
    "Access denied outside allowed time window".to_string()
}

/// 时段窗口配置
#[derive(Debug, Clone, Deserialize)]
pub struct TimeWindow {
    /// 适用的星期列表（1-7，1 为周一，7 为周日），空列表表示每天适用
    #[serde(default)]
    pub days_of_week: Vec<u8>,
    /// 开始时间，格式 "HH:MM" 或 "HH:MM:SS"
    pub start_time: String,
    /// 结束时间，格式 "HH:MM" 或 "HH:MM:SS"
    pub end_time: String,
}

/// 时段访问控制插件配置
#[derive(Debug, Clone, Deserialize)]
pub struct TimeBasedAccessConfig {
    /// 允许访问的时段列表（多个时段之间为 OR 关系）
    pub allow_windows: Vec<TimeWindow>,
    /// 时区（例如 "Asia/Shanghai", "UTC", "America/New_York"），默认 "Asia/Shanghai"
    #[serde(default = "default_timezone")]
    pub timezone: String,
    /// 拒绝时的 HTTP 状态码，默认 403
    #[serde(default = "default_403")]
    pub reject_status: u16,
    /// 拒绝时的响应消息，默认 "Access denied outside allowed time window"
    #[serde(default = "default_reject_msg")]
    pub reject_message: String,
}

/// 预解析后的时段窗口
#[derive(Debug, Clone)]
struct ParsedWindow {
    days_of_week: Vec<u8>,
    start: NaiveTime,
    end: NaiveTime,
}

impl ParsedWindow {
    fn matches(&self, day: u8, time: NaiveTime) -> bool {
        // 1. 检查星期
        if !self.days_of_week.is_empty() && !self.days_of_week.contains(&day) {
            return false;
        }

        // 2. 检查时间段（支持跨午夜时间段，如 22:00 ~ 06:00）
        if self.start <= self.end {
            time >= self.start && time <= self.end
        } else {
            // 跨午夜：当前时间大于等于 start，或小于等于 end
            time >= self.start || time <= self.end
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
    anyhow::bail!("无法解析时间字符串: '{}', 期望格式为 HH:MM 或 HH:MM:SS", s)
}

/// 时段访问控制插件：基于时区和星期几控制路由的时间访问窗口，实现业务维护期阻断或仅在工作时间开放接口。
pub struct TimeBasedAccessPlugin {
    windows: Vec<ParsedWindow>,
    tz: Tz,
    reject_status: u16,
    reject_body: Arc<str>,
}

impl TimeBasedAccessPlugin {
    pub fn new(config: TimeBasedAccessConfig) -> anyhow::Result<Self> {
        let tz = Tz::from_str(&config.timezone)
            .map_err(|_| anyhow::anyhow!("无效的时区名称: '{}'", config.timezone))?;

        if !(400..=599).contains(&config.reject_status) {
            anyhow::bail!("reject_status 必须在 400..=599 之间");
        }

        let mut windows = Vec::new();
        for w in &config.allow_windows {
            let start = parse_time(&w.start_time)?;
            let end = parse_time(&w.end_time)?;
            for &d in &w.days_of_week {
                if !(1..=7).contains(&d) {
                    anyhow::bail!("days_of_week 中的星期值必须在 1..=7 之间，当前为: {}", d);
                }
            }
            windows.push(ParsedWindow {
                days_of_week: w.days_of_week.clone(),
                start,
                end,
            });
        }

        let reject_json = serde_json::json!({
            "code": config.reject_status,
            "message": config.reject_message,
        });
        let reject_body = Arc::from(reject_json.to_string().as_str());

        Ok(Self {
            windows,
            tz,
            reject_status: config.reject_status,
            reject_body,
        })
    }

    /// 检查指定时间是否在允许窗口内
    pub fn is_allowed(&self, now: chrono::DateTime<Tz>) -> bool {
        if self.windows.is_empty() {
            return true;
        }

        // chrono 的 weekday: Mon=1..Sun=7
        let day = now.weekday().number_from_monday() as u8;
        let time = NaiveTime::from_hms_opt(now.hour(), now.minute(), now.second())
            .unwrap_or(NaiveTime::MIN);

        self.windows.iter().any(|w| w.matches(day, time))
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
                "TimeBasedAccess: 当前时间 [{}] 不在允许的时段窗口内，拦截请求",
                now_in_tz.to_rfc3339()
            );
            Ok(PluginAction::ShortCircuit {
                status: self.reject_status,
                body: self.reject_body.clone(),
                headers: None,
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
    use chrono::TimeZone;

    #[test]
    fn test_time_based_access_config_deserialization() {
        let json = serde_json::json!({
            "allow_windows": [
                {
                    "days_of_week": [1, 2, 3, 4, 5],
                    "start_time": "09:00",
                    "end_time": "18:00"
                }
            ],
            "timezone": "Asia/Shanghai",
            "reject_status": 403,
            "reject_message": "非工作时间禁止访问"
        });
        let config: TimeBasedAccessConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.allow_windows.len(), 1);
        assert_eq!(config.timezone, "Asia/Shanghai");
        assert_eq!(config.reject_status, 403);

        let plugin = TimeBasedAccessPlugin::new(config);
        assert!(plugin.is_ok());
    }

    #[test]
    fn test_window_matching_normal_and_overnight() {
        // 普通工作时间 09:00 ~ 18:00 (周一至周五)
        let normal_window = ParsedWindow {
            days_of_week: vec![1, 2, 3, 4, 5],
            start: NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
            end: NaiveTime::from_hms_opt(18, 0, 0).unwrap(),
        };
        // 周三 10:30 -> 允许
        assert!(normal_window.matches(3, NaiveTime::from_hms_opt(10, 30, 0).unwrap()));
        // 周三 20:00 -> 拒绝
        assert!(!normal_window.matches(3, NaiveTime::from_hms_opt(20, 0, 0).unwrap()));
        // 周六 10:30 -> 拒绝
        assert!(!normal_window.matches(6, NaiveTime::from_hms_opt(10, 30, 0).unwrap()));

        // 跨午夜夜间窗口 22:00 ~ 06:00 (每天)
        let overnight_window = ParsedWindow {
            days_of_week: vec![],
            start: NaiveTime::from_hms_opt(22, 0, 0).unwrap(),
            end: NaiveTime::from_hms_opt(6, 0, 0).unwrap(),
        };
        // 23:30 -> 允许
        assert!(overnight_window.matches(1, NaiveTime::from_hms_opt(23, 30, 0).unwrap()));
        // 03:15 -> 允许
        assert!(overnight_window.matches(2, NaiveTime::from_hms_opt(3, 15, 0).unwrap()));
        // 12:00 -> 拒绝
        assert!(!overnight_window.matches(3, NaiveTime::from_hms_opt(12, 0, 0).unwrap()));
    }

    #[test]
    fn test_timezone_matching() {
        let config = TimeBasedAccessConfig {
            allow_windows: vec![TimeWindow {
                days_of_week: vec![1], // 仅周一
                start_time: "09:00:00".to_string(),
                end_time: "12:00:00".to_string(),
            }],
            timezone: "Asia/Shanghai".to_string(),
            reject_status: 403,
            reject_message: "Forbidden".to_string(),
        };
        let plugin = TimeBasedAccessPlugin::new(config).unwrap();

        // 构造指定时间 (2026-08-17 是周一，09:30:00)
        let dt_mon_morning = chrono_tz::Asia::Shanghai
            .with_ymd_and_hms(2026, 8, 17, 9, 30, 0)
            .unwrap();
        assert!(plugin.is_allowed(dt_mon_morning));

        // 构造指定时间 (2026-08-17 周一 14:00:00)
        let dt_mon_afternoon = chrono_tz::Asia::Shanghai
            .with_ymd_and_hms(2026, 8, 17, 14, 0, 0)
            .unwrap();
        assert!(!plugin.is_allowed(dt_mon_afternoon));
    }
}
