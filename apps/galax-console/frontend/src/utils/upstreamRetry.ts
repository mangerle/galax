import type { RetryConfig } from '../types/console.ts';

/** 上游重试策略表单模型（路由级与服务级共用） */
export interface RetryFormModel {
  max_retries: number | null;
  on_connect: boolean;
  on_timeout: boolean;
  methods: string[];
  on_status_text: string;
  on_grpc_status_text: string;
  backoff_ms: number | null;
  max_backoff_ms: number | null;
  total_budget_ms: number | null;
}

/** 创建空重试表单默认值 */
export function createEmptyRetryForm(): RetryFormModel {
  return {
    max_retries: 2,
    on_connect: true,
    on_timeout: false,
    methods: [],
    on_status_text: '',
    on_grpc_status_text: '',
    backoff_ms: null,
    max_backoff_ms: null,
    total_budget_ms: null,
  };
}

/** 将后端 RetryConfig 回填至表单模型，返回是否启用自定义重试 */
export function hydrateRetryForm(
  target: RetryFormModel,
  source?: RetryConfig | null
): boolean {
  const empty = createEmptyRetryForm();
  Object.assign(target, empty);
  if (!source) {
    return false;
  }
  target.max_retries = source.max_retries ?? 2;
  target.on_connect = source.on_connect ?? true;
  target.on_timeout = source.on_timeout ?? false;
  target.methods = Array.isArray(source.methods) ? [...source.methods] : [];
  target.on_status_text = Array.isArray(source.on_status) ? source.on_status.join(', ') : '';
  target.on_grpc_status_text = Array.isArray(source.on_grpc_status)
    ? source.on_grpc_status.join(', ')
    : '';
  target.backoff_ms = source.backoff_ms ?? null;
  target.max_backoff_ms = source.max_backoff_ms ?? null;
  target.total_budget_ms = source.total_budget_ms ?? null;
  return source.enabled !== false;
}

function parseIntList(raw: string): number[] {
  return raw
    .split(/[,，\s]+/)
    .map((s) => Number.parseInt(s.trim(), 10))
    .filter((n) => Number.isFinite(n));
}

/** 将表单模型序列化为后端 RetryConfig（未启用时返回 undefined） */
export function serializeRetryForm(
  form: RetryFormModel,
  enabled: boolean
): RetryConfig | undefined {
  if (!enabled) {
    return undefined;
  }
  const onStatus = parseIntList(form.on_status_text);
  const onGrpcStatus = parseIntList(form.on_grpc_status_text);
  const cfg: RetryConfig = {
    enabled: true,
    max_retries: form.max_retries ?? 2,
    on_connect: form.on_connect,
    on_timeout: form.on_timeout,
  };
  if (form.methods.length > 0) cfg.methods = [...form.methods];
  if (onStatus.length > 0) cfg.on_status = onStatus;
  if (onGrpcStatus.length > 0) cfg.on_grpc_status = onGrpcStatus;
  if (form.backoff_ms != null) cfg.backoff_ms = form.backoff_ms;
  if (form.max_backoff_ms != null) cfg.max_backoff_ms = form.max_backoff_ms;
  if (form.total_budget_ms != null) cfg.total_budget_ms = form.total_budget_ms;
  return cfg;
}
