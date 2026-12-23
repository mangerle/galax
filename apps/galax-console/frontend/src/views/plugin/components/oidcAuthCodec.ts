/** OidcAuth 插件表单状态与 YAML 配置对象的纯函数编解码工具。 */

export interface OidcClaimPair {
  key: string;
  value: string;
}

export interface OidcAuthFormState {
  issuer: string;
  client_id: string;
  client_secret: string;
  redirect_uri: string;
  callback_path: string;
  logout_path: string;
  post_logout_redirect_uri: string;
  scopes: string[];
  session_secret: string;
  session_store_type: string;
  redis_namespace: string;
  redis_timeout_ms: number;
  cookie_name: string;
  cookie_secure: boolean;
  cookie_same_site: string;
  session_ttl_secs: number;
  transaction_ttl_secs: number;
  unauth_action: string;
  token_auth_method: string;
  pkce_enabled: boolean;
  allow_plain_http: boolean;
  inject_claims: OidcClaimPair[];
  inject_access_token_header: string;
  inject_id_token_header: string;
  sm2_public_key: string;
  exclude_paths: string[];
}

export const OIDC_AUTH_MANAGED_KEYS = [
  'issuer',
  'client_id',
  'client_secret',
  'redirect_uri',
  'callback_path',
  'logout_path',
  'post_logout_redirect_uri',
  'scopes',
  'session_secret',
  'session_store',
  'cookie_name',
  'cookie_secure',
  'cookie_same_site',
  'session_ttl_secs',
  'transaction_ttl_secs',
  'unauth_action',
  'token_auth_method',
  'pkce_enabled',
  'allow_plain_http',
  'inject_claims',
  'inject_access_token_header',
  'inject_id_token_header',
  'sm2_public_key',
  'exclude_paths',
];

export function createDefaultOidcAuthState(): OidcAuthFormState {
  return {
    issuer: '',
    client_id: '',
    client_secret: '',
    redirect_uri: '',
    callback_path: '/__galax/oidc/callback',
    logout_path: '/__galax/oidc/logout',
    post_logout_redirect_uri: '',
    scopes: ['openid', 'profile', 'email'],
    session_secret: '',
    session_store_type: 'cookie',
    redis_namespace: 'default',
    redis_timeout_ms: 100,
    cookie_name: 'galax_oidc_session',
    cookie_secure: true,
    cookie_same_site: 'lax',
    session_ttl_secs: 3600,
    transaction_ttl_secs: 300,
    unauth_action: 'auto',
    token_auth_method: 'client_secret_basic',
    pkce_enabled: true,
    allow_plain_http: false,
    inject_claims: [],
    inject_access_token_header: '',
    inject_id_token_header: '',
    sm2_public_key: '',
    exclude_paths: [],
  };
}

function asRecord(val: unknown): Record<string, unknown> | null {
  return val && typeof val === 'object' && !Array.isArray(val)
    ? (val as Record<string, unknown>)
    : null;
}

