import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  buildDiscoveryPayload,
  hydrateDiscoveryForm,
} from '../src/views/discovery/components/discoveryFormTypes.ts';

describe('discoveryFormTypes 发现源表单编解码测试', () => {
  it('静态发现源回填嵌套实例与元数据并可往返构建载荷', () => {
    const hydrated = hydrateDiscoveryForm({
      id: 'static-local',
      type: 'Static',
      enabled: true,
      active: true,
      config: {
        services: {
          'user-service': [
            { ip: '10.0.0.1', port: 8080, weight: 120, metadata: { version: 'v1' } },
          ],
        },
      },
    });
    assert.equal(hydrated.staticConfig.services.length, 1);
    assert.equal(hydrated.staticConfig.services[0].name, 'user-service');
    assert.equal(hydrated.staticConfig.services[0].instances[0].port, 8080);
    assert.deepEqual(hydrated.staticConfig.services[0].instances[0].metadata, [
      { key: 'version', value: 'v1' },
    ]);

    const result = buildDiscoveryPayload(hydrated);
    assert.equal(result.ok, true);
    if (!result.ok) return;
    assert.deepEqual(result.payload, {
      type: 'Static',
      id: 'static-local',
      enabled: true,
      services: {
        'user-service': [
          { ip: '10.0.0.1', port: 8080, weight: 120, metadata: { version: 'v1' } },
        ],
      },
    });
  });

  it('编辑模式保留已脱敏密码占位并校验必填项', () => {
    const hydrated = hydrateDiscoveryForm({
      id: 'nacos-1',
      type: 'Nacos',
      enabled: false,
      active: false,
      config: {
        server_addr: 'http://127.0.0.1:8848',
        password: '******',
      },
    });
    assert.equal(hydrated.nacosConfig.password, '******');
    assert.equal(hydrated.enabled, false);

    const invalid = buildDiscoveryPayload({
      ...hydrated,
      id: '',
    });
    assert.equal(invalid.ok, false);
    if (!invalid.ok) assert.match(invalid.warning, /ID/);
  });
});
