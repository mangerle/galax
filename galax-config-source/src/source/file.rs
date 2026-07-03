use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use async_trait::async_trait;
use notify::RecursiveMode;
use notify_debouncer_mini::new_debouncer;
use tokio::sync::mpsc::{self, Receiver};

use crate::config::DynamicConfig;
use crate::traits::ConfigSource;

/// 基于本地文件系统的动态配置源(单文件模式)。
///
/// 网关启动时把整份 YAML 直接反序列化为 [`DynamicConfig`],
/// 修改保存后由 [`notify`](notify) + `notify-debouncer-mini` 监听
/// (默认 300ms 防抖)触发热重载并推送新配置。
///
/// 任何读取或解析错误都显式抛出——用户的"路径错/写错/漏字段"
/// 必须被立刻看到,避免出现"配置少了 0 条路由但日志一片安静"的排坑灾难。
pub struct FileConfigSource {
    /// 完整配置 YAML 的物理路径
    path: PathBuf,
}

/// 配置推送通道容量。设置较大缓冲以容忍下游消费的瞬时延迟,
/// 但限制大小防止极端场景下(高频文件修改 + 消费者卡死)内存无限增长。
/// 通道满时新事件会被丢弃——反正下一波新事件马上来,丢一次不致命。
const CONFIG_CHANNEL_CAPACITY: usize = 128;

impl FileConfigSource {
    /// 构造一个新的文件配置源实例。
    pub fn new<P: Into<PathBuf>>(path: P) -> Self {
        Self { path: path.into() }
    }

    /// 纯同步版本的配置加载。该方法既服务于 async trait 实现,
    /// 也服务于文件监听线程内的重扫描(无需 tokio 运行时上下文)。
    fn load_config_sync(&self) -> Result<DynamicConfig> {
        let content = std::fs::read_to_string(&self.path)
            .with_context(|| format!("读取动态配置单文件 {:?} 失败", &self.path))?;
        let config: DynamicConfig = serde_yaml::from_str(&content)
            .with_context(|| format!("解析动态配置单文件 {:?} 失败", &self.path))?;
        config
            .validate()
            .with_context(|| format!("动态配置单文件 {:?} 语义校验失败", &self.path))?;
        log::info!(
            "已从单文件 {:?} 加载动态配置:routes={}, global_plugins={}, services={}",
            &self.path,
            config.routes.len(),
            config.global_plugins.len(),
            config.services.len()
        );
        Ok(config)
    }
}

#[async_trait]
impl ConfigSource for FileConfigSource {
    async fn load_config(&self) -> Result<DynamicConfig> {
        // 同步 I/O 直接调用即可,数量级极小(单进程本地文件),无需 spawn_blocking
        self.load_config_sync()
    }

