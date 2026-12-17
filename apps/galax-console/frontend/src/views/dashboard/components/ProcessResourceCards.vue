<template>
  <div class="card-row-title">网关系统资源</div>
  <a-row :gutter="[16, 16]" class="metrics-row">
    <a-col :xs="24" :sm="8" :md="8" :lg="8" :xl="8">
      <div class="stat-card stat-orange">
        <div class="stat-icon" aria-hidden="true">
          <DashboardOutlined />
        </div>
        <div class="stat-content">
          <div class="stat-label">进程 CPU 使用率</div>
          <div class="stat-value">{{ cpuUsage }} %</div>
        </div>
      </div>
    </a-col>

    <a-col :xs="24" :sm="8" :md="8" :lg="8" :xl="8">
      <div class="stat-card stat-green">
        <div class="stat-icon" aria-hidden="true">
          <HddOutlined />
        </div>
        <div class="stat-content">
          <div class="stat-label">常驻物理内存 (Resident Memory)</div>
          <div class="stat-value">
            {{ memoryResidentMB }} <span class="unit-span">MB</span>
          </div>
        </div>
      </div>
    </a-col>

    <a-col :xs="24" :sm="8" :md="8" :lg="8" :xl="8">
      <div class="stat-card stat-blue">
        <div class="stat-icon" aria-hidden="true">
          <FolderOpenOutlined />
        </div>
        <div class="stat-content">
          <div class="stat-label">系统文件描述符 (FD)</div>
          <div class="stat-value fd-value">
            {{ openFds }} <span class="fd-max-label">/ {{ maxFds }}</span>
          </div>
        </div>
      </div>
    </a-col>
  </a-row>
</template>

<script lang="ts" setup>
import { DashboardOutlined, FolderOpenOutlined, HddOutlined } from '@ant-design/icons-vue';

defineProps<{
  cpuUsage: string;
  memoryResidentMB: string;
  openFds: number;
  maxFds: number;
}>();
</script>

<style scoped>
.card-row-title {
  font-size: 15px;
  font-weight: 600;
  color: var(--color-text-secondary);
  margin: 16px 0 12px 4px;
}

.metrics-row {
  margin-bottom: 12px;
}

.stat-card {
  display: flex;
  align-items: center;
  gap: 16px;
  background: var(--color-bg-container);
  padding: 18px 20px;
  border-radius: 12px;
  box-shadow: 0 4px 10px rgba(0, 0, 0, 0.03);
  transition: all 0.3s ease;
  height: 100%;
  border: 1px solid rgba(0, 0, 0, 0.04);
}

.stat-card:hover {
  transform: translateY(-3px);
  box-shadow: 0 8px 16px rgba(0, 0, 0, 0.07);
}

.stat-icon {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 46px;
  height: 46px;
  border-radius: 10px;
  flex-shrink: 0;
  font-size: 22px;
}

.stat-content {
  display: flex;
  flex-direction: column;
  overflow: hidden;
}

.stat-label {
  font-size: 12px;
  color: var(--color-text-muted);
  margin-bottom: 4px;
}

.stat-value {
  font-size: 24px;
  font-weight: 700;
  line-height: 1.2;
  color: var(--color-text-heading);
}

.fd-value {
  font-size: 24px;
  line-height: 1.2;
}

.unit-span {
  font-size: 13px;
  font-weight: 500;
  color: var(--color-text-muted);
  margin-left: 3px;
}

.fd-max-label {
  font-size: 13px;
  font-weight: 500;
  color: var(--color-text-placeholder);
}

.stat-orange .stat-icon {
  background: rgba(250, 140, 22, 0.09);
  color: var(--color-warning);
}

.stat-orange .stat-value {
  color: var(--color-warning);
}

.stat-green {
  border: 1px solid rgba(82, 196, 26, 0.15);
}

.stat-blue .stat-icon {
  background: rgba(24, 144, 255, 0.09);
  color: var(--color-primary);
}

.stat-blue .stat-value {
  color: var(--color-primary);
}
</style>
