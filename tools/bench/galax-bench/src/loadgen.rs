//! 纯 Rust 异步 HTTP/1.1 Keep-Alive 压测引擎与多级微秒延迟直方图。
//!
//! # 设计原理
//! - 替代外部 `wrk` 与 Python 编排脚本，消除系统工具依赖与平台差异。
//! - 采用无锁分连接独立直方图 + 结束后归并模式，热路径零锁竞争、零每请求堆分配。
//! - 同时支持闭环（Closed-loop，打满极限吞吐）与开环（Open-loop，按固定 `--rate` 恒定发包，
//!   以逻辑计划时间作为延迟起点，避免 Coordinated Omission 掩盖长尾抖动）。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::JoinSet;

use crate::config_gen::Scenario;

const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// 延迟直方图规格：覆盖 0..10s，微秒级分段精度。
const T0_LEN: usize = 1_000; // [0, 1ms), 步长 1us
const T1_LEN: usize = 900; // [1ms, 10ms), 步长 10us
const T2_LEN: usize = 900; // [10ms, 100ms), 步长 100us
const T3_LEN: usize = 9_900; // [100ms, 10s), 步长 1ms
const HIST_LEN: usize = T0_LEN + T1_LEN + T2_LEN + T3_LEN + 1;

/// 轻量每秒窗口直方图规格（用于热更新每秒 P99 曲线，约 11 KiB/秒）。
const C0_LEN: usize = 100; // [0, 1ms), 步长 10us
const C1_LEN: usize = 180; // [1ms, 10ms), 步长 50us
const C2_LEN: usize = 180; // [10ms, 100ms), 步长 500us
const C3_LEN: usize = 980; // [100ms, 5s), 步长 5ms
const COARSE_LEN: usize = C0_LEN + C1_LEN + C2_LEN + C3_LEN + 1;

/// 多级微秒分辨率延迟直方图（堆分配定长数组，避免大对象占满线程栈）。
#[derive(Debug, Clone)]
pub struct LatencyHistogram {
    buckets: Vec<u64>,
    count: u64,
    sum_us: u128,
    max_us: u64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self::new()
    }
}

impl LatencyHistogram {
    pub fn new() -> Self {
        Self {
            buckets: vec![0; HIST_LEN],
            count: 0,
            sum_us: 0,
            max_us: 0,
        }
    }

    pub fn record_us(&mut self, us: u64) {
        let idx = Self::us_to_bucket(us);
        self.buckets[idx] = self.buckets[idx].saturating_add(1);
        self.count = self.count.saturating_add(1);
        self.sum_us = self.sum_us.saturating_add(u128::from(us));
        if us > self.max_us {
            self.max_us = us;
        }
    }

    pub fn merge(&mut self, other: &Self) {
        for (dst, &src) in self.buckets.iter_mut().zip(other.buckets.iter()) {
            *dst = dst.saturating_add(src);
        }
        self.count = self.count.saturating_add(other.count);
        self.sum_us = self.sum_us.saturating_add(other.sum_us);
        if other.max_us > self.max_us {
            self.max_us = other.max_us;
        }
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    pub fn avg_ms(&self) -> f64 {
        if self.count == 0 {
            return 0.0;
        }
        let avg_us = self.sum_us as f64 / self.count as f64;
        round_3(avg_us / 1000.0)
    }

    pub fn max_ms(&self) -> f64 {
        round_3(self.max_us as f64 / 1000.0)
    }

    /// 计算百分位延迟（`p` 取值 `0.0..=100.0`，单位 ms）。
    pub fn percentile_ms(&self, p: f64) -> f64 {
        if self.count == 0 {
            return 0.0;
        }
        let rank = ((self.count as f64 * (p / 100.0)).ceil() as u64).max(1);
        let mut acc = 0u64;
        for (idx, &cnt) in self.buckets.iter().enumerate() {
            if cnt == 0 {
                continue;
            }
            acc = acc.saturating_add(cnt);
            if acc >= rank {
                let us = Self::bucket_upper_us(idx).min(self.max_us);
                return round_3(us as f64 / 1000.0);
            }
        }
        self.max_ms()
    }

    fn us_to_bucket(us: u64) -> usize {
        if us < 1_000 {
            us as usize
        } else if us < 10_000 {
            T0_LEN + ((us - 1_000) / 10) as usize
        } else if us < 100_000 {
            T0_LEN + T1_LEN + ((us - 10_000) / 100) as usize
        } else if us < 10_000_000 {
            T0_LEN + T1_LEN + T2_LEN + ((us - 100_000) / 1_000) as usize
        } else {
            HIST_LEN - 1
        }
    }

    fn bucket_upper_us(idx: usize) -> u64 {
        if idx < T0_LEN {
            idx as u64
        } else if idx < T0_LEN + T1_LEN {
            1_000 + ((idx - T0_LEN + 1) as u64) * 10
        } else if idx < T0_LEN + T1_LEN + T2_LEN {
            10_000 + ((idx - T0_LEN - T1_LEN + 1) as u64) * 100
        } else if idx < T0_LEN + T1_LEN + T2_LEN + T3_LEN {
            100_000 + ((idx - T0_LEN - T1_LEN - T2_LEN + 1) as u64) * 1_000
        } else {
            10_000_000
        }
    }
}

/// 轻量级每秒窗口直方图，用于输出热更新期间每秒 P99 变化曲线。
#[derive(Debug, Clone)]
struct CoarseHistogram {
    buckets: Vec<u64>,
    count: u64,
    max_us: u64,
}

impl CoarseHistogram {
    fn new() -> Self {
        Self {
            buckets: vec![0; COARSE_LEN],
            count: 0,
            max_us: 0,
        }
    }

