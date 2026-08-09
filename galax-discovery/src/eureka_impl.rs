use crate::ServiceInstance;
use crate::client::{DiscoveryClient, SubscriptionToken};
use anyhow::Result;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use serde::{Deserialize, Deserializer};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Mutex as TokioMutex;
use tokio::task::JoinHandle;

type DiscoveryCallback = Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>;
type SubscriberList = Vec<(SubscriptionToken, DiscoveryCallback)>;
type FetchAppsResult = Result<(Option<String>, HashMap<String, Vec<ServiceInstance>>)>;

#[derive(Debug, Deserialize)]
struct EurekaResponseRoot {
    applications: EurekaApplicationsWrapper,
}

#[derive(Debug, Deserialize)]
struct EurekaApplicationsWrapper {
    #[serde(rename = "apps_hashcode", default)]
    apps_hashcode: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_one_or_many_lenient",
        rename = "application"
    )]
    application: Vec<EurekaApplication>,
}

fn deserialize_one_or_many_lenient<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let opt = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(val) = opt else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let items: Vec<serde_json::Value> = match serde_json::from_value(val.clone()) {
        Ok(arr) => arr,
        Err(_) => vec![val.clone()], // 单对象形式
    };
    // one-or-many 之上叠加逐条解析:单条失败(缺 status / port 为 null / 端口
    // 对象缺 `$` 等)仅跳过该条,不再让一个坏实例/坏应用拖垮整份响应——旧实现
    // 任一元素解析失败即整体 Err,该轮拉取失败、实例表停留旧值,已下线实例
    // 继续被转发(与 deserialize_lenient_metadata 的同类问题同源)。
    Ok(items
        .into_iter()
        .filter_map(|item| serde_json::from_value::<T>(item).ok())
        .collect())
}

fn deserialize_u16_from_number_or_string<'de, D>(deserializer: D) -> Result<u16, D::Error>
where
    D: Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    match val {
        serde_json::Value::Number(n) => n
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| serde::de::Error::custom("无效的端口数字")),
        serde_json::Value::String(s) => s
            .parse::<u16>()
            .map_err(|_| serde::de::Error::custom("无效的端口字符串")),
        _ => Err(serde::de::Error::custom("端口类型必须为数字或字符串")),
    }
}

/// 宽松的 metadata 反序列化:非字符串标量(数字/布尔,部分注册实例会发布)
/// 转为其字符串表示,复杂值(嵌套对象/数组)丢弃。
///
/// 旧实现直接 `HashMap<String, String>`:任一实例的 metadata 含数字/布尔值
/// 即导致整个响应解析失败——该轮全量拉取失败、实例表停留旧值、多 URL 时
/// 无谓 failover 到备用节点,一个实例拖垮整个注册表视图。
fn deserialize_lenient_metadata<'de, D>(
    deserializer: D,
) -> Result<HashMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    let map = HashMap::<String, serde_json::Value>::deserialize(deserializer)?;
    Ok(map
        .into_iter()
        .filter_map(|(k, v)| match v {
            serde_json::Value::String(s) => Some((k, s)),
            serde_json::Value::Number(n) => Some((k, n.to_string())),
            serde_json::Value::Bool(b) => Some((k, b.to_string())),
            _ => None,
        })
        .collect())
}

/// 宽松的 `@enabled` 反序列化:官方规范为字符串 "true"/"false",部分 Eureka
/// 兼容实现发布布尔值(true/false)。两者统一转 `Option<bool>`;未知值(空串等)
/// 转 None(端口启用判定回落到默认规则,等同旧 eq_ignore_ascii_case 的拒绝语义)。
fn deserialize_lenient_enabled<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(val) = val else {
        return Ok(None);
    };
    match val {
        serde_json::Value::Bool(b) => Ok(Some(b)),
        serde_json::Value::String(s) => match s.to_ascii_lowercase().as_str() {
            "true" => Ok(Some(true)),
            "false" => Ok(Some(false)),
            // 未知值显式视为禁用:与旧实现「非 true 即禁用」的拒绝语义一致
            _ => Ok(Some(false)),
        },
        // 数字/对象等异常类型同样视为禁用(显式拒绝未知值)
        _ => Ok(Some(false)),
    }
}

