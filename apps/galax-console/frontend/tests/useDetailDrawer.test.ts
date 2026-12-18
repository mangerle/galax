import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { useDetailDrawer } from '../src/composables/useDetailDrawer.ts';

interface DetailItem {
  id: string;
}

describe('useDetailDrawer 列表详情抽屉状态测试', () => {
  it('打开时记录当前条目，关闭时保留记录避免退场动画内容闪空', () => {
    const { detailOpen, detailRecord, openDetail, closeDetail } = useDetailDrawer<DetailItem>();
    assert.equal(detailOpen.value, false);
    assert.equal(detailRecord.value, null);

    openDetail({ id: 'a' });
    assert.equal(detailOpen.value, true);
    assert.deepEqual(detailRecord.value, { id: 'a' });

    closeDetail();
    assert.equal(detailOpen.value, false);
    assert.deepEqual(detailRecord.value, { id: 'a' });

    openDetail({ id: 'b' });
    assert.equal(detailOpen.value, true);
    assert.deepEqual(detailRecord.value, { id: 'b' });
  });
});
