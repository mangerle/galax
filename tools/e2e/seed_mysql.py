#!/usr/bin/env python3
"""将 e2e 测试配置灌入 MySQL 动态配置源(galax 库)。

用法:python3 seed_mysql.py
先清空全部配置表,再写入:静态发现源(svc-http 3 实例 / svc-ws 1 实例)、
全局插件、一组覆盖各断言维度的路由、MCP 本地 OpenAPI 服务。
"""
import json
import os
import subprocess
import sys

MYSQL = ["mysql", "-uroot", "-p123456", "galax", "-e"]

INSTANCES = {
    "svc-http": [
        {"ip": "127.0.0.1", "port": 18081, "weight": 100},
        {"ip": "127.0.0.1", "port": 18082, "weight": 200},
        {"ip": "127.0.0.1", "port": 18083, "weight": 100},
    ],
    "svc-ws": [
        {"ip": "127.0.0.1", "port": 18081, "weight": 100},
    ],
}

# 服务级 LB 策略(后续测试通过改表热切换)
SERVICES = {
    "svc-http": "round_robin",
    "svc-ws": "round_robin",
}

GLOBAL_PLUGINS = [
    {"name": "Header", "order": -100, "args": {"rules": [
        {"action": "add", "target": "response", "name": "X-Gateway", "value": "Galax-E2E"},
    ]}},
]

ROUTES = [
    # 1. 基础转发 + 负载均衡(round_robin 分布测试)
    {"id": "r-rr", "uri": "lb://svc-http", "order": 0,
     "predicates": {"path": ["/rr/**"]}},
    # 2. Method 断言:仅 GET
    {"id": "r-method", "uri": "lb://svc-http", "order": 0,
     "predicates": {"path": ["/method/**"], "method": ["GET"]}},
    # 3. Header 断言:X-Version 前缀 v2
    {"id": "r-header", "uri": "lb://svc-http", "order": 0,
     "predicates": {"path": ["/header/**"], "header": {"X-Version": {"match": "prefix", "value": "v2"}}}},
    # 4. Query 断言:env 精确 gray
    {"id": "r-query", "uri": "lb://svc-http", "order": 0,
     "predicates": {"path": ["/query/**"], "query": {"env": {"match": "exact", "value": "gray"}}}},
    # 5. Host 断言:test.galax.local(路由必须有 path 断言)
    {"id": "r-host", "uri": "lb://svc-http", "order": 0,
     "predicates": {"path": ["/h/**"], "host": ["test.galax.local"]}},
    # 6. strip_prefix:裁剪 1 级前缀
    {"id": "r-strip", "uri": "lb://svc-http", "order": 0,
     "predicates": {"path": ["/strip/**"]}, "strip_prefix": 1},
    # 7/8. order 优先级:/order/** 两条路由,低 order 优先
    {"id": "r-order-lo", "uri": "http://127.0.0.1:18083", "order": 10,
     "predicates": {"path": ["/order/**"]}},
    {"id": "r-order-hi", "uri": "lb://svc-http", "order": -10,
     "predicates": {"path": ["/order/**"]}},
    # 9. 直连(非 LB)上游
    {"id": "r-direct", "uri": "http://127.0.0.1:18083", "order": 0,
     "predicates": {"path": ["/direct/**"]}},
    # 10. WebSocket 路由
    {"id": "r-ws", "uri": "lb:ws://svc-ws", "order": 0,
     "predicates": {"path": ["/ws-route"]}},
    # 11. WebSocket + 路由级超时
    {"id": "r-ws-t", "uri": "lb:ws://svc-ws", "order": 0,
     "predicates": {"path": ["/ws-t-route"]},
     "timeout": {"connect": 5, "read": 60, "write": 60}},
    # 12. 限流:令牌桶 capacity 5 / refill 10,路由总量限流
    {"id": "r-rl", "uri": "lb://svc-http", "order": 0,
     "predicates": {"path": ["/rl/**"]},
     "plugins": [{"name": "RateLimit", "order": 0, "args": {
         "algorithm": {"type": "TokenBucket", "capacity": 5, "refill_rate": 10},
     }}]},
    # 13. 限流按 IP
    {"id": "r-rl-ip", "uri": "lb://svc-http", "order": 0,
     "predicates": {"path": ["/rl-ip/**"]},
     "plugins": [{"name": "RateLimit", "order": 0, "args": {
         "algorithm": {"type": "SlidingWindow", "window_ms": 5000, "max_requests": 3},
         "key": {"type": "Ip", "trust_x_forwarded_for": False},
     }}]},
    # 14. 慢上游 + 路由级超时(read 1s,上游 sleep 2s → 应 504)
    {"id": "r-slow", "uri": "http://127.0.0.1:18081", "order": 0,
     "predicates": {"path": ["/slow-route/**"]},
     "timeout": {"connect": 1, "read": 1, "write": 1}},
    # 15. 正则断言:X-Env 必须匹配 ^(prod|staging)$
    {"id": "r-regex", "uri": "lb://svc-http", "order": 0,
     "predicates": {"path": ["/regex/**"],
                    "header": {"X-Env": {"match": "regex", "value": "^(prod|staging)$"}}}},
    # 16. 单段通配:仅匹配单段路径
    {"id": "r-glob", "uri": "lb://svc-http", "order": 0,
     "predicates": {"path": ["/glob/*"]}},
    # 17. 参数路径
    {"id": "r-param", "uri": "lb://svc-http", "order": 0,
     "predicates": {"path": ["/user/{id}/info"]}},
]

