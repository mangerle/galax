# Galax E2E 测试状态

## 当前状态

- 最近一次完整人工 E2E 报告已归档为 [REPORT-2026-08-02.md](REPORT-2026-08-02.md)。
- 该历史报告针对旧提交与旧模块结构，其中的缺陷定位和通过项均不代表当前代码状态。
- 当前 CI 自动门禁包含前端构建、格式检查、Clippy、全目标编译和工作区测试；需要 MySQL、Nacos、外部上游和浏览器工具链的完整 E2E 尚未接入 CI。

## 重新执行完整 E2E 的前置条件

1. 准备 MySQL 8、可选 Nacos、Echo/HTTP/WebSocket 上游和 TLS 测试证书。
2. 使用当前 `gateway.yaml` 与 `gateway-dynamic.yaml` 重新生成独立测试数据，不复用历史数据库备份。
3. 执行 `e2e/README.md` 中的初始化与验证流程。
4. 新报告必须记录被测提交、构建类型、依赖服务版本、完整命令、通过率和失败日志。
5. 报告完成后替换本文件，并将上一版按日期归档。

## 当前自动验证基线

- `cargo fmt --all -- --check`
- `cargo clippy --all-targets -- -D warnings`
- `cargo check --all-targets`
- `cargo test --workspace`
- 属性测试覆盖路径规范化与路由 catch-all 匹配
- Criterion 基准覆盖 1000 路由匹配、64 节点轮询与一致性哈希选点
