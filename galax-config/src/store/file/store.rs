use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use tokio::sync::Mutex;

use super::super::contracts::{
    ConfigBackend, ConfigModify, ConfigStoreResult, StoreError, parse_yaml_config,
    serialize_yaml_config,
};
use galax_model::DynamicConfig;

/// 基于本地文件系统的动态配置持久化后端(单文件模式)。
///
/// 本类型只负责文件读写与原子替换；文件监听由 [`super::watcher::FileChangeSource`] 承担。
#[derive(Debug)]
pub struct FileConfigStore {
    /// 完整配置 YAML 的物理路径
    path: PathBuf,
    /// 写操作互斥锁,保证 read-modify-write 原子性
    write_lock: Mutex<()>,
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
        })
    }

    /// 返回配置文件路径，供对应的变更监听源复用。
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn read_content(path: &Path) -> Result<String> {
        std::fs::read_to_string(path).with_context(|| format!("读取动态配置单文件 {:?} 失败", path))
    }

    pub(crate) fn parse_content(content: &str, path: &Path) -> Result<DynamicConfig> {
        let config = parse_yaml_config(content)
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
    async fn load_config(&self) -> ConfigStoreResult<DynamicConfig> {
        let path = self.path.clone();
        let loaded = tokio::task::spawn_blocking(move || Self::load_from_path(&path))
            .await
            .map_err(|e| StoreError::from_anyhow("加载动态配置任务 join 失败", e.into()))?;
        loaded.map_err(|e| StoreError::from_anyhow("加载动态配置", e))
    }

    async fn modify_all(&self, modify: ConfigModify<'_>) -> ConfigStoreResult<Arc<DynamicConfig>> {
        let _guard = self.write_lock.lock().await;
        let path = self.path.clone();
        let mut config = tokio::task::spawn_blocking(move || Self::load_from_path(&path))
            .await
            .map_err(|e| StoreError::from_anyhow("读取配置任务 join 失败", e.into()))?
            .map_err(|e| StoreError::from_anyhow("读取配置", e))?;
        // 保留原始 StoreError（Conflict / NotFound / Validation）以便上层精准映射 HTTP 状态码
        modify(&mut config).map_err(|e| StoreError::from_anyhow("修改配置", e))?;
        let path = self.path.clone();
        let written = tokio::task::spawn_blocking(move || -> ConfigStoreResult<DynamicConfig> {
            crate::store::validate_dynamic_config(&mut config)?;
            let content = serialize_yaml_config(&config, "序列化配置内容为 YAML")?;
            if let Err(err) = Self::write_atomic(&path, &content) {
                return Err(StoreError::from_anyhow("写回配置", err));
            }
            Ok(config)
        })
        .await
        .map_err(|e| StoreError::from_anyhow("写回配置任务 join 失败", e.into()))??;
        Ok(Arc::new(written))
    }
}
