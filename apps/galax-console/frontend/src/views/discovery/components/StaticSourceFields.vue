<template>
  <div>
    <div class="section-title">服务列表</div>

    <div v-for="(svc, sIdx) in modelValue.services" :key="sIdx" class="service-card">
      <div class="service-header">
        <a-space align="center" style="width: 100%; justify-content: space-between;">
          <a-input
            v-model:value="svc.name"
            placeholder="服务名, 如 user-service"
            style="width: 320px"
          >
            <template #prefix><ApiOutlined style="color: #1677ff" /></template>
          </a-input>
          <a-button
            type="text"
            danger
            size="small"
            @click="modelValue.services.splice(sIdx, 1)"
          >
            <template #icon><DeleteOutlined /></template> 删除服务
          </a-button>
        </a-space>
      </div>

      <div class="instances-container">
        <div v-if="svc.instances.length > 0" class="instance-table-header">
          <span style="flex: 2">IP 地址</span>
          <span style="flex: 1">端口</span>
          <span style="flex: 1">权重</span>
          <span style="width: 60px; text-align: right">操作</span>
        </div>

        <div v-for="(inst, iIdx) in svc.instances" :key="iIdx" class="instance-item">
          <div class="instance-row">
            <a-input v-model:value="inst.ip" placeholder="例如 192.168.1.10" style="flex: 2" />
            <a-input-number
              v-model:value="inst.port"
              placeholder="端口"
              :min="1"
              :max="65535"
              style="flex: 1"
            />
            <a-input-number
              v-model:value="inst.weight"
              placeholder="权重"
              :min="0"
              :max="1000"
              style="flex: 1"
            />
            <div style="width: 60px; text-align: right">
              <a-button
                type="text"
                danger
                size="small"
                @click="svc.instances.splice(iIdx, 1)"
              >
                <template #icon><DeleteOutlined /></template>
              </a-button>
            </div>
          </div>

          <div class="metadata-section">
            <div class="meta-header">
              <span class="meta-title">元数据配置 ({{ inst.metadata.length }})</span>
              <a-button
                type="link"
                size="small"
                class="add-meta-btn"
                @click="inst.metadata.push({ key: '', value: '' })"
              >
                <template #icon><PlusOutlined /></template>添加键值
              </a-button>
            </div>

            <div v-if="inst.metadata.length > 0" class="meta-list">
              <div v-for="(m, mIdx) in inst.metadata" :key="mIdx" class="meta-item">
                <a-input
                  v-model:value="m.key"
                  placeholder="Key (如 version)"
                  size="small"
                  style="flex: 1"
                />
                <span class="meta-colon">:</span>
                <a-input
                  v-model:value="m.value"
                  placeholder="Value (如 v1.0)"
                  size="small"
                  style="flex: 1"
                />
                <a-button
                  type="text"
                  danger
                  size="small"
                  @click="inst.metadata.splice(mIdx, 1)"
                >
                  <template #icon><CloseOutlined /></template>
                </a-button>
              </div>
            </div>
          </div>
        </div>

        <a-button
          type="dashed"
          block
          class="add-btn"
          @click="svc.instances.push(createEmptyInstance())"
        >
          <template #icon><PlusOutlined /></template> 添加实例
        </a-button>
      </div>
    </div>

    <a-button
      type="dashed"
      block
      class="add-service-btn"
      @click="modelValue.services.push(createEmptyService())"
    >
      <template #icon><PlusOutlined /></template> 添加新服务
    </a-button>
  </div>
</template>

<script setup lang="ts">
import { ApiOutlined, CloseOutlined, DeleteOutlined, PlusOutlined } from '@ant-design/icons-vue';
import {
  createEmptyInstance,
  createEmptyService,
  type StaticSourceForm,
} from './discoveryFormTypes';

defineProps<{
  modelValue: StaticSourceForm;
}>();
</script>

<style scoped>
.section-title {
  font-weight: 600;
  font-size: 14px;
  color: #1e293b;
  margin-top: 16px;
  margin-bottom: 12px;
}

.service-card {
  border: 1px solid #e2e8f0;
  border-radius: 8px;
  background: var(--color-bg-container);
  margin-bottom: 16px;
  overflow: hidden;
  box-shadow: 0 1px 3px 0 rgba(0, 0, 0, 0.02);
}

.service-header {
  background: #f8fafc;
  padding: 12px 16px;
  border-bottom: 1px solid #e2e8f0;
}

.instances-container {
  padding: 16px;
}

.instance-table-header {
  display: flex;
  gap: 12px;
  font-size: 12px;
  font-weight: 500;
  color: #64748b;
  margin-bottom: 8px;
  padding: 0 8px;
}

.instance-item {
  background: #f8fafc;
  border: 1px solid #f1f5f9;
  border-radius: 6px;
  padding: 12px;
  margin-bottom: 12px;
}

.instance-row {
  display: flex;
  gap: 12px;
  align-items: center;
}

.metadata-section {
  margin-top: 12px;
  padding-top: 8px;
  border-top: 1px dashed #e2e8f0;
}

.meta-header {
  display: flex;
  justify-content: space-between;
  align-items: center;
  margin-bottom: 6px;
}

.meta-title {
  font-size: 12px;
  color: #64748b;
}

.add-meta-btn {
  padding: 0;
  font-size: 12px;
  height: auto;
}

.meta-list {
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.meta-item {
  display: flex;
  gap: 8px;
  align-items: center;
}

.meta-colon {
  color: #94a3b8;
}

.add-btn {
  margin-top: 8px;
}

.add-service-btn {
  margin-top: 8px;
  height: 40px;
}
</style>
