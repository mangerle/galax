import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  routeDefToView,
  routeFormToDef,
  type RouteDefinitionDto,
} from '../src/utils/routeCodec.ts';

describe('routeCodec 编解码契约测试', () => {
  it('支持 LB 与直连协议往返编解码且保留断言与前缀裁剪', () => {
    const dto: RouteDefinitionDto = {
      id: 'orders-h2',
      uri: 'lb:h2://order-service',
      order: 10,
      strip_prefix: 1,
      predicates: {
        path: ['/api/orders/**'],
        method: ['GET', 'POST'],
        header: {
          Host: { match: 'exact', value: 'api.example.com' },
          'X-Tenant': { match: 'prefix', value: 'cn-' },
        },
        query: {
          version: { match: 'regex', value: '^v[12]$' },
        },
      },
    };

    const view = routeDefToView(dto);
    assert.equal(view.name, 'orders-h2');
    assert.equal(view.upstreamType, 'lb');
    assert.equal(view.serviceName, 'order-service');
    assert.equal(view.scheme, 'h2');
    assert.equal(view.tls, true);
    assert.deepEqual(view.domains, ['api.example.com']);
    assert.equal(view.hostMatcher, null);
    assert.equal(view.headers.length, 1);
    assert.equal(view.queries.length, 1);

    const rebuilt = routeFormToDef({
      name: view.name,
      order: view.order,
      domains: view.domains,
      hostMatcher: view.hostMatcher,
      paths: view.paths,
      methods: view.methods,
      headers: view.headers,
      queries: view.queries,
      stripPrefix: view.stripPrefix,
      stripIndex: view.stripIndex,
      timeout: view.timeout,
      upstreamType: view.upstreamType,
      serviceName: view.serviceName,
      directHostVal: view.directHost,
      scheme: view.scheme,
      tls: view.tls,
    });

    assert.equal(rebuilt.id, 'orders-h2');
    assert.equal(rebuilt.uri, 'lb:h2://order-service');
    assert.equal(rebuilt.strip_prefix, 1);
    assert.equal(rebuilt.predicates?.header?.Host?.match, 'exact');
    assert.equal(rebuilt.predicates?.header?.Host?.value, 'api.example.com');
    assert.equal(rebuilt.predicates?.header?.['X-Tenant']?.match, 'prefix');
    assert.equal(rebuilt.predicates?.query?.version?.match, 'regex');
  });

  it('编辑包含原始 hostMatcher 的路由并新增域名时合并保留而非丢弃', () => {
    const rawDto: RouteDefinitionDto = {
      id: 'regex-host-route',
      uri: 'https://backend.internal',
      predicates: {
        path: ['/**'],
        header: {
          Host: { match: 'prefix', value: 'beta.' },
        },
      },
    };

    const view = routeDefToView(rawDto);
    assert.deepEqual(view.hostMatcher, { type: 'Prefix', value: 'beta.' });
    assert.deepEqual(view.domains, []);

    const rebuilt = routeFormToDef({
      name: view.name,
      order: view.order,
      domains: ['canary.example.com'],
      hostMatcher: view.hostMatcher,
      paths: view.paths,
      methods: view.methods,
      headers: view.headers,
      queries: view.queries,
      stripPrefix: null,
      stripIndex: null,
      timeout: null,
      upstreamType: view.upstreamType,
      serviceName: view.serviceName,
      directHostVal: view.directHost,
      scheme: view.scheme,
      tls: view.tls,
    });

    const hostRule = rebuilt.predicates?.header?.Host;
    assert.ok(hostRule, '合并后应存在 Host 断言');
    if (!hostRule) return;
    assert.equal(hostRule.match, 'regex');
    assert.match(hostRule.value, /beta\\\./);
    assert.match(hostRule.value, /canary\\\.example\\\.com/);
  });
});
