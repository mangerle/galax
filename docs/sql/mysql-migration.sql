-- ============================================================
-- Galax MySQL 配置库「存量升级」迁移脚本(幂等,可重复执行)
-- ============================================================
-- 说明:
--   docs/sql/mysql.sql 是全新部署的建表脚本(CREATE TABLE IF NOT EXISTS,
--   对已存在的表不生效);从旧版本升级时,新代码引用的列/约束不会自动出现,
--   启动会报 1054 (Unknown column)。本脚本按列存在性判断逐项补齐,
--   重复执行安全。
--
-- 用法: mysql -u root -p galax < docs/sql/mysql-migration.sql
--       (需在 galax 库所在连接中执行;DATABASE() 取当前库)

-- ------------------------------------------------------------
-- 1. routes.order:路由匹配优先级(2026-07,修复 MySQL 后端 order 静默丢失)
-- ------------------------------------------------------------
SET @col_exists := (
    SELECT COUNT(*) FROM INFORMATION_SCHEMA.COLUMNS
    WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'routes' AND COLUMN_NAME = 'order'
);
SET @ddl := IF(@col_exists = 0,
    'ALTER TABLE routes ADD COLUMN `order` INT NOT NULL DEFAULT 0 COMMENT ''匹配优先级: 数值越小越优先'' AFTER uri',
    'SELECT 1');
PREPARE stmt FROM @ddl; EXECUTE stmt; DEALLOCATE PREPARE stmt;

-- ------------------------------------------------------------
-- 2. mcp_services.openapi_content:内联 OpenAPI 内容(type=inline)
-- ------------------------------------------------------------
SET @col_exists := (
    SELECT COUNT(*) FROM INFORMATION_SCHEMA.COLUMNS
    WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'mcp_services' AND COLUMN_NAME = 'openapi_content'
);
SET @ddl := IF(@col_exists = 0,
    'ALTER TABLE mcp_services ADD COLUMN openapi_content TEXT DEFAULT NULL COMMENT ''type=inline 时的 OpenAPI JSON 内容'' AFTER openapi_url',
    'SELECT 1');
PREPARE stmt FROM @ddl; EXECUTE stmt; DEALLOCATE PREPARE stmt;

-- ------------------------------------------------------------
-- 3. users.username 排序规则:utf8mb4_general_ci -> utf8mb4_bin
--    (与 File 后端精确匹配一致,重名拒绝由应用层做大小写不敏感预检)
--    仅当仍为 general_ci 时变更;已是 bin 则跳过。
-- ------------------------------------------------------------
SET @coll_exists := (
    SELECT COUNT(*) FROM INFORMATION_SCHEMA.COLUMNS
    WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'users'
      AND COLUMN_NAME = 'username' AND COLLATION_NAME = 'utf8mb4_general_ci'
);
SET @ddl := IF(@coll_exists > 0,
    'ALTER TABLE users MODIFY username VARCHAR(32) NOT NULL PRIMARY KEY COLLATE utf8mb4_bin COMMENT ''与 File 后端一致,精确匹配''',
    'SELECT 1');
PREPARE stmt FROM @ddl; EXECUTE stmt; DEALLOCATE PREPARE stmt;

-- ------------------------------------------------------------
-- 4. routes.position:配置列表序(等 order 路由的匹配优先级 tie-break)。
--    旧版本按 (created_at, id) 排序,新插入行获得新 created_at,重载后
--    列表顺序与配置列表序不一致,等 order 路由优先级被静默改写。
--    新增列后按既有 created_at 回填,保持存量顺序;此后全量写按配置列表
--    序写入 position,行级新增路由追加到末尾(MAX(position)+1)。
-- ------------------------------------------------------------
SET @col_exists := (
    SELECT COUNT(*) FROM INFORMATION_SCHEMA.COLUMNS
    WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'routes' AND COLUMN_NAME = 'position'
);
SET @ddl := IF(@col_exists = 0,
    'ALTER TABLE routes ADD COLUMN position INT NOT NULL DEFAULT 0 COMMENT ''配置列表序: 等 order 路由匹配优先级 tie-break'' AFTER timeout',
    'SELECT 1');
PREPARE stmt FROM @ddl; EXECUTE stmt; DEALLOCATE PREPARE stmt;
-- 存量回填按 (created_at, id) 顺序编号(5.7 无窗口函数,用会话变量;
-- ORDER BY 在 UPDATE 中仅作用于变量递增顺序,不影响行的选择)
SET @backfill := IF(@col_exists = 0,
    'SET @pos := -1',
    'SELECT 1');
PREPARE stmt FROM @backfill; EXECUTE stmt; DEALLOCATE PREPARE stmt;
SET @backfill := IF(@col_exists = 0,
    'UPDATE routes SET position = (@pos := @pos + 1) ORDER BY created_at, id',
    'SELECT 1');
PREPARE stmt FROM @backfill; EXECUTE stmt; DEALLOCATE PREPARE stmt;

-- ------------------------------------------------------------
-- 5. 存量数据修正:MySQL 模式下旧数据中路由 order 恒为 0,
--    如需保留 File 后端原有的优先级,请在迁移前手动导出比对。
-- ------------------------------------------------------------
