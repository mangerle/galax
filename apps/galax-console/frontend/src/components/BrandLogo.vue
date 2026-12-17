<template>
  <div class="brand-logo" :class="[`size-${size}`, { compact }]">
    <img src="/favicon.svg" class="brand-logo-icon" alt="Galax 图标" />
    <span v-if="!compact" class="brand-logo-text">Galax</span>
  </div>
</template>

<script setup lang="ts">
withDefaults(
  defineProps<{
    size?: 'medium' | 'large';
    compact?: boolean;
  }>(),
  {
    size: 'medium',
    compact: false,
  }
);
</script>

<style scoped>
.brand-logo {
  display: inline-flex;
  align-items: center;
  white-space: nowrap;
}

.brand-logo-icon {
  flex: none;
  border-radius: 7px;
  box-shadow: 0 2px 6px rgba(37, 99, 235, 0.18);
}

.brand-logo-text {
  font-weight: 700;
  color: var(--color-text-heading);
  font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif;
  letter-spacing: 0.1px;
}

.size-medium {
  gap: 9px;
}

.size-medium .brand-logo-icon {
  width: 28px;
  height: 28px;
}

.size-medium .brand-logo-text {
  font-size: 21px;
}

.size-large {
  gap: 12px;
}

.size-large .brand-logo-icon {
  width: 40px;
  height: 40px;
  border-radius: 10px;
}

.size-large .brand-logo-text {
  font-size: 30px;
}
</style>