    fn record_us(&mut self, us: u64) {
        let idx = if us < 1_000 {
            (us / 10) as usize
        } else if us < 10_000 {
            C0_LEN + ((us - 1_000) / 50) as usize
        } else if us < 100_000 {
            C0_LEN + C1_LEN + ((us - 10_000) / 500) as usize
        } else if us < 5_000_000 {
            C0_LEN + C1_LEN + C2_LEN + ((us - 100_000) / 5_000) as usize
        } else {
            COARSE_LEN - 1
        };
        self.buckets[idx] = self.buckets[idx].saturating_add(1);
        self.count = self.count.saturating_add(1);
        if us > self.max_us {
            self.max_us = us;
        }
    }

    fn merge(&mut self, other: &Self) {
        for (dst, &src) in self.buckets.iter_mut().zip(other.buckets.iter()) {
            *dst = dst.saturating_add(src);
        }
        self.count = self.count.saturating_add(other.count);
        if other.max_us > self.max_us {
            self.max_us = other.max_us;
        }
    }

    fn p99_ms(&self) -> f64 {
        if self.count == 0 {
            return 0.0;
        }
        let rank = ((self.count as f64 * 0.99).ceil() as u64).max(1);
        let mut acc = 0u64;
        for (idx, &cnt) in self.buckets.iter().enumerate() {
            if cnt == 0 {
                continue;
            }
            acc = acc.saturating_add(cnt);
            if acc >= rank {
                let upper_us = if idx < C0_LEN {
                    ((idx + 1) as u64) * 10
                } else if idx < C0_LEN + C1_LEN {
                    1_000 + ((idx - C0_LEN + 1) as u64) * 50
                } else if idx < C0_LEN + C1_LEN + C2_LEN {
                    10_000 + ((idx - C0_LEN - C1_LEN + 1) as u64) * 500
                } else if idx < C0_LEN + C1_LEN + C2_LEN + C3_LEN {
                    100_000 + ((idx - C0_LEN - C1_LEN - C2_LEN + 1) as u64) * 5_000
                } else {
                    5_000_000
                };
                return round_3(upper_us.min(self.max_us) as f64 / 1000.0);
            }
        }
        round_3(self.max_us as f64 / 1000.0)
    }
}

/// 压测执行参数。
#[derive(Debug, Clone)]
pub struct LoadConfig {
    pub target: SocketAddr,
    pub scenario: Scenario,
    pub connections: usize,
    pub duration: Duration,
    pub target_qps: Option<u64>,
    pub route_count: usize,
    pub jwt_token: Option<String>,
    pub collect_per_sec: bool,
}

/// 压测汇总指标。
#[derive(Debug, Clone)]
pub struct LoadResult {
    pub qps: f64,
    pub requests: u64,
    pub avg_ms: f64,
    pub p50_ms: f64,
    pub p75_ms: f64,
    pub p90_ms: f64,
    pub p99_ms: f64,
    pub p999_ms: f64,
    pub max_ms: f64,
    pub non_2xx: u64,
    pub socket_errors: u64,
    pub per_sec_p99_ms: Vec<f64>,
}

/// 预构建请求载荷模板（所有工作协程共享只读引用）。
enum RequestPlan {
    Fixed(Vec<u8>),
    KeyTable(Vec<Vec<u8>>),
    RouteStride { route_count: usize },
}

impl RequestPlan {
    fn from_config(cfg: &LoadConfig) -> Result<Self> {
        match cfg.scenario {
            Scenario::Forward
            | Scenario::RateLimitReject
            | Scenario::HotReload
            | Scenario::HotUpgrade => Ok(Self::Fixed(
                b"GET /256 HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\n".to_vec(),
            )),
            Scenario::Jwt => {
                let token = cfg
                    .jwt_token
                    .as_deref()
                    .context("JWT 场景缺少预生成的签名令牌")?;
                let req = format!(
                    "GET /256 HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nConnection: keep-alive\r\n\r\n"
                );
                Ok(Self::Fixed(req.into_bytes()))
            }
            Scenario::RateLimitAllow => {
                let mut table = Vec::with_capacity(1000);
                for i in 0..1000 {
                    let req = format!(
                        "GET /256 HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Api-Key: key-{i}\r\nConnection: keep-alive\r\n\r\n"
                    );
                    table.push(req.into_bytes());
                }
                Ok(Self::KeyTable(table))
            }
            Scenario::RoutesScale => Ok(Self::RouteStride {
                route_count: cfg.route_count.max(1),
            }),
        }
    }

