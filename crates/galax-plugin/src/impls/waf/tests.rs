use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use parking_lot::Mutex;
use pingora::proxy::Session;
use proptest::prelude::*;

use super::*;
use crate::context::{PluginState, RequestCoreView};
use crate::impls::test_support::mock_session;
use crate::redis::{RedisFuture, RedisRateLimitReply, RedisScript, RedisService};
use crate::runtime::PluginBuildContext;
use crate::traits::GatewayPluginWithConfig;

fn base_config() -> WafConfig {
    WafConfig::default()
}

fn plugin_with(config: WafConfig) -> WafPlugin {
    WafPlugin::with_context(config, &PluginBuildContext::default()).expect("构造 Waf 插件应成功")
}

async fn run_request(plugin: &WafPlugin, raw_http: &[u8]) -> PluginAction {
    run_request_with_view(plugin, raw_http, RequestCoreView::default()).await
}

async fn run_request_with_view(
    plugin: &WafPlugin,
    raw_http: &[u8],
    view: RequestCoreView<'_>,
) -> PluginAction {
    let mut session = mock_session(raw_http).await;
    let mut state = PluginState::with_active_slot(0);
    let mut ctx = PluginCtx::new(view, &mut state);
    plugin
        .request_filter(&mut session, &mut ctx)
        .resolve()
        .await
        .expect("请求头阶段不应异常")
}

async fn run_request_with_ip(plugin: &WafPlugin, raw_http: &[u8], ip: IpAddr) -> PluginAction {
    let view = RequestCoreView {
        direct_client_ip: Some(ip),
        client_ip_addr: Some(ip),
        ..Default::default()
    };
    run_request_with_view(plugin, raw_http, view).await
}

struct RequestBatch {
    session: Session,
    plugin_state: PluginState,
}

impl RequestBatch {
    async fn new(
        plugin: &WafPlugin,
        raw_http: &[u8],
        view: RequestCoreView<'_>,
    ) -> (PluginAction, Self) {
        let mut session = mock_session(raw_http).await;
        let mut plugin_state = PluginState::with_active_slot(0);
        let action = {
            let mut ctx = PluginCtx::new(view, &mut plugin_state);
            plugin
                .request_filter(&mut session, &mut ctx)
                .resolve()
                .await
                .expect("请求头阶段不应异常")
        };
        (
            action,
            Self {
                session,
                plugin_state,
            },
        )
    }

    async fn send_body(
        &mut self,
        plugin: &WafPlugin,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
    ) -> PluginAction {
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut self.plugin_state);
        plugin
            .request_body_filter(&mut self.session, body, end_of_stream, &mut ctx)
            .resolve()
            .await
            .expect("请求体阶段不应异常")
    }
}

#[test]
fn detects_encoded_and_obfuscated_attacks_via_default_engine() {
    let plugin = plugin_with(base_config());
    let attacks: &[&[u8]] = &[
        b"admin' OR 1=1 --",
        b"%3Cscript%3Ealert(1)%3C/script%3E",
        b"%253Cscript%253Ealert(1)%253C/script%253E",
        b"&#x3c;script&#x3e;alert(1)&#x3c;/script&#x3e;",
        b"%26%23x3c%3bscript%26%23x3e%3b",
        "＜ｓｃｒｉｐｔ＞alert(1)＜／ｓｃｒｉｐｔ＞".as_bytes(),
        b"1 union/**/select 1,2,3",
        b"/*!50000UNION*/ SELECT 1",
        b"/static/../../etc/passwd",
        b"cmd=;cat /etc/passwd",
        b"line\r\nGET /admin HTTP/1.1",
    ];
    for payload in attacks {
        let matches = plugin.compiled.scan_input(&rules::ScanInput {
            target: WafTarget::Query,
            field_name: Some("q"),
            bytes: payload,
            decode: transform::DecodeMode::FormEncoded,
        });
        assert!(
            !matches.is_empty(),
            "默认引擎应命中攻击载荷: {:?}",
            String::from_utf8_lossy(payload)
        );
    }
    let json_payload = br#"{"html":"\u003cscript\u003ealert(1)\u003c/script\u003e"}"#;
    let matches = plugin.compiled.scan_input(&rules::ScanInput {
        target: WafTarget::Body,
        field_name: Some("html"),
        bytes: json_payload,
        decode: transform::DecodeMode::JsonEscaped,
    });
    assert!(!matches.is_empty(), "JSON 转义 XSS 载荷必须被默认引擎命中");
}

