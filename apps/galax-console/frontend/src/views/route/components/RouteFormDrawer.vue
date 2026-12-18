<template>
  <AppDrawer
    ref="drawerRef"
    :title="isEdit ? '编辑路由' : '创建路由'"
    size="md"
    :open="open"
    :dirty="isDirty"
    :submitting="submitting"
    :submit-text="isEdit ? '保存' : '创建'"
    @close="emit('close')"
    @submit="handleSubmit"
  >
    <a-form ref="formRef" :model="formState" layout="vertical" scroll-to-first-error>
      <RouteMatchFields :form="formState" :is-edit="isEdit" :domain-options="domainOptions" />
      <RouteUpstreamFields :form="formState" :services="services" :static-sites="staticSites" />
    </a-form>
  </AppDrawer>
</template>

<script lang="ts" setup>
import { reactive, ref, watch } from 'vue';
import { message } from 'ant-design-vue';
import AppDrawer from '../../../components/AppDrawer.vue';
import { useFormDirty } from '../../../composables/useFormDirty';
import type { RouteDefinitionDto, RouteView } from '../../../utils/routeCodec';
import RouteMatchFields from './RouteMatchFields.vue';
import RouteUpstreamFields from './RouteUpstreamFields.vue';
import {
  buildRouteDefinition,
  createEmptyRouteForm,
  hydrateRouteForm,
  type RouteFormState,
} from './routeFormState';

const props = withDefaults(
  defineProps<{
    open: boolean;
    isEdit: boolean;
    record: RouteView | null;
    services: Array<{ name: string }>;
    staticSites: string[];
    domainOptions: Array<{ label: string; value: string }>;
    submitting?: boolean;
  }>(),
  { submitting: false }
);

const emit = defineEmits<{
  (e: 'close'): void;
  (e: 'submit', payload: RouteDefinitionDto): void;
}>();

const formRef = ref();
const formState = reactive<RouteFormState>(createEmptyRouteForm());
const { isDirty, resetBaseline } = useFormDirty(() => formState);

watch(
  () => [props.open, props.isEdit, props.record] as const,
  ([isOpen, isEdit, record]) => {
    if (!isOpen) return;
    const nextState = isEdit && record ? hydrateRouteForm(record) : createEmptyRouteForm();
    Object.assign(formState, nextState);
    resetBaseline();
  },
  { immediate: true }
);

async function handleSubmit(): Promise<void> {
  try {
    await formRef.value.validate();
  } catch {
    message.warning('请检查表单中标红项，修正后再提交');
    return;
  }
  emit('submit', buildRouteDefinition(formState));
}
</script>