    fn fill_request<'a>(&'a self, seq: usize, scratch: &'a mut Vec<u8>) -> &'a [u8] {
        match self {
            Self::Fixed(bytes) => bytes,
            Self::KeyTable(table) => &table[seq % table.len()],
            Self::RouteStride { route_count } => {
                let idx = seq.wrapping_mul(7919) % *route_count;
                scratch.clear();
                use std::io::Write;
                let _ = write!(
                    scratch,
                    "GET /r-{idx}/256 HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\n"
                );
                scratch.as_slice()
            }
        }
    }
}

struct WorkerStats {
    hist: LatencyHistogram,
    per_sec: Vec<CoarseHistogram>,
    non_2xx: u64,
    socket_errors: u64,
}

struct WorkerContext {
    total_conns: usize,
    target: SocketAddr,
    plan: Arc<RequestPlan>,
    start: Instant,
    deadline: Instant,
    per_conn_interval: Option<Duration>,
    secs_count: usize,
}

/// 启动并发 HTTP/1.1 Keep-Alive 压测并返回精确聚合统计。
pub async fn run_load(cfg: LoadConfig) -> Result<LoadResult> {
    let connections = cfg.connections.max(1);
    let plan = Arc::new(RequestPlan::from_config(&cfg)?);
    let secs_count = if cfg.collect_per_sec {
        cfg.duration.as_secs().max(1) as usize
    } else {
        0
    };

    let per_conn_interval = cfg.target_qps.filter(|&q| q > 0).map(|qps| {
        let secs_per_req = connections as f64 / qps as f64;
        Duration::from_secs_f64(secs_per_req.max(1e-6))
    });

    let start = Instant::now();
    let ctx = Arc::new(WorkerContext {
        total_conns: connections,
        target: cfg.target,
        plan,
        start,
        deadline: start + cfg.duration,
        per_conn_interval,
        secs_count,
    });
    let mut join_set = JoinSet::new();

    for conn_id in 0..connections {
        let ctx = Arc::clone(&ctx);
        join_set.spawn(async move { run_connection_worker(conn_id, ctx).await });
    }

    let mut total_hist = LatencyHistogram::new();
    let mut total_per_sec: Vec<CoarseHistogram> =
        (0..secs_count).map(|_| CoarseHistogram::new()).collect();
    let mut non_2xx = 0u64;
    let mut socket_errors = 0u64;

    while let Some(joined) = join_set.join_next().await {
        let stats = joined.context("压测工作协程发生异常退出")?;
        total_hist.merge(&stats.hist);
        for (dst, src) in total_per_sec.iter_mut().zip(stats.per_sec.iter()) {
            dst.merge(src);
        }
        non_2xx = non_2xx.saturating_add(stats.non_2xx);
        socket_errors = socket_errors.saturating_add(stats.socket_errors);
    }

    let elapsed_secs = start.elapsed().as_secs_f64().max(1e-6);
    let requests = total_hist.count();
    let qps = ((requests as f64 / elapsed_secs) * 100.0).round() / 100.0;
    let per_sec_p99_ms = total_per_sec.iter().map(CoarseHistogram::p99_ms).collect();

    Ok(LoadResult {
        qps,
        requests,
        avg_ms: total_hist.avg_ms(),
        p50_ms: total_hist.percentile_ms(50.0),
        p75_ms: total_hist.percentile_ms(75.0),
        p90_ms: total_hist.percentile_ms(90.0),
        p99_ms: total_hist.percentile_ms(99.0),
        p999_ms: total_hist.percentile_ms(99.9),
        max_ms: total_hist.max_ms(),
        non_2xx,
        socket_errors,
        per_sec_p99_ms,
    })
}

async fn run_connection_worker(conn_id: usize, ctx: Arc<WorkerContext>) -> WorkerStats {
    let mut stats = WorkerStats {
        hist: LatencyHistogram::new(),
        per_sec: (0..ctx.secs_count)
            .map(|_| CoarseHistogram::new())
            .collect(),
        non_2xx: 0,
        socket_errors: 0,
    };
    let mut stream: Option<TcpStream> = None;
    let mut read_buf = Vec::with_capacity(8192);
    let mut req_scratch = Vec::with_capacity(256);
    let mut seq = conn_id;

    // 开环模式错峰排程，防止所有连接在同一微秒齐射导致人为突发毛刺
    let mut next_scheduled = ctx.per_conn_interval.map(|iv| {
        let stagger = iv.mul_f64(conn_id as f64 / ctx.total_conns.max(1) as f64);
        ctx.start + stagger
    });

    while Instant::now() < ctx.deadline {
        let req_origin =
            if let (Some(iv), Some(sched)) = (ctx.per_conn_interval, &mut next_scheduled) {
                let planned = *sched;
                if planned >= ctx.deadline {
                    break;
                }
                let now = Instant::now();
                if now < planned {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(planned)).await;
                }
                *sched = planned + iv;
                planned
            } else {
                Instant::now()
            };

        if stream.is_none() {
            match connect_stream(ctx.target).await {
                Ok(s) => {
                    read_buf.clear();
                    stream = Some(s);
                }
                Err(_) => {
                    stats.socket_errors = stats.socket_errors.saturating_add(1);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    continue;
                }
            }
        }

        let req_bytes = ctx.plan.fill_request(seq, &mut req_scratch);
        seq = seq.wrapping_add(1);

        let Some(conn) = stream.as_mut() else {
            continue;
        };

        match execute_http1_roundtrip(conn, req_bytes, &mut read_buf).await {
            Ok((status, keep_alive)) => {
                let elapsed_us = req_origin.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
                stats.hist.record_us(elapsed_us);
                if !stats.per_sec.is_empty() {
                    let sec_idx =
                        ctx.start
                            .elapsed()
                            .as_secs()
                            .min((stats.per_sec.len() - 1) as u64) as usize;
                    stats.per_sec[sec_idx].record_us(elapsed_us);
                }
                if !(200..300).contains(&status) {
                    stats.non_2xx = stats.non_2xx.saturating_add(1);
                }
                if !keep_alive {
                    stream = None;
                }
            }
            Err(_) => {
                stats.socket_errors = stats.socket_errors.saturating_add(1);
                stream = None;
            }
        }
    }

