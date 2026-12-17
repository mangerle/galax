<template>
  <div class="source-config-card">
    <a-form-item label="服务器地址" required>
      <a-input v-model:value="modelValue.server_addr" placeholder="如 http://127.0.0.1:8848" />
    </a-form-item>
    <a-form-item label="命名空间 (namespace)">
      <a-input v-model:value="modelValue.namespace" placeholder="可选，留空为 public" />
    </a-form-item>
    <a-form-item label="分组 (group)">
      <a-input v-model:value="modelValue.group" placeholder="可选，默认 DEFAULT_GROUP" />
    </a-form-item>
    <a-row :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item label="用户名">
          <a-input v-model:value="modelValue.username" placeholder="可选" autocomplete="off" />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="密码">
          <a-input-password
            v-model:value="modelValue.password"
            :placeholder="mode === 'edit' ? '不修改则保持不变(清空会删除密码)' : '可选'"
            autocomplete="new-password"
          />
        </a-form-item>
      </a-col>
    </a-row>
  </div>
</template>

<script setup lang="ts">
import type { NacosSourceForm } from './discoveryFormTypes';

defineProps<{
  modelValue: NacosSourceForm;
  mode: 'add' | 'edit';
}>();
</script>

<style scoped>
.source-config-card {
  background: #f8fafc;
  border: 1px solid #e2e8f0;
  border-radius: 8px;
  padding: 16px;
  margin-top: 8px;
}
</style>
