use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use tokio::sync::{Mutex, broadcast};
use tokio_util::sync::CancellationToken;

use super::super::contracts::{
    ConfigModify, ConfigNotification, ConfigStore, ConfigStoreResult, StoreError,
    content_fingerprint,
};
use super::watcher::{effective_parent, spawn_watcher};
use crate::dynamic::parse_dynamic_config;
use galax_model::DynamicConfig;

/// 基于本地文件系统的动态配置(单文件模式)。
#[derive(Debug)]
pub struct FileConfigStore {
    /// 完整配置 YAML 的物理路径
    path: PathBuf,
    /// 写操作互斥锁,保证 read-modify-write 原子性
    write_lock: Mutex<()>,
    /// 事件广播通道
    event_tx: broadcast::Sender<ConfigNotification>,
    /// 一次性初始加载缓存
    initial_cache: Arc<parking_lot::Mutex<Option<DynamicConfig>>>,
    /// 最近一次已知内容指纹，写回前同步更新以屏蔽本地写入回环。
    last_fingerprint: Arc<parking_lot::Mutex<Option<(usize, u64)>>>,
    /// 文件监听任务句柄，Drop 时取消并 abort，禁止成为脱缰线程。
    watcher_task: parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// 文件监听任务优雅停机令牌
    shutdown_token: CancellationToken,
}

impl FileConfigStore {
    fn stop_watcher(&self) {
        self.shutdown_token.cancel();
        if let Some(handle) = self.watcher_task.lock().take() {
            handle.abort();
        }
    }
}

impl Drop for FileConfigStore {
    fn drop(&mut self) {
        // 仅广播取消信号，不在 Drop 内同步 join 阻塞可能运行于 Tokio worker 的调用线程
        self.stop_watcher();
    }
}

impl FileConfigStore {
    /// 构造文件配置仓库并启动 watcher 线程。
    pub fn new<P: Into<PathBuf>>(path: P) -> ConfigStoreResult<Self> {
        Self::try_new(path).map_err(|error| StoreError::from_anyhow("构造文件配置仓库", error))
    }

    fn try_new<P: Into<PathBuf>>(path: P) -> Result<Self> {
        let path = path.into();
        let parent = effective_parent(&path);
        if !parent.is_dir() {
            anyhow::bail!("动态配置单文件父目录 {:?} 不存在,无法挂载监听", parent);
        }

        // 先完成初始文件读取与缓存填充，再启动监听线程，消除「线程先清缓存、主线程后回写旧值」的竞态
        let initial_content = Self::read_content(&path).ok();
        let initial_fingerprint = initial_content.as_deref().map(content_fingerprint);
        let initial_parsed = initial_content
            .as_deref()
            .and_then(|c| Self::parse_content(c, &path).ok());

        let (event_tx, _rx) = broadcast::channel(64);
        let initial_cache = Arc::new(parking_lot::Mutex::new(initial_parsed));
        let last_fingerprint = Arc::new(parking_lot::Mutex::new(initial_fingerprint));
        let shutdown_token = CancellationToken::new();
        let watcher_task = spawn_watcher(
            path.clone(),
            event_tx.clone(),
            initial_cache.clone(),
            last_fingerprint.clone(),
            shutdown_token.clone(),
        )?;

        Ok(Self {
            path,
            write_lock: Mutex::new(()),
            event_tx,
            initial_cache,
            last_fingerprint,
            watcher_task: parking_lot::Mutex::new(Some(watcher_task)),
            shutdown_token,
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
    async fn load_config(&self) -> ConfigStoreResult<DynamicConfig> {
        if let Some(cached) = self.initial_cache.lock().take() {
            return Ok(cached);
        }
        let path = self.path.clone();
        let loaded = tokio::task::spawn_blocking(move || Self::load_from_path(&path))
            .await
            .map_err(|e| StoreError::from_anyhow("加载动态配置任务 join 失败", e.into()))?;
        loaded.map_err(|e| StoreError::from_anyhow("加载动态配置", e))
    }

    async fn modify_all_snapshot(
        &self,
        modify: ConfigModify<'_>,
    ) -> ConfigStoreResult<Arc<DynamicConfig>> {
        let _guard = self.write_lock.lock().await;
        let path = self.path.clone();
        let mut config = tokio::task::spawn_blocking(move || Self::load_from_path(&path))
            .await
            .map_err(|e| StoreError::from_anyhow("读取配置任务 join 失败", e.into()))?
            .map_err(|e| StoreError::from_anyhow("读取配置", e))?;
        // 保留原始 StoreError（Conflict / NotFound / Validation）以便上层精准映射 HTTP 状态码
        modify(&mut config).map_err(|e| StoreError::from_anyhow("修改配置", e))?;
        let path = self.path.clone();
        let cache = self.initial_cache.clone();
        let last_fingerprint = self.last_fingerprint.clone();
        let written = tokio::task::spawn_blocking(move || -> ConfigStoreResult<DynamicConfig> {
            crate::store::validate_dynamic_config(&mut config)?;
            let content = yaml_serde::to_string(&config)
                .map_err(|e| StoreError::Backend(format!("序列化配置内容为 YAML 失败: {e}")))?;
            let prev_fp = *last_fingerprint.lock();
            *last_fingerprint.lock() = Some(content_fingerprint(&content));
            *cache.lock() = None;
            if let Err(err) = Self::write_atomic(&path, &content) {
                *last_fingerprint.lock() = prev_fp;
                return Err(StoreError::from_anyhow("写回配置", err));
            }
            Ok(config)
        })
        .await
        .map_err(|e| StoreError::from_anyhow("写回配置任务 join 失败", e.into()))??;
        Ok(Arc::new(written))
    }

    async fn subscribe(&self) -> ConfigStoreResult<broadcast::Receiver<ConfigNotification>> {
        Ok(self.event_tx.subscribe())
    }

    fn shutdown(&self) {
        self.stop_watcher();
    }

    fn notification_carries_snapshot(&self) -> bool {
        true
    }
}