    stats
}

async fn connect_stream(target: SocketAddr) -> Result<TcpStream> {
    let stream = tokio::time::timeout(IO_TIMEOUT, TcpStream::connect(target))
        .await
        .context("连接网关超时")?
        .context("连接网关失败")?;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

/// 在复用 TCP 连接上完成单次 HTTP/1.1 请求与完整响应帧读取。
async fn execute_http1_roundtrip(
    stream: &mut TcpStream,
    req_bytes: &[u8],
    buf: &mut Vec<u8>,
) -> Result<(u16, bool)> {
    tokio::time::timeout(IO_TIMEOUT, stream.write_all(req_bytes))
        .await
        .context("发送 HTTP 请求超时")?
        .context("发送 HTTP 请求失败")?;

    let header_end = loop {
        if let Some(pos) = find_header_end(buf) {
            break pos;
        }
        read_more(stream, buf).await?;
    };

    let meta = parse_response_headers(&buf[..header_end])?;
    let body_start = header_end + 4;

    if meta.is_chunked {
        let total_end = read_chunked_end(stream, buf, body_start).await?;
        consume_prefix(buf, total_end);
    } else if let Some(len) = meta.content_length {
        let total_end = body_start + len;
        while buf.len() < total_end {
            read_more(stream, buf).await?;
        }
        consume_prefix(buf, total_end);
    } else if !meta.keep_alive {
        // 未提供 Content-Length 且为 Connection: close，读至对端 EOF
        let mut tmp = [0u8; 4096];
        loop {
            let n = tokio::time::timeout(IO_TIMEOUT, stream.read(&mut tmp))
                .await
                .context("读取关闭连接响应体超时")?
                .context("读取关闭连接响应体失败")?;
            if n == 0 {
                break;
            }
        }
        buf.clear();
    } else {
        // 无响应体的状态码（如 204/304）
        consume_prefix(buf, body_start);
    }

    Ok((meta.status, meta.keep_alive))
}

async fn read_more(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Result<()> {
    let mut tmp = [0u8; 4096];
    let n = tokio::time::timeout(IO_TIMEOUT, stream.read(&mut tmp))
        .await
        .context("读取 HTTP 响应超时")?
        .context("读取 HTTP 响应失败")?;
    if n == 0 {
        anyhow::bail!("对端提前关闭 TCP 连接");
    }
    buf.extend_from_slice(&tmp[..n]);
    Ok(())
}

async fn read_chunked_end(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    body_start: usize,
) -> Result<usize> {
    let mut cursor = body_start;
    loop {
        let line_end = loop {
            if let Some(rel) = find_crlf(&buf[cursor..]) {
                break cursor + rel;
            }
            read_more(stream, buf).await?;
        };
        let size_line = std::str::from_utf8(&buf[cursor..line_end]).context("非法 chunk 长度行")?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(hex_part, 16).context("解析 chunk 长度失败")?;
        cursor = line_end + 2;

        if chunk_size == 0 {
            // 消费末尾 trailer 与空行 `\r\n`
            loop {
                if buf.len() >= cursor + 2 && &buf[cursor..cursor + 2] == b"\r\n" {
                    return Ok(cursor + 2);
                }
                if let Some(rel) = find_header_end(&buf[cursor..]) {
                    return Ok(cursor + rel + 4);
                }
                read_more(stream, buf).await?;
            }
        }

        let need_end = cursor + chunk_size + 2;
        while buf.len() < need_end {
            read_more(stream, buf).await?;
        }
        cursor = need_end;
    }
}

fn consume_prefix(buf: &mut Vec<u8>, consumed: usize) {
    if consumed >= buf.len() {
        buf.clear();
    } else {
        buf.drain(..consumed);
    }
}

struct ResponseMeta {
    status: u16,
    content_length: Option<usize>,
    is_chunked: bool,
    keep_alive: bool,
}

fn parse_response_headers(raw: &[u8]) -> Result<ResponseMeta> {
    let text = std::str::from_utf8(raw).context("HTTP 响应头非合法 UTF-8")?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next().context("HTTP 响应缺少状态行")?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .with_context(|| format!("无法解析 HTTP 状态码: {status_line}"))?;

    let mut content_length = None;
    let mut is_chunked = false;
    let mut keep_alive = true;

    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            let name = name.trim();
            let val = val.trim();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = val.parse::<usize>().ok();
            } else if name.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            } else if name.eq_ignore_ascii_case("connection") && val.eq_ignore_ascii_case("close") {
                keep_alive = false;
            }
        }
    }

    Ok(ResponseMeta {
        status,
        content_length,
        is_chunked,
        keep_alive,
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn find_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(2).position(|w| w == b"\r\n")
}

fn round_3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histogram_computes_accurate_percentiles_and_merges() {
        let mut h1 = LatencyHistogram::new();
        let mut h2 = LatencyHistogram::new();
        for us in 1..=500 {
            h1.record_us(us);
        }
        for us in 501..=1000 {
            h2.record_us(us);
        }
        h1.merge(&h2);
        assert_eq!(h1.count(), 1000);
        assert!((h1.p50_ms_for_test() - 0.5).abs() <= 0.01);
        assert!((h1.percentile_ms(99.0) - 0.99).abs() <= 0.02);
        assert_eq!(h1.max_ms(), 1.0);
    }

    impl LatencyHistogram {
        fn p50_ms_for_test(&self) -> f64 {
            self.percentile_ms(50.0)
        }
    }

    #[test]
    fn parse_http1_headers_extracts_status_length_and_connection() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 256\r\nConnection: keep-alive";
        let meta = parse_response_headers(raw).expect("解析标准响应头应成功");
        assert_eq!(meta.status, 200);
        assert_eq!(meta.content_length, Some(256));
        assert!(!meta.is_chunked);
        assert!(meta.keep_alive);

        let chunked =
            b"HTTP/1.1 429 Too Many Requests\r\nTransfer-Encoding: chunked\r\nConnection: close";
        let meta2 = parse_response_headers(chunked).expect("解析 chunked 响应头应成功");
        assert_eq!(meta2.status, 429);
        assert!(meta2.is_chunked);
        assert!(!meta2.keep_alive);
    }
}
