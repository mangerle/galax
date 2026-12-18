<template>
  <div class="error-page" role="alert">
    <div class="error-code" aria-hidden="true">403</div>
    <h2 class="error-title">无访问权限</h2>
    <p class="error-description">当前账号没有访问该页面的权限，如需使用请联系管理员分配对应角色。</p>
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
  color: var(--color-warning);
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