#[derive(Debug, Deserialize)]
struct EurekaApplication {
    name: String,
    #[serde(
        default,
        deserialize_with = "deserialize_one_or_many_lenient",
        rename = "instance"
    )]
    instance: Vec<EurekaInstance>,
}

#[derive(Debug, Deserialize)]
struct EurekaInstance {
    #[serde(rename = "instanceId", default)]
    instance_id: Option<String>,
    #[serde(rename = "ipAddr", default)]
    ip_addr: Option<String>,
    #[serde(rename = "hostName", default)]
    host_name: Option<String>,
    port: EurekaPortSpec,
    #[serde(rename = "securePort", default)]
    secure_port: Option<EurekaPortSpec>,
    status: String,
    #[serde(default, deserialize_with = "deserialize_lenient_metadata")]
    metadata: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct EurekaPortSpec {
    #[serde(
        rename = "$",
        deserialize_with = "deserialize_u16_from_number_or_string"
    )]
    port: u16,
    #[serde(
        rename = "@enabled",
        default,
        deserialize_with = "deserialize_lenient_enabled"
    )]
    enabled: Option<bool>,
}

/// Eureka 服务发现客户端。
///
/// 通过 HTTP REST API 定期(按 `refresh_interval_secs`,0 = 仅初始拉取不轮询,
/// 与 DNS 源同语义)向 Eureka Server 拉取全量服务列表。
/// 变更判定以内容级指纹 diff 为准(`apps_hashcode` 只覆盖实例 id/status,
/// metadata/weight 变更不体现其中,不能作为跳过信号),结合 `ArcSwap`
/// 实现无锁数据流更新。
pub struct EurekaDiscoveryClient {
    id: String,
    /// 全量微服务实例快照:service_name -> Vec<ServiceInstance>
    instances_cache: Arc<ArcSwap<HashMap<String, Vec<ServiceInstance>>>>,
    /// 订阅者映射列表
    subscribers: Arc<TokioMutex<HashMap<String, SubscriberList>>>,
    /// 后台周期拉取任务句柄
    task_handle: TokioMutex<Option<JoinHandle<()>>>,
}

impl EurekaDiscoveryClient {
    pub async fn new(
        id: String,
        service_urls: Vec<String>,
        refresh_interval_secs: u64,
        username: Option<String>,
        password: Option<String>,
    ) -> Self {
        // service_urls/username/password 仅在构造期使用(预格式化 URL、构造
        // Agent 与后台任务),active_url_index 随任务 move,
        // 均不需作为结构体字段留存(旧实现用 #[allow(dead_code)] 掩盖冗余存储)。
        let instances_cache = Arc::new(ArcSwap::from_pointee(HashMap::new()));
        let subscribers = Arc::new(TokioMutex::new(HashMap::new()));
        let active_url_index = Arc::new(AtomicUsize::new(0));

        // 构造期一次性预格式化全路径 URL，消除轮询时的字符串拼接开销
        let formatted_urls: Vec<String> = service_urls
            .iter()
            .map(|u| format!("{}/apps", u.trim_end_matches('/')))
            .collect();

        // 构造期创建全局复用的 HTTP Agent，避免每次 5 秒轮询重新构建
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(std::time::Duration::from_secs(5)))
            .build()
            .into();

        // 初始拉取一次
        if let Ok((hash, map)) = Self::fetch_eureka_apps(
            &agent,
            &formatted_urls,
            &username,
            &password,
            &active_url_index,
        )
        .await
        {
            log::info!(
                "Eureka 源 [id={}] 初始拉取成功,获取到 {} 个服务,hashcode: {:?}",
                id,
                map.len(),
                hash
            );
            instances_cache.store(Arc::new(map));
        } else {
            log::warn!(
                "Eureka 源 [id={}] 初始拉取失败{}",
                id,
                if refresh_interval_secs > 0 {
                    ",后台任务将按间隔重试"
                } else {
                    "(refresh_interval=0 不轮询,实例表保持为空)"
                }
            );
        }

