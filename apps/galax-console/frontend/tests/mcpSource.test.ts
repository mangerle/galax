import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { formatOpenapiSource } from '../src/utils/mcpSource.ts';

describe('mcpSource OpenAPI 来源摘要测试', () => {
  it('覆盖缺省、本地路径、远程地址与内联文本四种来源', () => {
    assert.equal(formatOpenapiSource(undefined), '-');
    assert.equal(formatOpenapiSource({ type: 'local', path: '/etc/openapi.yaml' }), '本地: /etc/openapi.yaml');
    assert.equal(
      formatOpenapiSource({ type: 'remote', url: 'https://example.com/openapi.json' }),
      '远程: https://example.com/openapi.json'
    );
    assert.equal(formatOpenapiSource({ type: 'inline', content: 'openapi: 3.0.0' }), '内联文本 (14 字符)');
  });
});
