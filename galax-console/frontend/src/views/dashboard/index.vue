<template>
  <div class="dashboard-container">
    <a-result
      status="info"
      title="未安装内置监控模块"
      subTitle="请人工配置监控面板地址以查看详细的网关运行指标。"
    >
      <template #extra>
        <a-button type="primary" @click="handleConfig">立即配置监控</a-button>
      </template>
    </a-result>
  </div>
</template>

<script lang="ts" setup>
import { message } from 'ant-design-vue';

const handleConfig = () => {
  message.info('本地 Mock 模式下监控配置暂不可修改，您可在“系统设置”或“插件配置”里预览其他功能。');
};
</script>

<style scoped>
.dashboard-container {
  display: flex;
  justify-content: center;
  align-items: center;
  height: 60vh;
}
</style>
