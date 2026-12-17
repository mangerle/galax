/**
 * 静态站点配置纯类型契约（与后端 galax-model::StaticSiteConfig 对齐）。
 *
 * 独立为无依赖纯 TS 模块，供静态站点表单纯逻辑与 node:test 契约测试共同导入。
 */

/** 静态资源预压缩编码 */
export type PrecompressedEncoding = 'br' | 'gzip';

/** 静态站点缓存规则：按最终服务文件相对站点 root 的路径前缀首个命中生效 */
export interface StaticCacheRule {
  prefix: string;
  value: string;
}

/** 静态资源站点配置（与后端 galax-model::StaticSiteConfig 对齐） */
export interface StaticSiteConfig {
  id: string;
  root: string;
  index: string;
  spa_fallback: boolean;
  precompressed?: PrecompressedEncoding[];
  cache_control?: StaticCacheRule[];
  headers?: Record<string, string>;
  not_found?: string | null;
}

