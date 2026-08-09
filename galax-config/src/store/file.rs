use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use notify::RecursiveMode;
use notify_debouncer_mini::new_debouncer;
use tokio::sync::{Mutex, broadcast};

use galax_common::store::{ConfigEvent, ConfigModify, ConfigStore, diff_configs};

use crate::dynamic::DynamicConfig;
use crate::dynamic::parse_dynamic_config;

/// 基于本地文件系统的动态配置(单文件模式)。
///
/// 网关启动时把整份 YAML 直接反序列化为 [`DynamicConfig`],
/// 写操作经 [`ConfigStore::modify_all`] 在写锁保护下原子落盘(同目录临时文件 + rename),
/// 修改后由 [`notify`](notify) + `notify-debouncer-mini` 监听
/// (默认 300ms 防抖)触发 watcher 线程 diff 新旧配置,
/// 向 [`broadcast`](broadcast) 通道广播细粒度 [`ConfigEvent`]。
///
/// **生命周期**:watcher 线程随构造启动、随进程存活(设计文档 §4.4 契约变更)——
/// broadcast send 失败仅表示当前没有接收方,之后仍可能有新订阅者,线程不退出。
///
/// 任何读取或解析错误都显式抛出——用户的"路径错/写错/漏字段"
/// 必须被立刻看到,避免出现"配置少了 0 条路由但日志一片安静"的排坑灾难。
#[derive(Debug)]
pub struct FileConfigStore {
    /// 完整配置 YAML 的物理路径
    path: PathBuf,
    /// 写操作互斥锁,保证 read-modify-write 原子性(贯穿 load -> 闭包 -> validate -> write)
    write_lock: Mutex<()>,
    /// 事件广播通道(构造时创建一次,subscribe 复用)
    event_tx: broadcast::Sender<Vec<ConfigEvent>>,
    /// 一次性缓存:new 阶段 watcher 初始解析的结果,供首次 `load_config` 复用,
    /// 消除启动期第二次 YAML 解析(1M 路由省 ~4s)。仅在初始解析成功(`prev_reliable`)时填充;
    /// `take()` 后为 None,后续 `load_config`(事件驱动全量恢复)走文件。
    /// 用 `parking_lot::Mutex` 因仅做 `take()` 不跨 await,比 tokio Mutex 轻。
    /// Arc 共享给 watcher 线程:watcher 检测到文件内容变化时同步失效缓存——
    /// 否则「new() 后、首次 load_config 前」的外部写入(事件无接收方被丢弃、
    /// 去重生效不重发)会让首个 load_config 返回陈旧配置,网关带着旧配置启动且不收敛。
    initial_cache: Arc<parking_lot::Mutex<Option<DynamicConfig>>>,
}

impl FileConfigStore {
    /// 构造文件配置仓库并启动 watcher 线程。
    ///
    /// 父目录必须存在(notify 挂载前提);配置文件本身可以缺失——
    /// 由调用方随后的 `load_config` 显式报错(启动期 fail-fast)。
    pub fn new<P: Into<PathBuf>>(path: P) -> Result<Self> {
        let path = path.into();
        let parent = effective_parent(&path);
        if !parent.is_dir() {
            anyhow::bail!("动态配置单文件父目录 {:?} 不存在,无法挂载监听", parent);
        }

        let (event_tx, _rx) = broadcast::channel(64);
        // 先建空 Arc 再填充:watcher 线程需要同一 Arc 以便失效缓存
        let initial_cache = Arc::new(parking_lot::Mutex::new(None));
        let cache_for_watcher = initial_cache.clone();
        let initial = Self::spawn_watcher(path.clone(), event_tx.clone(), cache_for_watcher)?;
        *initial_cache.lock() = initial;

        Ok(Self {
            path,
            write_lock: Mutex::new(()),
            event_tx,
            initial_cache,
        })
    }

    /// 读取动态配置文件的原始内容。
    ///
    /// 与 [`Self::parse_content`] 拆分,使文件监听线程能在重扫前先拿到原始内容做去重比对,
    /// 避免读两次文件。
    fn read_content(path: &Path) -> Result<String> {
        std::fs::read_to_string(path).with_context(|| format!("读取动态配置单文件 {:?} 失败", path))
    }

