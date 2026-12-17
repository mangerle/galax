<template>
  <div class="source-config-card">
    <a-form-item label="服务器 URL" required>
      <div
        v-for="(item, idx) in modelValue.service_urls"
        :key="idx"
        style="display: flex; gap: 8px; margin-bottom: 8px"
      >
        <a-input
          v-model:value="item.url"
          placeholder="如 http://127.0.0.1:8761/eureka"
          style="flex: 1"
        />
        <a-button
          type="text"
          danger
          :disabled="modelValue.service_urls.length <= 1"
          @click="modelValue.service_urls.splice(idx, 1)"
        >
          <template #icon><DeleteOutlined /></template>
        </a-button>
      </div>
      <a-button type="dashed" block @click="modelValue.service_urls.push({ url: '' })">
        <template #icon><PlusOutlined /></template> 添加服务器 URL
      </a-button>
    </a-form-item>
    <a-row :gutter="16">
      <a-col :xs="24" :sm="8">
        <a-form-item label="刷新周期 (秒)">
          <a-input-number
            v-model:value="modelValue.refresh_interval_secs"
            :min="1"
            :max="3600"
            style="width: 100%"
          />
          <span class="form-hint">默认 5 秒</span>
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="8">
        <a-form-item label="用户名">
          <a-input v-model:value="modelValue.username" placeholder="可选" autocomplete="off" />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="8">
        <a-form-item label="密码">
          <a-input-password
            v-model:value="modelValue.password"
            :placeholder="mode === 'edit' ? '不修改则保持不变' : '可选'"
            autocomplete="new-password"
          />
        </a-form-item>
      </a-col>
    </a-row>
  </div>
</template>

<script setup lang="ts">
import { DeleteOutlined, PlusOutlined } from '@ant-design/icons-vue';
import type { EurekaSourceForm } from './discoveryFormTypes';

defineProps<{
  modelValue: EurekaSourceForm;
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

.form-hint {
  font-size: 12px;
  color: #94a3b8;
}
</style>