        // refresh_interval_secs == 0 时仅做初始拉取、不启动后台任务,
        // 与 DNS 源的 resolve_interval_secs=0 语义对齐(0 = 不轮询):
        // 旧实现把 0 静默改成 5s,同一配置字段在两个源语义相反,
        // 且 Eureka 的 0 值无法表达「不轮询」。
        let handle = if refresh_interval_secs > 0 {
            let task_cache = instances_cache.clone();
            let task_subscribers = subscribers.clone();
            let task_urls = formatted_urls.clone();
            let task_user = username.clone();
            let task_pass = password.clone();
            let task_id = id.clone();
            let task_active_index = active_url_index.clone();
            let task_agent = agent.clone();

            let interval = std::time::Duration::from_secs(refresh_interval_secs);
            Some(tokio::spawn(async move {
                loop {
                    tokio::time::sleep(interval).await;
                    match Self::fetch_eureka_apps(
                        &task_agent,
                        &task_urls,
                        &task_user,
                        &task_pass,
                        &task_active_index,
                    )
                    .await
                    {
                        Ok((_new_hash, new_map)) => {
                            let old_map = task_cache.load_full();

                            // 对订阅服务做内容级指纹 diff:instance_id/ip/port/weight/metadata
                            // 是否变化。Eureka 服务端的 apps_hashcode 只由实例 id/status 计算,
                            // 实例通过 metadata 改权重(解析进 weight)或改灰度版本时 hashcode
                            // 不变——仅靠 hashcode 短路会永久遗漏这类变更,LB 缓存停留在
                            // 旧权重。因此 hashcode 不再作为跳过信号(旧实现 `hash 相同 →
                            // continue` 正是该缺陷),改为每轮对已订阅服务做指纹 diff 确认
                            // 无变化才跳过;未订阅服务的变更对 LB 无影响,不参与 diff。
                            // 指纹必须含 metadata:灰度插件按 metadata(如 version)匹配,
                            // 实例仅改灰度标签(不改 id/ip/port/weight)时旧指纹判无变化,
                            // 灰度流量分流失效且无日志——metadata 全表参与比较(HashMap
                            // 的 Hash/Eq 与键序无关,指纹相等性不受 map 内部顺序影响)。
                            let (notifications, changed): (
                                Vec<(DiscoveryCallback, Vec<ServiceInstance>)>,
                                bool,
                            ) = {
                                let subs: tokio::sync::MutexGuard<
                                    '_,
                                    HashMap<String, SubscriberList>,
                                > = task_subscribers.lock().await;
                                let mut pending = Vec::new();
                                let mut any_changed = false;
                                for (svc_name, list) in subs.iter() {
                                    let empty_vec = Vec::new();
                                    let old_insts = old_map.get(svc_name).unwrap_or(&empty_vec);
                                    let new_insts = new_map.get(svc_name).unwrap_or(&empty_vec);

                                    let old_fingerprints: HashSet<InstanceFingerprint> = old_insts
                                        .iter()
                                        .map(|i| {
                                            (
                                                i.instance_id.as_str(),
                                                i.ip.as_str(),
                                                i.port,
                                                i.weight,
                                                metadata_signature(&i.metadata),
                                            )
                                        })
                                        .collect();
                                    let new_fingerprints: HashSet<InstanceFingerprint> = new_insts
                                        .iter()
                                        .map(|i| {
                                            (
                                                i.instance_id.as_str(),
                                                i.ip.as_str(),
                                                i.port,
                                                i.weight,
                                                metadata_signature(&i.metadata),
                                            )
                                        })
                                        .collect();

                                    if old_fingerprints != new_fingerprints {
                                        any_changed = true;
                                        let insts_to_notify: Vec<ServiceInstance> =
                                            new_insts.clone();
                                        for item in list {
                                            pending.push((item.1.clone(), insts_to_notify.clone()));
                                        }
                                    }
                                }
                                (pending, any_changed)
                            };

                            // 始终刷新缓存(即使无订阅服务受影响):hashcode 变化而订阅指纹
                            // 未变的场景下,旧缓存若不更新,下次轮询会与过期内容反复比对。
                            // new_map 在 diff 块后不再使用,直接 move 进 Arc——
                            // 旧实现 clone 在实例上千时每轮(默认 5s)做一次全量深拷贝。
                            let new_services_count = new_map.len();
                            task_cache.store(Arc::new(new_map));

                            if !changed {
                                continue;
                            }

                            log::debug!(
                                "Eureka 源 [id={}] 实例刷新完成,旧服务数: {}, 新服务数: {}",
                                task_id,
                                old_map.len(),
                                new_services_count
                            );

                            // 互斥锁彻底释放后，无锁调用回调闭包，彻底防止重入死锁！
                            for (cb, insts) in notifications {
                                cb(insts);
                            }
                        }
                        Err(e) => {
                            log::warn!("Eureka 源 [id={}] 后台周期拉取失败: {:?}", task_id, e);
                        }
                    }
                }
            }))
        } else {
            // 0 = 仅初始拉取,不启动后台任务(见上方注释)
            None
        };

