-- MySQL dump 10.13  Distrib 8.4.10, for Linux (x86_64)
--
-- Host: localhost    Database: galax
-- ------------------------------------------------------
-- Server version	8.4.10-0ubuntu0.26.04.1

/*!40101 SET @OLD_CHARACTER_SET_CLIENT=@@CHARACTER_SET_CLIENT */;
/*!40101 SET @OLD_CHARACTER_SET_RESULTS=@@CHARACTER_SET_RESULTS */;
/*!40101 SET @OLD_COLLATION_CONNECTION=@@COLLATION_CONNECTION */;
/*!50503 SET NAMES utf8mb4 */;
/*!40103 SET @OLD_TIME_ZONE=@@TIME_ZONE */;
/*!40103 SET TIME_ZONE='+00:00' */;
/*!40014 SET @OLD_UNIQUE_CHECKS=@@UNIQUE_CHECKS, UNIQUE_CHECKS=0 */;
/*!40014 SET @OLD_FOREIGN_KEY_CHECKS=@@FOREIGN_KEY_CHECKS, FOREIGN_KEY_CHECKS=0 */;
/*!40101 SET @OLD_SQL_MODE=@@SQL_MODE, SQL_MODE='NO_AUTO_VALUE_ON_ZERO' */;
/*!40111 SET @OLD_SQL_NOTES=@@SQL_NOTES, SQL_NOTES=0 */;

--
-- Table structure for table `certificates`
--

