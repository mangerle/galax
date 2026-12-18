<template>
  <div class="dashboard-skeleton" role="status" aria-live="polite" aria-busy="true">
    <span class="sr-only">正在加载监控指标</span>
    <div class="skeleton-panel" aria-hidden="true">
      <div class="skeleton-line title"></div>
      <div class="skeleton-grid">
        <div v-for="index in 4" :key="index" class="skeleton-cell">
          <div class="skeleton-circle"></div>
          <div class="skeleton-cell-content">
            <div class="skeleton-line short"></div>
            <div class="skeleton-line value"></div>
          </div>
        </div>
      </div>
      <div class="skeleton-divider"></div>
      <div class="skeleton-line title"></div>
      <div class="skeleton-grid resource">
        <div v-for="index in 3" :key="index" class="skeleton-cell">
          <div class="skeleton-circle"></div>
          <div class="skeleton-cell-content">
            <div class="skeleton-line short"></div>
            <div class="skeleton-line value"></div>
          </div>
        </div>
      </div>
    </div>

    <div class="skeleton-charts" aria-hidden="true">
      <div v-for="index in 2" :key="index" class="skeleton-chart-card">
        <div class="skeleton-line title"></div>
        <div class="skeleton-chart-area"></div>
      </div>
    </div>
  </div>
</template>

<style scoped>
.dashboard-skeleton {
  display: flex;
  flex-direction: column;
  gap: var(--space-4);
}

.skeleton-panel,
.skeleton-chart-card {
  padding: var(--space-5);
  background: var(--color-bg-container);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-xl);
  box-shadow: var(--shadow-card);
}

.skeleton-line,
.skeleton-circle,
.skeleton-chart-area {
  background: linear-gradient(
    90deg,
    var(--color-bg-muted) 25%,
    var(--color-bg-subtle) 37%,
    var(--color-bg-muted) 63%
  );
  background-size: 400% 100%;
  animation: skeleton-shimmer 1.4s ease infinite;
}

.skeleton-line {
  height: 14px;
  border-radius: var(--radius-sm);
}

.skeleton-line.title {
  width: 140px;
  margin-bottom: var(--space-4);
}

.skeleton-line.short {
  width: 96px;
}

.skeleton-line.value {
  width: 72px;
  height: 24px;
}

.skeleton-grid {
  display: grid;
  grid-template-columns: repeat(4, minmax(0, 1fr));
  gap: var(--space-5);
}

.skeleton-grid.resource {
  grid-template-columns: repeat(3, minmax(0, 1fr));
}

.skeleton-cell {
  display: flex;
  align-items: flex-start;
  gap: var(--space-3);
}

.skeleton-cell-content {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
  flex: 1;
}

.skeleton-circle {
  flex: none;
  width: 40px;
  height: 40px;
  border-radius: var(--radius-lg);
}

.skeleton-divider {
  height: 1px;
  margin: var(--space-5) 0;
  background: var(--color-border);
}

.skeleton-charts {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: var(--space-4);
}

.skeleton-chart-area {
  height: 180px;
  border-radius: var(--radius-md);
}

@keyframes skeleton-shimmer {
  0% {
    background-position: 100% 50%;
  }
  100% {
    background-position: 0 50%;
  }
}

@media (max-width: 900px) {
  .skeleton-grid,
  .skeleton-grid.resource,
  .skeleton-charts {
    grid-template-columns: 1fr;
  }
}
</style>