#[test]
fn benign_corpus_does_not_trigger_default_rules() {
    let plugin = plugin_with(base_config());
    let benign: &[&[u8]] = &[
        b"hello normal world",
        b"SELECT * FROM users WHERE id = 1",
        b"user@example.com",
        b"action=login&user=alice&remember=true",
        b"{\"name\":\"alice\",\"role\":\"editor\"}",
        b"<div class=\"container\">hello</div>",
        b"online=1&onboarding=done",
        b"price=100%25&rate=50%",
        b"path=/api/v1/users/list",
        b"QUJDK2RlZg==",
        b"amount=1+1=2",
        b"I need sleep 5 minutes",
        b"version=2026-12-22T10:00:00Z",
    ];
    for sample in benign {
        let matches = plugin.compiled.scan_input(&rules::ScanInput {
            target: WafTarget::Query,
            field_name: Some("q"),
            bytes: sample,
            decode: transform::DecodeMode::FormEncoded,
        });
        assert!(
            matches.is_empty(),
            "正常文本不应触发规则: {:?}, 命中: {:?}",
            String::from_utf8_lossy(sample),
            matches
        );
    }
}

#[tokio::test]
async fn request_filter_blocks_default_attacks_and_detect_mode_allows() {
    let block_plugin = plugin_with(base_config());
    let raw = b"GET /search?q=admin%27+OR+1%3D1+-- HTTP/1.1\r\nHost: example.com\r\n\r\n";
    assert!(matches!(
        run_request(&block_plugin, raw).await,
        PluginAction::ShortCircuit { status: 403, .. }
    ));

    let mut config = base_config();
    config.mode = WafMode::Detect;
    let detect_plugin = plugin_with(config);
    assert_eq!(
        run_request(&detect_plugin, raw).await,
        PluginAction::Continue
    );
}

#[tokio::test]
async fn scans_body_regardless_of_declared_content_type() {
    for content_type in [
        "application/octet-stream",
        "multipart/form-data; boundary=abc",
        "image/png",
    ] {
        let mut config = base_config();
        config.body_limit = 4096;
        let plugin = plugin_with(config);
        let raw = format!(
            "POST /upload HTTP/1.1\r\nHost: example.com\r\nContent-Type: {content_type}\r\nContent-Length: 25\r\n\r\n"
        );
        let (action, mut batch) =
            RequestBatch::new(&plugin, raw.as_bytes(), RequestCoreView::default()).await;
        assert_eq!(action, PluginAction::Continue);
        let mut body = Some(Bytes::from_static(b"id=1' OR 1=1 -- payload"));
        let action = batch.send_body(&plugin, &mut body, true).await;
        assert!(
            matches!(action, PluginAction::ShortCircuit { status: 403, .. }),
            "伪造 Content-Type [{content_type}] 不得绕过请求体扫描"
        );
    }
}

#[tokio::test]
async fn body_chunk_buffering_over_limit_and_release_contract() {
    let mut config = base_config();
    config.rules = vec![WafRule::SqlInjection];
    config.body_limit = 1024;
    let plugin = plugin_with(config);
    let raw = b"POST /login HTTP/1.1\r\nHost: example.com\r\nContent-Type: application/x-www-form-urlencoded\r\n\r\n";
    let (action, mut batch) = RequestBatch::new(&plugin, raw, RequestCoreView::default()).await;
    assert_eq!(action, PluginAction::Continue);

    let mut chunk1 = Some(Bytes::from_static(b"user=admin' "));
    let action = batch.send_body(&plugin, &mut chunk1, false).await;
    assert_eq!(action, PluginAction::Continue);
    assert!(
        chunk1.as_ref().is_some_and(Bytes::is_empty),
        "未结束时中间分块必须暂扣为空 Bytes 占位"
    );
    let mut chunk2 = Some(Bytes::from_static(b"OR 1=1 --"));
    let action = batch.send_body(&plugin, &mut chunk2, true).await;
    assert!(matches!(
        action,
        PluginAction::ShortCircuit { status: 403, .. }
    ));

    let mut config = base_config();
    config.body_limit = 10;
    let small_plugin = plugin_with(config);
    let raw = b"POST /login HTTP/1.1\r\nHost: example.com\r\nContent-Type: application/x-www-form-urlencoded\r\n\r\n";
    let (action, mut batch) =
        RequestBatch::new(&small_plugin, raw, RequestCoreView::default()).await;
    assert_eq!(action, PluginAction::Continue);
    let mut big_chunk = Some(Bytes::from_static(b"123456789012345"));
    let action = batch.send_body(&small_plugin, &mut big_chunk, false).await;
    assert!(matches!(
        action,
        PluginAction::ShortCircuit { status: 413, .. }
    ));
}

