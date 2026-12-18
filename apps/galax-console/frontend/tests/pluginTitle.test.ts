import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { formatPluginTitle } from '../src/utils/pluginTitle.ts';

describe('pluginTitle 标题格式化测试', () => {
  it('移除末尾英文插件标识括号并保留中文与常规技术名词', () => {
    assert.equal(formatPluginTitle('自适应过载保护 (AdaptiveConcurrency)'), '自适应过载保护');
    assert.equal(formatPluginTitle('API Key 鉴权 (ApiKey)'), 'API Key 鉴权');
    assert.equal(formatPluginTitle('Header 头修饰（Header）'), 'Header 头修饰');
    assert.equal(formatPluginTitle('Basic Auth 账密鉴权 (BasicAuth)'), 'Basic Auth 账密鉴权');
  });

  it('无括号后缀或空标题时保持安全回退', () => {
    assert.equal(formatPluginTitle('限流保护'), '限流保护');
    assert.equal(formatPluginTitle('  '), '');
    assert.equal(formatPluginTitle('', 'FallbackName'), 'FallbackName');
    assert.equal(formatPluginTitle(' (CustomPlugin) ', 'CustomPlugin'), 'CustomPlugin');
  });
});
