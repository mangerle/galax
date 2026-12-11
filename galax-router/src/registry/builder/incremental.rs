use super::*;

/// 增量路由重建所需的现有索引与变更集合。
pub(crate) struct IncrementalReindexParams<'a, T> {
    pub(crate) entries: &'a HashMap<String, Arc<RouteEntry<T>>>,
    pub(crate) exact_buckets: &'a HashMap<String, Arc<HostBucket<T>>>,
    pub(crate) wildcard_buckets: &'a HashMap<String, Arc<HostBucket<T>>>,
    pub(crate) global_bucket: &'a Arc<HostBucket<T>>,
    pub(crate) route_targets: &'a HashMap<String, BucketTargets>,
    pub(crate) upserts: Vec<RouteDefinition>,
    pub(crate) removals: &'a [String],
}

/// 基于现有桶映射执行局部增量重建（Cow 复用所有未受影响的 `Arc<HostBucket<T>>`）。
struct IncrementalIndexState<T> {
    entries: HashMap<String, Arc<RouteEntry<T>>>,
    route_targets: HashMap<String, BucketTargets>,
    removed_entries: Vec<Arc<RouteEntry<T>>>,
    inserted_entries: Vec<(Arc<RouteEntry<T>>, Vec<String>)>,
    dirty_global: bool,
    dirty_exact: HashSet<String>,
    dirty_wildcard: HashSet<String>,
}

/// 基于现有桶映射执行局部增量重建（Cow 复用所有未受影响的 `Arc<HostBucket<T>>`）。
pub(crate) fn apply_incremental_bucket_changes<T, F>(
    params: IncrementalReindexParams<'_, T>,
    mut build_payload: F,
) -> Result<BuiltBuckets<T>, RouteRegistryError>
where
    F: FnMut(&Arc<Route>) -> Result<T, Box<dyn std::error::Error + Send + Sync>>,
{
    let IncrementalReindexParams {
        entries: base_entries,
        exact_buckets: base_exact,
        wildcard_buckets: base_wildcard,
        global_bucket: base_global,
        route_targets: base_route_targets,
        upserts,
        removals,
    } = params;
    let mut state = IncrementalIndexState {
        entries: base_entries.clone(),
        route_targets: base_route_targets.clone(),
        removed_entries: Vec::with_capacity(removals.len()),
        inserted_entries: Vec::with_capacity(upserts.len()),
        dirty_global: false,
        dirty_exact: HashSet::new(),
        dirty_wildcard: HashSet::new(),
    };
    apply_route_removals(&mut state, removals);
    apply_route_upserts(&mut state, upserts, &mut build_payload)?;
    let (global_paths, exact_paths, wildcard_paths) =
        build_dirty_path_maps(&state, base_global, base_exact, base_wildcard);

    Ok(BuiltBuckets {
        entries: state.entries,
        exact_buckets: rebuild_exact_buckets(base_exact, &state.dirty_exact, exact_paths),
        wildcard_buckets: rebuild_wildcard_buckets(
            base_wildcard,
            &state.dirty_wildcard,
            wildcard_paths,
        ),
        global_bucket: rebuild_global_bucket(base_global, global_paths),
        route_targets: state.route_targets,
    })
}

/// 删除旧路由并记录其影响的 Host 桶。
fn apply_route_removals<T>(state: &mut IncrementalIndexState<T>, removals: &[String]) {
    for id in removals {
        if let Some(old_entry) = state.entries.remove(id) {
            if let Some(targets) = state.route_targets.remove(id) {
                mark_targets(
                    &targets,
                    &mut state.dirty_global,
                    &mut state.dirty_exact,
                    &mut state.dirty_wildcard,
                );
            }
            state.removed_entries.push(old_entry);
        }
    }
}