#[tokio::test]
async fn custom_rules_accumulate_anomaly_score_and_dedupe_rule() {
    let mut config = base_config();
    config.rules = vec![];
    config.anomaly_threshold = 10;
    config.custom_rules = vec![
        WafCustomRule {
            id: "token-leak".to_string(),
            pattern: "secret-token".to_string(),
            targets: vec![WafTarget::Query],
            score: 6,
            severity: WafSeverity::High,
            message: Some("泄露标记".to_string()),
            tags: vec!["leak".to_string()],
        },
        WafCustomRule {
            id: "extra-hit".to_string(),
            pattern: "extra-hit".to_string(),
            targets: vec![WafTarget::Query],
            score: 5,
            severity: WafSeverity::Medium,
            message: None,
            tags: Vec::new(),
        },
    ];
    let plugin = plugin_with(config.clone());

    // 同一规则在两个参数重复命中仅计分一次（6 分 < 10）
    let raw = b"GET /api?a=secret-token&b=secret-token HTTP/1.1\r\nHost: example.com\r\n\r\n";
    assert_eq!(run_request(&plugin, raw).await, PluginAction::Continue);

    // 两个不同规则命中累计 11 分达到阈值并拦截
    let raw = b"GET /api?a=secret-token&b=extra-hit HTTP/1.1\r\nHost: example.com\r\n\r\n";
    assert!(matches!(
        run_request(&plugin, raw).await,
        PluginAction::ShortCircuit { status: 403, .. }
    ));

    // Detect 模式只记录不拦截
    config.mode = WafMode::Detect;
    let detect_plugin = plugin_with(config);
    assert_eq!(
        run_request(&detect_plugin, raw).await,
        PluginAction::Continue
    );
}

#[tokio::test]
async fn exclusions_support_query_header_cookie_and_json_fields() {
    let mut config = base_config();
    config.exclusions = vec![
        WafExclusion {
            rule_ids: vec!["SqlInjection".to_string()],
            target: WafTarget::Query,
            name: Some("search".to_string()),
        },
        WafExclusion {
            rule_ids: vec!["Xss".to_string()],
            target: WafTarget::Header,
            name: Some("x-debug".to_string()),
        },
        WafExclusion {
            rule_ids: vec!["Xss".to_string()],
            target: WafTarget::Cookie,
            name: Some("preview".to_string()),
        },
        WafExclusion {
            rule_ids: vec!["Xss".to_string()],
            target: WafTarget::Body,
            name: Some("html".to_string()),
        },
    ];
    let plugin = plugin_with(config);

    let excluded_query =
        b"GET /api?search=admin%27+OR+1%3D1+-- HTTP/1.1\r\nHost: example.com\r\n\r\n";
    assert_eq!(
        run_request(&plugin, excluded_query).await,
        PluginAction::Continue
    );
    let other_query = b"GET /api?other=admin%27+OR+1%3D1+-- HTTP/1.1\r\nHost: example.com\r\n\r\n";
    assert!(matches!(
        run_request(&plugin, other_query).await,
        PluginAction::ShortCircuit { status: 403, .. }
    ));

    let excluded_header =
        b"GET /api HTTP/1.1\r\nHost: example.com\r\nX-Debug: <script>alert(1)</script>\r\n\r\n";
    assert_eq!(
        run_request(&plugin, excluded_header).await,
        PluginAction::Continue
    );

    let excluded_cookie = b"GET /api HTTP/1.1\r\nHost: example.com\r\nCookie: preview=<script>alert(1)</script>; theme=dark\r\n\r\n";
    assert_eq!(
        run_request(&plugin, excluded_cookie).await,
        PluginAction::Continue
    );

    let raw = b"POST /api HTTP/1.1\r\nHost: example.com\r\nContent-Type: application/json\r\n\r\n";
    let (action, mut batch) = RequestBatch::new(&plugin, raw, RequestCoreView::default()).await;
    assert_eq!(action, PluginAction::Continue);
    let mut body = Some(Bytes::from_static(
        br#"{"html":"<script>alert(1)</script>","other":"ok"}"#,
    ));
    let action = batch.send_body(&plugin, &mut body, true).await;
    assert_eq!(action, PluginAction::Continue);

    let (action, mut batch) = RequestBatch::new(&plugin, raw, RequestCoreView::default()).await;
    assert_eq!(action, PluginAction::Continue);
    let mut body = Some(Bytes::from_static(
        br#"{"safe":"<script>alert(1)</script>"}"#,
    ));
    let action = batch.send_body(&plugin, &mut body, true).await;
    assert!(matches!(
        action,
        PluginAction::ShortCircuit { status: 403, .. }
    ));
}

