<template>
  <AppDrawer
    ref="drawerRef"
    :title="drawerTitle"
    :width="640"
    :open="open"
    :dirty="isDirty"
    :submitting="submitting"
    @close="emit('close')"
  >
    <div v-if="plugin" style="margin-bottom: 24px">
      <h4 style="font-weight: bold; margin-bottom: 4px">{{ plugin.title }}</h4>
      <p style="color: rgba(0, 0, 0, 0.45)">{{ plugin.description }}</p>
    </div>

    <a-form layout="vertical">
      <a-form-item label="插件启用状态">
        <div style="display: flex; justify-content: space-between; align-items: center">
          <span>{{ enableSwitchDesc }}</span>
          <a-switch v-model:checked="formState.enabled" />
        </div>
      </a-form-item>

      <a-form-item label="执行优先级 (order)" :tooltip="priorityTooltip">
        <a-input-number
          v-model:value="formState.priority"
          style="width: 100%"
          :placeholder="scope === 'global' ? '请输入优先级数值，例如 -100' : '请输入优先级数值，例如 0'"
        />
      </a-form-item>

      <a-tabs v-model:activeKey="activeTabKey" @change="handleTabChange" style="margin-top: 16px">
        <a-tab-pane key="form" tab="表单配置">
          <div v-if="!isYamlValid" style="margin-bottom: 16px">
            <a-alert
              message="检测到当前 YAML 语法存在错误，请先切回“YAML配置”进行格式修复以生成表单。"
              type="warning"
              show-icon
            />
          </div>

          <div v-else style="padding-top: 8px">
            <component
              v-if="activeFormComponent"
              :is="activeFormComponent"
              v-model="formState.configYaml"
            />
            <a-empty
              v-else
              description="该自定义插件未定义表单 Schema，请使用“YAML配置”进行文本修改"
            />
          </div>
        </a-tab-pane>

        <a-tab-pane key="yaml" tab="YAML配置">
          <a-form-item label="YAML 参数">
            <template #extra>
              请输入标准格式的 YAML 内容进行参数修改。
            </template>
            <a-textarea
              v-model:value="formState.configYaml"
              :rows="12"
              style="font-family: monospace; font-size: 13px"
              placeholder="# 请输入 YAML 配置"
              @blur="validateYamlSyntax"
            />
          </a-form-item>
        </a-tab-pane>
      </a-tabs>
    </a-form>

    <template #extra>
      <a-space>
        <a-button :disabled="submitting" @click="requestClose">取消</a-button>
        <a-button type="primary" :loading="submitting" @click="handleSubmit">保存配置</a-button>
      </a-space>
    </template>
  </AppDrawer>
</template>

<script lang="ts" setup>
import { computed, reactive, ref, watch } from 'vue';
import { message } from 'ant-design-vue';
import * as jsYaml from 'js-yaml';
import type { PluginConfigPayload, PluginViewItem } from '../types/console';
import { resolvePluginFormComponent } from '../views/plugin/registry';
import AppDrawer from './AppDrawer.vue';
import { useFormDirty } from '../composables/useFormDirty';

const props = withDefaults(
  defineProps<{
    open: boolean;
    plugin: PluginViewItem | null;
    scope: 'global' | 'route';
    routeName?: string;
    submitting?: boolean;
  }>(),
  {
    routeName: '',
    submitting: false,
  }
);

const emit = defineEmits<{
  (e: 'close'): void;
  (e: 'submit', payload: PluginConfigPayload): void;
}>();

const activeTabKey = ref('form');
const isYamlValid = ref(true);

const formState = reactive({
  enabled: false,
  priority: 0,
  configYaml: '',
});
const drawerRef = ref<InstanceType<typeof AppDrawer> | null>(null);
const { isDirty, resetBaseline } = useFormDirty(() => formState);
const requestClose = () => {
  drawerRef.value?.requestClose();
};

const defaultPriority = computed(() => (props.scope === 'global' ? -100 : 0));

const drawerTitle = computed(() => {
  if (props.scope === 'route' && props.routeName) {
    return `配置路由插件 (${props.routeName})`;
  }
  return '配置策略插件';
});

const enableSwitchDesc = computed(() =>
  props.scope === 'global'
    ? '是否在网关全局激活此策略插件'
    : '是否在此路由上激活此策略插件'
);

const priorityTooltip = computed(() =>
  props.scope === 'global'
    ? '控制全局策略插件的执行顺序。数值越小越优先执行。默认路由级插件优先级为 0，若希望全局插件在路由插件之前执行，建议设为负数（如 -100）。'
    : '控制路由级策略插件的执行顺序。数值越小越优先执行，默认值为 0。'
);

const activeFormComponent = computed(() => resolvePluginFormComponent(props.plugin?.name));

const validateYamlSyntax = () => {
  const yamlStr = formState.configYaml;
  if (!yamlStr || !yamlStr.trim()) {
    isYamlValid.value = true;
    return;
  }
  try {
    jsYaml.load(yamlStr);
    isYamlValid.value = true;
  } catch {
    isYamlValid.value = false;
  }
};

watch(
  () => [props.open, props.plugin] as const,
  ([isOpen, plugin]) => {
    if (!isOpen || !plugin) return;
    formState.enabled = plugin.enabled;
    formState.priority = plugin.priority !== undefined ? plugin.priority : defaultPriority.value;
    const hasForm = Boolean(resolvePluginFormComponent(plugin.name));
    formState.configYaml = plugin.configYaml || '';
    activeTabKey.value = hasForm ? 'form' : 'yaml';
    validateYamlSyntax();
    resetBaseline();
  },
  { immediate: true }
);

const handleTabChange = (key: string) => {
  if (key === 'form') {
    validateYamlSyntax();
  }
};

const handleSubmit = () => {
  if (!props.plugin) return;
  if (!formState.enabled && !props.plugin.enabled) {
    message.warning('请先开启「插件启用状态」，否则配置不会保存到配置文件');
    return;
  }
  validateYamlSyntax();
  if (!isYamlValid.value) {
    message.warning('YAML 语法有误，请修正后再保存');
    return;
  }
  emit('submit', {
    enabled: formState.enabled,
    configYaml: formState.configYaml,
    priority: formState.priority,
  });
};
</script>
