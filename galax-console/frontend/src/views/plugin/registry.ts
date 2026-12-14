import { defineAsyncComponent, type Component } from 'vue';

/**
 * 内置插件表单组件动态注册表。
 *
 * 使用 defineAsyncComponent 按需异步加载各插件表单，避免全局插件页与路由页
 * 各自静态引入 31 个组件导致代码重复与首屏包体积膨胀。
 */
export const PLUGIN_FORM_REGISTRY: Record<string, Component> = {
  Header: defineAsyncComponent(() => import('./components/HeaderForm.vue')),
  ApiSignature: defineAsyncComponent(() => import('./components/ApiSignatureForm.vue')),
  CircuitBreaker: defineAsyncComponent(() => import('./components/CircuitBreakerForm.vue')),
  Cors: defineAsyncComponent(() => import('./components/CorsForm.vue')),
  GrayRelease: defineAsyncComponent(() => import('./components/GrayReleaseForm.vue')),
  IPRestriction: defineAsyncComponent(() => import('./components/IPRestrictionForm.vue')),
  RateLimit: defineAsyncComponent(() => import('./components/RateLimitForm.vue')),
  Redirect: defineAsyncComponent(() => import('./components/RedirectForm.vue')),
  Mock: defineAsyncComponent(() => import('./components/MockForm.vue')),
  RequestId: defineAsyncComponent(() => import('./components/RequestIdForm.vue')),
  BodySizeLimit: defineAsyncComponent(() => import('./components/BodySizeLimitForm.vue')),
  Jwt: defineAsyncComponent(() => import('./components/JwtForm.vue')),
  ApiKey: defineAsyncComponent(() => import('./components/ApiKeyForm.vue')),
  BasicAuth: defineAsyncComponent(() => import('./components/BasicAuthForm.vue')),
  FaultInjection: defineAsyncComponent(() => import('./components/FaultInjectionForm.vue')),
  TrafficColoration: defineAsyncComponent(() => import('./components/TrafficColorationForm.vue')),
  CanarySplit: defineAsyncComponent(() => import('./components/CanarySplitForm.vue')),
  TrafficMirror: defineAsyncComponent(() => import('./components/TrafficMirrorForm.vue')),
  RequestValidator: defineAsyncComponent(() => import('./components/RequestValidatorForm.vue')),
  WafLite: defineAsyncComponent(() => import('./components/WafLiteForm.vue')),
  ResponseCache: defineAsyncComponent(() => import('./components/ResponseCacheForm.vue')),
  Compression: defineAsyncComponent(() => import('./components/CompressionForm.vue')),
  RequestTransform: defineAsyncComponent(() => import('./components/RequestTransformForm.vue')),
  ResponseTransform: defineAsyncComponent(() => import('./components/ResponseTransformForm.vue')),
  TimeBasedAccess: defineAsyncComponent(() => import('./components/TimeBasedAccessForm.vue')),
  DebugHeaders: defineAsyncComponent(() => import('./components/DebugHeadersForm.vue')),
  ConcurrencyLimit: defineAsyncComponent(() => import('./components/ConcurrencyLimitForm.vue')),
  RequestDecompression: defineAsyncComponent(() => import('./components/RequestDecompressionForm.vue')),
  AdaptiveConcurrency: defineAsyncComponent(() => import('./components/AdaptiveConcurrencyForm.vue')),
  TrafficLane: defineAsyncComponent(() => import('./components/TrafficLaneForm.vue')),
  GrpcGovernance: defineAsyncComponent(() => import('./components/GrpcGovernanceForm.vue')),
};

/** 根据插件名称获取对应表单组件，自定义或未定义 Schema 的插件返回 null */
export function resolvePluginFormComponent(pluginName?: string): Component | null {
  if (!pluginName) return null;
  return PLUGIN_FORM_REGISTRY[pluginName] ?? null;
}
