<template>
  <AppDrawer
    :title="drawerTitle"
    size="md"
    :open="open"
    :dirty="isDirty"
    :submitting="submitting"
    submit-text="保存配置"
    :submit-disabled="submitDisabled"
    @close="emit('close')"
    @submit="handleSubmit"
  >
    <div v-if="plugin" class="plugin-meta">
      <h4 class="plugin-meta-title">{{ formatPluginTitle(plugin.title, plugin.name) }}</h4>
      <p class="plugin-meta-desc">{{ plugin.description }}</p>
    </div>

    <a-form layout="vertical">
      <a-form-item label="插件启用状态">
        <div class="switch-row">
          <span>{{ enableSwitchDesc }}</span>
          <a-switch v-model:checked="formState.enabled" />
        </div>
      </a-form-item>
      <a-alert
        v-if="disabledWithoutConfig"
        type="info"
        show-icon
        class="plugin-alert"
        message="插件当前处于停用状态：开启「插件启用状态」后保存才会写入配置文件。"
      />
      <a-alert
        v-else-if="disableOnSave"
        type="warning"
        show-icon
        class="plugin-alert"
        message="保存后将停用该插件，并从配置文件中移除其配置。"
      />

      <a-form-item label="执行优先级 (order)" :tooltip="priorityTooltip">
        <a-input-number
          v-model:value="formState.priority"
          class="field-full"
          :placeholder="scope === 'global' ? '请输入优先级数值，例如 -100' : '请输入优先级数值，例如 0'"
        />
      </a-form-item>

      <a-tabs v-model:activeKey="activeTabKey" class="plugin-tabs" @change="handleTabChange">
        <a-tab-pane key="form" tab="表单配置">
          <a-alert
            v-if="!isYamlValid"
            type="warning"
            show-icon
            class="plugin-alert"
            message="检测到当前 YAML 语法存在错误，请先切回“YAML 配置”修复格式后再使用表单。"
          />

          <div v-else class="plugin-form-body">
            <component
              v-if="activeFormComponent"
              :is="activeFormComponent"
              v-model="formState.configYaml"
            />
            <a-empty
              v-else
              description="该自定义插件未定义表单 Schema，请使用“YAML 配置”进行文本编辑"
            />
          </div>
        </a-tab-pane>

        <a-tab-pane key="yaml" tab="YAML 配置">
          <a-form-item label="YAML 参数">
            <template #extra>
              支持 Tab 缩进与一键格式化，表单与 YAML 会保持双向同步。
            </template>
            <YamlCodeEditor
              v-model="formState.configYaml"
              :error-message="isYamlValid ? '' : yamlError"
              :error-line="yamlErrorLine"
              @blur="validateYamlSyntax"
            />
          </a-form-item>
          <a-alert
            v-if="!isYamlValid"
            type="error"
            show-icon
            :message="yamlErrorLine ? `YAML 语法错误（第 ${yamlErrorLine} 行）：${yamlError}` : `YAML 语法错误：${yamlError}`"
          />
        </a-tab-pane>
      </a-tabs>
    </a-form>
  </AppDrawer>
</template>

<script lang="ts" setup>
import { computed, onUnmounted, reactive, ref, watch } from 'vue';
import { message } from 'ant-design-vue';
import * as jsYaml from 'js-yaml';
import type { PluginConfigPayload, PluginViewItem } from '../types/console';
import { resolvePluginFormComponent } from '../views/plugin/registry';
import AppDrawer from './AppDrawer.vue';
import YamlCodeEditor from './YamlCodeEditor.vue';
import { useFormDirty } from '../composables/useFormDirty';
import { formatPluginTitle } from '../utils/pluginTitle';
import { extractYamlErrorLine } from '../utils/yamlHighlight';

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
const yamlError = ref('');
const yamlErrorLine = ref<number | null>(null);

const formState = reactive({
  enabled: false,
  priority: 0,
  configYaml: '',
});
const { isDirty, resetBaseline } = useFormDirty(() => formState);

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

// 插件目前处于停用状态且未开启：后端禁用语义会移除配置，禁止无意义保存并给出说明
const disabledWithoutConfig = computed(
  () => Boolean(props.plugin) && !formState.enabled && !props.plugin?.enabled
);

const disableOnSave = computed(
  () => Boolean(props.plugin?.enabled) && !formState.enabled
);

const submitDisabled = computed(() => !props.plugin || !isYamlValid.value || disabledWithoutConfig.value);

const validateYamlSyntax = (): boolean => {
  const yamlStr = formState.configYaml;
  if (!yamlStr || !yamlStr.trim()) {
    isYamlValid.value = true;
    yamlError.value = '';
    yamlErrorLine.value = null;
    return true;
  }
  try {
    jsYaml.load(yamlStr);
    isYamlValid.value = true;
    yamlError.value = '';
    yamlErrorLine.value = null;
    return true;
  } catch (error) {
    isYamlValid.value = false;
    const rawMessage = error instanceof Error ? error.message : 'YAML 解析失败';
    yamlError.value = rawMessage.split('\n')[0];
    yamlErrorLine.value = extractYamlErrorLine(error);
    return false;
  }
};

let yamlValidateTimer: ReturnType<typeof setTimeout> | null = null;

watch(
  () => formState.configYaml,
  () => {
    if (!props.open) return;
    if (yamlValidateTimer !== null) {
      clearTimeout(yamlValidateTimer);
    }
    yamlValidateTimer = setTimeout(() => {
      yamlValidateTimer = null;
      validateYamlSyntax();
    }, 180);
  }
);

onUnmounted(() => {
  if (yamlValidateTimer !== null) {
    clearTimeout(yamlValidateTimer);
  }
});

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
  if (!validateYamlSyntax()) {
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

<style scoped>
.plugin-meta {
  margin-bottom: var(--space-5);
}

.plugin-meta-title {
  margin: 0 0 var(--space-1);
  font-size: var(--font-size-lg);
  font-weight: 600;
  color: var(--color-text-heading);
}

.plugin-meta-desc {
  margin: 0;
  font-size: var(--font-size-sm);
  line-height: 1.6;
  color: var(--color-text-tertiary);
}

.plugin-alert {
  margin-bottom: var(--space-4);
}

.plugin-tabs {
  margin-top: var(--space-4);
}

.plugin-tabs :deep(.ant-tabs-nav) {
  margin-bottom: var(--space-4);
}

.plugin-form-body {
  padding-top: var(--space-2);
}
</style>
