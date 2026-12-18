import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  buildRouteDefinition,
  createEmptyRouteForm,
  describeAliasPathHint,
  describeHostMatcher,
  hydrateRouteForm,
  joinDirectHost,
  splitDirectHost,
  validateRoutePaths,
} from '../src/views/route/components/routeFormState.ts';
import { routeDefToView } from '../src/utils/routeCodec.ts';

describe('routeFormState 路由表单状态编解码测试', () => {
  it('直连连接协议拆分与拼装保持幂等', () => {
    assert.deepEqual(splitDirectHost('https://api.example.com:8443'), {
      protocol: 'https://',
      host: 'api.example.com:8443',
    });
    assert.deepEqual(splitDirectHost('127.0.0.1:8080'), {
      protocol: 'http://',
      host: '127.0.0.1:8080',
    });
    assert.equal(joinDirectHost('h2://', 'h2://backend:9000'), 'h2://backend:9000');
    assert.equal(joinDirectHost('http://', '127.0.0.1:8080'), 'http://127.0.0.1:8080');
  });

  it('从视图回填后构建定义不修改表单状态并保留超时配置', () => {
    const view = routeDefToView({
      id: 'api-route',
      uri: 'https://127.0.0.1:8080',
      order: 5,
      timeout: { connect: 2, tcp_keepalive: { idle: 60 } },
      predicates: {
        path: ['/api/**'],
        host: ['api.example.com'],
      },
    });
    const form = hydrateRouteForm(view);
    assert.equal(form.directProtocol, 'https://');
    assert.equal(form.directHost, '127.0.0.1:8080');
    assert.equal(form.timeoutEnabled, true);
    assert.equal(form.keepaliveEnabled, true);

    const def = buildRouteDefinition(form);
    assert.equal(def.id, 'api-route');
    assert.equal(def.order, 5);
    assert.equal(def.uri, 'https://127.0.0.1:8080');
    assert.deepEqual(def.predicates?.host, ['api.example.com']);
    assert.deepEqual(def.timeout, { connect: 2, tcp_keepalive: { idle: 60 } });
    assert.equal(form.directHost, '127.0.0.1:8080', '构建载荷不得原地修改表单值');
  });

  it('空白表单、路径校验与提示文案', () => {
    const form = createEmptyRouteForm();
    assert.deepEqual(form.paths, ['']);
    assert.equal(validateRoutePaths(['', '   ']), '请至少填写一条非空匹配路径');
    assert.equal(validateRoutePaths(['/api/**']), null);
    assert.match(describeHostMatcher({ type: 'Regex', pattern: '^a$' }), /原始 Host 正则/);
    assert.match(describeHostMatcher({ type: 'Prefix', value: 'beta.' }), /Host 前缀匹配/);
    assert.equal(describeHostMatcher(null), '');

    form.upstreamType = 'static';
    form.staticMount = 'alias';
    form.paths = ['/test'];
    assert.match(describeAliasPathHint(form), /\/test/);
    form.paths = ['/test/**'];
    assert.equal(describeAliasPathHint(form), '');
  });
});