        Self {
            id,
            instances_cache,
            subscribers,
            task_handle: TokioMutex::new(handle),
        }
    }

    /// 发起拉取 Eureka Apps 的全量请求 (带复用 Agent 与游标主备故障漂移能力)
    async fn fetch_eureka_apps(
        agent: &ureq::Agent,
        formatted_urls: &[String],
        username: &Option<String>,
        password: &Option<String>,
        active_url_index: &Arc<AtomicUsize>,
    ) -> FetchAppsResult {
        let total = formatted_urls.len();
        if total == 0 {
            return Err(anyhow::anyhow!("未配置任何 Eureka URL"));
        }
        let start_idx = active_url_index.load(Ordering::Relaxed);
        let mut last_err = anyhow::anyhow!("所有 Eureka URL 均不可达");

        for offset in 0..total {
            let idx = (start_idx + offset) % total;
            let url = &formatted_urls[idx];
            let mut req = agent.get(url).header("Accept", "application/json");
            if let (Some(u), Some(p)) = (username, password) {
                // 添加 Basic 认证
                use base64::Engine;
                let credentials = format!("{}:{}", u, p);
                let auth_header = format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode(credentials)
                );
                req = req.header("Authorization", &auth_header);
            }

            // 在 spawn_blocking 中执行同步阻塞 HTTP 请求，避免阻塞 Tokio Runtime
            let res = tokio::task::spawn_blocking(move || -> Result<String> {
                use std::io::Read;
                let resp = req
                    .call()
                    .map_err(|e| anyhow::anyhow!("HTTP 请求失败: {:?}", e))?;
                let mut reader = resp.into_body().into_reader().take(10 * 1024 * 1024 + 1);
                let mut text = String::new();
                reader
                    .read_to_string(&mut text)
                    .map_err(|e| anyhow::anyhow!("读取 Eureka 响应失败: {:?}", e))?;
                Ok(text)
            })
            .await;

            match res {
                Ok(Ok(text)) => {
                    // 若首选节点失败漂移到了备用健康节点，原子更新游标避让失败节点
                    if offset > 0 {
                        active_url_index.store(idx, Ordering::Relaxed);
                        log::info!(
                            "Eureka 游标成功由故障节点漂移至健康节点 [{}] (index: {})",
                            url,
                            idx
                        );
                    }
                    match parse_eureka_json(&text) {
                        Ok((hash, map)) => return Ok((hash, map)),
                        Err(e) => {
                            // HTTP 成功但响应不可解析(反代/负载均衡器返回 HTML 错误页
                            // 或半截 JSON):必须降级为 last_err 并继续尝试下一个 URL——
                            // 否则主节点恢复前整个轮询失败且永不 failover 到备用节点,
                            // 实例列表持续使用旧缓存。
                            last_err =
                                anyhow::anyhow!("解析 Eureka URL [{}] 响应失败: {:?}", url, e);
                        }
                    }
                }
                Ok(Err(e)) => {
                    last_err = anyhow::anyhow!("请求 Eureka URL [{}] 失败: {:?}", url, e);
                }
                Err(e) => {
                    last_err = anyhow::anyhow!("执行 Eureka HTTP 任务异常: {:?}", e);
                }
            }
        }
        Err(last_err)
    }
}

/// 实例内容指纹:instance_id/ip/port/weight + metadata 签名。
/// 用于订阅变更 diff,任意维度变化(含仅 metadata 的灰度标签变更)都判为变化。
type InstanceFingerprint<'a> = (&'a str, &'a str, u16, u32, Vec<(&'a str, &'a str)>);

