import type { Component } from 'vue';
import {
  AimOutlined,
  ApartmentOutlined,
  ApiOutlined,
  AuditOutlined,
  BranchesOutlined,
  BugOutlined,
  ClockCircleOutlined,
  CloudServerOutlined,
  CodeOutlined,
  ColumnHeightOutlined,
  CompressOutlined,
  ControlOutlined,
  DatabaseOutlined,
  DisconnectOutlined,
  ExpandAltOutlined,
  ExperimentOutlined,
  FileProtectOutlined,
  ForkOutlined,
  GlobalOutlined,
  HourglassOutlined,
  KeyOutlined,
  NumberOutlined,
  SafetyCertificateOutlined,
  SecurityScanOutlined,
  SendOutlined,
  SlidersOutlined,
  SyncOutlined,
  TagsOutlined,
  TransactionOutlined,
  UserOutlined,
} from '@ant-design/icons-vue';

/** 插件分类对应的视觉色调。 */
export type PluginVisualTone = 'auth' | 'security' | 'traffic' | 'default';

const PLUGIN_ICON_MAP: Record<string, Component> = {
  AdaptiveConcurrency: ControlOutlined,
  ApiKey: KeyOutlined,
  ApiSignature: FileProtectOutlined,
  BasicAuth: UserOutlined,
  BodySizeLimit: ColumnHeightOutlined,
  CanarySplit: BranchesOutlined,
  CircuitBreaker: DisconnectOutlined,
  Compression: CompressOutlined,
  ConcurrencyLimit: SlidersOutlined,
  Cors: GlobalOutlined,
  DebugHeaders: CodeOutlined,
  FaultInjection: BugOutlined,
  GrpcGovernance: CloudServerOutlined,
  Header: TagsOutlined,
  IPRestriction: AimOutlined,
  Jwt: SafetyCertificateOutlined,
  Mock: ExperimentOutlined,
  OidcAuth: SafetyCertificateOutlined,
  RateLimit: HourglassOutlined,
  Redirect: SendOutlined,
  RequestDecompression: ExpandAltOutlined,
  RequestId: NumberOutlined,
  RequestTransform: TransactionOutlined,
  RequestValidator: AuditOutlined,
  ResponseCache: DatabaseOutlined,
  ResponseTransform: SyncOutlined,
  TimeBasedAccess: ClockCircleOutlined,
  TrafficMirror: ForkOutlined,
  TrafficRouting: ApartmentOutlined,
  WafLite: SecurityScanOutlined,
};

/** 根据插件名称解析卡片图标，未知自定义插件回退通用接口图标。 */
export function resolvePluginIcon(pluginName: string): Component {
  return PLUGIN_ICON_MAP[pluginName] ?? ApiOutlined;
}

/** 将后端插件分类映射为图标色系，未知分类使用中性色。 */
export function resolvePluginTone(category: string): PluginVisualTone {
  switch (category) {
    case 'auth':
      return 'auth';
    case 'security':
      return 'security';
    case 'traffic':
      return 'traffic';
    default:
      return 'default';
  }
}