    async fn watch(&self) -> Result<Receiver<DynamicConfig>> {
        // 先做最关键的可达性检查:父目录必须在,否则监听会失败;
        // 这一步若直接交给 notify 库处理,会得到一段非常含糊的错误。
        // 注意:裸文件名(如 "gateway-dynamic.yaml")的 parent() 返回 Some(""),
        // 空路径 is_dir() 为 false,会把合法场景误判为不可达,因此需过滤空路径,
        // 回落为当前目录 "."。
        let path = self.path.clone();
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        if !parent.is_dir() {
            anyhow::bail!("动态配置单文件父目录 {:?} 不存在,无法挂载监听", parent);
        }

        // 同步完成 debouncer 构造与 watch 注册:任一失败都直接向上返回错误,
        // 兑现 trait 契约"启动失败必须显式报错,杜绝 watch 已注册但实际没监听的静默不一致"。
        // 之前的实现把这两步放在 spawn 线程内,失败只 log 后 return,
        // 而 watch() 已经返回 Ok(rx),调用方无从知晓监听其实未启动。
        let (raw_tx, raw_rx) = std::sync::mpsc::channel();
        let mut debouncer = new_debouncer(Duration::from_millis(300), raw_tx)
            .map_err(|e| anyhow::anyhow!("构造文件监听 debouncer 失败: {:?}", e))?;
        debouncer
            .watcher()
            .watch(&parent, RecursiveMode::NonRecursive)
            .map_err(|e| anyhow::anyhow!("监听单文件父目录 {:?} 失败: {:?}", parent, e))?;

        log::info!(
            "动态配置文件监听器已启动,目标文件={:?},监听父目录={:?}",
            path,
            parent
        );

        // 内部通道:文件监听线程(同步上下文)→ ConfigWatchService(异步上下文)
        // 使用 bounded 通道,容量见 CONFIG_CHANNEL_CAPACITY 常量;
        // 通道满时新事件被丢弃,避免极端场景下内存无限增长。
        let (tx, rx) = mpsc::channel::<DynamicConfig>(CONFIG_CHANNEL_CAPACITY);

        // 单独一个 OS 线程承载 notify 的同步事件循环,避免与 tokio 调度器耦合。
        // 线程内部使用同步 I/O 重扫描,不再依赖 async 运行时。
        // debouncer 必须 move 进线程以保持 watcher 存活,否则监听立即失效。
        std::thread::Builder::new()
            .name("galax-cfg-watcher".into())
            .spawn(move || {
                let _debouncer = debouncer;
                let src = FileConfigSource { path };
                // 上次成功重扫的 mtime,用于"事件到达但 mtime 未变"的短路,
                // 避免一次保存触发多个子事件(写 .swp / 写 target / rename /
                // 删 .swp)导致的重复重扫 + 重复推送。
                let mut last_mtime: Option<SystemTime> = None;

                for res in raw_rx {
                    let events = match res {
                        Ok(ev) => ev,
                        Err(errs) => {
                            log::error!("动态配置文件监听事件异常:{:?}", errs);
                            continue;
                        }
                    };

                    // 监听器只能稳定地挂到「父目录」上(inotify 对单文件的
                    // 某些事件如 rename 会丢),因此收到的是父目录内任何
                    // 子项的变化事件。
                    //
                    // 这里**不再做精确路径过滤**,因为:
                    // - vim/部分编辑器的"原子保存"会先写 `target.yaml.swp`
                    //   再 rename 成 `target.yaml`,事件源是临时文件而非
                    //   target,精确匹配会漏触发,导致"改了文件没反应"
                    // - rename 事件可能用旧名,精确匹配仍漏
                    // 重扫成本极低(单文件读+反序列化,< 1ms),接受
                    // "父目录下任何变化都触发"的语义反而更稳。
                    log::debug!(
                        "检测到父目录 {:?} 下的变化,尝试重扫 (event paths: {:?})",
                        parent,
                        events.iter().map(|e| &e.path).collect::<Vec<_>>()
                    );

                    // mtime 短路:仅在文件 mtime 真正变化时才读+解析+推送。
                    // 这样原子保存产生的多个子事件(写 .swp → 写 target →
                    // rename → 删 .swp)只会推一次;其他无关文件变化(临时
                    // 文件、邻居文件被改)也只在 mtime 不变时静默跳过。
                    let current_mtime = std::fs::metadata(&src.path)
                        .and_then(|m| m.modified())
                        .ok();
                    if last_mtime.is_some() && current_mtime == last_mtime {
                        log::debug!(
                            "{:?} mtime 未变化({:?}),跳过本次重扫,避免重复推送",
                            src.path,
                            current_mtime
                        );
                        continue;
                    }

                    match src.load_config_sync() {
                        Ok(config) => {
                            last_mtime = current_mtime;
                            // try_send 三态处理:
                            // - Ok:正常入队
                            // - Full:通道满,丢弃本次(消费者暂时跟不上,丢一两次不致命)
                            // - Closed:接收端已 drop,监听线程退出,避免空转
                            match tx.try_send(config) {
                                Ok(()) => {}
                                Err(mpsc::error::TrySendError::Full(_)) => {
                                    log::warn!(
                                        "动态配置推送通道已满({}),丢弃本次更新,等待消费者跟上",
                                        CONFIG_CHANNEL_CAPACITY
                                    );
                                }
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    log::info!("动态配置接收端已关闭,监听线程退出");
                                    break;
                                }
                            }
                        }
                        Err(e) => log::error!("动态配置热重载扫描失败:{:?}", e),
                    }
                }

                log::info!("动态配置监听线程退出");
            })
            .context("启动动态配置文件监听线程失败")?;