#[tokio::test]
async fn anomaly_score_accumulates_across_head_and_body_phases() {
    let mut config = base_config();
    config.rules = vec![];
    config.anomaly_threshold = 10;
    config.custom_rules = vec![
        WafCustomRule {
            id: "head-rule".to_string(),
            pattern: "head-hit".to_string(),
            targets: vec![WafTarget::Query],
            score: 6,
            severity: WafSeverity::Medium,
            message: None,
            tags: Vec::new(),
        },
        WafCustomRule {
            id: "body-rule".to_string(),
            pattern: "body-hit".to_string(),
            targets: vec![WafTarget::Body],
            score: 5,
            severity: WafSeverity::Medium,
            message: None,
            tags: Vec::new(),
        },
    ];
    let plugin = plugin_with(config);
    let raw = b"POST /api?x=head-hit HTTP/1.1\r\nHost: example.com\r\nContent-Type: application/x-www-form-urlencoded\r\n\r\n";
    let (action, mut batch) = RequestBatch::new(&plugin, raw, RequestCoreView::default()).await;
    assert_eq!(action, PluginAction::Continue);
    let mut body = Some(Bytes::from_static(b"field=body-hit"));
    let action = batch.send_body(&plugin, &mut body, true).await;
    assert!(matches!(
        action,
        PluginAction::ShortCircuit { status: 403, .. }
    ));
}

#[tokio::test]
async fn custom_rule_target_filter_and_invalid_config_are_enforced() {
    let mut config = base_config();
    config.rules = vec![];
    config.custom_rules = vec![WafCustomRule {
        id: "only-header".to_string(),
        pattern: "marker".to_string(),
        targets: vec![WafTarget::Header],
        score: 10,
        severity: WafSeverity::Low,
        message: None,
        tags: Vec::new(),
    }];
    let plugin = plugin_with(config);
    let header_hit = b"GET /api HTTP/1.1\r\nHost: example.com\r\nX-Mark: marker\r\n\r\n";
    assert!(matches!(
        run_request(&plugin, header_hit).await,
        PluginAction::ShortCircuit { status: 403, .. }
    ));
    let query_hit = b"GET /api?q=marker HTTP/1.1\r\nHost: example.com\r\n\r\n";
    assert_eq!(
        run_request(&plugin, query_hit).await,
        PluginAction::Continue
    );

    let mut bad = base_config();
    bad.reject_status = 99;
    assert!(WafPlugin::new(bad).is_err());

    let mut bad = base_config();
    bad.custom_rules.push(WafCustomRule {
        id: "bad-regex".to_string(),
        pattern: "(".to_string(),
        targets: vec![WafTarget::Query],
        score: 5,
        severity: WafSeverity::Medium,
        message: None,
        tags: Vec::new(),
    });
    assert!(WafPlugin::new(bad).is_err());
}

