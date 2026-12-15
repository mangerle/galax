use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use async_trait::async_trait;
use tokio::sync::Mutex;

use super::super::change::RevisionClock;
use crate::parse_dynamic_config;

use super::super::contracts::{
    ConfigBackend, ConfigModify, ConfigStoreResult, StoreError, VersionedConfig,
    serialize_yaml_config,
};
use galax_model::DynamicConfig;

/// 基于本地文件系统的动态配置持久化后端(单文件模式)。
///
/// 本类型只负责文件读写与原子替换；文件监听由 [`super::watcher::FileChangeSource`] 承担。
/// 文件后端本身不提供跨进程版本号，因此本类型与同源变更监听共享一个进程内单调
/// [`RevisionClock`]，保证读写与监听事件在同一个全序中比较，避免晚到的旧快照覆盖新状态。
#[derive(Debug)]
pub struct FileConfigStore {
    /// 完整配置 YAML 的物理路径
    path: PathBuf,
    /// 写操作互斥锁,保证 read-modify-write 原子性
    write_lock: Mutex<()>,
    /// 与同源变更监听共享的进程内单调修订号时钟
    revision_clock: RevisionClock,
}

impl FileConfigStore {
    /// 构造文件配置持久化后端，仅校验父目录存在，不启动任何后台监听。
    pub fn new<P: Into<PathBuf>>(path: P) -> ConfigStoreResult<Self> {
        Self::try_new(path).map_err(|error| StoreError::from_anyhow("构造文件配置仓库", error))
    }

    fn try_new<P: Into<PathBuf>>(path: P) -> Result<Self> {
        let path = path.into();
        let parent = super::watcher::effective_parent(&path);
        if !parent.is_dir() {
            anyhow::bail!("动态配置单文件父目录 {:?} 不存在,无法挂载监听", parent);
        }
        Ok(Self {
            path,
            write_lock: Mutex::new(()),
            revision_clock: RevisionClock::new(),
        })
    }

    /// 返回配置文件路径，供对应的变更监听源复用。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 构造共享同一文件路径与修订号时钟的变更监听源。
    ///
    /// # 设计原理（Why）
    /// 单文件后端没有服务端版本号，若存储后端与监听源各自独立计数，监听事件可能
    /// 携带比新加载快照更大的修订号而反向覆盖；共享时钟确保读写与监听观测严格有序。
    /// # 代价与局限
    /// 修订号只在当前进程内单调，多进程同时直写同一文件的顺序仍需部署方保证单写者约定。
    pub fn change_source(&self) -> super::watcher::FileChangeSource {
        super::watcher::FileChangeSource::new_shared(self.path.clone(), self.revision_clock.clone())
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
impl ConfigBackend for FileConfigStore {
    async fn load_config(&self) -> ConfigStoreResult<VersionedConfig> {
        // 在读取文件之前预留修订号，使并发或乱序返回的快照仍按观测时序排序。
        let revision = self.revision_clock.next_revision();
        let path = self.path.clone();
        let loaded = tokio::task::spawn_blocking(move || Self::load_from_path(&path))
            .await
            .map_err(|e| StoreError::from_anyhow("加载动态配置任务 join 失败", e.into()))?;
        let config = loaded.map_err(|e| StoreError::from_anyhow("加载动态配置", e))?;
        Ok(VersionedConfig::new(config, revision))
    }

    async fn modify_all(&self, modify: ConfigModify<'_>) -> ConfigStoreResult<VersionedConfig> {
        let _guard = self.write_lock.lock().await;
        let path = self.path.clone();
        let mut config = tokio::task::spawn_blocking(move || Self::load_from_path(&path))
            .await
            .map_err(|e| StoreError::from_anyhow("读取配置任务 join 失败", e.into()))?
            .map_err(|e| StoreError::from_anyhow("读取配置", e))?;
        // 保留原始 StoreError（Conflict / NotFound / Validation）以便上层精准映射 HTTP 状态码
        modify(&mut config).map_err(|e| StoreError::from_anyhow("修改配置", e))?;
        let path = self.path.clone();
        let revision_clock = self.revision_clock.clone();
        let written = tokio::task::spawn_blocking(move || -> ConfigStoreResult<VersionedConfig> {
            crate::store::validate_dynamic_config(&mut config)?;
            let content = serialize_yaml_config(&config, "序列化配置内容为 YAML")?;
            // 在原子替换前预留修订号，保证本次写入与后续外部观测的修订号严格递增。
            let revision = revision_clock.next_revision();
            if let Err(err) = Self::write_atomic(&path, &content) {
                return Err(StoreError::from_anyhow("写回配置", err));
            }
            Ok(VersionedConfig::new(config, revision))
        })
        .await
        .map_err(|e| StoreError::from_anyhow("写回配置任务 join 失败", e.into()))??;
        Ok(written)
    }
}