    /// 解析原始内容为 [`DynamicConfig`] 并记录加载日志。
    ///
    /// 抽出解析与日志,供 [`Self::load_from_path`] 与监听线程重扫共用,
    /// 保证两条路径的日志格式完全一致。
    fn parse_content(content: &str, path: &Path) -> Result<DynamicConfig> {
        let config = parse_dynamic_config(content)
            .with_context(|| format!("加载动态配置单文件 {:?} 失败", path))?;
        log::info!(
            "从配置文件 [path={:?}] 加载动态配置 [routes={}, global_plugins={}, services={}]",
            path,
            config.routes.len(),
            config.global_plugins.len(),
            config.services.len()
        );
        Ok(config)
    }

    /// 读取并解析指定路径的动态配置(读 + [`parse_dynamic_config`])。
    ///
    /// 设计为关联函数(非 `&self` 方法):既服务于 async trait 实现,
    /// 也服务于文件监听线程内的重扫描——后者在独立 OS 线程里只持有 `PathBuf`,
    /// 不持有 `&self`。关联函数避免了「在闭包内重建一个 `FileConfigStore`」的脆弱模式
    /// (未来给本类型新增字段时容易漏拷贝)。
    fn load_from_path(path: &Path) -> Result<DynamicConfig> {
        let content = Self::read_content(path)?;
        Self::parse_content(&content, path)
    }