export function decodeOidcAuthObject(
  state: OidcAuthFormState,
  obj: Record<string, unknown>
): void {
  state.issuer = typeof obj.issuer === 'string' ? obj.issuer : '';
  state.client_id = typeof obj.client_id === 'string' ? obj.client_id : '';
  state.client_secret = typeof obj.client_secret === 'string' ? obj.client_secret : '';
  state.redirect_uri = typeof obj.redirect_uri === 'string' ? obj.redirect_uri : '';
  state.callback_path =
    typeof obj.callback_path === 'string' && obj.callback_path
      ? obj.callback_path
      : '/__galax/oidc/callback';
  state.logout_path = typeof obj.logout_path === 'string' ? obj.logout_path : '';
  state.post_logout_redirect_uri =
    typeof obj.post_logout_redirect_uri === 'string' ? obj.post_logout_redirect_uri : '';
  state.scopes = Array.isArray(obj.scopes)
    ? (obj.scopes as string[])
    : ['openid', 'profile', 'email'];
  state.session_secret = typeof obj.session_secret === 'string' ? obj.session_secret : '';

  const store = asRecord(obj.session_store) ?? {};
  state.session_store_type = store.type === 'redis' ? 'redis' : 'cookie';
  state.redis_namespace =
    typeof store.namespace === 'string' && store.namespace ? store.namespace : 'default';
  state.redis_timeout_ms = Number(store.timeout_ms ?? 100);

  state.cookie_name =
    typeof obj.cookie_name === 'string' && obj.cookie_name
      ? obj.cookie_name
      : 'galax_oidc_session';
  state.cookie_secure = obj.cookie_secure !== false;
  state.cookie_same_site = typeof obj.cookie_same_site === 'string' ? obj.cookie_same_site : 'lax';
  state.session_ttl_secs = Number(obj.session_ttl_secs ?? 3600);
  state.transaction_ttl_secs = Number(obj.transaction_ttl_secs ?? 300);
  state.unauth_action = typeof obj.unauth_action === 'string' ? obj.unauth_action : 'auto';
  state.token_auth_method =
    typeof obj.token_auth_method === 'string' ? obj.token_auth_method : 'client_secret_basic';
  state.pkce_enabled = obj.pkce_enabled !== false;
  state.allow_plain_http = obj.allow_plain_http === true;

  const claimsObj = asRecord(obj.inject_claims) ?? {};
  state.inject_claims = Object.entries(claimsObj).map(([key, value]) => ({
    key,
    value: typeof value === 'string' ? value : String(value ?? ''),
  }));
  state.inject_access_token_header =
    typeof obj.inject_access_token_header === 'string' ? obj.inject_access_token_header : '';
  state.inject_id_token_header =
    typeof obj.inject_id_token_header === 'string' ? obj.inject_id_token_header : '';
  state.sm2_public_key = typeof obj.sm2_public_key === 'string' ? obj.sm2_public_key : '';
  state.exclude_paths = Array.isArray(obj.exclude_paths) ? (obj.exclude_paths as string[]) : [];
}

export function encodeOidcAuthObject(state: OidcAuthFormState): Record<string, unknown> {
  const injectClaims: Record<string, string> = {};
  for (const item of state.inject_claims) {
    const k = item.key.trim();
    const v = item.value.trim();
    if (k && v) {
      injectClaims[k] = v;
    }
  }

  const sessionStore: Record<string, unknown> =
    state.session_store_type === 'redis'
      ? {
          type: 'redis',
          namespace: state.redis_namespace.trim() || 'default',
          timeout_ms: state.redis_timeout_ms,
        }
      : { type: 'cookie' };

  const out: Record<string, unknown> = {
    issuer: state.issuer.trim(),
    client_id: state.client_id.trim(),
    client_secret: state.client_secret,
    redirect_uri: state.redirect_uri.trim(),
    callback_path: state.callback_path.trim() || '/__galax/oidc/callback',
    logout_path: state.logout_path.trim() || null,
    scopes: state.scopes.filter((s) => s.trim().length > 0),
    session_secret: state.session_secret,
    session_store: sessionStore,
    cookie_name: state.cookie_name.trim() || 'galax_oidc_session',
    cookie_secure: state.cookie_secure,
    cookie_same_site: state.cookie_same_site,
    session_ttl_secs: state.session_ttl_secs,
    transaction_ttl_secs: state.transaction_ttl_secs,
    unauth_action: state.unauth_action,
    token_auth_method: state.token_auth_method,
    pkce_enabled: state.pkce_enabled,
    allow_plain_http: state.allow_plain_http,
    inject_claims: injectClaims,
    exclude_paths: state.exclude_paths.filter((p) => p.trim().length > 0),
  };
  if (state.post_logout_redirect_uri.trim()) {
    out.post_logout_redirect_uri = state.post_logout_redirect_uri.trim();
  }
  if (state.inject_access_token_header.trim()) {
    out.inject_access_token_header = state.inject_access_token_header.trim();
  }
  if (state.inject_id_token_header.trim()) {
    out.inject_id_token_header = state.inject_id_token_header.trim();
  }
  if (state.sm2_public_key.trim()) {
    out.sm2_public_key = state.sm2_public_key.trim();
  }
  return out;
}