/// metadata 指纹签名:std HashMap 不实现 Hash(哈希无序性未定义),按排序后的
/// (k,v) 键值对序列做签名,相等性不受 map 内部顺序影响。轮询为冷路径,
/// 每实例每轮的排序分配可接受。
fn metadata_signature(m: &HashMap<String, String>) -> Vec<(&str, &str)> {
    let mut pairs: Vec<(&str, &str)> = m.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    pairs.sort_unstable();
    pairs
}

/// 解析 Eureka 官方 JSON 文本并转化为标准的 ServiceInstance 字典
fn parse_eureka_json(json_text: &str) -> FetchAppsResult {
    let root: EurekaResponseRoot = serde_json::from_str(json_text)?;
    let hashcode = root.applications.apps_hashcode;
    let mut map: HashMap<String, Vec<ServiceInstance>> = HashMap::new();

    for app in root.applications.application {
        let service_name = app.name.to_lowercase();
        let mut instances = Vec::new();
        for inst in app.instance {
            if !inst.status.eq_ignore_ascii_case("UP") {
                continue;
            }

            // 同一份 @enabled 属性在 HTTP 端口与 securePort 上必须一致:
            // 缺失(Option::None)视为启用、显式 false/未知值视为禁用。
            // 反序列化层已将 bool/字符串/未知值统一为 Option<bool>
            // (deserialize_lenient_enabled),此处按语义取用即可:
            // - 端口:None 或 true → 启用(默认开启)
            // - securePort:仅 Some(true) → 启用
            let is_port_enabled = inst.port.enabled.unwrap_or(true);
            let is_secure_enabled = inst
                .secure_port
                .as_ref()
                .and_then(|s| s.enabled)
                .unwrap_or(false);

            // 优先提取 HTTP 端口；若 HTTP 端口禁用但开启了 securePort，自动提取 HTTPS 端口
            let port = if is_port_enabled {
                inst.port.port
            } else if is_secure_enabled {
                inst.secure_port.as_ref().unwrap().port
            } else {
                continue;
            };

            // ipAddr/hostName 均缺失或为空:实例不可寻址,直接跳过。旧实现回落
            // 到 "127.0.0.1" 会把畸形/半注册实例当作「网关自身」转发——打到本机
            // 无关监听端口或 502,且外观与健康实例无异,难以排查。
            let Some(ip) = inst
                .ip_addr
                .filter(|s| !s.is_empty())
                .or_else(|| inst.host_name.filter(|s| !s.is_empty()))
            else {
                log::warn!(
                    "Eureka 源: 实例 [service={} instance_id={:?}] 缺少 ipAddr/hostName,已跳过",
                    service_name,
                    inst.instance_id
                );
                continue;
            };
            let instance_id = inst
                .instance_id
                .unwrap_or_else(|| format!("{}#{}#{}", ip, port, service_name));

            // 从 metadata 解析权重 (若有)，默认 100
            let weight = inst
                .metadata
                .get("weight")
                .and_then(|w| w.parse::<u32>().ok())
                .unwrap_or(100);

            instances.push(ServiceInstance {
                instance_id,
                service_name: service_name.clone(),
                ip,
                port,
                metadata: inst.metadata,
                weight,
                active_conns: Default::default(),
            });
        }
        if !instances.is_empty() {
            map.entry(service_name).or_default().extend(instances);
        }
    }

    Ok((hashcode, map))
}

#[async_trait]
impl DiscoveryClient for EurekaDiscoveryClient {
    fn client_name(&self) -> &str {
        "Eureka"
    }

    fn client_id(&self) -> &str {
        &self.id
    }

    async fn dispose(&self) -> Result<()> {
        let mut handle = self.task_handle.lock().await;
        if let Some(h) = handle.take() {
            h.abort();
        }
        Ok(())
    }

    async fn get_instances(&self, service_name: &str) -> Result<Vec<ServiceInstance>> {
        let cache = self.instances_cache.load();
        let lower = service_name.to_lowercase();
        Ok(cache.get(&lower).cloned().unwrap_or_default())
    }

    async fn get_services(&self) -> Result<Vec<String>> {
        let cache = self.instances_cache.load();
        Ok(cache.keys().cloned().collect())
    }

