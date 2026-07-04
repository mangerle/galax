use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use notify::RecursiveMode;
use notify_debouncer_mini::new_debouncer;
use tokio::sync::watch;

use super::ConfigSource;
use crate::dynamic::DynamicConfig;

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

impl FileConfigSource {
    /// 构造一个新的文件配置源实例。
    pub fn new<P: Into<PathBuf>>(path: P) -> Self {
        Self { path: path.into() }
    }

    /// 读取并解析指定路径的动态配置(读 + [`DynamicConfig::parse_yaml`])。
    ///
    /// 设计为关联函数(非 `&self` 方法):既服务于 async trait 实现,
    /// 也服务于文件监听线程内的重扫描——后者在独立 OS 线程里只持有 `PathBuf`,
    /// 不持有 `&self`。关联函数避免了「在闭包内重建一个 `FileConfigSource`」的脆弱模式
    /// (未来给本类型新增字段时容易漏拷贝)。
    fn load_from_path(path: &Path) -> Result<DynamicConfig> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("读取动态配置单文件 {:?} 失败", path))?;
        let config = DynamicConfig::parse_yaml(&content)
            .with_context(|| format!("加载动态配置单文件 {:?} 失败", path))?;
        log::info!(
            "已从单文件 {:?} 加载动态配置:routes={}, global_plugins={}, services={}",
            path,
            config.routes.len(),
            config.global_plugins.len(),
            config.services.len()
        );
        Ok(config)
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
impl ConfigSource for FileConfigSource {
    async fn load_config(&self) -> Result<DynamicConfig> {
        // 同步 I/O 直接调用即可,数量级极小(单进程本地文件),无需 spawn_blocking
        Self::load_from_path(&self.path)
    }

    async fn watch(&self) -> Result<watch::Receiver<DynamicConfig>> {
        let path = self.path.clone();
        let parent = effective_parent(&path);
        if !parent.is_dir() {
            anyhow::bail!("动态配置单文件父目录 {:?} 不存在,无法挂载监听", parent);
        }

        // 同步完成 debouncer 构造与 watch 注册:任一失败都直接向上返回错误,
        // 兑现 trait 契约「启动失败必须显式报错,杜绝 watch 已注册但实际没监听的静默不一致」。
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

        // watch channel:文件监听线程(同步上下文)→ ConfigSourceService(异步上下文)。
        // watch 天然只保留最新一份配置,慢消费者跳过中间值;初始值 default 仅占位,
        // 调用方已先经 load_config apply 真实初始,首次 changed() 阻塞到第一次 send。
        let (tx, rx) = watch::channel(DynamicConfig::default());

        // 单独一个 OS 线程承载 notify 的同步事件循环,避免与 tokio 调度器耦合。
        // 线程内部使用同步 I/O 重扫描,不再依赖 async 运行时。
        // debouncer 必须 move 进线程以保持 watcher 存活,否则监听立即失效。
        std::thread::Builder::new()
            .name("galax-cfg-watcher".into())
            .spawn(move || {
                let _debouncer = debouncer;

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

                    // 每次事件都直接重扫,不做 mtime 短路:重扫成本 < 1ms,
                    // 而 mtime 短路在秒级精度文件系统上存在「同 mtime 但内容已变」
                    // 的漏推风险。防抖已由 debouncer(300ms)承担,这里把正确性放首位,
                    // 接受极端场景下的少量重复重扫——其唯一代价是一次无副作用的
                    // 原子 store + 重建,远好于漏推一份用户刚保存的配置。
                    match Self::load_from_path(&path) {
                        Ok(config) => {
                            // watch::Sender::send 在所有 receiver drop 时返回 Err,
                            // 据此退出监听线程,兑现 trait 契约「接收端 drop 后主动退出」。
                            if tx.send(config).is_err() {
                                log::info!("动态配置接收端已关闭,监听线程退出");
                                break;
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
        let dir =
            std::env::temp_dir().join(format!("galax-cfg-test-single-{}", std::process::id()));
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
        let dir = std::env::temp_dir().join(format!("galax-cfg-test-bad-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bad.yaml");

        // routes 字段不是数组,反序列化必失败
        fs::write(&path, "routes: \"not-a-list\"\n").unwrap();

        let src = FileConfigSource::new(&path);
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

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_watch_returns_error_when_parent_dir_missing() {
        // watch 必须对"父目录不存在"这种情况显式失败,
        // 避免出现 watch "成功"但实际没监听的静默状态
        let parent_dir =
            std::env::temp_dir().join(format!("galax-cfg-test-no-parent-{}", std::process::id()));
        let _ = fs::remove_dir_all(&parent_dir);
        // parent 目录刻意不创建
        let path = parent_dir.join("x.yaml");

        let src = FileConfigSource::new(&path);
        let err = src
            .watch()
            .await
            .expect_err("watch should fail when parent missing");
        let msg = format!("{:?}", err);
        assert!(
            msg.contains("父目录") || msg.contains("不存在"),
            "错误信息应提示父目录缺失,实际:{}",
            msg
        );
    }

    /// 端到端验证:文件变更后,watch 通道应推送最新的完整配置。
    /// 这是 FileConfigSource 最核心的行为,覆盖「debounce → 重扫 → send → changed()」全链路。
    #[tokio::test]
    async fn test_watch_propagates_file_change() {
        let dir = std::env::temp_dir().join(format!("galax-cfg-test-watch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dynamic.yaml");

        fs::write(&path, "routes: []\nglobal_plugins: []\nservices: {}\n").unwrap();

        let src = FileConfigSource::new(&path);
        let mut rx = src.watch().await.expect("watch 应成功启动");

        // 修改文件,触发 debounce 后应收到新配置
        fs::write(
            &path,
            "routes:\n  - id: x\n    uri: lb://x\n    predicates: []\nglobal_plugins: []\nservices: {}\n",
        )
        .unwrap();

        // debounce 300ms + 文件系统延迟,给足 2s 余量
        let changed = tokio::time::timeout(Duration::from_secs(2), rx.changed()).await;
        assert!(changed.is_ok(), "应在文件变更后收到推送");
        let config = rx.borrow().clone();
        assert_eq!(config.routes.len(), 1);
        assert_eq!(config.routes[0].id, "x");

        drop(rx); // 触发监听线程退出,避免空转
        let _ = fs::remove_dir_all(&dir);
    }

    // ====================== effective_parent 单测 ======================
    // 覆盖原「裸文件名端到端 watch 测试」要验证的核心逻辑:
    // parent() 返回空字符串时回落到 ".",避免误报父目录不存在。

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