#[test]
fn gateway_plugin_with_config_constructs_and_old_instance_is_independent() {
    let first = <WafPlugin as GatewayPluginWithConfig>::create_with_config(WafConfig::default())
        .expect("默认配置应可创建");
    let mut config = base_config();
    config.custom_rules.push(WafCustomRule {
        id: "custom".to_string(),
        pattern: "abc".to_string(),
        targets: vec![WafTarget::Query],
        score: 10,
        severity: WafSeverity::Low,
        message: None,
        tags: Vec::new(),
    });
    let second =
        <WafPlugin as GatewayPluginWithConfig>::create_with_config(config).expect("新配置应可创建");
    assert_eq!(first.name(), "Waf");
    assert_eq!(second.name(), "Waf");
}

struct MockBanRedis {
    data: Mutex<HashMap<String, String>>,
    fail_get: AtomicBool,
    fail_script: AtomicBool,
    script_calls: AtomicUsize,
    last_args: Mutex<Vec<i64>>,
    window_score: AtomicI64,
}

impl MockBanRedis {
    fn new() -> Self {
        Self {
            data: Mutex::new(HashMap::new()),
            fail_get: AtomicBool::new(false),
            fail_script: AtomicBool::new(false),
            script_calls: AtomicUsize::new(0),
            last_args: Mutex::new(Vec::new()),
            window_score: AtomicI64::new(0),
        }
    }

    fn with_ban(key: &str, raw: &str) -> Self {
        let mock = Self::new();
        mock.data.lock().insert(key.to_string(), raw.to_string());
        mock
    }
}

impl RedisService for MockBanRedis {
    fn key_prefix(&self) -> &str {
        "galax:"
    }

    fn is_connected(&self) -> bool {
        true
    }

    fn get<'a>(&'a self, key: &'a str, _timeout: Duration) -> RedisFuture<'a, Option<String>> {
        let fail = self.fail_get.load(Ordering::Acquire);
        let value = self.data.lock().get(key).cloned();
        Box::pin(async move {
            if fail {
                return Err(crate::redis::RedisError::Timeout {
                    op: "GET",
                    timeout_ms: 30,
                });
            }
            Ok(value)
        })
    }

    fn set_ex<'a>(
        &'a self,
        key: &'a str,
        value: &'a str,
        _ttl: Duration,
        _timeout: Duration,
    ) -> RedisFuture<'a, ()> {
        self.data.lock().insert(key.to_string(), value.to_string());
        Box::pin(async { Ok(()) })
    }

    fn del<'a>(&'a self, key: &'a str, _timeout: Duration) -> RedisFuture<'a, bool> {
        let removed = self.data.lock().remove(key).is_some();
        Box::pin(async move { Ok(removed) })
    }

    fn eval_rate_limit<'a>(
        &'a self,
        _script: RedisScript<'a>,
        _key: &'a str,
        _args: &'a [i64],
        _timeout: Duration,
    ) -> RedisFuture<'a, RedisRateLimitReply> {
        Box::pin(async { Ok(RedisRateLimitReply::Allowed { remaining: 1 }) })
    }

    fn eval_i64_script<'a>(
        &'a self,
        _script: RedisScript<'a>,
        key: &'a str,
        args: &'a [i64],
        _timeout: Duration,
    ) -> RedisFuture<'a, Vec<i64>> {
        self.script_calls.fetch_add(1, Ordering::AcqRel);
        *self.last_args.lock() = args.to_vec();
        let fail = self.fail_script.load(Ordering::Acquire);
        let trigger = args.first().copied().unwrap_or(10);
        let ban_ms = args.get(2).copied().unwrap_or(60_000);
        let delta = args.get(3).copied().unwrap_or(0);
        let score = self.window_score.fetch_add(delta, Ordering::AcqRel) + delta;
        let banned = score >= trigger;
        if banned {
            self.data
                .lock()
                .insert(key.to_string(), format!("{}:0:{}", i64::MAX, score));
        }
        Box::pin(async move {
            if fail {
                return Err(crate::redis::RedisError::Timeout {
                    op: "EVALSHA",
                    timeout_ms: 30,
                });
            }
            if banned {
                Ok(vec![1, score, ban_ms])
            } else {
                Ok(vec![0, score, 0])
            }
        })
    }
}