    async fn subscribe(
        &self,
        service_name: &str,
        callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
    ) -> Result<SubscriptionToken> {
        let token = SubscriptionToken::new();
        let lower = service_name.to_lowercase();

        let initial_insts = {
            let cache = self.instances_cache.load();
            cache.get(&lower).cloned()
        };

        {
            let mut subs = self.subscribers.lock().await;
            subs.entry(lower)
                .or_default()
                .push((token, callback.clone()));
        }

        // 若已有快照实例，立刻向新订阅者发送初始状态通知
        if let Some(insts) = initial_insts {
            callback(insts);
        }

        Ok(token)
    }

    async fn unsubscribe(&self, service_name: &str, token: &SubscriptionToken) -> Result<()> {
        let lower = service_name.to_lowercase();
        let mut subs = self.subscribers.lock().await;
        if let Some(list) = subs.get_mut(&lower) {
            list.retain(|(t, _)| t != token);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_eureka_json() {
        let json_data = r#"{
            "applications": {
                "apps_hashcode": "UP_2_DOWN_0_",
                "application": [
                    {
                        "name": "USER-SERVICE",
                        "instance": [
                            {
                                "instanceId": "192.168.1.10:user-service:8080",
                                "ipAddr": "192.168.1.10",
                                "port": { "$": 8080, "@enabled": "true" },
                                "status": "UP",
                                "metadata": {
                                    "version": "1.0",
                                    "env": "gray",
                                    "weight": "150"
                                }
                            }
                        ]
                    },
                    {
                        "name": "ORDER-SERVICE",
                        "instance": [
                            {
                                "instanceId": "192.168.1.11:order-service:9090",
                                "ipAddr": "192.168.1.11",
                                "port": { "$": 9090, "@enabled": "true" },
                                "status": "DOWN",
                                "metadata": {}
                            }
                        ]
                    }
                ]
            }
        }"#;

        let (hashcode, map) = parse_eureka_json(json_data).expect("解析 Eureka JSON 应该成功");
        assert_eq!(hashcode.as_deref(), Some("UP_2_DOWN_0_"));
        assert_eq!(map.len(), 1); // ORDER-SERVICE 是 DOWN 状态，被过滤

        let user_insts = map.get("user-service").expect("应该包含 user-service");
        assert_eq!(user_insts.len(), 1);
        let inst = &user_insts[0];
        assert_eq!(inst.ip, "192.168.1.10");
        assert_eq!(inst.port, 8080);
        assert_eq!(inst.weight, 150);
        assert_eq!(inst.metadata.get("env").map(|s| s.as_str()), Some("gray"));
    }

    #[test]
    fn test_parse_eureka_single_instance_object() {
        // 测试单个 application 非数组形态的反序列化兼容性
        let json_data = r#"{
            "applications": {
                "apps_hashcode": "UP_1_DOWN_0_",
                "application": {
                    "name": "PAYMENT-SERVICE",
                    "instance": {
                        "instanceId": "192.168.1.20:payment-service:7070",
                        "ipAddr": "192.168.1.20",
                        "port": { "$": 7070, "@enabled": "true" },
                        "status": "UP",
                        "metadata": {}
                    }
                }
            }
        }"#;

        let (hashcode, map) = parse_eureka_json(json_data).expect("解析单对象形态应该成功");
        assert_eq!(hashcode.as_deref(), Some("UP_1_DOWN_0_"));
        assert_eq!(map.len(), 1);
        assert!(map.contains_key("payment-service"));
    }

    #[tokio::test]
    async fn test_subscribe_immediate_initial_callback() {
        let client = EurekaDiscoveryClient::new(
            "test-eureka".to_string(),
            vec!["http://127.0.0.1:8761/eureka".to_string()],
            0,
            None,
            None,
        )
        .await;

        // 模拟向内存快照中注入初始实例数据
        let mut mock_map = HashMap::new();
        let inst = ServiceInstance {
            instance_id: "192.168.1.50#8080#demo-service".to_string(),
            service_name: "demo-service".to_string(),
            ip: "192.168.1.50".to_string(),
            port: 8080,
            metadata: HashMap::new(),
            weight: 100,
            active_conns: Default::default(),
        };
        mock_map.insert("demo-service".to_string(), vec![inst]);
        client.instances_cache.store(Arc::new(mock_map));

        let received = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let received_clone = received.clone();

        // 建立新订阅，验证是否在 subscribe 调用的瞬间即刻拿到初始快照数据
        let _token = client
            .subscribe(
                "demo-service",
                Arc::new(move |insts| {
                    *received_clone.lock() = insts;
                }),
            )
            .await
            .unwrap();

        let insts = received.lock().clone();
        assert_eq!(insts.len(), 1);
        assert_eq!(insts[0].ip, "192.168.1.50");
    }