/// 插入或替换路由，并构建对应的编译载荷。
fn apply_route_upserts<T, F>(
    state: &mut IncrementalIndexState<T>,
    upserts: Vec<RouteDefinition>,
    build_payload: &mut F,
) -> Result<(), RouteRegistryError>
where
    F: FnMut(&Arc<Route>) -> Result<T, Box<dyn std::error::Error + Send + Sync>>,
{
    for definition in upserts {
        let route = Arc::new(Route::from(definition));
        let formatted_patterns = extract_formatted_patterns(&route)?;
        let targets = collect_route_bucket_targets(&route);
        let data = build_payload(&route).map_err(|source| RouteRegistryError::PayloadBuild {
            route_id: route.id.clone(),
            source,
        })?;
        let new_entry = Arc::new(RouteEntry { route, data });
        let route_id = new_entry.route.id.clone();
        if let Some(old_targets) = state
            .route_targets
            .insert(route_id.clone(), targets.clone())
        {
            mark_targets(
                &old_targets,
                &mut state.dirty_global,
                &mut state.dirty_exact,
                &mut state.dirty_wildcard,
            );
        }
        mark_targets(
            &targets,
            &mut state.dirty_global,
            &mut state.dirty_exact,
            &mut state.dirty_wildcard,
        );
        if let Some(old_entry) = state.entries.insert(route_id, new_entry.clone()) {
            state.removed_entries.push(old_entry);
        }
        state.inserted_entries.push((new_entry, formatted_patterns));
    }
    Ok(())
}

/// 复制受影响的路径索引，并移除/加入本次变更路由。
fn build_dirty_path_maps<T>(
    state: &IncrementalIndexState<T>,
    base_global: &Arc<HostBucket<T>>,
    base_exact: &HashMap<String, Arc<HostBucket<T>>>,
    base_wildcard: &HashMap<String, Arc<HostBucket<T>>>,
) -> (
    Option<PathEntriesMap<T>>,
    HostBucketPathsMap<T>,
    HostBucketPathsMap<T>,
) {
    let mut global_paths = state
        .dirty_global
        .then(|| (*base_global.path_entries).clone());
    let mut exact_paths = clone_dirty_paths(&state.dirty_exact, base_exact);
    let mut wildcard_paths = clone_dirty_paths(&state.dirty_wildcard, base_wildcard);
    {
        let mut dirty_maps = DirtyPathMaps {
            global: &mut global_paths,
            exact: &mut exact_paths,
            wildcard: &mut wildcard_paths,
            dirty_exact: &state.dirty_exact,
            dirty_wildcard: &state.dirty_wildcard,
        };
        for entry in &state.removed_entries {
            let patterns = formatted_route_patterns(&entry.route);
            let targets = collect_route_bucket_targets(&entry.route);
            dirty_maps.remove_route(&targets, &patterns, &entry.route.id);
        }
        for (entry, patterns) in &state.inserted_entries {
            let targets = collect_route_bucket_targets(&entry.route);
            dirty_maps.add_route(&targets, patterns, entry);
        }
    }
    (global_paths, exact_paths, wildcard_paths)
}

/// 复制指定 Host 桶已有的路径索引；不存在的桶返回空映射。
fn clone_dirty_paths<T>(
    dirty_keys: &HashSet<String>,
    buckets: &HashMap<String, Arc<HostBucket<T>>>,
) -> HostBucketPathsMap<T> {
    let mut paths = HashMap::with_capacity(dirty_keys.len());
    for key in dirty_keys {
        let bucket_paths = buckets
            .get(key)
            .map(|bucket| (*bucket.path_entries).clone())
            .unwrap_or_default();
        paths.insert(key.clone(), bucket_paths);
    }
    paths
}

fn rebuild_global_bucket<T>(
    base_global: &Arc<HostBucket<T>>,
    paths: Option<PathEntriesMap<T>>,
) -> Arc<HostBucket<T>> {
    paths
        .map(|paths| Arc::new(build_host_bucket(paths)))
        .unwrap_or_else(|| base_global.clone())
}

fn rebuild_exact_buckets<T>(
    base: &HashMap<String, Arc<HostBucket<T>>>,
    dirty_keys: &HashSet<String>,
    mut paths: HostBucketPathsMap<T>,
) -> HashMap<String, Arc<HostBucket<T>>> {
    let mut buckets = base.clone();
    for key in dirty_keys {
        replace_bucket(&mut buckets, key, paths.remove(key));
    }
    buckets
}

