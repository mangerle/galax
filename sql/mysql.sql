-- Galax 网关 MySQL 动态配置仓库建表脚本（版本化快照表）。
-- 执行一次即可（幂等）；字符集 utf8mb4。
-- 要求 MySQL 5.7+ 或 8.0+（InnoDB 引擎，支持行级排他锁与 LONGTEXT）。

CREATE TABLE IF NOT EXISTS config_snapshots (
    config_key VARCHAR(64) NOT NULL PRIMARY KEY COMMENT '配置作用域键（默认 global）',
    version    BIGINT      NOT NULL DEFAULT 1 COMMENT '单调递增配置版本号',
    content    LONGTEXT    NOT NULL COMMENT '完整 DynamicConfig JSON 快照',
    updated_at TIMESTAMP   NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP COMMENT '最近更新时间'
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COMMENT='网关动态配置版本化快照表';
