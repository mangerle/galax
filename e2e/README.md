# Galax e2e 测试工具集

本目录是网关端到端功能测试的可复用工具集。首次全流程测试见 `REPORT.md`
(85 项测试矩阵与已发现的缺陷),本文件说明如何快速复用。

## 文件清单

### 可直接复用(下次测试直接跑)

| 文件 | 用途 | 下次怎么用 |
|---|---|---|
| `upstream.py` | 上游回显服务:单端口同时提供 HTTP 回显(含 `/slow` 2s 延迟、`/status/500`、`/count`、`/large?n=`)+ WebSocket 回显(ping/pong/大帧) | `python3 upstream.py <实例名> <端口>` |
| `wsclient.py` | 最小 WebSocket 客户端(纯 stdlib),验证网关 WS 代理回显/大消息 | `python3 wsclient.py <端口> <路径> [消息]` |
| `seed_mysql.py` | 把基础测试配置灌入 MySQL 动态源:Static 发现源(svc-http 3 实例 100/200/100、svc-ws)、17 条测试路由(断言/LB/strip/order/限流/慢上游/正则/通配/参数)、全局 Header 插件、本地 MCP 服务 | `python3 seed_mysql.py`(幂等:先清空再灌入) |
| `seed_plugins.py` | 追加 11 条插件测试路由(Jwt/BasicAuth/ApiKey/Mock/Redirect/RequestId/IPRestriction/FaultInjection/BodySizeLimit/Cors/GrayRelease) | `python3 seed_plugins.py`(幂等) |
| `petstore.json` | 本地 OpenAPI 3.0 规范(MCP tools/list、tools/call 测试用,4 个操作) | 无需改动 |
| `gateway-file-test.yaml` | File 动态源测试网关静态配置(HTTP 8100 / 管理 9100,与主网关并存) | `./target/debug/galax -c e2e/gateway-file-test.yaml` |
| `gateway-dynamic-test.yaml` | 上述网关的动态配置(干净基线:file-route + svc-file + static-file) | 热更新测试时修改后用 `mv` 原子替换 |
| `genhash/` | 生成 argon2id 密码哈希(控制台账号密码重置用) | `cd genhash && cargo run --offline -- <密码>` |
| `backup_galax_20260802_114934.sql` | 测试前的 MySQL `galax` 库完整备份 | 恢复:停机后 `mysql galax < 该文件` |
| `REPORT.md` | 首轮完整测试报告(测试矩阵/缺陷/结论) | 参考 |

### 已清理(运行期自动再生的产物)

日志(`up-*.log`、`gateway-*.log`)、`__pycache__`、`genhash/target`
(43MB 构建产物,下次用 `cargo run --offline` 会重新编译)。

## 快速开始(下次完整回归)

```bash
# 1. 启动 3 个上游实例(A/B/C,端口 18081/18082/18083)
python3 e2e/upstream.py A 18081 &
python3 e2e/upstream.py B 18082 &
python3 e2e/upstream.py C 18083 &

# 2. 灌入 MySQL 动态配置(幂等,会清空并重建测试数据)
python3 e2e/seed_mysql.py
python3 e2e/seed_plugins.py

# 3. 启动主网关(MySQL 源,8000/8443/9000/9001)
./target/debug/galax &
# 可选:File 源对照网关(8100/9100)
./target/debug/galax -c e2e/gateway-file-test.yaml &

# 4. 控制台登录(测试账号 tester/Test@12345,admin 角色;
#    若库被恢复过备份导致无此账号,用 genhash 生成新哈希后 INSERT 到 users 表)
curl -X POST http://127.0.0.1:9001/api/session/login \
  -d '{"username":"tester","password":"Test@12345"}'
```

## 常用验证命令速查

```bash
# 转发 + 负载均衡分布(期望 5/5/5 或按权重)
for i in $(seq 1 15); do curl -s http://127.0.0.1:8000/rr/x \
  | python3 -c "import json,sys;print(json.load(sys.stdin)['instance'])"; done | sort | uniq -c

# 健康检查(摘除/恢复)
curl -s http://127.0.0.1:9000/health
mysql -uroot -p123456 galax -e "UPDATE services SET health_check='...' WHERE name='svc-http'; UPDATE config_meta SET version=version+1;"

# WebSocket 代理
python3 e2e/wsclient.py 8000 /ws-route hello

# MCP tools/list
curl -s -X POST http://127.0.0.1:8000/mcp-servers/petstore \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'

# MySQL 源热更新:任何变更后必须手动 bump 版本号触发轮询(~1s)
mysql -uroot -p123456 galax -e "UPDATE config_meta SET version=version+1 WHERE meta_key='global';"

# 指标
curl -s http://127.0.0.1:9000/metrics | grep '^galax_requests_total'
```

## 踩坑记录(下次避免)

1. **MySQL 源发现源热同步**:修复(95f3fa3)后同 id 发现源内容更新已即时生效;
   修改 discovery_sources 表用 `JSON_SET(config, '$."services"."<svc>"[0].port', <port>)`
   注意 JSON 路径中 key 需引号包裹。
2. **插件 args 灌库转义**:JSON 含嵌套引号时嵌入 SQL 必须转义反斜杠
   (seed_plugins.py 已内置 `sql_lit()`),否则 MySQL 吃掉 `\"` 导致库中
   非法 JSON、网关加载失败退避重试。
3. **HTTP 头顺序敏感缺陷**:BasicAuth/Jwt/ApiKey 的头剥离曾触发 pingora
   断言 panic(3f67e32 已修);回归验证时务必用 `curl -u`(Authorization
   在请求头中间),不要只用 `-H` 手动追加(头在末尾会掩盖问题)。
4. **裸 `/**` 路径**:曾产出 `//{*path}`(9b027f9 已修);catch-all 测试
   路由用 `/**` 即可,命中后记得删除(它会吞掉所有未匹配路径)。
5. **File 配置热更新**:用 `mv` 原子替换文件(watcher 建议),不要原地覆写。
6. **进程清理**:杀网关用 `pgrep -x galax | xargs -r kill`;不要用
   `pkill -f "target/debug/galax"`——命令自身含该字符串会被匹配误杀。
