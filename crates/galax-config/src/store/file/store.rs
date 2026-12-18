use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use async_trait::async_trait;
use fs2::FileExt;
use tokio::sync::Mutex;

use super::super::change::{ChangeEmitter, RevisionClock};
use crate::dynamic::deserialize_dynamic_config;
use crate::parse_dynamic_config;

use super::super::contracts::{
    ConfigBackend, ConfigModify, ConfigStoreResult, StoreError, VersionedConfig,
    serialize_yaml_config,
};
use galax_model::DynamicConfig;

/// 跨进程文件锁获取超时上限。
const FILE_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
/// 跨进程文件锁竞争时的重试间隔。
const FILE_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(10);
/// 进程内临时文件命名序号，配合进程号与纳秒时间戳避免多进程/并发写碰撞。
static TEMP_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// 本地文件动态配置持久化后端（单文件模式）。
///
/// # 设计原理（Why）
/// - **原子替换与持久性**：先写入同目录唯一临时文件并 `sync_all`，rename 覆盖目标后再
///   同步父目录元数据，避免监听方读到半截文件，并降低进程或主机崩溃丢失最后写入的风险。
/// - **跨进程写串行化**：进程内 `write_lock` 配合配置目录下的 `.{filename}.lock`
///   排他文件锁，在锁内完成完整「读-改-校验-写」，多个本机进程并发修改同一文件时
///   不会发生最后写入者覆盖丢失更新。
/// - **修订号有序**：文件后端没有服务端版本号，本类型与同源变更监听共享进程内单调
///   [`RevisionClock`]，确保本进程内读写与监听事件可比较，拒绝晚到旧快照。
///
/// # 部署契约与代价
/// - 文件锁是操作系统 advisory lock，仅约束同样通过本存储写入的进程；人工编辑或其他
///   绕过本存储的工具必须避免与在线写入并发。
/// - 多主机共享网络文件系统时需确认底层文件锁语义可靠；生产多副本管理端建议使用
///   MySQL / Nacos / etcd 等具备服务端并发控制能力的配置源。
/// - 锁文件 `.{filename}.lock` 与临时文件位于配置同目录，运行账号需具备目录写权限；
///   进程异常崩溃可能残留临时文件，但不影响目标配置完整性。
/// - 每次写入执行文件与目录 fsync，以少量低频写延迟换取崩溃持久性。
/// - 修订号仅在当前进程内单调，不代表跨进程全局版本号。
#[derive(Debug)]
pub struct FileConfigStore {
    /// 完整配置 YAML 的物理路径
    path: PathBuf,
    /// 与配置文件同目录的跨进程排他锁文件路径
    lock_path: PathBuf,
    /// 进程内写操作互斥锁，保证 read-modify-write 串行化
    write_lock: Mutex<()>,
    /// 与同源变更监听共享的进程内单调修订号时钟
    revision_clock: RevisionClock,
    /// 与 [`super::watcher::FileChangeSource`] 共享的活跃发射器，写成功后更新指纹跳过自写回环解析
    active_emitter: Arc<parking_lot::Mutex<Option<ChangeEmitter>>>,
}

impl FileConfigStore {
    /// 构造文件配置持久化后端，仅校验父目录存在，不启动任何后台监听。
    ///
    /// # Errors
    /// 配置路径缺少文件名、父目录不存在或路径无法规范化时返回错误。
    pub fn new<P: Into<PathBuf>>(path: P) -> ConfigStoreResult<Self> {
        Self::try_new(path).map_err(|error| StoreError::from_anyhow("构造文件配置仓库", error))
    }

