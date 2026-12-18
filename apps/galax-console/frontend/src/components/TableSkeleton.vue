<template>
  <div class="table-skeleton" role="status" aria-live="polite" aria-busy="true">
    <span class="sr-only">正在加载列表数据</span>
    <div class="skeleton-head" aria-hidden="true">
      <span
        v-for="index in columns"
        :key="`head-${index}`"
        class="skeleton-bar header"
        :class="{ 'is-first': index === 1 }"
      ></span>
    </div>
    <div
      v-for="row in rows"
      :key="`row-${row}`"
      class="skeleton-row"
      aria-hidden="true"
    >
      <span
        v-for="index in columns"
        :key="`cell-${row}-${index}`"
        class="skeleton-bar"
        :class="{ 'is-first': index === 1 }"
      ></span>
    </div>
  </div>
</template>

<script setup lang="ts">
withDefaults(
  defineProps<{
    rows?: number;
    columns?: number;
  }>(),
  { rows: 5, columns: 5 }
);
</script>

<style scoped>
.table-skeleton {
  overflow: hidden;
  background: var(--color-bg-container);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-md);
}

.skeleton-head,
.skeleton-row {
  display: flex;
  align-items: center;
  gap: var(--space-4);
  padding: var(--space-3) var(--space-4);
}

.skeleton-head {
  background: var(--color-bg-subtle);
  border-bottom: 1px solid var(--color-border);
}

.skeleton-row {
  border-bottom: 1px solid var(--color-border);
}

.skeleton-row:last-child {
  border-bottom: none;
}

.skeleton-bar {
  flex: 1;
  height: 12px;
  background: linear-gradient(
    90deg,
    var(--color-bg-muted) 25%,
    var(--color-bg-subtle) 37%,
    var(--color-bg-muted) 63%
  );
  background-size: 400% 100%;
  border-radius: var(--radius-sm);
  animation: table-skeleton-shimmer 1.4s ease infinite;
}

.skeleton-bar.is-first {
  flex: 1.6;
}

.skeleton-bar.header {
  height: 10px;
  opacity: 0.85;
}

@keyframes table-skeleton-shimmer {
  0% {
    background-position: 100% 50%;
  }
  100% {
    background-position: 0 50%;
  }
}
</style>
