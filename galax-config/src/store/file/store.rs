use super::watcher::{effective_parent, spawn_watcher};
use crate::dynamic::{DynamicConfig, parse_dynamic_config};
use anyhow::{Context, Result};
use async_trait::async_trait;
use galax_common::store::{ConfigModify, ConfigNotification, ConfigStore};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{Mutex, broadcast};
use tokio_util::sync::CancellationToken;

/// 基于本地文件系统的动态配置(单文件模式)。
#[derive(Debug)]
pub struct FileConfigStore {
    /// 完整配置 YAML 的物理路径
    path: PathBuf,
    /// 写操作互斥锁,保证 read-modify-write 原子性
    write_lock: Mutex<()>,
    /// 事件广播通道
    event_tx: broadcast::Sender<ConfigNotification>,
    /// 一次性缓存
    initial_cache: Arc<parking_lot::Mutex<Option<DynamicConfig>>>,
    /// 文件监听线程优雅停机令牌
    shutdown_token: CancellationToken,
    /// 文件监听 OS 线程句柄
    watcher_handle: parking_lot::Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Drop for FileConfigStore {
    fn drop(&mut self) {
        self.shutdown_token.cancel();
        if let Some(handle) = self.watcher_handle.lock().take() {
            let _ = handle.join();
        }
    }
}

impl FileConfigStore {
    /// 构造文件配置仓库并启动 watcher 线程。
    pub fn new<P: Into<PathBuf>>(path: P) -> Result<Self> {
        let path = path.into();
        let parent = effective_parent(&path);
        if !parent.is_dir() {
            anyhow::bail!("动态配置单文件父目录 {:?} 不存在,无法挂载监听", parent);
        }

        let (event_tx, _rx) = broadcast::channel(64);
        let initial_cache = Arc::new(parking_lot::Mutex::new(None));
        let shutdown_token = CancellationToken::new();
        let cache_for_watcher = initial_cache.clone();
        let (initial, handle) = spawn_watcher(
            path.clone(),
            event_tx.clone(),
            cache_for_watcher,
            shutdown_token.clone(),
        )?;
        *initial_cache.lock() = initial;

        Ok(Self {
            path,
            write_lock: Mutex::new(()),
            event_tx,
            initial_cache,
            shutdown_token,
            watcher_handle: parking_lot::Mutex::new(Some(handle)),
        })
    }

    pub(crate) fn read_content(path: &Path) -> Result<String> {
        std::fs::read_to_string(path).with_context(|| format!("读取动态配置单文件 {:?} 失败", path))
    }

    pub(crate) fn parse_content(content: &str, path: &Path) -> Result<DynamicConfig> {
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

    fn load_from_path(path: &Path) -> Result<DynamicConfig> {
        let content = Self::read_content(path)?;
        Self::parse_content(&content, path)
    }

    fn write_atomic(path: &Path, content: &str) -> Result<()> {
        let file_name = path
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("配置文件路径 {:?} 无文件名", path))?
            .to_string_lossy();
        let tmp = path.with_file_name(format!(".{}.tmp", file_name));
        std::fs::write(&tmp, content)
            .with_context(|| format!("写入临时配置文件 {:?} 失败", tmp))?;

        // 在 Windows 平台下，文件可能由于被监听器/杀毒软件等句柄短暂占用而导致 rename 报告拒绝访问。
        // 通过指数退避微重试消除瞬时文件锁竞争。
        let mut attempts = 0;
        let max_attempts = 5;
        let mut last_err = None;

        while attempts < max_attempts {
            match std::fs::rename(&tmp, path) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    attempts += 1;
                    last_err = Some(e);
                    if attempts < max_attempts {
                        std::thread::sleep(std::time::Duration::from_millis(
                            10 * (1 << (attempts - 1)),
                        ));
                    }
                }
            }
        }

        // 重命名彻底失败时清理残留的临时文件
        let _ = std::fs::remove_file(&tmp);
        Err(anyhow::anyhow!(
            "原子替换配置文件 {:?} 失败(重试 {} 次后仍被占用): {:?}",
            path,
            max_attempts,
            last_err
        ))
    }
}

#[async_trait]
impl ConfigStore for FileConfigStore {
    async fn load_config(&self) -> Result<DynamicConfig> {
        if let Some(cached) = self.initial_cache.lock().take() {
            return Ok(cached);
        }
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || Self::load_from_path(&path))
            .await
            .context("加载动态配置任务 join 失败")?
    }

    async fn modify_all(&self, modify: ConfigModify<'_>) -> Result<()> {
        let _guard = self.write_lock.lock().await;
        let path = self.path.clone();
        let mut config = tokio::task::spawn_blocking(move || Self::load_from_path(&path))
            .await
            .context("读取配置任务 join 失败")??;
        modify(&mut config).context("修改配置失败")?;
        config.validate().context("修改后配置语义校验失败")?;
        let path = self.path.clone();
        let cache = self.initial_cache.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let content = serde_yaml::to_string(&config).context("序列化配置内容为 YAML 失败")?;
            *cache.lock() = None;
            Self::write_atomic(&path, &content)?;
            Ok(())
        })
        .await
        .context("写回配置任务 join 失败")??;
        Ok(())
    }

    async fn subscribe(&self) -> Result<broadcast::Receiver<ConfigNotification>> {
        Ok(self.event_tx.subscribe())
    }

    fn shutdown(&self) {
        self.shutdown_token.cancel();
    }
}
