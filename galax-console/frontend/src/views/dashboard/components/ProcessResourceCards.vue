<template>
  <div class="card-row-title">网关系统资源</div>
  <a-row :gutter="[16, 16]" class="metrics-row">
    <a-col :xs="24" :sm="8" :md="8" :lg="8" :xl="8">
      <div class="stat-card stat-orange">
        <div class="stat-icon">
          <svg viewBox="0 0 24 24" width="24" height="24">
            <path
              fill="currentColor"
              d="M12,6A6,6 0 0,1 18,12C18,14.21 16.79,16.14 15,17.12V19.18C17.91,18.1 20,15.3 20,12A8,8 0 0,0 12,4A8,8 0 0,0 4,12C4,15.3 6.09,18.1 9,19.18V17.12C7.21,16.14 6,14.21 6,12A6,6 0 0,1 12,6M12,10A2,2 0 0,0 10,12A2,2 0 0,0 12,14A2,2 0 0,0 14,12A2,2 0 0,0 12,10M12,2A10,10 0 0,0 2,12A10,10 0 0,0 12,22A10,10 0 0,0 22,12A10,10 0 0,0 12,2Z"
            />
          </svg>
        </div>
        <div class="stat-content">
          <div class="stat-label">进程 CPU 使用率</div>
          <div class="stat-value">{{ cpuUsage }} %</div>
        </div>
      </div>
    </a-col>

    <a-col :xs="24" :sm="8" :md="8" :lg="8" :xl="8">
      <div class="stat-card stat-green">
        <div class="stat-icon">
          <svg viewBox="0 0 24 24" width="24" height="24">
            <path
              fill="currentColor"
              d="M2,17h20v2H2v-2zm0-4h20v2H2v-2zm0-4h20v2H2V9zm0-4h20v2H2V5z"
            />
          </svg>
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
        <div class="stat-icon">
          <svg viewBox="0 0 24 24" width="24" height="24">
            <path
              fill="currentColor"
              d="M14,2H6A2,2 0 0,0 4,4V20A2,2 0 0,0 6,20H18A2,2 0 0,0 20,18V8L14,2M18,18H6V4H13V9H18V18M11,12.5A1.5,1.5 0 0,1 12.5,11A1.5,1.5 0 0,1 14,12.5A1.5,1.5 0 0,1 12.5,14A1.5,1.5 0 0,1 11,12.5Z"
            />
          </svg>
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
  color: #595959;
  margin: 16px 0 12px 4px;
}

.metrics-row {
  margin-bottom: 12px;
}

.stat-card {
  display: flex;
  align-items: center;
  gap: 16px;
  background: #ffffff;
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
}

.stat-content {
  display: flex;
  flex-direction: column;
  overflow: hidden;
}

.stat-label {
  font-size: 12px;
  color: #8c8c8c;
  margin-bottom: 4px;
}

.stat-value {
  font-size: 24px;
  font-weight: 700;
  line-height: 1.2;
  color: #262626;
}

.fd-value {
  font-size: 24px;
  line-height: 1.2;
}

.unit-span {
  font-size: 13px;
  font-weight: 500;
  color: #8c8c8c;
  margin-left: 3px;
}

.fd-max-label {
  font-size: 13px;
  font-weight: 500;
  color: #bfbfbf;
}

.stat-orange .stat-icon {
  background: rgba(250, 140, 22, 0.09);
  color: #fa8c16;
}

.stat-orange .stat-value {
  color: #fa8c16;
}

.stat-green {
  border: 1px solid rgba(82, 196, 26, 0.15);
}

.stat-blue .stat-icon {
  background: rgba(24, 144, 255, 0.09);
  color: #1890ff;
}

.stat-blue .stat-value {
  color: #1890ff;
}
</style>
