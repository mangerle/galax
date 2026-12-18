import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { useListFilter } from '../src/composables/useListFilter.ts';

describe('useListFilter 受控筛选与分页状态测试', () => {
  it('草稿修改不影响生效快照，应用后同步且重置恢复初值', () => {
    const { draft, applied, apply, reset } = useListFilter({
      name: '',
      tags: [] as string[],
      enabled: undefined as boolean | undefined,
    });
    draft.name = 'api';
    draft.tags.push('v1');
    draft.enabled = false;
    assert.equal(applied.value.name, '');
    assert.deepEqual(applied.value.tags, []);
    assert.equal(applied.value.enabled, undefined);

    apply();
    assert.equal(applied.value.name, 'api');
    assert.deepEqual(applied.value.tags, ['v1']);
    assert.equal(applied.value.enabled, false);

    draft.tags.push('v2');
    assert.deepEqual(applied.value.tags, ['v1'], '生效快照与草稿数组不得共享引用');

    reset();
    assert.equal(draft.name, '');
    assert.deepEqual(draft.tags, []);
    assert.equal(draft.enabled, undefined);
    assert.equal(applied.value.name, '');
    assert.deepEqual(applied.value.tags, []);
  });

  it('文本防抖筛选在窗口结束后生效，重置基线不受外部恢复状态污染', async () => {
    const changes: string[] = [];
    const { draft, applied, scheduleApply, hydrate, reset } = useListFilter(
      { keyword: '', enabled: true },
      {
        debounceMs: 20,
        onChange: (filter) => {
          changes.push(filter.keyword);
        },
      }
    );

    hydrate({ keyword: 'from-url', enabled: false }, { page: 2, pageSize: 50 });
    assert.equal(applied.value.keyword, 'from-url');
    assert.equal(applied.value.enabled, false);

    draft.keyword = 'typed';
    scheduleApply();
    assert.equal(applied.value.keyword, 'from-url', '防抖窗口内不应立即生效');
    await new Promise((resolve) => setTimeout(resolve, 35));
    assert.equal(applied.value.keyword, 'typed');
    assert.deepEqual(changes, ['typed']);

    reset();
    assert.equal(draft.keyword, '');
    assert.equal(applied.value.keyword, '', '重置应恢复页面默认值而非 URL 恢复值');
    assert.equal(applied.value.enabled, true);
  });

  it('patchApplied 局部更新生效筛选并回到第一页', () => {
    const events: Array<{ names: string[]; page: number }> = [];
    const { draft, patchApplied, pagination } = useListFilter(
      { names: [] as string[] },
      {
        onChange: (filter, paging) => {
          events.push({ names: [...filter.names], page: paging.page });
        },
      }
    );
    pagination.value.onChange(3, 20);
    patchApplied({ names: ['route-a'] });
    assert.deepEqual(draft.names, ['route-a']);
    assert.deepEqual(events.at(-1), { names: ['route-a'], page: 1 });
    assert.deepEqual(events.at(-1)?.names, ['route-a']);
  });

  it('应用筛选回到第一页，分页变化触发回调并保持筛选条件', () => {
    const calls: Array<{ page: number; pageSize: number; name: string }> = [];
    const { draft, apply, pagination } = useListFilter(
      { name: '' },
      {
        initialPage: 3,
        onChange: (_filter, paging) => {
          calls.push({ ...paging, name: _filter.name });
        },
      }
    );
    draft.name = 'svc';
    apply();
    assert.equal(calls[0].page, 1);

    pagination.value.onChange(2, 50);
    assert.equal(calls.at(-1)?.page, 2);
    assert.equal(calls.at(-1)?.pageSize, 50);
    assert.equal(calls.at(-1)?.name, 'svc');
  });
});
