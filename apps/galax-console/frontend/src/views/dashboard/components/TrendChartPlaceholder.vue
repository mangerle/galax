<template>
  <div class="chart-placeholder" role="status" aria-live="polite">
    <div class="placeholder-bars" aria-hidden="true">
      <span v-for="index in 4" :key="index" class="placeholder-bar" :class="`bar-${index}`"></span>
    </div>
    <div class="placeholder-caption">
      <LineChartOutlined class="placeholder-icon" aria-hidden="true" />
      <div class="placeholder-text">
        <span class="placeholder-title">{{ title }}</span>
        <span class="placeholder-subtitle">{{ subtitle }}</span>
      </div>
    </div>
  </div>
</template>

<script setup lang="ts">
import { LineChartOutlined } from '@ant-design/icons-vue';

defineProps<{
  title: string;
  subtitle: string;
}>();
</script>

<style scoped>
.chart-placeholder {
  position: relative;
  display: flex;
  align-items: center;
  justify-content: center;
  width: 100%;
  height: 200px;
  overflow: hidden;
  background: var(--color-bg-subtle);
  border: 1px dashed var(--color-border);
  border-radius: var(--radius-md);
}

.placeholder-bars {
  position: absolute;
  inset: 20px 24px;
  display: flex;
  flex-direction: column;
  justify-content: space-between;
  opacity: 0.6;
}

.placeholder-bar {
  height: 1px;
  background: var(--color-border-strong);
  border-radius: 1px;
}

.placeholder-bar.bar-1 {
  width: 100%;
}

.placeholder-bar.bar-2 {
  width: 86%;
}

.placeholder-bar.bar-3 {
  width: 70%;
}

.placeholder-bar.bar-4 {
  width: 54%;
}

.placeholder-caption {
  position: relative;
  z-index: 1;
  display: flex;
  align-items: center;
  gap: var(--space-2);
  padding: var(--space-2) var(--space-3);
  background: var(--color-bg-container);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-md);
  box-shadow: var(--shadow-xs);
}

.placeholder-icon {
  flex: none;
  font-size: 16px;
  color: var(--color-primary);
}

.placeholder-text {
  display: flex;
  flex-direction: column;
  gap: 1px;
}

.placeholder-title {
  font-size: var(--font-size-xs);
  font-weight: 500;
  line-height: 16px;
  color: var(--color-text-secondary);
}

.placeholder-subtitle {
  font-size: 11px;
  line-height: 15px;
  color: var(--color-text-muted);
}
</style>
