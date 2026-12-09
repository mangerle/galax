//! 端到端集成测试:验证新配置仓库(`ConfigStore`)的全实体 CRUD ->
//! 热更新重构 -> 服务转发链路重建 -> 配置生效 全链路。
//!
//! 测试思路(参考 `bench/` 压测的转发能力):
//! 1. 在测试进程内启动两个 echo 上游(返回可辨识 body,`/sick` 直接断开连接供健康检查标记不健康);
//! 2. 以子进程拉起 galax 网关(静态启动配置指向临时目录,动态配置走 File 后端);
//! 3. 测试侧持**同一** `FileConfigStore`(指向同一动态配置文件)做全实体 CRUD,
//!    写操作经 `modify_all` 原子落盘后,网关侧 watcher 在 300ms 内 diff 产事件、
//!    `ConfigStoreService` 收到事件 `load_config` + `apply_dynamic` 全量重建;
//! 4. 用极简 HTTP/1.1 客户端向网关发请求,验证转发行为随配置热更新而变化。
//!
//! 覆盖 `DynamicConfig` 全部六类实体:路由 / 全局插件 / 服务配置 / 证书 / 域名 / MCP 服务。
//! 每类逐项验证 **新增 / 修改 / 删除**,并按实体特性选择可观测的「配置生效」断言:
//! - 路由:转发 200/404 + `/health` route_count;
//! - 全局插件:转发响应头变化;
//! - 服务配置:健康检查 path 切换驱动实例健康/不健康 -> 转发 200/503;
//! - 证书 / 域名:HTTP 模式下不直接影响转发,验证 CRUD 持久化 + 重建不失败(rebuild_failures
//!   不增,即 `apply_dynamic` 成功重建 state,证书被 `TlsCertificateManager` 成功加载)+
//!   核心 HTTP 转发链路维持;
//! - MCP 服务:CRUD 持久化 + route_count 随 catch-all 路由展开增减 + 重建不失败。
//!
//! 运行:`cargo test -p galax --test config_hot_reload_forward -- --nocapture --test-threads=1`

#[path = "config_hot_reload_forward/support.rs"]
mod support;
