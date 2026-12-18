<template>
  <a-config-provider :locale="zhCN" :theme="themeConfig">
    <div class="app-viewport">
      <RouteProgressBar />
      <router-view />
    </div>
  </a-config-provider>
</template>

<script setup lang="ts">
import { computed } from 'vue';
import zhCN from 'ant-design-vue/es/locale/zh_CN';
import dayjs from 'dayjs';
import 'dayjs/locale/zh-cn';
import { useThemeStore } from './stores/theme';
import { buildAntdTheme } from './styles/theme';
import RouteProgressBar from './components/RouteProgressBar.vue';

dayjs.locale('zh-cn');

const themeStore = useThemeStore();
const themeConfig = computed(() => buildAntdTheme(themeStore.isDark));
</script>

<style scoped>
.app-viewport {
  height: 100%;
}
</style>
