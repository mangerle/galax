/**
 * 节点配置发布与生效状态纯类型契约（与后端 galax-common::config_status 对齐）。
 *
 * 独立为无依赖纯 TS 模块，供控制台组件与 node:test 纯函数契约测试共同导入。
 */

/** 节点配置生效状态分类 */
export type ConfigApplyState =
  | 'starting'
  | 'publishing'
  | 'applied'
  | 'pending'
  | 'failed'
  | 'draining';

/** 处于 Pending 状态时的结构化原因 */
export type ConfigApplyPendingReason =
  | 'revision_pending'
  | 'pending_dimensions'
  | 'discovery_sync_failed';

/** 配置发布失败分类代码（与后端共享稳定枚举） */
export type ConfigApplyFailureCategory =
  | 'static_site_config_invalid'
  | 'static_site_root_not_found'
  | 'static_site_root_invalid'
  | 'static_site_root_not_directory'
  | 'static_site_root_forbidden'
  | 'route_compile'
  | 'config_compile'
  | 'discovery_sync'
  | 'concurrency_exhausted';

/** 失败归属实体类型 */
export type ConfigApplyEntityKind = 'static_site' | 'route' | 'config';

/** 配置发布失败的实体级明细 */
export interface ConfigApplyEntityFailure {
  entityType: ConfigApplyEntityKind;
  entityId: string;
  reason: string;
  detail?: string | null;
}

/** 配置发布失败详情 */
export interface ConfigApplyFailure {
  category: ConfigApplyFailureCategory;
  message: string;
  attemptedRevision: number;
  occurredAtMs: number;
  entities: ConfigApplyEntityFailure[];
}

/** 当前生效静态站点摘要 */
export interface ActiveStaticSite {
  id: string;
  configuredRoot: string;
  resolvedRoot: string;
}

/** 节点动态配置发布与生效状态 */
export interface ConfigApplyStatus {
  state: ConfigApplyState;
  pendingReason?: ConfigApplyPendingReason | null;
  lifecycle: string;
  activeGeneration: number;
  activeRevision: number;
  desiredRevision?: number | null;
  activeRoutesCount: number;
  activeStaticSites: ActiveStaticSite[];
  lastAttemptRevision?: number | null;
  lastSuccessRevision?: number | null;
  lastSuccessGeneration?: number | null;
  lastSuccessAtMs?: number | null;
  failureCount: number;
  pendingDimensions: string[];
  lastFailure?: ConfigApplyFailure | null;
}

/** 单节点生效状态查询结果 */
export interface NodeConfigApplyStatus {
  nodeId: string;
  status?: ConfigApplyStatus | null;
  error?: string | null;
}

/** 控制台节点配置生效状态报告 */
export interface ConfigStatusReport {
  configRevision: number;
  nodes: NodeConfigApplyStatus[];
}

