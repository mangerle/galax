<template>
  <a-tooltip v-if="text" :title="text" placement="topLeft">
    <span class="cell-ellipsis ellipsis-text" :class="{ 'mono-text': mono }">{{ text }}</span>
  </a-tooltip>
  <span v-else class="muted-text">{{ fallback }}</span>
</template>

<script setup lang="ts">
withDefaults(
  defineProps<{
    text?: string | null;
    mono?: boolean;
    fallback?: string;
  }>(),
  {
    text: '',
    mono: false,
    fallback: '-',
  }
);
</script>

<style scoped>
.ellipsis-text {
  max-width: 100%;
}
</style>
