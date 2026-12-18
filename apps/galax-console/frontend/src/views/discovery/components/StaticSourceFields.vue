<template>
  <div>
    <div class="section-title">服务列表</div>

    <div v-for="(svc, sIdx) in modelValue.services" :key="sIdx" class="service-card">
      <div class="service-header">
        <a-space align="center" class="service-header-row">
          <a-input
            v-model:value="svc.name"
            class="service-name-input"
            placeholder="服务名, 如 user-service"
          >
            <template #prefix><ApiOutlined class="primary-icon" /></template>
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
          <span class="col-flex-wide">IP 地址</span>
          <span class="col-flex">端口</span>
          <span class="col-flex">权重</span>
          <span class="col-action">操作</span>
        </div>

        <div v-for="(inst, iIdx) in svc.instances" :key="iIdx" class="instance-item">
          <div class="instance-row">
            <a-input v-model:value="inst.ip" class="col-flex-wide" placeholder="例如 192.168.1.10" />
            <a-input-number
              v-model:value="inst.port"
              class="col-flex"
              placeholder="端口"
              :min="1"
              :max="65535"
            />
            <a-input-number
              v-model:value="inst.weight"
              class="col-flex"
              placeholder="权重"
              :min="0"
              :max="1000"
            />
            <div class="col-action">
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
                  class="flex-fill"
                  placeholder="Key (如 version)"
                  size="small"
                />
                <span class="meta-colon">:</span>
                <a-input
                  v-model:value="m.value"
                  class="flex-fill"
                  placeholder="Value (如 v1.0)"
                  size="small"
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
.service-card {
  margin-bottom: var(--space-4);
  overflow: hidden;
  background: var(--color-bg-container);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-md);
  box-shadow: var(--shadow-xs);
}

.service-header {
  padding: var(--space-3) var(--space-4);
  background: var(--color-bg-subtle);
  border-bottom: 1px solid var(--color-border);
}

.service-header-row {
  width: 100%;
  justify-content: space-between;
}

.service-name-input {
  width: 320px;
  max-width: 100%;
}

.instances-container {
  padding: var(--space-4);
}

.instance-table-header {
  display: flex;
  gap: var(--space-3);
  padding: 0 var(--space-2);
  margin-bottom: var(--space-2);
  font-size: var(--font-size-xs);
  font-weight: 500;
  color: var(--color-text-tertiary);
}

.col-flex {
  flex: 1;
  min-width: 0;
}

.col-flex-wide {
  flex: 2;
  min-width: 0;
}

.col-action {
  flex: none;
  width: 60px;
  text-align: right;
}

.instance-item {
  padding: var(--space-3);
  margin-bottom: var(--space-3);
  background: var(--color-bg-subtle);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-sm);
}

.instance-row {
  display: flex;
  align-items: center;
  gap: var(--space-3);
}

.metadata-section {
  padding-top: var(--space-2);
  margin-top: var(--space-3);
  border-top: 1px dashed var(--color-border-strong);
}

.meta-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  margin-bottom: 6px;
}

.meta-title {
  font-size: var(--font-size-xs);
  color: var(--color-text-tertiary);
}

.add-meta-btn {
  height: auto;
  padding: 0;
  font-size: var(--font-size-xs);
}

.meta-list {
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.meta-item {
  display: flex;
  align-items: center;
  gap: var(--space-2);
}

.meta-colon {
  color: var(--color-text-muted);
}

.add-btn {
  margin-top: var(--space-2);
}

.add-service-btn {
  height: 40px;
  margin-top: var(--space-2);
}
</style>