fn auto_ban_config() -> WafAutoBanConfig {
    WafAutoBanConfig {
        namespace: "edge".to_string(),
        timeout_ms: 30,
        window_secs: 60,
        trigger_score: 30,
        ban_secs: 300,
        cache_ttl_secs: 5,
        trust_x_forwarded_for: false,
        trusted_proxies: Vec::new(),
        whitelist: Vec::new(),
        failure_policy: WafBanFailurePolicy::FailOpen,
    }
}

#[tokio::test]
async fn auto_ban_requires_redis_and_rejects_detect_mode() {
    let mut config = base_config();
    config.auto_ban = Some(auto_ban_config());
    assert!(WafPlugin::with_context(config.clone(), &PluginBuildContext::default()).is_err());

    let mut detect = config.clone();
    detect.mode = WafMode::Detect;
    let mock = Arc::new(MockBanRedis::new());
    let ctx = PluginBuildContext::default().with_redis(mock);
    assert!(WafPlugin::with_context(detect, &ctx).is_err());

    let mock = Arc::new(MockBanRedis::new());
    let ctx = PluginBuildContext::default().with_redis(mock);
    assert!(WafPlugin::with_context(config, &ctx).is_ok());
}

#[tokio::test]
async fn auto_ban_checks_remote_ban_and_honors_whitelist() {
    let ip: IpAddr = "203.0.113.9".parse().expect("测试 IP 合法");
    let key = "waf:ban:edge:203.0.113.9";
    let mut config = base_config();
    config.auto_ban = Some(auto_ban_config());
    let mock = Arc::new(MockBanRedis::with_ban(key, "999999999999999:0:30"));
    let plugin = WafPlugin::with_context(config, &PluginBuildContext::default().with_redis(mock))
        .expect("构建带自动封禁插件应成功");
    let raw = b"GET /api HTTP/1.1\r\nHost: example.com\r\n\r\n";
    assert!(matches!(
        run_request_with_ip(&plugin, raw, ip).await,
        PluginAction::ShortCircuit { status: 403, .. }
    ));

    let mut whitelisted = auto_ban_config();
    whitelisted.whitelist = vec!["203.0.113.0/24".to_string()];
    let mut config = base_config();
    config.auto_ban = Some(whitelisted);
    let mock = Arc::new(MockBanRedis::with_ban(key, "999999999999999:0:30"));
    let plugin = WafPlugin::with_context(config, &PluginBuildContext::default().with_redis(mock))
        .expect("构建白名单插件应成功");
    assert_eq!(
        run_request_with_ip(&plugin, raw, ip).await,
        PluginAction::Continue
    );
}

