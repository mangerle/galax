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
  box-shadow: 0 2px 6px var(--color-primary-border);
}

.brand-logo-text {
  font-weight: 700;
  color: var(--color-text-heading);
  font-family: var(--font-sans);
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
  gap: var(--space-3);
}

.size-large .brand-logo-icon {
  width: 40px;
  height: 40px;
  border-radius: var(--radius-lg);
}

.size-large .brand-logo-text {
  font-size: 30px;
}
</style>
