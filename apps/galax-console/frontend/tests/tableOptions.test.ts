import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { resolveRowNumber } from '../src/utils/tableOptions.ts';

describe('tableOptions 表格序号计算测试', () => {
  it('首页从 1 开始连续编号', () => {
    assert.equal(resolveRowNumber({ current: 1, pageSize: 20 }, 0), 1);
    assert.equal(resolveRowNumber({ current: 1, pageSize: 20 }, 4), 5);
  });

  it('跨页时按当前页起始偏移保持连续编号', () => {
    assert.equal(resolveRowNumber({ current: 2, pageSize: 20 }, 0), 21);
    assert.equal(resolveRowNumber({ current: 3, pageSize: 10 }, 9), 30);
  });

  it('分页信息缺省或非法值时降级为默认首屏', () => {
    assert.equal(resolveRowNumber(undefined, 0), 1);
    assert.equal(resolveRowNumber({ current: 0, pageSize: 0 }, 2), 3);
  });
});
