use galax_common::ServiceInstance;

/// 零克隆候选节点视图：在 `upstream_peer_filter` 阶段直接借用后端节点，
/// 常见节点规模使用栈内存储，避免每请求堆分配。
pub struct PeerCandidates<'a> {
    inline: [Option<CandidateRef<'a>>; INLINE_PEER_CAPACITY],
    len: usize,
    overflow: Option<Vec<CandidateRef<'a>>>,
}

/// 候选集内联容量。覆盖绝大多数单服务实例规模，超出后自动回退堆存储。
const INLINE_PEER_CAPACITY: usize = 16;
/// 选点位图覆盖的最大后端数量。
const PEER_SELECTION_BITMASK_LIMIT: usize = 128;

type CandidateRef<'a> = (usize, &'a ServiceInstance);

/// 插件过滤后的候选节点选择结果。
pub enum PeerCandidateSelection {
    /// 后端数不超过 128 时的零堆分配位图。
    Bitmask(u128),
    /// 大后端集合使用的有序下标列表。
    Indices(Vec<usize>),
}

impl<'a> PeerCandidates<'a> {
    /// 由带原始下标的实例迭代器构造候选视图。
    pub fn from_indexed<I>(iter: I) -> Self
    where
        I: IntoIterator<Item = (usize, &'a ServiceInstance)>,
    {
        let mut iter = iter.into_iter();
        if iter.size_hint().0 > INLINE_PEER_CAPACITY {
            return Self {
                inline: [None; INLINE_PEER_CAPACITY],
                len: 0,
                overflow: Some(iter.collect()),
            };
        }

        let mut items = [None; INLINE_PEER_CAPACITY];
        let mut len = 0;
        while let Some(item) = iter.next() {
            if len == INLINE_PEER_CAPACITY {
                let mut heap = Vec::with_capacity(len.saturating_add(1));
                heap.extend(items.iter().flatten().copied());
                heap.push(item);
                heap.extend(iter);
                return Self {
                    inline: [None; INLINE_PEER_CAPACITY],
                    len: 0,
                    overflow: Some(heap),
                };
            }
            items[len] = Some(item);
            len += 1;
        }
        Self {
            inline: items,
            len,
            overflow: None,
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.overflow.as_ref().map_or(self.len, Vec::len)
    }

    #[inline]
    pub fn iter(&self) -> PeerCandidateIter<'a, '_> {
        match &self.overflow {
            Some(items) => PeerCandidateIter::Heap(items.iter()),
            None => PeerCandidateIter::Inline(self.inline[..self.len].iter()),
        }
    }

    #[inline]
    pub fn retain<F>(&mut self, mut predicate: F)
    where
        F: FnMut(&ServiceInstance) -> bool,
    {
        match &mut self.overflow {
            Some(items) => items.retain(|&(_, inst)| predicate(inst)),
            None => {
                let old_len = self.len;
                let mut write = 0;
                for read in 0..old_len {
                    if let Some(item) = self.inline[read]
                        && predicate(item.1)
                    {
                        self.inline[write] = Some(item);
                        write += 1;
                    }
                }
                for item in &mut self.inline[write..old_len] {
                    *item = None;
                }
                self.len = write;
            }
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        match &mut self.overflow {
            Some(items) => items.clear(),
            None => {
                for item in &mut self.inline[..self.len] {
                    *item = None;
                }
                self.len = 0;
            }
        }
    }

    /// 消费候选集并生成选点结果。
    ///
    /// 后端数不超过 128 时生成栈上位图，避免把候选下标再次收集到堆 `Vec`。
    pub fn into_selection(self, node_count: usize) -> PeerCandidateSelection {
        if node_count <= PEER_SELECTION_BITMASK_LIMIT {
            let mut mask = 0u128;
            self.for_each_index(|idx| {
                if idx < node_count && idx < PEER_SELECTION_BITMASK_LIMIT {
                    mask |= 1u128 << idx;
                }
            });
            PeerCandidateSelection::Bitmask(mask)
        } else {
            let mut indices = Vec::with_capacity(self.len());
            self.for_each_index(|idx| indices.push(idx));
            PeerCandidateSelection::Indices(indices)
        }
    }

    fn for_each_index(self, mut f: impl FnMut(usize)) {
        match self.overflow {
            Some(items) => {
                for (idx, _) in items {
                    f(idx);
                }
            }
            None => {
                for item in self.inline.into_iter().take(self.len).flatten() {
                    f(item.0);
                }
            }
        }
    }
}

/// [`PeerCandidates::iter`] 返回的统一迭代器。
pub enum PeerCandidateIter<'a, 'b> {
    Inline(std::slice::Iter<'b, Option<CandidateRef<'a>>>),
    Heap(std::slice::Iter<'b, CandidateRef<'a>>),
}

impl<'a> Iterator for PeerCandidateIter<'a, '_> {
    type Item = &'a ServiceInstance;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Inline(iter) => iter.find_map(|item| item.map(|(_, instance)| instance)),
            Self::Heap(iter) => iter.next().map(|(_, instance)| *instance),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance(id: usize) -> ServiceInstance {
        ServiceInstance {
            instance_id: format!("instance-{id}"),
            service_name: "svc".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 8080,
            metadata: Default::default(),
            weight: 1,
            sni_host: None,
        }
    }

    #[test]
    fn inline_storage_and_bitmask_selection() {
        let instances = [instance(0), instance(1), instance(2)];
        let mut candidates = PeerCandidates::from_indexed(instances.iter().enumerate());
        assert!(candidates.overflow.is_none());
        candidates.retain(|instance| instance.instance_id != "instance-1");
        assert_eq!(
            candidates
                .iter()
                .map(|i| i.instance_id.as_str())
                .collect::<Vec<_>>(),
            vec!["instance-0", "instance-2"]
        );

        match candidates.into_selection(instances.len()) {
            PeerCandidateSelection::Bitmask(mask) => assert_eq!(mask, 0b101),
            PeerCandidateSelection::Indices(_) => panic!("小规模候选集必须使用位图"),
        }
    }

    #[test]
    fn spills_to_heap_for_large_sets() {
        let instances: Vec<ServiceInstance> = (0..33).map(instance).collect();
        let candidates = PeerCandidates::from_indexed(instances.iter().enumerate());
        assert!(candidates.overflow.is_some());
        match candidates.into_selection(129) {
            PeerCandidateSelection::Indices(indices) => assert_eq!(indices.len(), 33),
            PeerCandidateSelection::Bitmask(_) => panic!("大后端集合必须使用下标列表"),
        }
    }
}
