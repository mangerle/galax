//! Waf 检测引擎基准测试：覆盖常规请求头扫描与小请求体 JSON 扫描基线。

use std::hint::black_box;

use bytes::Bytes;
use criterion::{Criterion, criterion_group, criterion_main};
use galax_plugin::impls::WafPlugin;
use galax_plugin::impls::waf::WafConfig;
use galax_plugin::{
    GatewayPlugin, HookOutput, PluginAction, PluginCtx, PluginState, RequestCoreView,
};
use pingora::proxy::Session;
use tokio::io::AsyncWriteExt;

fn build_session(runtime: &tokio::runtime::Runtime, raw: &[u8]) -> Session {
    let request = raw.to_vec();
    runtime.block_on(async move {
        let (mut client, server) = tokio::io::duplex(request.len().max(1024));
        client
            .write_all(&request)
            .await
            .expect("写入基准 HTTP 请求失败");
        let mut session = Session::new_h1(Box::new(server));
        session
            .read_request()
            .await
            .expect("解析基准 HTTP 请求头失败");
        session
    })
}

fn run_head(plugin: &WafPlugin, session: &mut Session) -> bool {
    let mut state = PluginState::default();
    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut state);
    ctx.set_active_slot(0);
    match plugin.request_filter(session, &mut ctx) {
        HookOutput::Ready(result) => result.is_ok(),
        HookOutput::Pending(_) => false,
    }
}

fn waf_scan_benchmark(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("构建基准 Tokio 运行时失败");
    let plugin = WafPlugin::new(WafConfig::default()).expect("构建默认 Waf 插件失败");

    let benign_session = build_session(
        &runtime,
        b"GET /api/v1/users?page=2&size=20&sort=name&q=hello HTTP/1.1\r\nHost: api.example.com\r\nUser-Agent: benchmark/1.0\r\nAccept: application/json\r\n\r\n",
    );
    let attack_session = build_session(
        &runtime,
        b"GET /api/v1/search?q=admin%27+OR+1%3D1+-- HTTP/1.1\r\nHost: api.example.com\r\nUser-Agent: benchmark/1.0\r\n\r\n",
    );
    let mut benign_session = benign_session;
    let mut attack_session = attack_session;

    let mut group = c.benchmark_group("waf_request_head");
    group.bench_function("benign_default_rules", |bencher| {
        bencher.iter(|| black_box(run_head(&plugin, &mut benign_session)))
    });
    group.bench_function("sqli_attack_default_rules", |bencher| {
        bencher.iter(|| black_box(run_head(&plugin, &mut attack_session)))
    });
    group.finish();

    let body_session = build_session(
        &runtime,
        b"POST /api/v1/events HTTP/1.1\r\nHost: api.example.com\r\nContent-Type: application/json\r\nContent-Length: 120\r\n\r\n",
    );
    let mut current_session = body_session;
    let body_bytes = Bytes::from_static(
        br#"{"event":"page_view","user":"alice","page":"/home","meta":{"source":"web"}}"#,
    );
    c.benchmark_group("waf_json_body")
        .bench_function("benign_default_rules", |bencher| {
            bencher.iter(|| {
                let mut state = PluginState::default();
                let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut state);
                ctx.set_active_slot(0);
                let head_blocked = matches!(
                    plugin.request_filter(&mut current_session, &mut ctx),
                    HookOutput::Ready(Ok(PluginAction::ShortCircuit { .. }))
                );
                let mut body = Some(body_bytes.clone());
                let body_outcome =
                    plugin.request_body_filter(&mut current_session, &mut body, true, &mut ctx);
                let blocked = head_blocked
                    || matches!(
                        body_outcome,
                        HookOutput::Ready(Ok(PluginAction::ShortCircuit { .. }))
                    );
                black_box(blocked)
            })
        });
}

criterion_group!(benches, waf_scan_benchmark);
criterion_main!(benches);
