import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  ROUTE_UPSTREAM_TYPE_LABELS,
  joinRouteValues,
  routeProtocolLabel,
  routeTargetName,
} from '../src/utils/routeSummary.ts';
import type { RouteView } from '../src/utils/routeCodec.ts';

function makeRoute(overrides: Partial<RouteView> = {}): RouteView {
  return {
    name: 'route-a',
    order: 0,
    domains: [],
    hostMatcher: null,
    paths: [],
    methods: [],
    headers: [],
    queries: [],
    stripPrefix: null,
    stripIndex: null,
    timeout: null,
    upstreamType: 'lb',
    serviceName: '',
    directHost: '',
    staticSiteName: '',
    staticMount: 'root',
    isWebsocket: false,
    scheme: 'http',
    tls: false,
    ...overrides,
  };
}

describe('routeSummary 路由列表辅助函数测试', () => {
  it('多值字段拼接支持自定义分隔符与缺省空数组', () => {
    assert.equal(joinRouteValues(['a.example.com', 'b.example.com']), 'a.example.com, b.example.com');
    assert.equal(joinRouteValues(['/api', '/legacy'], ' / '), '/api / /legacy');
    assert.equal(joinRouteValues(undefined), '');
  });

  it('上游目标、协议标签与上游类型映射保持稳定', () => {
    assert.equal(
      routeTargetName(makeRoute({ upstreamType: 'lb', serviceName: 'svc-a' })),
      'svc-a'
    );
    assert.equal(
      routeTargetName(makeRoute({ upstreamType: 'direct', directHost: '127.0.0.1:8080' })),
      '127.0.0.1:8080'
    );
    assert.equal(
      routeTargetName(makeRoute({ upstreamType: 'static', staticSiteName: 'site-a' })),
      'site-a'
    );
    assert.equal(routeProtocolLabel(makeRoute({ scheme: 'h2', tls: true })), 'H2 (TLS)');
    assert.equal(routeProtocolLabel(makeRoute()), 'HTTP');
    assert.equal(ROUTE_UPSTREAM_TYPE_LABELS.static, '静态站点');
  });
});
