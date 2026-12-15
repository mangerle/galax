use super::*;
use chrono::{Datelike, NaiveDate, NaiveTime, TimeZone};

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
