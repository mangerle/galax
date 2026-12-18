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
    assert.deepEqual(rebuilt.predicates?.host, ['api.example.com']);
    assert.equal(rebuilt.predicates?.header?.Host, undefined);
    assert.equal(rebuilt.predicates?.header?.['X-Tenant']?.match, 'prefix');
    assert.equal(rebuilt.predicates?.query?.version?.match, 'regex');
  });


  it('原生 predicates.host 往返无损且不再降级为 header.Host', () => {
    const dto: RouteDefinitionDto = {
      id: 'native-host',
      uri: 'http://127.0.0.1:8080',
      predicates: {
        path: ['/api/**'],
        host: ['api.example.com', '*.example.org'],
      },
    };
    const view = routeDefToView(dto);
    assert.deepEqual(view.domains, ['api.example.com', '*.example.org']);
    assert.equal(view.hostMatcher, null);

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
    assert.deepEqual(rebuilt.predicates?.host, ['api.example.com', '*.example.org']);
    assert.equal(rebuilt.predicates?.header?.Host, undefined);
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

  it('支持 static:// 静态站点目标往返编解码', () => {
    const dto: RouteDefinitionDto = {
      id: 'frontend-web',
      uri: 'static://web',
      predicates: {
        path: ['/**'],
      },
    };

    const view = routeDefToView(dto);
    assert.equal(view.upstreamType, 'static');
    assert.equal(view.staticSiteName, 'web');
    assert.equal(view.directHost, '');
    assert.equal(view.serviceName, '');
    assert.equal(view.tls, false);
    assert.equal(view.scheme, 'http');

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
      staticSiteName: view.staticSiteName,
      scheme: view.scheme,
      tls: view.tls,
    });

    assert.equal(rebuilt.id, 'frontend-web');
    assert.equal(rebuilt.uri, 'static://web');
    assert.equal(rebuilt.static_mount, undefined);
    assert.deepEqual(rebuilt.predicates?.path, ['/**']);
  });

  it('支持 static_mount=alias 往返编解码并仅对静态路由输出', () => {
    const dto: RouteDefinitionDto = {
      id: 'frontend-alias',
      uri: 'static://web',
      static_mount: 'alias',
      predicates: {
        path: ['/test/**'],
      },
    };

    const view = routeDefToView(dto);
    assert.equal(view.upstreamType, 'static');
    assert.equal(view.staticSiteName, 'web');
    assert.equal(view.staticMount, 'alias');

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
      staticSiteName: view.staticSiteName,
      staticMount: view.staticMount,
      scheme: view.scheme,
      tls: view.tls,
    });
    assert.equal(rebuilt.static_mount, 'alias');
    assert.deepEqual(rebuilt.predicates?.path, ['/test/**']);
  });
});