    /// 原子写回配置:先写同目录临时文件,再 rename 覆盖目标。
    ///
    /// rename(2) 在 Linux 上是原子的,杜绝 watcher 线程读到半截文件
    /// (直接用 `std::fs::write` 时,大文件写入期间 watcher 可能读到不完整 YAML)。
    /// 临时文件与目标同目录,保证 rename 不跨文件系统;watcher 监听父目录,
    /// rename 事件同样会被捕获。
    fn write_atomic(path: &Path, content: &str) -> Result<()> {
        let file_name = path
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("配置文件路径 {:?} 无文件名", path))?
            .to_string_lossy();
        let tmp = path.with_file_name(format!(".{}.tmp", file_name));
        std::fs::write(&tmp, content)
            .with_context(|| format!("写入临时配置文件 {:?} 失败", tmp))?;
        std::fs::rename(&tmp, path).with_context(|| format!("原子替换配置文件 {:?} 失败", path))?;
        Ok(())
    }

    /// 启动文件监听线程(构造时调用一次)。
    ///
    /// 线程职责:监听父目录变更(notify + 300ms 防抖)→ 重读文件 →
    /// diff 新旧配置 → 向 event_tx 广播细粒度事件批次。
    ///
    /// **diff 基线在线程启动前同步读取**:确保基线快照与构造后发生的写入无竞态
    /// (构造返回后的任何写入都发生在基线之后,一定能被 diff 捕获)。
    fn spawn_watcher(
        path: PathBuf,
        event_tx: broadcast::Sender<Vec<ConfigEvent>>,
        initial_cache: Arc<parking_lot::Mutex<Option<DynamicConfig>>>,
    ) -> Result<Option<DynamicConfig>> {
        let parent = effective_parent(&path);

        let (raw_tx, raw_rx) = std::sync::mpsc::channel();
        let mut debouncer = new_debouncer(Duration::from_millis(300), raw_tx)
            .map_err(|e| anyhow::anyhow!("构造文件监听 debouncer 失败: {:?}", e))?;
        debouncer
            .watcher()
            .watch(&parent, RecursiveMode::NonRecursive)
            .map_err(|e| anyhow::anyhow!("监听单文件父目录 {:?} 失败: {:?}", parent, e))?;

        // 先注册监听、后读基线:旧实现先读后 watch,「读与注册之间」发生的写入
        // 不产生 inotify 事件,且 last_content 去重以陈旧基线为准,永不收敛——
        // 网关启动瞬间的保存恰好落进该窗口就永远跑在旧配置上。watch 先行后,
        // 注册之后的任何写入都会触发事件并 invalidate 缓存;读文件本身不产生
        // inotify 事件,不会引入误触发;注册与读之间发生的写入要么被初始读
        // 捕获(基线即新内容),要么事件触发后按新内容重读、与基线一致而去重。
        // 同步读取初始状态(线程启动前):读一次 + 解析一次(原先 read_content + load_from_path
        // 读了两次文件,此处复用 read_content 的结果给 parse_content,消除冗余读)。
        // 原始串给 watcher 的内容去重(last_content),解析结果给 diff 基线(prev)。
        let initial_content = Self::read_content(&path).ok();
        let (initial_prev, prev_reliable) = match initial_content.as_deref() {
            Some(content) => match Self::parse_content(content, &path) {
                Ok(c) => (c, true),
                // 初始解析失败(文件缺失或非法):基线不可靠,首次成功加载退化为 FullReload,
                // 避免把整份配置误报为「全部新增」
                Err(_) => (DynamicConfig::default(), false),
            },
            None => (DynamicConfig::default(), false),
        };

        // 缓存一份供首次 load_config 复用(仅基线可靠时),消除启动期第二次 YAML 解析。
        // clone 替代原先 load_config 的重复解析(1M 路由 ~200-500ms clone vs ~4s 解析,净赚)。
        // initial_prev 随后 move 进 watcher 线程,此处先 clone 出缓存。
        // 注意命名:参数 initial_cache 是 Arc(供线程失效缓存用),这里用 cache_to_return 避免遮蔽。
        let cache_to_return = if prev_reliable {
            Some(initial_prev.clone())
        } else {
            None
        };

        log::info!(
            "动态配置文件监听器已启动 [path={:?}, parent={:?}]",
            path,
            parent
        );

        std::thread::Builder::new()
            .name("galax-cfg-watcher".into())
            .spawn(move || {
                let _debouncer = debouncer;

                let mut prev: DynamicConfig = initial_prev;
                let mut prev_reliable = prev_reliable;
                // 上次成功处理的文件原始内容,用于内容级去重
                // (编辑器原子保存/本仓库 write_atomic 的 rename 都会产生重复事件)
                let mut last_content: Option<String> = initial_content;

                for res in raw_rx {
                    let events = match res {
                        Ok(ev) => ev,
                        Err(errs) => {
                            // inotify 队列溢出(IN_Q_OVERFLOW):事件已丢失,不能
                            // 只记日志跳过——丢失的变更可能永远不会再有事件触发,
                            // 数据面停留在旧配置且无任何收敛信号。以空事件列表
                            // 落入下方统一重扫路径(内容级去重仍生效,无变化不误报)。
                            log::error!(
                                "动态配置文件监听事件异常(疑似 inotify 队列溢出,强制重扫): {:?}",
                                errs
                            );
                            Vec::new()
                        }
                    };

                    log::debug!(
                        "检测到父目录 [parent={:?}] 发生变更，尝试重新扫描 (event paths: {:?})",
                        parent,
                        events.iter().map(|e| &e.path).collect::<Vec<_>>()
                    );

                    let content = match Self::read_content(&path) {
                        Ok(c) => c,
                        Err(e) => {
                            log::error!("动态配置热重载读取失败: {:?}", e);
                            continue;
                        }
                    };
                    if last_content.as_deref() == Some(content.as_str()) {
                        log::debug!("动态配置文件 [path={:?}] 内容未变化，跳过本次热重载", path);
                        continue;
                    }

                    // 文件内容已变化:new() 阶段填充的一次性缓存失效。
                    // 订阅者尚未建立时事件被丢弃(去重生效不重发),
                    // 首个 load_config 必须重读文件,不能返回陈旧缓存。
                    *initial_cache.lock() = None;

                    match Self::parse_content(&content, &path) {
                        Ok(new) => {
                            last_content = Some(content);
                            let events = if prev_reliable {
                                diff_configs(&prev, &new)
                            } else {
                                prev_reliable = true;
                                vec![ConfigEvent::FullReload(new.clone())]
                            };
                            prev = new;
                            if !events.is_empty() {
                                // send 返回 Err 仅表示当前没有接收方,线程不退出:
                                // 之后仍可能有新订阅者(设计文档 §4.4 生命周期契约)
                                let _ = event_tx.send(events);
                            }
                        }
                        // 解析失败(如外部写入非法 YAML):仅 log,基线不更新,
                        // 数据面保留旧配置;下次成功加载时 diff 的是累积变更,事件仍正确
                        Err(e) => log::error!("动态配置热重载扫描失败: {:?}", e),
                    }
                }

                log::info!("动态配置监听线程已退出");
            })
            .context("启动配置文件监听线程失败")?;

        Ok(cache_to_return)
    }
}