    #[test]
    fn test_parse_eureka_secure_port_only() {
        // 测试纯 HTTPS 实例(HTTP port 禁用,仅 securePort 开启)的解析支持
        let json_data = r#"{
            "applications": {
                "apps_hashcode": "UP_1_DOWN_0_",
                "application": {
                    "name": "SECURE-SERVICE",
                    "instance": {
                        "instanceId": "192.168.1.30:secure-service:8443",
                        "ipAddr": "192.168.1.30",
                        "port": { "$": 8080, "@enabled": "false" },
                        "securePort": { "$": 8443, "@enabled": "true" },
                        "status": "UP",
                        "metadata": {}
                    }
                }
            }
        }"#;

        let (_, map) = parse_eureka_json(json_data).expect("解析 securePort 应该成功");
        assert_eq!(map.len(), 1);
        let insts = map.get("secure-service").expect("应解析出 secure-service");
        assert_eq!(insts.len(), 1);
        assert_eq!(insts[0].port, 8443);
    }

    /// 回归:实例 metadata 含非字符串值(数字/布尔)时,整轮解析不得失败——
    /// 旧实现 `HashMap<String, String>` 严格反序列化,一个实例拖垮整个注册表视图。
    #[test]
    fn test_parse_eureka_lenient_metadata() {
        let json_data = r#"{
            "applications": {
                "apps_hashcode": "UP_1_DOWN_0_",
                "application": {
                    "name": "MIXED-SERVICE",
                    "instance": {
                        "instanceId": "192.168.1.40:mixed-service:7070",
                        "ipAddr": "192.168.1.40",
                        "port": { "$": 7070, "@enabled": "true" },
                        "status": "UP",
                        "metadata": {
                            "version": "1.0",
                            "weight": 150,
                            "canary": true,
                            "nested": { "k": "v" },
                            "list": [1, 2]
                        }
                    }
                }
            }
        }"#;

        let (_, map) = parse_eureka_json(json_data).expect("含非字符串 metadata 也应解析成功");
        let insts = map.get("mixed-service").expect("应解析出 mixed-service");
        assert_eq!(insts.len(), 1);
        let metadata = &insts[0].metadata;
        assert_eq!(metadata.get("version").map(|s| s.as_str()), Some("1.0"));
        assert_eq!(metadata.get("weight").map(|s| s.as_str()), Some("150"));
        assert_eq!(metadata.get("canary").map(|s| s.as_str()), Some("true"));
        assert!(
            !metadata.contains_key("nested") && !metadata.contains_key("list"),
            "嵌套对象/数组应被丢弃"
        );
    }

    #[test]
    fn test_parse_eureka_string_port_and_hostname_fallback() {
        // 测试字符串端口 ("$": "8080") 以及缺失 ipAddr 时自动使用 hostName 兜底
        let json_data = r#"{
            "applications": {
                "apps_hashcode": "UP_1_DOWN_0_",
                "application": {
                    "name": "PY-SERVICE",
                    "instance": {
                        "instanceId": "py-host:py-service:8080",
                        "hostName": "py-host.internal",
                        "port": { "$": "8080", "@enabled": "true" },
                        "status": "UP",
                        "metadata": {}
                    }
                }
            }
        }"#;

        let (_, map) = parse_eureka_json(json_data).expect("解析字符串端口与 hostName 应成功");
        assert_eq!(map.len(), 1);
        let insts = map.get("py-service").expect("应解析出 py-service");
        assert_eq!(insts.len(), 1);
        assert_eq!(insts[0].ip, "py-host.internal");
        assert_eq!(insts[0].port, 8080);
    }
}
