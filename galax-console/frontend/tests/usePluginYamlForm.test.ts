import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { nextTick, reactive, ref } from 'vue';
import * as jsYaml from 'js-yaml';
import { usePluginYamlForm } from '../src/composables/usePluginYamlForm.ts';

describe('usePluginYamlForm 防回环与未知字段保留测试', () => {
  it('添加空白输入行并同步 YAML 时不会触发自回环抹除空行', async () => {
    const modelValue = ref('');
    const formState = reactive<{ users: Array<{ username: string; password: string }> }>({
      users: [],
    });

    const { syncFormToYaml } = usePluginYamlForm(
      () => modelValue.value,
      (val) => {
        modelValue.value = val;
      },
      {
        managedKeys: ['users'],
        fromObject: (obj, isEmpty) => {
          if (isEmpty) {
            if (formState.users.length === 0) {
              formState.users.push({ username: '', password: '' });
            }
            return;
          }
          formState.users = Array.isArray(obj.users)
            ? (obj.users as Array<{ username: string; password: string }>)
            : [];
        },
        toObject: () => ({
          users: formState.users.filter((u) => u.username.trim() !== '' || u.password.trim() !== ''),
        }),
      }
    );

    await nextTick();
    assert.equal(formState.users.length, 1, '首次打开应保留初始化空行，不被自身回显清空');

    formState.users.push({ username: '', password: '' });
    syncFormToYaml();
    await nextTick();
    assert.equal(formState.users.length, 2, '点击新增空行后应完整保留，不得被 watch 回环抹除');
  });

  it('在表单中微调受管字段时保留原 YAML 中的未知高级字段不擦除', async () => {
    const initialYaml = jsYaml.dump({
      allow_list: ['10.0.0.0/8'],
      future_advanced_flag: true,
      custom_nested: { threshold: 42 },
    });
    const modelValue = ref(initialYaml);
    const formState = reactive({
      allow_list: [] as string[],
      deny_list: [] as string[],
    });

    const { syncFormToYaml } = usePluginYamlForm(
      () => modelValue.value,
      (val) => {
        modelValue.value = val;
      },
      {
        managedKeys: ['allow_list', 'deny_list'],
        fromObject: (obj, isEmpty) => {
          if (isEmpty) return;
          formState.allow_list = Array.isArray(obj.allow_list) ? (obj.allow_list as string[]) : [];
          formState.deny_list = Array.isArray(obj.deny_list) ? (obj.deny_list as string[]) : [];
        },
        toObject: () => ({
          allow_list: formState.allow_list,
          deny_list: formState.deny_list,
        }),
      }
    );

    formState.deny_list = ['192.168.1.99'];
    syncFormToYaml();
    await nextTick();

    const parsed = jsYaml.load(modelValue.value) as Record<string, unknown>;
    assert.deepEqual(parsed.allow_list, ['10.0.0.0/8']);
    assert.deepEqual(parsed.deny_list, ['192.168.1.99']);
    assert.equal(parsed.future_advanced_flag, true, '未知布尔字段应被保留');
    assert.deepEqual(parsed.custom_nested, { threshold: 42 }, '未知嵌套对象字段应被保留');
  });
});
