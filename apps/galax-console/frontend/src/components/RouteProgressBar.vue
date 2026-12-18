<template>
  <div
    v-if="routeNavigating"
    class="route-progress"
    role="progressbar"
    aria-label="页面加载中"
    aria-busy="true"
  >
    <div class="route-progress-bar"></div>
  </div>
</template>

<script setup lang="ts">
import { routeNavigating } from '../utils/routeProgress';
</script>

<style scoped>
.route-progress {
  position: fixed;
  top: 0;
  left: 0;
  z-index: 2000;
  width: 100%;
  height: 2px;
  overflow: hidden;
  pointer-events: none;
}

.route-progress-bar {
  width: 35%;
  height: 100%;
  background: var(--color-primary);
  border-radius: var(--radius-pill);
  animation: route-progress-slide 1s ease-in-out infinite;
}

@keyframes route-progress-slide {
  0% {
    transform: translateX(-100%);
  }
  100% {
    transform: translateX(320%);
  }
}
</style>
