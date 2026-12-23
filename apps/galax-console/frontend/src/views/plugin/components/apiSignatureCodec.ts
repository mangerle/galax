/** ApiSignature 插件表单状态与 YAML 配置对象的纯函数编解码工具。 */

export type ApiSignatureAlgorithm = 'hmac_sm3' | 'hmac_sha256' | 'sm2';

export interface ApiSignaturePair {
  key: string;
  value: string;
}

export interface ApiSignatureFormState {
  algorithm: ApiSignatureAlgorithm;
  clock_skew_seconds: number;
  require_body_sha256: boolean;
  max_body_buffer_bytes: number;
  app_secrets: ApiSignaturePair[];
  public_keys: ApiSignaturePair[];
}

export const DEFAULT_MAX_BODY_BUFFER_BYTES = 10 * 1024 * 1024;

export const API_SIGNATURE_MANAGED_KEYS = [
  'algorithm',
  'clock_skew_seconds',
  'require_body_sha256',
  'max_body_buffer_bytes',
  'app_secrets',
  'public_keys',
];

export function createDefaultApiSignatureState(): ApiSignatureFormState {
  return {
    algorithm: 'hmac_sm3',
    clock_skew_seconds: 300,
    require_body_sha256: true,
    max_body_buffer_bytes: DEFAULT_MAX_BODY_BUFFER_BYTES,
    app_secrets: [],
    public_keys: [],
  };
}

function asStringMap(raw: unknown): ApiSignaturePair[] {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) {
    return [];
  }
  return Object.entries(raw as Record<string, unknown>).map(([key, value]) => ({
    key,
    value: String(value ?? ''),
  }));
}

function pairsToMap(pairs: ApiSignaturePair[]): Record<string, string> {
  const map: Record<string, string> = {};
  for (const item of pairs) {
    const key = item.key.trim();
    if (key) {
      map[key] = item.value;
    }
  }
  return map;
}

export function normalizeApiSignatureAlgorithm(raw: unknown): ApiSignatureAlgorithm {
  if (raw === 'hmac_sha256' || raw === 'sm2' || raw === 'hmac_sm3') {
    return raw;
  }
  return 'hmac_sm3';
}

export function decodeApiSignatureObject(
  state: ApiSignatureFormState,
  obj: Record<string, unknown>
): void {
  state.algorithm = normalizeApiSignatureAlgorithm(obj.algorithm);
  state.clock_skew_seconds = Number(obj.clock_skew_seconds ?? 300);
  state.require_body_sha256 = obj.require_body_sha256 !== false;
  state.max_body_buffer_bytes = Number(
    obj.max_body_buffer_bytes ?? DEFAULT_MAX_BODY_BUFFER_BYTES
  );
  state.app_secrets = asStringMap(obj.app_secrets);
  state.public_keys = asStringMap(obj.public_keys);
}

export function encodeApiSignatureObject(state: ApiSignatureFormState): Record<string, unknown> {
  const out: Record<string, unknown> = {
    algorithm: state.algorithm,
    clock_skew_seconds: state.clock_skew_seconds,
    require_body_sha256: state.require_body_sha256,
    max_body_buffer_bytes: state.max_body_buffer_bytes || DEFAULT_MAX_BODY_BUFFER_BYTES,
  };
  if (state.algorithm === 'sm2') {
    out.public_keys = pairsToMap(state.public_keys);
  } else {
    out.app_secrets = pairsToMap(state.app_secrets);
  }
  return out;
}

export function digestHeaderLabel(algorithm: ApiSignatureAlgorithm): string {
  return algorithm === 'hmac_sha256' ? 'X-Body-Sha256' : 'X-Body-Sm3';
}