    fn try_new<P: Into<PathBuf>>(path: P) -> Result<Self> {
        let path = path.into();
        let parent = super::watcher::effective_parent(&path);
        if !parent.is_dir() {
            anyhow::bail!("动态配置单文件父目录 {:?} 不存在,无法挂载监听", parent);
        }
        let file_name = path
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("配置文件路径 {:?} 无文件名", path))?
            .to_string_lossy();
        let lock_path = path.with_file_name(format!(".{file_name}.lock"));
        Ok(Self {
            path,
            lock_path,
            write_lock: Mutex::new(()),
            revision_clock: RevisionClock::new(),
            active_emitter: Arc::new(parking_lot::Mutex::new(None)),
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
    /// 修订号只在当前进程内单调；跨进程写入由唯一临时文件 + 排他文件锁串行化，
    /// 但仍要求所有写者通过本存储而不是绕过锁直接覆盖文件。
    pub fn change_source(&self) -> super::watcher::FileChangeSource {
        super::watcher::FileChangeSource::new_shared(
            self.path.clone(),
            self.revision_clock.clone(),
            self.active_emitter.clone(),
        )
    }

    pub(crate) fn read_content(path: &Path) -> Result<String> {
        std::fs::read_to_string(path).with_context(|| format!("读取动态配置单文件 {:?} 失败", path))
    }

    pub(crate) fn parse_content(content: &str, path: &Path) -> ConfigStoreResult<DynamicConfig> {
        let config = parse_dynamic_config(content)
            .map_err(|error| error.with_context(format!("加载动态配置单文件 {:?} 失败", path)))?;
        log::info!(
            "从配置文件 [path={:?}] 加载动态配置 [routes={}, global_plugins={}, services={}]",
            path,
            config.routes.len(),
            config.global_plugins.len(),
            config.services.len()
        );
        Ok(config)
    }

    /// 写路径读取旧配置：仅做语法解析与发现源 ID 规范化，持久化前统一做一次完整校验。
    fn load_for_update(path: &Path) -> ConfigStoreResult<DynamicConfig> {
        let content = Self::read_content(path)
            .map_err(|error| StoreError::from_anyhow("读取动态配置单文件", error))?;
        deserialize_dynamic_config(&content)
            .map_err(|error| error.with_context(format!("加载动态配置单文件 {:?} 失败", path)))
    }

    fn unique_temp_path(path: &Path) -> Result<PathBuf> {
        let file_name = path
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("配置文件路径 {:?} 无文件名", path))?
            .to_string_lossy();
        let sequence = TEMP_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        Ok(path.with_file_name(format!(
            ".{file_name}.{}.{timestamp}.{sequence}.tmp",
            std::process::id()
        )))
    }

    fn write_atomic(path: &Path, content: &str) -> Result<()> {
        let tmp = Self::unique_temp_path(path)?;
        let write_result = (|| -> Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .with_context(|| format!("创建临时配置文件 {:?} 失败", tmp))?;
            file.write_all(content.as_bytes())
                .with_context(|| format!("写入临时配置文件 {:?} 失败", tmp))?;
            file.sync_all()
                .with_context(|| format!("同步临时配置文件 {:?} 失败", tmp))?;
            Ok(())
        })();
        if let Err(error) = write_result {
            let _ = std::fs::remove_file(&tmp);
            return Err(error);
        }

        let mut attempts = 0;
        let max_attempts = 5;
        let mut last_err = None;

        while attempts < max_attempts {
            match std::fs::rename(&tmp, path) {
                Ok(()) => {
                    sync_parent_directory(path)?;
                    return Ok(());
                }
                Err(e) => {
                    attempts += 1;
                    last_err = Some(e);
                    if attempts < max_attempts {
                        std::thread::sleep(Duration::from_millis(10 * (1 << (attempts - 1))));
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

/// 跨进程排他文件锁的 RAII 守卫，析构时释放锁。
struct FileLockGuard {
    file: File,
    lock_path: PathBuf,
}

impl FileLockGuard {
    /// 在超时上限内循环尝试获取排他文件锁，避免竞争方永久挂起。
    fn acquire(lock_path: &Path, timeout: Duration) -> ConfigStoreResult<Self> {
        Self::acquire_with_mode(lock_path, timeout, false)
    }

    /// 在超时上限内循环尝试获取共享文件锁，用于读取路径与排他写者串行化。
    fn acquire_shared(lock_path: &Path, timeout: Duration) -> ConfigStoreResult<Self> {
        Self::acquire_with_mode(lock_path, timeout, true)
    }

    fn acquire_with_mode(
        lock_path: &Path,
        timeout: Duration,
        shared: bool,
    ) -> ConfigStoreResult<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)
            .with_context(|| format!("打开文件配置锁 {:?} 失败", lock_path))
            .map_err(|error| StoreError::from_anyhow("打开文件配置锁", error))?;
        let contended = fs2::lock_contended_error();
        let deadline = Instant::now() + timeout;
        loop {
            let result = if shared {
                FileExt::try_lock_shared(&file)
            } else {
                FileExt::try_lock_exclusive(&file)
            };
            match result {
                Ok(()) => {
                    return Ok(Self {
                        file,
                        lock_path: lock_path.to_path_buf(),
                    });
                }
                Err(error) if is_lock_contended(&error, &contended) => {
                    if Instant::now() >= deadline {
                        return Err(StoreError::Timeout {
                            operation: format!("获取文件配置锁({})", lock_path.display()),
                            timeout_ms: timeout.as_millis() as u64,
                        });
                    }
                    std::thread::sleep(FILE_LOCK_RETRY_INTERVAL);
                }
                Err(error) => {
                    return Err(StoreError::from_anyhow(
                        format!("获取文件配置锁({})", lock_path.display()),
                        error.into(),
                    ));
                }
            }
        }
    }
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        if let Err(error) = FileExt::unlock(&self.file) {
            log::warn!("释放文件配置写锁失败 [path={:?}]: {error}", self.lock_path);
        }
    }
}

/// 判断文件锁错误是否属于竞争重试场景。
fn is_lock_contended(error: &std::io::Error, expected: &std::io::Error) -> bool {
    match (error.raw_os_error(), expected.raw_os_error()) {
        (Some(actual), Some(want)) => actual == want,
        _ => error.kind() == expected.kind(),
    }
}

/// 同步配置文件父目录元数据，确保 rename 在主机崩溃后仍能恢复。
#[cfg(unix)]
fn sync_parent_directory(path: &Path) -> Result<()> {
    let parent = super::watcher::effective_parent(path);
    let directory = File::open(&parent)
        .with_context(|| format!("打开配置父目录 {:?} 以同步元数据失败", parent))?;
    directory
        .sync_all()
        .with_context(|| format!("同步配置父目录 {:?} 元数据失败", parent))?;
    Ok(())
}

/// 非 Unix 平台跳过目录 fsync（部分平台不支持对目录句柄执行 fsync）。
#[cfg(not(unix))]
fn sync_parent_directory(_path: &Path) -> Result<()> {
    Ok(())
}

#[async_trait]
impl ConfigBackend for FileConfigStore {
    async fn load_config(&self) -> ConfigStoreResult<VersionedConfig> {
        let path = self.path.clone();
        let lock_path = self.lock_path.clone();
        let revision_clock = self.revision_clock.clone();
        tokio::task::spawn_blocking(move || -> ConfigStoreResult<VersionedConfig> {
            // 读取与修订号分配需在共享文件锁内完成：排他写者在写锁内先分配修订号再原子替换，
            // 读者等待共享锁释放后才能读取并分配更高修订号，保证内容与修订号观测顺序一致。
            let guard = FileLockGuard::acquire_shared(&lock_path, FILE_LOCK_TIMEOUT)?;
            let content = Self::read_content(&path)
                .map_err(|error| StoreError::from_anyhow("读取动态配置单文件", error))?;
            let revision = revision_clock.next_revision();
            drop(guard);
            let config = Self::parse_content(&content, &path)?;
            Ok(VersionedConfig::new(config, revision))
        })
        .await
        .map_err(|e| StoreError::from_anyhow("加载动态配置任务 join 失败", e.into()))?
    }

    async fn modify_all(&self, modify: ConfigModify) -> ConfigStoreResult<VersionedConfig> {
        let _guard = self.write_lock.lock().await;
        let lock_path = self.lock_path.clone();
        let path = self.path.clone();
        let revision_clock = self.revision_clock.clone();
        let active_emitter = self.active_emitter.clone();
        tokio::task::spawn_blocking(move || -> ConfigStoreResult<VersionedConfig> {
            // 跨进程文件锁、读取、闭包修改、校验序列化与原子写全部收敛在单个阻塞任务中，
            // 锁守卫不会跨越任何异步 await 点，异常路径由 RAII 自动释放锁。
            let _file_lock = FileLockGuard::acquire(&lock_path, FILE_LOCK_TIMEOUT)?;
            let mut config =
                Self::load_for_update(&path).map_err(|error| error.with_context("读取配置"))?;
            // 保留原始 StoreError（Conflict / NotFound / Validation）以便上层精准映射 HTTP 状态码
            modify(&mut config).map_err(|error| StoreError::from_anyhow("修改配置", error))?;
            crate::store::validate_dynamic_config(&mut config)?;
            let content = serialize_yaml_config(&config, "序列化配置内容为 YAML")?;
            // 在原子替换前预留修订号，保证本次写入与后续外部观测的修订号严格递增。
            let revision = revision_clock.next_revision();
            Self::write_atomic(&path, &content)
                .map_err(|error| StoreError::from_anyhow("写回配置", error))?;
            if let Some(emitter) = active_emitter.lock().as_ref() {
                emitter.mark_content_seen(&content);
            }
            Ok(VersionedConfig::new(config, revision))
        })
        .await
        .map_err(|error| StoreError::from_anyhow("文件配置修改任务 join 失败", error.into()))?
    }
}
