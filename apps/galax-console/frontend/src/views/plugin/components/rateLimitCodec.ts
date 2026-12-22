/** RateLimit 插件表单状态与 YAML 配置对象的纯函数编解码与校验工具。 */

export const DEFAULT_RATE_LIMIT_MESSAGE =
  '{"error": "Too Many Requests", "message": "请求过于频繁,请稍后再试"}';

export const RATE_LIMIT_MANAGED_KEYS = [
  'algorithm',
  'key',
  'storage',
  'behavior',
  'rejected_status',
  'rejected_message',
];

export interface RateLimitFormState {
  algo_type: string;
  capacity: number;
  refill_rate: number;
  window_ms: number;
  max_requests: number;
  key_type: string;
  key_header_name: string;
  key_expr: string;
  trust_x_forwarded_for: boolean;
  trusted_proxies: string[];
  rejected_status: number;
  rejected_message: string;
  behavior_type: string;
  warm_up_secs: number;
  cold_factor: number;
  max_wait_ms: number;
  max_waiting: number;
  storage_type: string;
  redis_namespace: string;
  redis_timeout_ms: number;
  redis_failure_policy: string;
  redis_mode_type: string;
  redis_batch_size: number;
}

export function createDefaultRateLimitState(): RateLimitFormState {
  return {
    algo_type: 'TokenBucket',
    capacity: 100,
    refill_rate: 10,
    window_ms: 1000,
    max_requests: 10,
    key_type: 'None',
    key_header_name: '',
    key_expr: '',
    trust_x_forwarded_for: false,
    trusted_proxies: [],
    rejected_status: 429,
    rejected_message: DEFAULT_RATE_LIMIT_MESSAGE,
    behavior_type: 'reject',
    warm_up_secs: 60,
    cold_factor: 3,
    max_wait_ms: 500,
    max_waiting: 1000,
    storage_type: 'local',
    redis_namespace: 'default',
    redis_timeout_ms: 30,
    redis_failure_policy: 'fallback_local',
    redis_mode_type: 'exact',
    redis_batch_size: 10,
  };
}

function asRecord(val: unknown): Record<string, unknown> | null {
  return val && typeof val === 'object' && !Array.isArray(val)
    ? (val as Record<string, unknown>)
    : null;
}

export function decodeRateLimitObject(
  state: RateLimitFormState,
  obj: Record<string, unknown>
): void {
  const algo = asRecord(obj.algorithm) ?? {};
  state.algo_type = typeof algo.type === 'string' && algo.type ? algo.type : 'TokenBucket';
  state.capacity = Number(algo.capacity ?? 100);
  state.refill_rate = Number(algo.refill_rate ?? 10);
  state.window_ms = Number(algo.window_ms ?? 1000);
  state.max_requests = Number(algo.max_requests ?? 10);

  const keySpec = asRecord(obj.key);
  if (!keySpec) {
    state.key_type = 'None';
    state.key_header_name = '';
    state.key_expr = '';
    state.trust_x_forwarded_for = false;
    state.trusted_proxies = [];
  } else {
    state.key_type = typeof keySpec.type === 'string' && keySpec.type ? keySpec.type : 'Ip';
    state.key_header_name = typeof keySpec.name === 'string' ? keySpec.name : '';
    state.key_expr = typeof keySpec.expr === 'string' ? keySpec.expr : '';
    state.trust_x_forwarded_for = keySpec.trust_x_forwarded_for === true;
    state.trusted_proxies = Array.isArray(keySpec.trusted_proxies)
      ? (keySpec.trusted_proxies as string[])
      : [];
  }

  state.rejected_status = Number(obj.rejected_status ?? 429);
  state.rejected_message =
    typeof obj.rejected_message === 'string' ? obj.rejected_message : DEFAULT_RATE_LIMIT_MESSAGE;

  const behavior = asRecord(obj.behavior) ?? {};
  state.behavior_type = typeof behavior.type === 'string' && behavior.type ? behavior.type : 'reject';
  state.warm_up_secs = Number(behavior.warm_up_secs ?? 60);
  state.cold_factor = Number(behavior.cold_factor ?? 3);
  state.max_wait_ms = Number(behavior.max_wait_ms ?? 500);
  state.max_waiting = Number(behavior.max_waiting ?? 1000);

  const storage = asRecord(obj.storage) ?? {};
  state.storage_type = storage.type === 'redis' ? 'redis' : 'local';
  state.redis_namespace =
    typeof storage.namespace === 'string' && storage.namespace ? storage.namespace : 'default';
  state.redis_timeout_ms = Number(storage.timeout_ms ?? 30);
  state.redis_failure_policy =
    typeof storage.failure_policy === 'string' && storage.failure_policy
      ? storage.failure_policy
      : 'fallback_local';
  const redisMode = asRecord(storage.mode) ?? {};
  state.redis_mode_type = redisMode.type === 'batch' ? 'batch' : 'exact';
  state.redis_batch_size = Number(redisMode.batch_size ?? 10);
}

export function encodeRateLimitObject(state: RateLimitFormState): Record<string, unknown> {
  const algo: Record<string, unknown> = { type: state.algo_type };
  if (state.algo_type === 'TokenBucket') {
    algo.capacity = state.capacity;
    algo.refill_rate = state.refill_rate;
  } else {
    algo.window_ms = state.window_ms;
    algo.max_requests = state.max_requests;
  }

  let keySpec: Record<string, unknown> | null = null;
  if (state.key_type !== 'None') {
    keySpec = { type: state.key_type };
    if (state.key_type === 'Header') {
      keySpec.name = state.key_header_name;
    } else if (state.key_type === 'Expr') {
      keySpec.expr = state.key_expr;
    } else if (state.key_type === 'Ip') {
      keySpec.trust_x_forwarded_for = state.trust_x_forwarded_for;
      keySpec.trusted_proxies = state.trusted_proxies;
    }
  }

  let behavior: Record<string, unknown> = { type: 'reject' };
  if (state.behavior_type === 'warm_up') {
    behavior = {
      type: 'warm_up',
      warm_up_secs: state.warm_up_secs,
      cold_factor: state.cold_factor,
    };
  } else if (state.behavior_type === 'queueing') {
    behavior = {
      type: 'queueing',
      max_wait_ms: state.max_wait_ms,
      max_waiting: state.max_waiting,
    };
  }

  const storage: Record<string, unknown> =
    state.storage_type === 'redis'
      ? {
          type: 'redis',
          namespace: state.redis_namespace.trim() || 'default',
          timeout_ms: state.redis_timeout_ms,
          failure_policy: state.redis_failure_policy,
          mode:
            state.redis_mode_type === 'batch'
              ? { type: 'batch', batch_size: state.redis_batch_size }
              : { type: 'exact' },
        }
      : { type: 'local' };

  return {
    algorithm: algo,
    key: keySpec,
    storage,
    behavior,
    rejected_status: state.rejected_status,
    rejected_message: state.rejected_message,
  };
}

/** 前端前置联动校验，避免明显非法配置直达后端。 */
export function validateRateLimitKeyFields(state: RateLimitFormState): string | null {
  if (state.key_type === 'Header' && !state.key_header_name.trim()) {
    return '请输入请求头名称';
  }
  if (state.key_type === 'Expr' && !state.key_expr.trim()) {
    return '请输入动态 Key 表达式';
  }
  if (
    state.key_type === 'Ip' &&
    state.trust_x_forwarded_for &&
    state.trusted_proxies.filter((p) => p.trim().length > 0).length === 0
  ) {
    return '开启信任 X-Forwarded-For 时必须配置至少一个可信代理 IP/CIDR';
  }
  return null;
}