        Ok(rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn test_loads_complete_config() {
        let dir = std::env::temp_dir()
            .join(format!("galax-cfg-test-single-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dynamic.yaml");

        fs::write(
            &path,
            r#"
routes:
  - id: user-api
    uri: "lb://user-service"
    predicates:
      - type: Path
        args: "/user/**"
    strip_prefix: 1
global_plugins:
  - name: AddResponseHeader
    args:
      headers:
        X-Gateway: "Galax"
    order: -100
services:
  user-service:
    lb_policy: "weighted_round_robin"
"#,
        )
        .unwrap();

        let src = FileConfigSource::new(&path);
        let config = src.load_config().await.expect("load ok");

        assert_eq!(config.routes.len(), 1);
        assert_eq!(config.routes[0].id, "user-api");
        assert_eq!(config.global_plugins.len(), 1);
        assert_eq!(config.services.len(), 1);
        assert_eq!(
            config.services.get("user-service").unwrap().lb_policy,
            "weighted_round_robin"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_propagates_missing_file_error() {
        // 路径指向不存在的文件必须返回错误,不允许静默返回空配置
        let path =
            std::env::temp_dir().join(format!("galax-cfg-test-missing-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);

        let src = FileConfigSource::new(&path);
        let err = src.load_config().await.expect_err("missing file should error");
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
        let dir = std::env::temp_dir()
            .join(format!("galax-cfg-test-bad-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bad.yaml");

        // routes 字段不是数组,反序列化必失败
        fs::write(&path, "routes: \"not-a-list\"\n").unwrap();

        let src = FileConfigSource::new(&path);
        let err = src.load_config().await.expect_err("parse fail should error");
        let msg = format!("{:?}", err);
        assert!(
            msg.contains("解析动态配置单文件"),
            "错误信息应提示单文件解析失败,实际:{}",
            msg
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_watch_returns_error_when_parent_dir_missing() {
        // watch 必须对"父目录不存在"这种情况显式失败,
        // 避免出现 watch "成功"但实际没监听的静默状态
        let parent_dir = std::env::temp_dir()
            .join(format!("galax-cfg-test-no-parent-{}", std::process::id()));
        let _ = fs::remove_dir_all(&parent_dir);
        // parent 目录刻意不创建
        let path = parent_dir.join("x.yaml");

        let src = FileConfigSource::new(&path);
        let err = src.watch().await.expect_err("watch should fail when parent missing");
        let msg = format!("{:?}", err);
        assert!(
            msg.contains("父目录") || msg.contains("不存在"),
            "错误信息应提示父目录缺失,实际:{}",
            msg
        );
    }

    /// 验证"短时间内多次事件 + mtime 不变"时不会被重复推送到 channel。
    /// 模拟 vim 原子保存产生的多次子事件(写 .swp → 写 target → rename → 删 .swp)
    /// 在第一次成功后 mtime 不再变化,后续事件应被 mtime 短路跳过。
    ///
    /// 注:本测试不实际启动 watch 线程(那样会牵涉真实文件监听 + 进程间时序),
    /// 而是直接复测"mtime 相同 → 跳过"的核心判定逻辑在 mtime 层面成立。
    /// 真实的事件去重由 watch 循环里的 `if current_mtime == last_mtime { continue }` 保证。
    #[tokio::test]
    async fn test_mtime_short_circuit_skips_unchanged_file() {
        use std::time::Duration;

        let dir = std::env::temp_dir()
            .join(format!("galax-cfg-test-mtime-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dynamic.yaml");

        fs::write(
            &path,
            r#"
routes: []
global_plugins: []
services: {}
"#,
        )
        .unwrap();

        // 第一次 stat 拿 mtime
        let mtime1 = fs::metadata(&path).unwrap().modified().unwrap();

        // 不修改文件,稍等一会儿再 stat —— mtime 应保持不变
        std::thread::sleep(Duration::from_millis(50));
        let mtime2 = fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(
            mtime1, mtime2,
            "未修改文件的 mtime 必须保持不变,mtime 短路才有意义"
        );

        // 修改文件内容,mtime 应变化
        std::thread::sleep(Duration::from_millis(1100)); // 跨文件系统 mtime 精度
        fs::write(
            &path,
            r#"
routes:
  - id: new
    uri: "lb://x"
    predicates: []
    plugins: []
    strip_prefix: null
    strip_index: null
global_plugins: []
services: {}
"#,
        )
        .unwrap();
        let mtime3 = fs::metadata(&path).unwrap().modified().unwrap();
        assert_ne!(
            mtime1, mtime3,
            "修改文件后 mtime 必须变化,否则去重逻辑会误判"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// 验证裸文件名(无目录前缀)能正常启动监听。
    /// 修复前:`"dynamic.yaml".parent()` 返回 `Some("")`,空路径 `is_dir()` 为 false,
    /// watch() 会误报"父目录不存在";修复后空路径被过滤、回落到 ".",应正常返回 Ok。
    #[tokio::test]
    async fn test_watch_accepts_bare_filename_without_dir_prefix() {
        // 在当前目录创建临时裸文件名,避免 chdir 影响并行测试
        let path = std::path::PathBuf::from("galax-bare-filename-test.yaml");
        fs::write(&path, "routes: []\nglobal_plugins: []\nservices: {}\n").unwrap();

        let src = FileConfigSource::new(&path);
        let result = src.watch().await;

        // 无论结果如何都清理文件
        let _ = fs::remove_file(&path);

        let rx = result.expect("裸文件名应能正常启动监听,不应误报父目录不存在");
        drop(rx); // 触发监听线程退出,避免空转
    }
}
