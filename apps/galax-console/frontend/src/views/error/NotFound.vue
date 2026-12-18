<template>
  <div class="error-page" role="alert">
    <div class="error-code" aria-hidden="true">404</div>
    <h2 class="error-title">页面不存在</h2>
    <p class="error-description">您访问的地址不存在或已被移除，请检查链接是否正确，或返回监控面板继续操作。</p>
    <a-space>
      <a-button type="primary" @click="goHome">返回首页</a-button>
      <a-button @click="goBack">返回上一页</a-button>
    </a-space>
  </div>
</template>

<script setup lang="ts">
import { useRouter } from 'vue-router';

const router = useRouter();

function goHome(): void {
  router.push('/dashboard');
}

function goBack(): void {
  if (window.history.length > 1) {
    router.back();
  } else {
    router.push('/dashboard');
  }
}
</script>

<style scoped>
.error-page {
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: var(--space-3);
  min-height: 60%;
  padding: var(--space-8) var(--space-5);
  text-align: center;
}

.error-code {
  font-size: 64px;
  font-weight: 700;
  line-height: 1;
  color: var(--color-primary);
  letter-spacing: 0.04em;
}

.error-title {
  margin: var(--space-2) 0 0;
  font-size: var(--font-size-2xl);
  font-weight: 600;
  color: var(--color-text-heading);
}

.error-description {
  max-width: 420px;
  margin: 0 0 var(--space-2);
  font-size: var(--font-size-sm);
  line-height: 1.7;
  color: var(--color-text-tertiary);
}
</style>
