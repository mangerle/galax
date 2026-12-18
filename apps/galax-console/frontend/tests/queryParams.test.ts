import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  readQueryBoolean,
  readQueryOptionalString,
  readQueryPositiveInt,
  readQueryString,
  readQueryStringList,
} from '../src/utils/queryParams.ts';

describe('queryParams 路由参数解析测试', () => {
  it('读取字符串、可选字符串与重复参数数组', () => {
    assert.equal(readQueryString({ name: 'api' }, 'name'), 'api');
    assert.equal(readQueryString({}, 'name'), '');
    assert.equal(readQueryString({ name: ['first', 'second'] }, 'name'), 'first');
    assert.equal(readQueryOptionalString({ type: '  ' }, 'type'), undefined);
    assert.equal(readQueryOptionalString({ type: ['Nacos'] }, 'type'), 'Nacos');
    assert.deepEqual(readQueryStringList({ names: ['a', 'b'] }, 'names'), ['a', 'b']);
    assert.deepEqual(readQueryStringList({ names: 'single' }, 'names'), ['single']);
    assert.deepEqual(readQueryStringList({ names: ['', ' '] }, 'names'), []);
    assert.deepEqual(readQueryStringList({}, 'names'), []);
  });

  it('读取布尔值与正整数并在非法输入时回退', () => {
    assert.equal(readQueryBoolean({ enabled: 'true' }, 'enabled'), true);
    assert.equal(readQueryBoolean({ enabled: '1' }, 'enabled'), true);
    assert.equal(readQueryBoolean({ enabled: 'false' }, 'enabled'), false);
    assert.equal(readQueryBoolean({ enabled: '0' }, 'enabled'), false);
    assert.equal(readQueryBoolean({ enabled: 'yes' }, 'enabled'), undefined);
    assert.equal(readQueryPositiveInt({ page: '3' }, 'page', 1), 3);
    assert.equal(readQueryPositiveInt({ page: '0' }, 'page', 1), 1);
    assert.equal(readQueryPositiveInt({ page: 'abc' }, 'page', 20), 20);
    assert.equal(readQueryPositiveInt({}, 'pageSize', 20), 20);
  });
});