DROP TABLE IF EXISTS `certificates`;
/*!40101 SET @saved_cs_client     = @@character_set_client */;
/*!50503 SET character_set_client = utf8mb4 */;
CREATE TABLE `certificates` (
  `id` varchar(255) NOT NULL,
  `cert` text NOT NULL COMMENT 'PEM 内容或路径',
  `key` text NOT NULL COMMENT '私钥 PEM 内容或路径',
  `created_at` datetime NOT NULL DEFAULT CURRENT_TIMESTAMP,
  `updated_at` datetime NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;
/*!40101 SET character_set_client = @saved_cs_client */;

--
-- Dumping data for table `certificates`
--

LOCK TABLES `certificates` WRITE;
/*!40000 ALTER TABLE `certificates` DISABLE KEYS */;
/*!40000 ALTER TABLE `certificates` ENABLE KEYS */;
UNLOCK TABLES;

--
-- Table structure for table `config_meta`
--

DROP TABLE IF EXISTS `config_meta`;
/*!40101 SET @saved_cs_client     = @@character_set_client */;
/*!50503 SET character_set_client = utf8mb4 */;
CREATE TABLE `config_meta` (
  `meta_key` varchar(64) NOT NULL,
  `version` bigint NOT NULL DEFAULT '0',
  `updated_at` datetime NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
  PRIMARY KEY (`meta_key`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;
/*!40101 SET character_set_client = @saved_cs_client */;

--
-- Dumping data for table `config_meta`
--

LOCK TABLES `config_meta` WRITE;
/*!40000 ALTER TABLE `config_meta` DISABLE KEYS */;
INSERT INTO `config_meta` VALUES ('global',38,'2026-08-02 03:43:30');
/*!40000 ALTER TABLE `config_meta` ENABLE KEYS */;
UNLOCK TABLES;

--
-- Table structure for table `discovery_sources`
--

DROP TABLE IF EXISTS `discovery_sources`;
/*!40101 SET @saved_cs_client     = @@character_set_client */;
/*!50503 SET character_set_client = utf8mb4 */;
CREATE TABLE `discovery_sources` (
  `id` varchar(128) NOT NULL,
  `type` varchar(16) NOT NULL COMMENT 'Static / Nacos',
  `config` json NOT NULL COMMENT '完整 DiscoveryConfig 序列化(含 id/type/services 或 server_addr 等)',
  `version` bigint NOT NULL DEFAULT '0',
  `created_at` datetime NOT NULL DEFAULT CURRENT_TIMESTAMP,
  `updated_at` datetime NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;
/*!40101 SET character_set_client = @saved_cs_client */;

--
-- Dumping data for table `discovery_sources`
--

LOCK TABLES `discovery_sources` WRITE;
/*!40000 ALTER TABLE `discovery_sources` DISABLE KEYS */;
/*!40000 ALTER TABLE `discovery_sources` ENABLE KEYS */;
UNLOCK TABLES;

--
-- Table structure for table `domains`
--

DROP TABLE IF EXISTS `domains`;
/*!40101 SET @saved_cs_client     = @@character_set_client */;
/*!50503 SET character_set_client = utf8mb4 */;
CREATE TABLE `domains` (
  `host` varchar(255) NOT NULL,
  `certificate_id` varchar(255) DEFAULT NULL,
  `https_mode` varchar(16) NOT NULL DEFAULT 'off' COMMENT 'off / on / force',
  `created_at` datetime NOT NULL DEFAULT CURRENT_TIMESTAMP,
  `updated_at` datetime NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
  PRIMARY KEY (`host`),
  KEY `idx_cert_id` (`certificate_id`),
  CONSTRAINT `fk_domains_cert` FOREIGN KEY (`certificate_id`) REFERENCES `certificates` (`id`) ON DELETE RESTRICT
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;
/*!40101 SET character_set_client = @saved_cs_client */;

--
-- Dumping data for table `domains`
--

LOCK TABLES `domains` WRITE;
/*!40000 ALTER TABLE `domains` DISABLE KEYS */;
INSERT INTO `domains` VALUES ('www.baidu.com',NULL,'off','2026-08-02 03:43:30','2026-08-02 03:43:30');
/*!40000 ALTER TABLE `domains` ENABLE KEYS */;
UNLOCK TABLES;

--
-- Table structure for table `global_plugins`
--

DROP TABLE IF EXISTS `global_plugins`;
/*!40101 SET @saved_cs_client     = @@character_set_client */;
/*!50503 SET character_set_client = utf8mb4 */;
CREATE TABLE `global_plugins` (
  `name` varchar(128) NOT NULL,
  `args` text COMMENT 'JSON: 插件参数',
  `order` int NOT NULL DEFAULT '0',
  `created_at` datetime NOT NULL DEFAULT CURRENT_TIMESTAMP,
  `updated_at` datetime NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
  PRIMARY KEY (`name`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;
/*!40101 SET character_set_client = @saved_cs_client */;

--
-- Dumping data for table `global_plugins`
--

LOCK TABLES `global_plugins` WRITE;
/*!40000 ALTER TABLE `global_plugins` DISABLE KEYS */;
/*!40000 ALTER TABLE `global_plugins` ENABLE KEYS */;
UNLOCK TABLES;

--
-- Table structure for table `mcp_global`
--

DROP TABLE IF EXISTS `mcp_global`;
/*!40101 SET @saved_cs_client     = @@character_set_client */;
/*!50503 SET character_set_client = utf8mb4 */;
CREATE TABLE `mcp_global` (
  `id` int NOT NULL DEFAULT '1' COMMENT '此表只允许 id=1 一行,应用层保证',
  `path_prefix` varchar(255) NOT NULL DEFAULT '/mcp-servers',
  `sse_endpoint_mode` varchar(32) NOT NULL DEFAULT 'merged',
  `response_buffer_limit` bigint NOT NULL DEFAULT '16777216',
  `updated_at` datetime NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;
/*!40101 SET character_set_client = @saved_cs_client */;

--
-- Dumping data for table `mcp_global`
--

LOCK TABLES `mcp_global` WRITE;
/*!40000 ALTER TABLE `mcp_global` DISABLE KEYS */;
INSERT INTO `mcp_global` VALUES (1,'/mcp-servers','merged',16777216,'2026-08-01 10:42:11');
/*!40000 ALTER TABLE `mcp_global` ENABLE KEYS */;
UNLOCK TABLES;

--
-- Table structure for table `mcp_global_plugins`
--

DROP TABLE IF EXISTS `mcp_global_plugins`;
/*!40101 SET @saved_cs_client     = @@character_set_client */;
/*!50503 SET character_set_client = utf8mb4 */;
CREATE TABLE `mcp_global_plugins` (
  `name` varchar(128) NOT NULL,
  `args` text COMMENT 'JSON: 插件参数',
  `order` int NOT NULL DEFAULT '0',
  `created_at` datetime NOT NULL DEFAULT CURRENT_TIMESTAMP,
  `updated_at` datetime NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
  PRIMARY KEY (`name`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;
/*!40101 SET character_set_client = @saved_cs_client */;

--
-- Dumping data for table `mcp_global_plugins`
--

LOCK TABLES `mcp_global_plugins` WRITE;
/*!40000 ALTER TABLE `mcp_global_plugins` DISABLE KEYS */;
/*!40000 ALTER TABLE `mcp_global_plugins` ENABLE KEYS */;
UNLOCK TABLES;

--
-- Table structure for table `mcp_services`
--

DROP TABLE IF EXISTS `mcp_services`;
/*!40101 SET @saved_cs_client     = @@character_set_client */;
/*!50503 SET character_set_client = utf8mb4 */;
CREATE TABLE `mcp_services` (
  `id` varchar(255) NOT NULL,
  `enabled` tinyint(1) NOT NULL DEFAULT '1',
  `description` text,
  `base_path` varchar(255) DEFAULT NULL,
  `upstream` varchar(255) DEFAULT NULL,
  `openapi_type` varchar(16) NOT NULL COMMENT 'local / remote',
  `openapi_path` text COMMENT 'type=local 时的文件路径',
  `openapi_url` text COMMENT 'type=remote 时的 URL',
  `openapi_content` text COMMENT 'type=inline 时的 OpenAPI JSON 内容',
  `openapi_refresh` int NOT NULL DEFAULT '300' COMMENT '远程拉取间隔(秒)',
  `openapi_include` text NOT NULL COMMENT 'JSON 数组: 白名单 operationId',
  `openapi_exclude` text NOT NULL COMMENT 'JSON 数组: 黑名单 operationId',
  `version` bigint NOT NULL DEFAULT '0',
  `created_at` datetime NOT NULL DEFAULT CURRENT_TIMESTAMP,
  `updated_at` datetime NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;
/*!40101 SET character_set_client = @saved_cs_client */;

--
-- Dumping data for table `mcp_services`
--

LOCK TABLES `mcp_services` WRITE;
/*!40000 ALTER TABLE `mcp_services` DISABLE KEYS */;
/*!40000 ALTER TABLE `mcp_services` ENABLE KEYS */;
UNLOCK TABLES;

--
-- Table structure for table `routes`
--

DROP TABLE IF EXISTS `routes`;
/*!40101 SET @saved_cs_client     = @@character_set_client */;
/*!50503 SET character_set_client = utf8mb4 */;
CREATE TABLE `routes` (
  `id` varchar(255) NOT NULL COMMENT '路由业务 id',
  `uri` text NOT NULL,
  `order` int NOT NULL DEFAULT '0' COMMENT '匹配优先级: 数值越小越优先',
  `predicates` text NOT NULL COMMENT 'JSON: Path/Header/Method 等断言',
  `plugins` text NOT NULL COMMENT 'JSON 数组: 路由级插件列表',
  `strip_prefix` int DEFAULT NULL,
  `strip_index` int DEFAULT NULL,
  `timeout` text COMMENT 'JSON: {connect, read, write, idle}',
  `version` bigint NOT NULL DEFAULT '0',
  `created_at` datetime NOT NULL DEFAULT CURRENT_TIMESTAMP,
  `updated_at` datetime NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;
/*!40101 SET character_set_client = @saved_cs_client */;

--
-- Dumping data for table `routes`
--

LOCK TABLES `routes` WRITE;
/*!40000 ALTER TABLE `routes` DISABLE KEYS */;
/*!40000 ALTER TABLE `routes` ENABLE KEYS */;
UNLOCK TABLES;

--
-- Table structure for table `services`
--

DROP TABLE IF EXISTS `services`;
/*!40101 SET @saved_cs_client     = @@character_set_client */;
/*!50503 SET character_set_client = utf8mb4 */;
CREATE TABLE `services` (
  `name` varchar(255) NOT NULL,
  `lb_policy` varchar(64) NOT NULL DEFAULT 'round_robin',
  `protocol` varchar(32) NOT NULL DEFAULT 'http' COMMENT 'http / h2 / websocket',
  `tls` tinyint(1) NOT NULL DEFAULT '0',
  `health_check` text COMMENT 'JSON: {type, path, interval_secs, ...}',
  `timeout` text COMMENT 'JSON: 超时配置',
  `version` bigint NOT NULL DEFAULT '0',
  `created_at` datetime NOT NULL DEFAULT CURRENT_TIMESTAMP,
  `updated_at` datetime NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
  PRIMARY KEY (`name`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;
/*!40101 SET character_set_client = @saved_cs_client */;

--
-- Dumping data for table `services`
--

LOCK TABLES `services` WRITE;
/*!40000 ALTER TABLE `services` DISABLE KEYS */;
INSERT INTO `services` VALUES ('agree','round_robin','http',1,NULL,NULL,0,'2026-08-02 03:43:30','2026-08-02 03:43:30');
/*!40000 ALTER TABLE `services` ENABLE KEYS */;
UNLOCK TABLES;

--
-- Table structure for table `users`
--

DROP TABLE IF EXISTS `users`;
/*!40101 SET @saved_cs_client     = @@character_set_client */;
/*!50503 SET character_set_client = utf8mb4 */;
CREATE TABLE `users` (
  `username` varchar(32) CHARACTER SET utf8mb4 COLLATE utf8mb4_general_ci NOT NULL,
  `role` varchar(16) NOT NULL COMMENT 'admin / user',
  `password_hash` varchar(255) NOT NULL COMMENT 'argon2id PHC 编码字符串(含 salt)',
  `created_at` bigint NOT NULL,
  `updated_at` bigint NOT NULL,
  PRIMARY KEY (`username`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;
/*!40101 SET character_set_client = @saved_cs_client */;

--
-- Dumping data for table `users`
--

LOCK TABLES `users` WRITE;
/*!40000 ALTER TABLE `users` DISABLE KEYS */;
INSERT INTO `users` VALUES ('admin','admin','$argon2id$v=19$m=19456,t=2,p=1$6qQDCsITY71sz4ANQWJfYA$HpJggEiSaVycipXZPtesJZhID65c6oWfPA76Wvd0Hv4',1785554338,1785554338);
/*!40000 ALTER TABLE `users` ENABLE KEYS */;
UNLOCK TABLES;
/*!40103 SET TIME_ZONE=@OLD_TIME_ZONE */;

/*!40101 SET SQL_MODE=@OLD_SQL_MODE */;
/*!40014 SET FOREIGN_KEY_CHECKS=@OLD_FOREIGN_KEY_CHECKS */;
/*!40014 SET UNIQUE_CHECKS=@OLD_UNIQUE_CHECKS */;
/*!40101 SET CHARACTER_SET_CLIENT=@OLD_CHARACTER_SET_CLIENT */;
/*!40101 SET CHARACTER_SET_RESULTS=@OLD_CHARACTER_SET_RESULTS */;
/*!40101 SET COLLATION_CONNECTION=@OLD_COLLATION_CONNECTION */;
/*!40111 SET SQL_NOTES=@OLD_SQL_NOTES */;

-- Dump completed on 2026-08-02 11:49:34
