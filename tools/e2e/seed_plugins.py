#!/usr/bin/env python3
"""追加插件测试路由到 MySQL 动态配置。"""
import json
import subprocess
import sys

MYSQL = ["mysql", "-uroot", "-p123456", "galax", "-e"]

PLUGIN_ROUTES = [
    # RequestId:响应回传 X-Request-Id
    {"id": "r-pl-reqid", "uri": "lb://svc-http", "predicates": {"path": ["/pl/reqid/**"]},
     "plugins": [{"name": "RequestId", "order": 0, "args": {"header_name": "X-Request-Id"}}]},
    # Mock:直接返回 mock 响应,不打上游
    {"id": "r-pl-mock", "uri": "lb://svc-http", "predicates": {"path": ["/pl/mock/**"]},
     "plugins": [{"name": "Mock", "order": 0, "args": {"status": 200, "body": "{\"mock\": true}", "content_type": "application/json"}}]},
    # Redirect:302 跳转
    {"id": "r-pl-redirect", "uri": "lb://svc-http", "predicates": {"path": ["/pl/redirect/**"]},
     "plugins": [{"name": "Redirect", "order": 0, "args": {"status": 302, "location": "http://example.com/target"}}]},
    # Jwt:HS256 校验
    {"id": "r-pl-jwt", "uri": "lb://svc-http", "predicates": {"path": ["/pl/jwt/**"]},
     "plugins": [{"name": "Jwt", "order": 0, "args": {"algorithm": "HS256", "secret": "test-secret-0123456789abcdef"}}]},
    # BasicAuth
    {"id": "r-pl-basic", "uri": "lb://svc-http", "predicates": {"path": ["/pl/basic/**"]},
     "plugins": [{"name": "BasicAuth", "order": 0, "args": {"users": [{"username": "admin", "password": "secret123"}]}}]},
    # ApiKey:Header 方式
    {"id": "r-pl-apikey", "uri": "lb://svc-http", "predicates": {"path": ["/pl/apikey/**"]},
     "plugins": [{"name": "ApiKey", "order": 0, "args": {"keys": [{"key": "mykey123", "client_id": "tester"}]}}]},
    # IPRestriction:拒绝本机
    {"id": "r-pl-ip", "uri": "lb://svc-http", "predicates": {"path": ["/pl/ip/**"]},
     "plugins": [{"name": "IPRestriction", "order": 0, "args": {"deny_list": ["127.0.0.1"]}}]},
    # FaultInjection:100% abort 503
    {"id": "r-pl-fault", "uri": "lb://svc-http", "predicates": {"path": ["/pl/fault/**"]},
     "plugins": [{"name": "FaultInjection", "order": 0, "args": {"abort": {"percentage": 100.0, "status": 503, "body": "{\"chaos\": true}"}}}]},
    # BodySizeLimit:请求体上限 100 字节
    {"id": "r-pl-body", "uri": "lb://svc-http", "predicates": {"path": ["/pl/body/**"]},
     "plugins": [{"name": "BodySizeLimit", "order": 0, "args": {"max_request_size": 100}}]},
    # Cors:允许 *
    {"id": "r-pl-cors", "uri": "lb://svc-http", "predicates": {"path": ["/pl/cors/**"]},
     "plugins": [{"name": "Cors", "order": 0, "args": {"allow_origins": ["*"], "allow_methods": ["GET", "POST"], "allow_headers": ["Content-Type"]}}]},
    # GrayRelease:按 X-Gray 头匹配实例 metadata.canary
    {"id": "r-pl-gray", "uri": "lb://svc-http", "predicates": {"path": ["/pl/gray/**"]},
     "plugins": [{"name": "GrayRelease", "order": 0, "args": {"header_name": "X-Gray", "meta_key": "canary"}}]},
]


def q(conn, sql):
    r = subprocess.run(conn + [sql], capture_output=True, text=True)
    if r.returncode != 0:
        print(f"SQL ERROR: {r.stderr}")
        sys.exit(1)


def sql_lit(v):
    """嵌入 MySQL 单引号字面量的字符串:转义反斜杠与单引号。"""
    return v.replace("\\", "\\\\").replace("'", "\\'")


def main():
    conn = MYSQL[:]
    for r in PLUGIN_ROUTES:
        pred = json.dumps(r["predicates"], ensure_ascii=False)
        plugins = json.dumps(r["plugins"], ensure_ascii=False)
        q(conn, f"INSERT INTO routes (id, uri, `order`, predicates, plugins) "
                f"VALUES ('{sql_lit(r['id'])}', '{sql_lit(r['uri'])}', 0, "
                f"'{sql_lit(pred)}', '{sql_lit(plugins)}')")
    q(conn, "UPDATE config_meta SET version = version + 1 WHERE meta_key = 'global'")
    print(f"seeded {len(PLUGIN_ROUTES)} plugin routes")


if __name__ == "__main__":
    main()