/// 计算用于挂载 inotify 监听的有效父目录。
///
/// 监听器只能稳定地挂到「父目录」上(inotify 对单文件的某些事件如 rename 会丢),
/// 因此需要拿到目标文件的父目录。裸文件名(如 "dynamic.yaml")的 `parent()` 返回
/// `Some("")`,空路径 `is_dir()` 为 false 会把合法场景误判为不可达,因此过滤空路径
/// 回落到当前目录 "."。
fn effective_parent(path: &Path) -> PathBuf {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

#[async_trait]
impl ConfigStore for FileConfigStore {
    async fn load_config(&self) -> Result<DynamicConfig> {
        // 首次调用复用 new 阶段 watcher 已解析的结果(一次性缓存),消除启动期第二次 YAML 解析。
        // take() 后缓存清空,后续调用(事件驱动的全量恢复 / 控制台查询)照常读文件。
        if let Some(cached) = self.initial_cache.lock().take() {
            return Ok(cached);
        }
        // 大配置的 YAML 反序列化是 CPU 密集工作(1M 路由 ≈ 4s),事件批次驱动
        // 的全量恢复在 async worker 上执行——同步解析会占死整个 runtime worker。
        // 移到 spawn_blocking:worker 挂起等待而非阻塞,数据面其他请求不受影响。
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || Self::load_from_path(&path))
            .await
            .context("加载动态配置任务 join 失败")?
    }

    async fn modify_all(&self, modify: ConfigModify<'_>) -> Result<()> {
        // 锁横跨整个 load -> 闭包 -> validate -> write 周期,杜绝并发丢失更新。
        // tokio Mutex 守卫 Send,可跨 spawn_blocking 的 await 持有。
        let _guard = self.write_lock.lock().await;
        // 大配置的「读文件 + YAML 反序列化」与「YAML 序列化 + 原子落盘」是同步
        // CPU 密集工作(1M 路由各 ≈4s),与 load_config 同口径移入 spawn_blocking,
        // 不阻塞 async worker——旧实现整段在 worker 上同步执行,控制台每次保存
        // 阻塞 worker,拖慢配置事件循环/健康检查/MySQL poller 等依赖该 runtime
        // 的任务。修改闭包是轻量用户代码(通常 O(1) 的增删改)且可能借用调用方
        // 栈(ConfigModify<'_>),留在 worker 上执行。
        let path = self.path.clone();
        let mut config = tokio::task::spawn_blocking(move || Self::load_from_path(&path))
            .await
            .context("读取配置任务 join 失败")??;
        modify(&mut config).context("修改配置失败")?;
        config.validate().context("修改后配置语义校验失败")?;
        let path = self.path.clone();
        let cache = self.initial_cache.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let content = serde_yaml::to_string(&config).context("序列化配置内容为 YAML 失败")?;
            // 写入前清空初始缓存:缓存仅在 new -> 首次 load_config(无写操作)间有效。
            // 任何写操作使文件内容变化,下次 load_config 必须重读权威内容,不能用旧缓存。
            // 放在 write_atomic 之前,确保并发 load_config 不会拿到"文件已写、缓存仍旧"的裂隙。
            *cache.lock() = None;
            Self::write_atomic(&path, &content)?;
            Ok(())
        })
        .await
        .context("写回配置任务 join 失败")??;
        Ok(())
    }

    async fn subscribe(&self) -> Result<broadcast::Receiver<Vec<ConfigEvent>>> {
        Ok(self.event_tx.subscribe())
    }

    // CRUD 方法无需覆盖:默认实现全部委托 modify_all,
    // 在写锁保护下天然具备 read-modify-write 原子性。
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_common::RouteDefinition;
    use std::fs;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("galax-cfg-test-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn setup(tag: &str, content: &str) -> (PathBuf, FileConfigStore) {
        let dir = temp_dir(tag);
        let path = dir.join("dynamic.yaml");
        fs::write(&path, content).unwrap();
        let store = FileConfigStore::new(&path).expect("构造应成功");
        (path, store)
    }

    /// 在 debounce(300ms)+ 文件系统延迟内等待下一批事件
    async fn recv_events(rx: &mut broadcast::Receiver<Vec<ConfigEvent>>) -> Vec<ConfigEvent> {
        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("应在超时内收到事件批次")
            .expect("通道未关闭且未 Lagged")
    }

    #[tokio::test]
    async fn test_loads_complete_config() {
        let (_path, store) = setup(
            "load",
            r#"
routes:
  - id: user-api
    uri: "lb://user-service"
    predicates:
      path:
        - "/user/**"
    strip_prefix: 1
global_plugins:
  - name: Header
    args:
      rules:
        - action: add
          target: response
          name: X-Gateway
          value: "Galax"
    order: -100
services:
  user-service:
    lb_policy: "weighted_round_robin"
"#,
        );

        let config = store.load_config().await.expect("load ok");

        assert_eq!(config.routes.len(), 1);
        assert_eq!(config.routes[0].id, "user-api");
        assert_eq!(config.global_plugins.len(), 1);
        assert_eq!(config.services.len(), 1);
        assert_eq!(
            config.services.get("user-service").unwrap().lb_policy,
            "weighted_round_robin"
        );
    }

    #[tokio::test]
    async fn test_propagates_missing_file_error() {
        // 路径指向不存在的文件必须返回错误,不允许静默返回空配置。
        // 父目录存在,构造成功;错误在 load_config 暴露。
        let dir = temp_dir("missing");
        let path = dir.join("not-exist.yaml");

        let src = FileConfigStore::new(&path).expect("父目录存在,构造应成功");
        let err = src
            .load_config()
            .await
            .expect_err("missing file should error");
        let msg = format!("{:?}", err);
        assert!(
            msg.contains("读取动态配置单文件") || msg.contains("No such file"),
            "错误信息应提示单文件读取失败,实际:{}",
            msg
        );
    }

    #[tokio::test]
    async fn test_propagates_parse_error() {
        // 内容无法反序列化为 DynamicConfig 必须返回错误
        let (_path, src) = setup("bad", "routes: \"not-a-list\"\n");
        let err = src
            .load_config()
            .await
            .expect_err("parse fail should error");
        let msg = format!("{:?}", err);
        assert!(
            msg.contains("加载动态配置单文件"),
            "错误信息应提示单文件加载失败,实际:{}",
            msg
        );
    }

    #[tokio::test]
    async fn test_new_fails_when_parent_dir_missing() {
        // 父目录不存在时构造必须显式失败(原 watch() 的校验时机前移到构造)
        let parent_dir = std::env::temp_dir().join(format!(
            "galax-cfg-test-no-parent-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = fs::remove_dir_all(&parent_dir);
        // parent 目录刻意不创建
        let path = parent_dir.join("x.yaml");

        let err = FileConfigStore::new(&path).expect_err("new should fail when parent missing");
        let msg = format!("{:?}", err);
        assert!(
            msg.contains("父目录") || msg.contains("不存在"),
            "错误信息应提示父目录缺失,实际:{}",
            msg
        );
    }

    /// 端到端验证:文件变更后,subscribe 通道应广播细粒度事件。
    /// 覆盖「debounce → 重扫 → diff → broadcast」全链路。
    #[tokio::test]
    async fn test_subscribe_propagates_file_change() {
        let (path, store) = setup("watch", "routes: []\nglobal_plugins: []\nservices: {}\n");
        let mut rx = store.subscribe().await.expect("subscribe 应成功");

        // 修改文件,触发 debounce 后应收到 RouteCreated 事件
        fs::write(
            &path,
            "routes:\n  - id: x\n    uri: lb://x\n    predicates: {}\nglobal_plugins: []\nservices: {}\n",
        )
        .unwrap();

        let events = recv_events(&mut rx).await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ConfigEvent::RouteCreated(r) if r.id == "x")),
            "应收到路由 x 的 RouteCreated 事件,实际:{:?}",
            events
        );
    }

    /// 验证内容级去重:文件内容未变化时(如编辑器原子保存产生的重复事件),
    /// 不应重复广播。
    #[tokio::test]
    async fn test_subscribe_skips_unchanged_content() {
        let (path, store) = setup("dedup", "routes: []\nglobal_plugins: []\nservices: {}\n");
        let mut rx = store.subscribe().await.expect("subscribe 应成功");

        let content_b = "routes:\n  - id: x\n    uri: lb://x\n    predicates: {}\nglobal_plugins: []\nservices: {}\n";

        // 第一次变更:A → B,应广播
        fs::write(&path, content_b).unwrap();
        let _ = recv_events(&mut rx).await;

        // 再次写入相同内容 B(模拟编辑器原子保存触发的重复事件):不应广播
        fs::write(&path, content_b).unwrap();
        let no_event = tokio::time::timeout(Duration::from_millis(1000), rx.recv()).await;
        assert!(
            no_event.is_err(),
            "内容未变化时不应重复广播事件,实际:{:?}",
            no_event
        );
    }

    /// CRUD 全链路:upsert(新增/更新)+ delete,逐个核对事件类型。
    #[tokio::test]
    async fn test_crud_events() {
        let (_path, store) = setup("crud", "routes: []\nglobal_plugins: []\nservices: {}\n");
        let mut rx = store.subscribe().await.expect("subscribe 应成功");

        // 新增
        let is_new = store
            .upsert_route(RouteDefinition::new("a", "lb://a"))
            .await
            .expect("upsert 应成功");
        assert!(is_new);
        let events = recv_events(&mut rx).await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ConfigEvent::RouteCreated(r) if r.id == "a"))
        );

        // 更新(同 id,改 uri)
        let is_new = store
            .upsert_route(RouteDefinition::new("a", "lb://a-v2"))
            .await
            .expect("upsert 应成功");
        assert!(!is_new);
        let events = recv_events(&mut rx).await;
        assert!(events.iter().any(
            |e| matches!(e, ConfigEvent::RouteUpdated(r) if r.id == "a" && r.uri == "lb://a-v2")
        ));

        // 删除
        store.delete_route("a").await.expect("delete 应成功");
        let events = recv_events(&mut rx).await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ConfigEvent::RouteDeleted(id) if id == "a"))
        );
    }

    /// 闭包返回 Err -> modify_all 整体不落盘。
    #[tokio::test]
    async fn test_modify_all_closure_error_aborts() {
        let (path, store) = setup("abort", "routes: []\nglobal_plugins: []\nservices: {}\n");
        let before = fs::read_to_string(&path).unwrap();

        let err = store
            .modify_all(Box::new(|config| {
                config.routes.push(RouteDefinition::new("a", "lb://a"));
                anyhow::bail!("业务冲突:模拟先检查后写入的失败");
            }))
            .await
            .expect_err("闭包 Err 应导致整体失败");
        assert!(format!("{:?}", err).contains("业务冲突"));

        // 文件内容必须未被修改
        let after = fs::read_to_string(&path).unwrap();
        assert_eq!(before, after, "闭包失败时不应落盘");
    }

    /// 修改后校验失败 -> 不落盘(空 uri 过不了 validate)。
    #[tokio::test]
    async fn test_modify_all_validates_after_modify() {
        let (path, store) = setup("validate", "routes: []\nglobal_plugins: []\nservices: {}\n");
        let before = fs::read_to_string(&path).unwrap();

        let err = store
            .upsert_route(RouteDefinition::new("bad", ""))
            .await
            .expect_err("空 uri 应校验失败");
        assert!(format!("{:?}", err).contains("uri"));

        let after = fs::read_to_string(&path).unwrap();
        assert_eq!(before, after, "校验失败时不应落盘");
    }

    /// 并发 upsert 不同路由:写锁保证无丢失更新。
    #[tokio::test]
    async fn test_concurrent_upserts_no_lost_updates() {
        let (_path, store) = setup(
            "concurrent",
            "routes: []\nglobal_plugins: []\nservices: {}\n",
        );
        let store = std::sync::Arc::new(store);

        let mut handles = Vec::new();
        for i in 0..20 {
            let s = store.clone();
            handles.push(tokio::spawn(async move {
                s.upsert_route(RouteDefinition::new(
                    format!("r{}", i),
                    format!("lb://svc-{}", i),
                ))
                .await
                .expect("并发 upsert 应成功");
            }));
        }
        for h in handles {
            h.await.unwrap();
        }

        let config = store.load_config().await.expect("load ok");
        assert_eq!(config.routes.len(), 20, "并发写入不应丢失更新");
    }

    /// 回归:new() 后、首次 load_config 前外部改写文件,首个 load_config 必须
    /// 读到新内容,不能返回陈旧缓存——此时事件无接收方被丢弃(去重生效不重发),
    /// 若缓存不失效,网关带着旧配置启动且永远不收敛。
    #[tokio::test]
    async fn test_initial_cache_invalidated_by_external_change() {
        let (path, store) = setup(
            "cache-desync",
            "routes:\n  - id: a\n    uri: lb://a\n    predicates: {}\nglobal_plugins: []\nservices: {}\n",
        );

        // 首次 load_config 之前外部改写文件(watcher 未建立订阅,事件会被丢弃)
        std::fs::write(
            &path,
            "routes:\n  - id: b\n    uri: lb://b\n    predicates: {}\nglobal_plugins: []\nservices: {}\n",
        )
        .unwrap();
        // 等 watcher 防抖(300ms)+ 处理完成,缓存已失效。固定 sleep(800ms)在慢速
        // CI/高负载机器上不可靠(可能不够也可能白白等待):改为轮询——5s 截止、
        // 每 100ms 重试 load_config,直到路由 id 为 "b"(缓存失效后首个 load_config
        // 重读文件)或超时,消除时序脆弱性。
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let config = store.load_config().await.unwrap();
            if config.routes[0].id == "b" {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "5s 内缓存未失效,load_config 仍返回陈旧内容"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// update_route_with:存在 -> 原位修改并返回 true;不存在 -> 不写入返回 false。
    #[tokio::test]
    async fn test_update_route_with() {
        let (_path, store) = setup(
            "update-with",
            "routes:\n  - id: a\n    uri: lb://a\n    predicates: {}\nglobal_plugins: []\nservices: {}\n",
        );

        // 存在:给路由 a 加一个插件
        let found = store
            .update_route_with(
                "a",
                Box::new(|route| {
                    route.plugins.push(galax_common::PluginDefinition {
                        name: "RequestId".to_string(),
                        args: None,
                        order: 0,
                    });
                    Ok(())
                }),
            )
            .await
            .expect("update_route_with 应成功");
        assert!(found);
        let config = store.load_config().await.unwrap();
        assert_eq!(config.routes[0].plugins.len(), 1);
        assert_eq!(config.routes[0].plugins[0].name, "RequestId");

        // 不存在:返回 false 且不写入
        let found = store
            .update_route_with(
                "not-exist",
                Box::new(|route| {
                    route.uri = "lb://hacked".to_string();
                    Ok(())
                }),
            )
            .await
            .expect("不存在应返回 Ok(false)");
        assert!(!found);
        let config = store.load_config().await.unwrap();
        assert_eq!(config.routes.len(), 1);
        assert_eq!(config.routes[0].uri, "lb://a");
    }

    /// MCP 全局配置变更退化为 FullReload。
    #[tokio::test]
    async fn test_mcp_global_change_full_reload() {
        let (_path, store) = setup(
            "mcp-global",
            "routes: []\nglobal_plugins: []\nservices: {}\n",
        );
        let mut rx = store.subscribe().await.expect("subscribe 应成功");

        store
            .modify_all(Box::new(|config| {
                config.mcp.path_prefix = "/custom-prefix".to_string();
                Ok(())
            }))
            .await
            .expect("modify_all 应成功");

        let events = recv_events(&mut rx).await;
        assert_eq!(events.len(), 1, "全局配置变更应只产出一个 FullReload");
        assert!(matches!(
            &events[0],
            ConfigEvent::FullReload(cfg) if cfg.mcp.path_prefix == "/custom-prefix"
        ));
    }

    /// 删除仍被域名引用的证书:全量 validate 拒绝写入。
    #[tokio::test]
    async fn test_delete_referenced_certificate_fails() {
        let (_path, store) = setup(
            "cert-ref",
            r#"
certificates:
  - id: c1
    cert: /tmp/c.pem
    key: /tmp/c.key
domains:
  - host: a.com
    certificate_id: c1
"#,
        );

        let err = store
            .delete_certificate("c1")
            .await
            .expect_err("删除被引用的证书应失败");
        assert!(format!("{:?}", err).contains("证书"));

        let config = store.load_config().await.unwrap();
        assert_eq!(config.certificates.len(), 1, "校验失败不应落盘");
    }

    // ====================== effective_parent 单测 ======================

    #[test]
    fn test_effective_parent_bare_filename_falls_back_to_dot() {
        assert_eq!(
            effective_parent(Path::new("dynamic.yaml")),
            PathBuf::from(".")
        );
    }

    #[test]
    fn test_effective_parent_relative_path() {
        assert_eq!(
            effective_parent(Path::new("config/dynamic.yaml")),
            PathBuf::from("config")
        );
    }

    #[test]
    fn test_effective_parent_absolute_path() {
        assert_eq!(
            effective_parent(Path::new("/etc/galax/dynamic.yaml")),
            PathBuf::from("/etc/galax")
        );
    }
}
