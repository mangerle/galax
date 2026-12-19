//! 请求级类型化扩展存储。

use std::any::{Any, TypeId};

/// 请求级类型化扩展表（框架不感知任何具体插件类型）。
///
/// # 设计原理（Why）
/// 插件框架层只需要提供类型擦除的请求级扩展槽位，跨插件共享的请求状态（如认证凭据标记、
/// 请求体管线缓存、gRPC 状态）由各插件模块自行定义类型并存取，避免在框架上下文里硬编码
/// 特定插件的字段。请求级扩展数量通常极少（0~2 个），采用紧凑 `Vec` 线性查找比哈希表
/// 更轻量且避免未使用时的内存预分配。
#[derive(Default)]
pub(crate) struct ExtensionStore {
    entries: Vec<(TypeId, Box<dyn Any + Send + Sync>)>,
}

impl ExtensionStore {
    #[inline]
    fn position<T: Any>(&self) -> Option<usize> {
        let type_id = TypeId::of::<T>();
        self.entries.iter().position(|(id, _)| *id == type_id)
    }

    /// 写入或覆盖指定类型的扩展状态。
    pub(crate) fn set<T: Any + Send + Sync>(&mut self, value: T) {
        if let Some(index) = self.position::<T>() {
            self.entries[index].1 = Box::new(value);
            return;
        }
        self.entries.push((TypeId::of::<T>(), Box::new(value)));
    }

    /// 读取指定类型的扩展状态。
    #[inline]
    pub(crate) fn get<T: Any>(&self) -> Option<&T> {
        let index = self.position::<T>()?;
        self.entries[index].1.downcast_ref::<T>()
    }

    /// 读取指定类型的扩展状态可变引用。
    #[inline]
    pub(crate) fn get_mut<T: Any>(&mut self) -> Option<&mut T> {
        let index = self.position::<T>()?;
        self.entries[index].1.downcast_mut::<T>()
    }

    /// 若扩展不存在则用 `init` 初始化后返回可变引用。
    pub(crate) fn get_or_insert_with<T: Any + Send + Sync>(
        &mut self,
        init: impl FnOnce() -> T,
    ) -> &mut T {
        let index = match self.position::<T>() {
            Some(index) => index,
            None => {
                self.entries.push((TypeId::of::<T>(), Box::new(init())));
                self.entries.len() - 1
            }
        };
        // 不变量：索引对应的 TypeId 刚由 position 确认或按 TypeId::of::<T> 插入，
        // 扩展表内类型唯一，必定可安全下转为 T。
        self.entries[index]
            .1
            .downcast_mut::<T>()
            .expect("扩展表内 TypeId 与类型必定匹配")
    }

    /// 取出并移除指定类型的扩展状态。
    pub(crate) fn take<T: Any>(&mut self) -> Option<T> {
        let index = self.position::<T>()?;
        let (_, boxed) = self.entries.remove(index);
        boxed.downcast::<T>().ok().map(|boxed| *boxed)
    }
}
