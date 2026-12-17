<template>
  <div class="source-config-card">
    <a-form-item label="服务名" required>
      <a-input
        v-model:value="modelValue.service_name"
        placeholder="路由 lb:// 引用的服务名, 如 my-api"
      />
    </a-form-item>
    <a-form-item label="域名" required>
      <a-input
        v-model:value="modelValue.domain"
        placeholder="待解析的域名, 如 api.example.com"
      />
    </a-form-item>
    <a-row :gutter="16">
      <a-col :xs="24" :sm="8">
        <a-form-item label="端口">
          <a-input-number
            v-model:value="modelValue.port"
            placeholder="留空自动 80/443"
            :min="1"
            :max="65535"
            style="width: 100%"
          />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="8">
        <a-form-item label="解析间隔 (秒)">
          <a-input-number
            v-model:value="modelValue.resolve_interval_secs"
            :min="0"
            :max="86400"
            style="width: 100%"
          />
          <span class="form-hint">0 = 仅解析一次, 默认 30</span>
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="8">
        <a-form-item label="IP 版本">
          <a-select v-model:value="modelValue.ip_version" style="width: 100%">
            <a-select-option value="ipv4">仅 IPv4</a-select-option>
            <a-select-option value="ipv6">仅 IPv6</a-select-option>
            <a-select-option value="both">IPv4 + IPv6</a-select-option>
          </a-select>
        </a-form-item>
      </a-col>
    </a-row>
  </div>
</template>

<script setup lang="ts">
import type { DnsSourceForm } from './discoveryFormTypes';

defineProps<{
  modelValue: DnsSourceForm;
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
