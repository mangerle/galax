<template>
  <div>
    <h3 style="margin-bottom: 24px; font-weight: bold">系统设置</h3>
    <a-descriptions title="网关基本信息" bordered>
      <a-descriptions-item label="系统版本">1.0.0-mock</a-descriptions-item>
      <a-descriptions-item label="平台架构">Mock Platform</a-descriptions-item>
      <a-descriptions-item label="运行状态">
        <a-badge status="processing" text="本地 Mock 运行中" />
      </a-descriptions-item>
      <a-descriptions-item label="开发者支持">
        <a href="https://github.com/galax-gateway/galax" target="_blank">点击访问 GitHub</a>
      </a-descriptions-item>
    </a-descriptions>
  </div>
</template>

<script lang="ts" setup>
</script>
