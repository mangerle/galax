-- ============================================================
-- Galax 动态配置 MySQL 初始化脚本(设计文档 docs/config_store_design.md §7.1)
--
-- 适用版本:MySQL 5.7+(避免 8.0+ 特有语法:窗口函数 / CTE / 函数索引等)。
-- 使用方式:由用户在目标数据库上手动执行,例如:
--     mysql -h127.0.0.1 -uroot -p galax < docs/sql/mysql.sql
--
-- 全部语句幂等(CREATE TABLE IF NOT EXISTS + INSERT IGNORE),可重复执行。
-- 网关启动连接 MySQL 配置源时会校验 config_meta 与 mcp_global 的种子行,
-- 缺失则 fail-fast 并提示执行本脚本,不会自动建表。
--
-- ⚠️ 存量库升级:本脚本对已存在的表不生效。从旧版本升级(如启动报
--    1054 Unknown column)请执行配套迁移脚本 docs/sql/mysql-migration.sql,
--    按列存在性幂等补齐新列/约束。
-- ============================================================

-- ------------------------------------------------------------
-- 配置元信息(全局版本号 + 全量写串行化行锁)
-- config_meta.meta_key='global' 行是全量写 modify_all 的 FOR UPDATE 行锁锚点,
-- 行级 CRUD 也通过 UPDATE 该行与全量写互相串行化。
-- ------------------------------------------------------------
CREATE TABLE IF NOT EXISTS config_meta (
    meta_key    VARCHAR(64)  NOT NULL PRIMARY KEY,
    version     BIGINT       NOT NULL DEFAULT 0,
    updated_at  DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

INSERT IGNORE INTO config_meta (meta_key, version) VALUES ('global', 0);

-- ------------------------------------------------------------
-- 路由
-- JSON 嵌套结构(predicates/plugins/timeout)用 TEXT 列存储,应用层序列化。
-- ------------------------------------------------------------
CREATE TABLE IF NOT EXISTS routes (
    id           VARCHAR(255) NOT NULL PRIMARY KEY COMMENT '路由业务 id',
    uri          TEXT         NOT NULL,
    `order`      INT          NOT NULL DEFAULT 0 COMMENT '匹配优先级: 数值越小越优先',
    predicates   TEXT         NOT NULL COMMENT 'JSON: Path/Header/Method 等断言',
    plugins      TEXT         NOT NULL COMMENT 'JSON 数组: 路由级插件列表',
    strip_prefix INT                   DEFAULT NULL,
    strip_index  INT                   DEFAULT NULL,
    timeout      TEXT                  DEFAULT NULL COMMENT 'JSON: {connect, read, write, idle}',
    position     INT          NOT NULL DEFAULT 0 COMMENT '配置列表序(全量写按此写入,读取按此排序):等 order 路由的匹配优先级 tie-break 与 File 后端保序一致',
    version      BIGINT       NOT NULL DEFAULT 0,
    created_at   DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at   DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

-- ------------------------------------------------------------
-- 全局插件
-- ------------------------------------------------------------
CREATE TABLE IF NOT EXISTS global_plugins (
    name       VARCHAR(128) NOT NULL PRIMARY KEY,
    args       TEXT                  DEFAULT NULL COMMENT 'JSON: 插件参数',
    `order`    INT          NOT NULL DEFAULT 0,
    created_at DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

-- ------------------------------------------------------------
-- 服务配置
-- ------------------------------------------------------------
CREATE TABLE IF NOT EXISTS services (
    name         VARCHAR(255) NOT NULL PRIMARY KEY,
    lb_policy    VARCHAR(64)  NOT NULL DEFAULT 'round_robin',
    protocol     VARCHAR(32)  NOT NULL DEFAULT 'http' COMMENT 'http / h2 / websocket',
    tls          TINYINT(1)   NOT NULL DEFAULT 0,
    health_check TEXT                  DEFAULT NULL COMMENT 'JSON: {type, path, interval_secs, ...}',
    timeout      TEXT                  DEFAULT NULL COMMENT 'JSON: 超时配置',
    version      BIGINT       NOT NULL DEFAULT 0,
    created_at   DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at   DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

-- ------------------------------------------------------------
-- 证书
-- ------------------------------------------------------------
CREATE TABLE IF NOT EXISTS certificates (
    id         VARCHAR(255) NOT NULL PRIMARY KEY,
    cert       TEXT         NOT NULL COMMENT 'PEM 内容或路径',
    `key`      TEXT         NOT NULL COMMENT '私钥 PEM 内容或路径',
    created_at DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

-- ------------------------------------------------------------
-- 域名
-- certificate_id 外键 ON DELETE RESTRICT:与 File 后端全量校验语义统一,
-- 有域名引用证书时拒绝删除证书,store 层将外键违例映射为友好错误。
-- ------------------------------------------------------------
CREATE TABLE IF NOT EXISTS domains (
    host           VARCHAR(255) NOT NULL PRIMARY KEY,
    certificate_id VARCHAR(255)          DEFAULT NULL,
    https_mode     VARCHAR(16)  NOT NULL DEFAULT 'off' COMMENT 'off / on / force',
    created_at     DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at     DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
    KEY idx_cert_id (certificate_id),
    CONSTRAINT fk_domains_cert FOREIGN KEY (certificate_id) REFERENCES certificates(id) ON DELETE RESTRICT
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

-- ------------------------------------------------------------
-- MCP 全局配置(单行表,应用层保证只存在 id=1 一行)
-- ------------------------------------------------------------
CREATE TABLE IF NOT EXISTS mcp_global (
    id                    INT          NOT NULL PRIMARY KEY DEFAULT 1 COMMENT '此表只允许 id=1 一行,应用层保证',
    path_prefix           VARCHAR(255) NOT NULL DEFAULT '/mcp-servers',
    sse_endpoint_mode     VARCHAR(32)  NOT NULL DEFAULT 'merged',
    response_buffer_limit BIGINT       NOT NULL DEFAULT 16777216,
    updated_at            DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

INSERT IGNORE INTO mcp_global (id) VALUES (1);

-- ------------------------------------------------------------
-- MCP 全局插件
-- ------------------------------------------------------------
CREATE TABLE IF NOT EXISTS mcp_global_plugins (
    name       VARCHAR(128) NOT NULL PRIMARY KEY,
    args       TEXT                  DEFAULT NULL COMMENT 'JSON: 插件参数',
    `order`    INT          NOT NULL DEFAULT 0,
    created_at DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

-- ------------------------------------------------------------
-- MCP 服务
-- ------------------------------------------------------------
CREATE TABLE IF NOT EXISTS mcp_services (
    id              VARCHAR(255) NOT NULL PRIMARY KEY,
    enabled         TINYINT(1)   NOT NULL DEFAULT 1,
    description     TEXT                  DEFAULT NULL,
    base_path       VARCHAR(255)          DEFAULT NULL,
    upstream        VARCHAR(255)          DEFAULT NULL,
    openapi_type    VARCHAR(16)  NOT NULL COMMENT 'local / remote / inline',
    openapi_path    TEXT                  DEFAULT NULL COMMENT 'type=local 时的文件路径',
    openapi_url     TEXT                  DEFAULT NULL COMMENT 'type=remote 时的 URL',
    openapi_content TEXT                  DEFAULT NULL COMMENT 'type=inline 时的 OpenAPI JSON 内容',
    openapi_refresh INT          NOT NULL DEFAULT 300 COMMENT '远程拉取间隔(秒)',
    openapi_include TEXT         NOT NULL COMMENT 'JSON 数组: 白名单 operationId',
    openapi_exclude TEXT         NOT NULL COMMENT 'JSON 数组: 黑名单 operationId',
    version         BIGINT       NOT NULL DEFAULT 0,
    created_at      DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at      DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

-- 服务发现源(静态/Nacos),运行期可从控制台增删改,热生效。
-- config 列存完整 DiscoveryConfig 序列化(含 type tag),type 列冗余便于查询展示。
CREATE TABLE IF NOT EXISTS discovery_sources (
    id          VARCHAR(128) NOT NULL PRIMARY KEY,
    type        VARCHAR(16)  NOT NULL COMMENT 'Static / Nacos',
    config      JSON         NOT NULL COMMENT '完整 DiscoveryConfig 序列化(含 id/type/services 或 server_addr 等)',
    version     BIGINT       NOT NULL DEFAULT 0,
    created_at  DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at  DATETIME     NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

-- ------------------------------------------------------------
-- 控制台用户
-- password_hash 存 argon2id PHC 编码字符串(含 per-user salt),非明文。
-- users 表为空表示控制台未初始化,首次通过 /api/setup/init 设置管理员密码。
-- 详见 docs/console_auth_design.md。
-- ------------------------------------------------------------
CREATE TABLE IF NOT EXISTS users (
    username      VARCHAR(32)  NOT NULL PRIMARY KEY COLLATE utf8mb4_bin COMMENT '与 File 后端一致,精确匹配;重名拒绝在应用层做大小写不敏感预检',
    role          VARCHAR(16)  NOT NULL COMMENT 'admin / user',
    password_hash VARCHAR(255) NOT NULL COMMENT 'argon2id PHC 编码字符串(含 salt)',
    created_at    BIGINT       NOT NULL,
    updated_at    BIGINT       NOT NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
