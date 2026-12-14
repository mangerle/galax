<template>
  <div>
    <a-form-item label="IP 白名单 (Allow List)">
      <a-select v-model:value="formState.allow_list" mode="tags" style="width: 100%" placeholder="输入 IP 或网段并按回车，例如: 192.168.1.100 或 10.0.0.0/24" @change="syncFormToYaml" />
    </a-form-item>
    <a-form-item label="IP 黑名单 (Deny List)">
      <a-select v-model:value="formState.deny_list" mode="tags" style="width: 100%" placeholder="输入 IP 或网段并按回车" @change="syncFormToYaml" />
    </a-form-item>
    <a-form-item label="信任 X-Forwarded-For">
      <a-switch v-model:checked="formState.trust_x_forwarded_for" @change="syncFormToYaml" />
      <span style="margin-left: 8px; color: rgba(0,0,0,0.45)">网关前置可信代理时开启，以代理传递的客户端 IP 进行匹配</span>
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { reactive } from 'vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive({
  allow_list: [] as string[],
  deny_list: [] as string[],
  trust_x_forwarded_for: false,
});

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: ['allow_list', 'deny_list', 'trust_x_forwarded_for'],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      formState.allow_list = Array.isArray(obj.allow_list) ? (obj.allow_list as string[]) : [];
      formState.deny_list = Array.isArray(obj.deny_list) ? (obj.deny_list as string[]) : [];
      formState.trust_x_forwarded_for = obj.trust_x_forwarded_for === true;
    },
    toObject: () => ({
      allow_list: formState.allow_list,
      deny_list: formState.deny_list,
      trust_x_forwarded_for: formState.trust_x_forwarded_for,
    }),
  }
);
</script>
