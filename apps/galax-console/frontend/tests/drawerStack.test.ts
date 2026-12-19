import assert from 'node:assert/strict';
import { beforeEach, describe, it } from 'node:test';
import {
  allocateDrawerId,
  isTopDrawer,
  pushDrawerToStack,
  removeDrawerFromStack,
  resetDrawerStackForTest,
} from '../src/utils/drawerStack.ts';

describe('drawerStack 嵌套抽屉快捷键层级栈测试', () => {
  beforeEach(() => {
    resetDrawerStackForTest();
  });

  it('仅最顶层打开的抽屉被识别为栈顶，关闭后恢复下层抽屉', () => {
    const outer = allocateDrawerId();
    const inner = allocateDrawerId();

    pushDrawerToStack(outer);
    assert.equal(isTopDrawer(outer), true);

    pushDrawerToStack(inner);
    assert.equal(isTopDrawer(outer), false);
    assert.equal(isTopDrawer(inner), true);

    removeDrawerFromStack(inner);
    assert.equal(isTopDrawer(outer), true);
    assert.equal(isTopDrawer(inner), false);
  });

  it('重复推入已存在抽屉时将其提升至栈顶且不产生重复项', () => {
    const first = allocateDrawerId();
    const second = allocateDrawerId();

    pushDrawerToStack(first);
    pushDrawerToStack(second);
    pushDrawerToStack(first);

    assert.equal(isTopDrawer(first), true);
    removeDrawerFromStack(first);
    assert.equal(isTopDrawer(second), true);
  });
});
