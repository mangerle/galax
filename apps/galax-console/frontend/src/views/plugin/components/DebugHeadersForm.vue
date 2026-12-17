<template>
  <div>
    <a-row :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item label="触发请求头 (Trigger Header)" required tooltip="客户端发起请求时需携带的诊断触发头（默认 X-Debug）">
          <a-input v-model:value="formState.trigger_header" placeholder="X-Debug" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="触发匹配值 (Trigger Value)" tooltip="Header 必须满足的取值（例如 true 或自定义 Token，留空表示只要存在该 Header 即可触发）">
          <a-input v-model:value="formState.trigger_value" placeholder="true (留空匹配任意值)" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
    </a-row>

    <a-divider orientation="left" style="font-size: 14px">选择注入的调试响应头</a-divider>

    <a-form-item label="注入网关总耗时 (X-Debug-Duration-Ms)" tooltip="注入从请求进入网关到响应完成的总毫秒耗时">
      <a-switch v-model:checked="formState.include_duration" @change="syncFormToYaml" />
    </a-form-item>

    <a-form-item label="注入路由 ID (X-Debug-Route-Id)" tooltip="注入命中匹配的路由唯一标识">
      <a-switch v-model:checked="formState.include_route_id" @change="syncFormToYaml" />
    </a-form-item>

    <a-form-item label="注入命中插件列表 (X-Debug-Plugins)" tooltip="注入本请求在网关中依次执行的插件链列表">
      <a-switch v-model:checked="formState.include_plugins" @change="syncFormToYaml" />
    </a-form-item>

    <a-form-item label="注入上游目标 (X-Debug-Upstream)" tooltip="注入实际被选中的上游后端服务节点">
      <a-switch v-model:checked="formState.include_upstream" @change="syncFormToYaml" />
    </a-form-item>

    <a-form-item label="注入网关节点标识 (X-Debug-Node)" tooltip="注入处理该请求的网关物理机或容器 Hostname 节点名">
      <a-switch v-model:checked="formState.include_node" @change="syncFormToYaml" />
    </a-form-item>

    <a-form-item v-if="formState.include_node" label="自定义节点名称 (Node Name)" tooltip="留空则自动读取环境变量 HOSTNAME">
      <a-input v-model:value="formState.node_name" placeholder="gateway-node-01" @change="syncFormToYaml" />
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { reactive } from 'vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive<{
  trigger_header: string;
  trigger_value: string;
  include_duration: boolean;
  include_route_id: boolean;
  include_plugins: boolean;
  include_upstream: boolean;
  include_node: boolean;
  node_name: string;
}>({
  trigger_header: 'X-Debug',
  trigger_value: 'true',
  include_duration: true,
  include_route_id: true,
  include_plugins: true,
  include_upstream: true,
  include_node: false,
  node_name: '',
});

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: [
      'trigger_header',
      'trigger_value',
      'include_duration',
      'include_route_id',
      'include_plugins',
      'include_upstream',
      'include_node',
      'node_name',
    ],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      formState.trigger_header =
        typeof obj.trigger_header === 'string' && obj.trigger_header
          ? obj.trigger_header
          : 'X-Debug';
      formState.trigger_value = typeof obj.trigger_value === 'string' ? obj.trigger_value : '';
      formState.include_duration = obj.include_duration !== false;
      formState.include_route_id = obj.include_route_id !== false;
      formState.include_plugins = obj.include_plugins !== false;
      formState.include_upstream = obj.include_upstream !== false;
      formState.include_node = obj.include_node === true;
      formState.node_name = typeof obj.node_name === 'string' ? obj.node_name : '';
    },
    toObject: () => {
      const obj: Record<string, unknown> = {
        trigger_header: formState.trigger_header || 'X-Debug',
        include_duration: formState.include_duration,
        include_route_id: formState.include_route_id,
        include_plugins: formState.include_plugins,
        include_upstream: formState.include_upstream,
        include_node: formState.include_node,
      };
      if (formState.trigger_value) {
        obj.trigger_value = formState.trigger_value;
      }
      if (formState.include_node && formState.node_name) {
        obj.node_name = formState.node_name;
      }
      return obj;
    },
  }
);
</script>