MCP_SERVICES = [
    {"id": "petstore", "enabled": 1,
     "openapi_type": "local",
     "openapi_path": os.path.join(os.path.dirname(os.path.abspath(__file__)), "petstore.json"),
     "upstream": "lb://svc-http"},
]


def q(conn, sql):
    r = subprocess.run(conn + [sql], capture_output=True, text=True)
    if r.returncode != 0:
        print(f"SQL ERROR: {r.stderr}")
        sys.exit(1)


def esc(v):
    return json.dumps(v, ensure_ascii=False)


def main():
    conn = MYSQL[:]
    q(conn, "SET FOREIGN_KEY_CHECKS=0")
    for t in ["routes", "global_plugins", "services", "discovery_sources",
              "mcp_services", "mcp_global_plugins", "certificates", "domains"]:
        q(conn, f"DELETE FROM {t}")

    # 发现源:Static,三个服务实例
    disc = {"type": "Static", "id": "static-test",
            "services": {k: v for k, v in INSTANCES.items()}}
    q(conn, f"INSERT INTO discovery_sources (id, type, config) VALUES "
            f"('static-test', 'Static', '{esc(disc)}')")

    # 服务级 LB 策略
    for name, policy in SERVICES.items():
        q(conn, f"INSERT INTO services (name, lb_policy, protocol, tls) VALUES "
                f"('{name}', '{policy}', 'http', 0)")

    # 全局插件
    for i, p in enumerate(GLOBAL_PLUGINS):
        q(conn, f"INSERT INTO global_plugins (name, args, `order`) VALUES "
                f"('{p['name']}', '{esc(p['args'])}', {p['order']})")

    # 路由
    for r in ROUTES:
        pred = esc(r.get("predicates", {}))
        plugins = esc(r.get("plugins", []))
        strip_prefix = r.get("strip_prefix", "NULL")
        if strip_prefix is not None:
            strip_prefix = str(strip_prefix)
        timeout = r.get("timeout")
        timeout_sql = f"'{esc(timeout)}'" if timeout else "NULL"
        q(conn, f"INSERT INTO routes (id, uri, `order`, strip_prefix, predicates, plugins, timeout) "
                f"VALUES ('{r['id']}', '{r['uri']}', {r['order']}, {strip_prefix}, "
                f"'{pred}', '{plugins}', {timeout_sql})")

    # MCP 服务
    for m in MCP_SERVICES:
        q(conn, f"INSERT INTO mcp_services (id, enabled, upstream, openapi_type, openapi_path, "
                f"openapi_include, openapi_exclude) "
                f"VALUES ('{m['id']}', {m['enabled']}, '{m['upstream']}', "
                f"'{m['openapi_type']}', '{m['openapi_path']}', '[]', '[]')")

    # 版本号 +1 触发热更新
    q(conn, "UPDATE config_meta SET version = version + 1 WHERE meta_key = 'global'")
    print("seed OK")


if __name__ == "__main__":
    main()
