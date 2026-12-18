import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { reactive, ref } from 'vue';
import { usePluginYamlForm } from '../src/composables/usePluginYamlForm.ts';

describe('usePluginYamlForm 连续同步节流测试', () => {
  it('首次修改立即写回，窗口内连续修改合并为尾缘一次写回', async () => {
    const modelValue = ref('');
    const emitted: string[] = [];
    const formState = reactive({ count: 0 });
    const { syncFormToYaml } = usePluginYamlForm(
      () => modelValue.value,
      (val) => {
        emitted.push(val);
        modelValue.value = val;
      },
      {
        managedKeys: ['count'],
        emitOnEmpty: false,
        fromObject: (obj, isEmpty) => {
          if (isEmpty) return;
          formState.count = Number(obj.count ?? 0);
        },
        toObject: () => ({ count: formState.count }),
      }
    );

    formState.count = 1;
    syncFormToYaml();
    assert.equal(emitted.length, 1, '前缘修改应立即写回');
    assert.match(emitted[0], /count: 1/);

    formState.count = 2;
    syncFormToYaml();
    formState.count = 3;
    syncFormToYaml();
    assert.equal(emitted.length, 1, '节流窗口内的后续修改不应立即重复序列化');

    await new Promise((resolve) => setTimeout(resolve, 160));
    assert.equal(emitted.length, 2, '窗口结束应合并写回一次');
    assert.match(emitted[1], /count: 3/, '尾缘写回必须包含最新值');
  });
});
