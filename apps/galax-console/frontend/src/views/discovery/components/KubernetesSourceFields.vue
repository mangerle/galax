<template>
  <div class="source-config-card">
    <a-row :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item label="命名空间 (namespace)">
          <a-input v-model:value="modelValue.namespace" placeholder="可选，留空监听全集群" />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="标签选择器 (label_selector)">
          <a-input v-model:value="modelValue.label_selector" placeholder="可选，如 app=order" />
        </a-form-item>
      </a-col>
    </a-row>

    <a-form-item label="API Server 地址 (api_server)">
      <a-input
        v-model:value="modelValue.api_server"
        placeholder="集群内运行可留空（自动读取 KUBERNETES_SERVICE_HOST），集群外如 https://10.96.0.1:443"
      />
    </a-form-item>

    <a-row :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item label="Bearer Token">
          <a-input-password
            v-model:value="modelValue.bearer_token"
            :placeholder="mode === 'edit' ? '不修改则保持不变(清空会移除自定义 Token)' : '集群内留空自动读取 ServiceAccount Token'"
            autocomplete="new-password"
          />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="CA 根证书路径 (ca_cert_path)">
          <a-input
            v-model:value="modelValue.ca_cert_path"
            placeholder="集群内留空自动读取 serviceaccount/ca.crt"
          />
        </a-form-item>
      </a-col>
    </a-row>

    <a-row :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item label="刷新间隔 (秒)">
          <a-input-number
            v-model:value="modelValue.refresh_interval_secs"
            :min="1"
            :max="3600"
            style="width: 100%"
          />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="跳过 TLS 证书校验">
          <div class="switch-row">
            <span>仅建议本地测试环境开启</span>
            <a-switch v-model:checked="modelValue.insecure_skip_tls_verify" />
          </div>
        </a-form-item>
      </a-col>
    </a-row>
  </div>
</template>

<script setup lang="ts">
import type { KubernetesSourceForm } from './discoveryFormTypes';

defineProps<{
  modelValue: KubernetesSourceForm;
  mode: 'add' | 'edit';
}>();
</script>