#[tokio::test]
async fn auto_ban_failure_policy_and_local_ban_after_attack_report() {
    let ip: IpAddr = "198.51.100.7".parse().expect("测试 IP 合法");
    let raw_attack = b"GET /api?q=admin%27+OR+1%3D1+-- HTTP/1.1\r\nHost: example.com\r\n\r\n";
    let raw_clean = b"GET /api HTTP/1.1\r\nHost: example.com\r\n\r\n";

    let mut config = base_config();
    let mut ban = auto_ban_config();
    ban.trigger_score = 10;
    config.auto_ban = Some(ban.clone());
    let mock = Arc::new(MockBanRedis::new());
    let plugin = WafPlugin::with_context(
        config,
        &PluginBuildContext::default().with_redis(mock.clone()),
    )
    .expect("构建自动封禁插件应成功");
    assert!(matches!(
        run_request_with_ip(&plugin, raw_attack, ip).await,
        PluginAction::ShortCircuit { status: 403, .. }
    ));
    // 等待后台任务消费风险分并更新本地封禁缓存
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let banned = plugin
                .auto_ban
                .as_ref()
                .is_some_and(|auto_ban| auto_ban.lookup_local(ip) == BanLookup::Banned);
            if banned {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("攻击分上报后应在超时内触发本地封禁缓存");
    assert_eq!(
        run_request_with_ip(&plugin, raw_clean, ip).await,
        PluginAction::ShortCircuit {
            status: 403,
            body: PluginAction::reject_json_bytes("WAF_BANNED", "客户端 IP 因高频攻击被临时封禁"),
            headers: None,
            reason: Some("WAF_BANNED: 客户端 IP 因高频攻击被临时封禁".into()),
        }
    );

    // FailOpen：Redis 查询失败仍放行正常请求
    let mut fail_open = base_config();
    fail_open.auto_ban = Some(ban.clone());
    let mock = Arc::new(MockBanRedis::new());
    mock.fail_get.store(true, Ordering::Release);
    let plugin =
        WafPlugin::with_context(fail_open, &PluginBuildContext::default().with_redis(mock))
            .expect("构建故障降级插件应成功");
    assert_eq!(
        run_request_with_ip(&plugin, raw_clean, ip).await,
        PluginAction::Continue
    );

    // FailClosed：Redis 查询失败拒绝请求
    let mut fail_closed = auto_ban_config();
    fail_closed.failure_policy = WafBanFailurePolicy::FailClosed;
    let mut config = base_config();
    config.auto_ban = Some(fail_closed);
    let mock = Arc::new(MockBanRedis::new());
    mock.fail_get.store(true, Ordering::Release);
    let plugin = WafPlugin::with_context(config, &PluginBuildContext::default().with_redis(mock))
        .expect("构建 FailClosed 插件应成功");
    assert!(matches!(
        run_request_with_ip(&plugin, raw_clean, ip).await,
        PluginAction::ShortCircuit { status: 403, .. }
    ));
}

#[tokio::test]
async fn header_and_query_matching_is_case_and_source_accurate() {
    let plugin = plugin_with(base_config());
    let raw = b"GET /api?q=normal HTTP/1.1\r\nHost: example.com\r\nUser-Agent: <img src=x onerror=alert(1)>\r\n\r\n";
    assert!(matches!(
        run_request(&plugin, raw).await,
        PluginAction::ShortCircuit { status: 403, .. }
    ));
    let cookie =
        b"GET /api HTTP/1.1\r\nHost: example.com\r\nCookie: sid=admin%27%20OR%201=1--\r\n\r\n";
    assert!(matches!(
        run_request(&plugin, cookie).await,
        PluginAction::ShortCircuit { status: 403, .. }
    ));
}

#[tokio::test]
async fn json_body_escaped_payload_and_form_body_plus_payload_are_blocked() {
    let plugin = plugin_with(base_config());
    let raw = b"POST /api HTTP/1.1\r\nHost: example.com\r\nContent-Type: application/json; charset=utf-8\r\n\r\n";
    let (action, mut batch) = RequestBatch::new(&plugin, raw, RequestCoreView::default()).await;
    assert_eq!(action, PluginAction::Continue);
    let mut body = Some(Bytes::from_static(
        br#"{"comment":"\u003cscript\u003ealert(1)\u003c/script\u003e"}"#,
    ));
    let action = batch.send_body(&plugin, &mut body, true).await;
    assert!(
        matches!(action, PluginAction::ShortCircuit { status: 403, .. }),
        "JSON 请求体中的 \\u003c 转义 XSS 必须被拦截"
    );

    let raw = b"POST /api HTTP/1.1\r\nHost: example.com\r\nContent-Type: application/x-www-form-urlencoded\r\n\r\n";
    let (action, mut batch) = RequestBatch::new(&plugin, raw, RequestCoreView::default()).await;
    assert_eq!(action, PluginAction::Continue);
    let mut body = Some(Bytes::from_static(b"q=1+union+select+1"));
    let action = batch.send_body(&plugin, &mut body, true).await;
    assert!(
        matches!(action, PluginAction::ShortCircuit { status: 403, .. }),
        "表单请求体经 + 解码后命中的 SQL 注入必须被拦截"
    );
}

proptest! {
    #[test]
    fn arbitrary_bytes_never_panic_scanner(bytes in prop::collection::vec(any::<u8>(), 0..256)) {
        let plugin = plugin_with(base_config());
        let _ = plugin.compiled.scan_input(&rules::ScanInput {
            target: WafTarget::Body,
            field_name: Some("f"),
            bytes: &bytes,
            decode: transform::DecodeMode::JsonEscaped,
        });
        let _ = transform::normalize_sql_view(&bytes);
        let _ = sql_lexer::detect_sqli(&bytes);
        let _ = xss_lexer::detect_xss(&bytes);
    }
}