fn rebuild_wildcard_buckets<T>(
    base: &HashMap<String, Arc<HostBucket<T>>>,
    dirty_keys: &HashSet<String>,
    mut paths: HostBucketPathsMap<T>,
) -> HashMap<String, Arc<HostBucket<T>>> {
    let mut buckets = base.clone();
    for key in dirty_keys {
        replace_bucket(&mut buckets, key, paths.remove(key));
    }
    buckets
}

fn replace_bucket<T>(
    buckets: &mut HashMap<String, Arc<HostBucket<T>>>,
    key: &str,
    paths: Option<PathEntriesMap<T>>,
) {
    match paths {
        Some(paths) if !paths.is_empty() => {
            buckets.insert(key.to_string(), Arc::new(build_host_bucket(paths)));
        }
        _ => {
            buckets.remove(key);
        }
    }
}

fn mark_targets(
    targets: &BucketTargets,
    dirty_global: &mut bool,
    dirty_exact: &mut HashSet<String>,
    dirty_wildcard: &mut HashSet<String>,
) {
    if targets.is_global {
        *dirty_global = true;
    } else {
        dirty_exact.extend(targets.exact.iter().cloned());
        dirty_wildcard.extend(targets.wildcard.iter().cloned());
    }
}

fn formatted_route_patterns(route: &Route) -> Vec<String> {
    route
        .predicates
        .path
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|pattern| format_matchit_path(pattern))
        .collect()
}

struct DirtyPathMaps<'a, T> {
    global: &'a mut Option<PathEntriesMap<T>>,
    exact: &'a mut HostBucketPathsMap<T>,
    wildcard: &'a mut HostBucketPathsMap<T>,
    dirty_exact: &'a HashSet<String>,
    dirty_wildcard: &'a HashSet<String>,
}

impl<T> DirtyPathMaps<'_, T> {
    fn remove_route(&mut self, targets: &BucketTargets, patterns: &[String], route_id: &str) {
        if targets.is_global {
            if let Some(paths) = self.global.as_mut() {
                remove_route_from_path_map(paths, patterns, route_id);
            }
            return;
        }
        for host in &targets.exact {
            if self.dirty_exact.contains(host)
                && let Some(paths) = self.exact.get_mut(host)
            {
                remove_route_from_path_map(paths, patterns, route_id);
            }
        }
        for suffix in &targets.wildcard {
            if self.dirty_wildcard.contains(suffix)
                && let Some(paths) = self.wildcard.get_mut(suffix)
            {
                remove_route_from_path_map(paths, patterns, route_id);
            }
        }
    }

    fn add_route(
        &mut self,
        targets: &BucketTargets,
        patterns: &[String],
        entry: &Arc<RouteEntry<T>>,
    ) {
        if targets.is_global {
            if let Some(paths) = self.global.as_mut() {
                add_route_to_path_map(paths, patterns, entry);
            }
            return;
        }
        for host in &targets.exact {
            if self.dirty_exact.contains(host) {
                add_route_to_path_map(self.exact.entry(host.clone()).or_default(), patterns, entry);
            }
        }
        for suffix in &targets.wildcard {
            if self.dirty_wildcard.contains(suffix) {
                add_route_to_path_map(
                    self.wildcard.entry(suffix.clone()).or_default(),
                    patterns,
                    entry,
                );
            }
        }
    }
}

fn remove_route_from_path_map<T>(
    paths: &mut PathEntriesMap<T>,
    patterns: &[String],
    route_id: &str,
) {
    for pattern in patterns {
        if let Some(routes) = paths.get_mut(pattern) {
            routes.retain(|entry| entry.route.id != route_id);
            if routes.is_empty() {
                paths.remove(pattern);
            }
        }
    }
}

fn add_route_to_path_map<T>(
    paths: &mut PathEntriesMap<T>,
    patterns: &[String],
    entry: &Arc<RouteEntry<T>>,
) {
    for pattern in patterns {
        let routes = paths.entry(pattern.clone()).or_default();
        routes.retain(|existing| existing.route.id != entry.route.id);
        routes.push(entry.clone());
    }
}
