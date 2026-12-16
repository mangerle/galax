-- Galax 管理端（控制台）独立数据库建表脚本。
-- 与动态配置中心数据库完全分离：建议使用独立 schema 与独立账号。
-- 执行一次即可（幂等）；要求 MySQL 5.7+ / 8.0+（InnoDB）。

CREATE TABLE IF NOT EXISTS console_meta (
    meta_key   VARCHAR(64)  NOT NULL PRIMARY KEY,
    meta_value VARCHAR(255) NOT NULL DEFAULT ''
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin COMMENT='管理端内部元数据与初始化锁';

INSERT IGNORE INTO console_meta (meta_key, meta_value) VALUES ('bootstrap', '');

CREATE TABLE IF NOT EXISTS console_users (
    username       VARCHAR(64)  NOT NULL PRIMARY KEY,
    username_lower VARCHAR(64)  NOT NULL,
    role           VARCHAR(16)  NOT NULL,
    password_hash  VARCHAR(255) NOT NULL,
    token_version  BIGINT       NOT NULL DEFAULT 1,
    created_at     BIGINT       NOT NULL,
    updated_at     BIGINT       NOT NULL,
    UNIQUE KEY uk_console_users_username_lower (username_lower)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin COMMENT='控制台用户账号';

CREATE TABLE IF NOT EXISTS console_audit_logs (
    id             BIGINT       NOT NULL AUTO_INCREMENT PRIMARY KEY,
    username       VARCHAR(64)  NOT NULL,
    username_lower VARCHAR(64)  NOT NULL DEFAULT '',
    action         VARCHAR(128) NOT NULL,
    method         VARCHAR(16)  NOT NULL,
    path           VARCHAR(255) NOT NULL,
    status_code    INT          NOT NULL,
    detail         VARCHAR(512) NOT NULL DEFAULT '',
    created_at     BIGINT       NOT NULL,
    KEY idx_console_audit_created_at (created_at),
    KEY idx_console_audit_username_lower_id (username_lower, id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin COMMENT='管理端操作审计日志';

CREATE TABLE IF NOT EXISTS console_login_failures (
    id          BIGINT       NOT NULL AUTO_INCREMENT PRIMARY KEY,
    limit_key   VARCHAR(255) NOT NULL,
    occurred_at BIGINT       NOT NULL,
    KEY idx_console_login_key_time (limit_key, occurred_at),
    KEY idx_console_login_time (occurred_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin COMMENT='共享登录失败限流记录';

CREATE TABLE IF NOT EXISTS console_nodes (
    node_id           VARCHAR(128)  NOT NULL PRIMARY KEY,
    api_url           VARCHAR(512)  NOT NULL,
    version           VARCHAR(64)   NOT NULL DEFAULT '',
    started_at        BIGINT        NOT NULL DEFAULT 0,
    last_heartbeat_at BIGINT        NOT NULL,
    metadata          VARCHAR(1024) NOT NULL DEFAULT '',
    KEY idx_console_nodes_heartbeat (last_heartbeat_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin COMMENT='网关节点注册与心跳';
