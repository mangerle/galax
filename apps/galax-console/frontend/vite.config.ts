import { defineConfig } from 'vite'
import vue from '@vitejs/plugin-vue'

// https://vite.dev/config/
export default defineConfig({
  plugins: [vue()],
  server: {
    proxy: {
      '/api': {
        target: 'http://localhost:9001',
        changeOrigin: true,
      }
    }
  },
  build: {
    // antd 按需注册后 vendor-antd 约 930KB(minified)/280KB(gzip),属组件库固有体积,
    // 阈值调高避免每次构建都输出无意义警告(CI 噪音)。
    chunkSizeWarningLimit: 950,
    rolldownOptions: {
      output: {
        // 代码分割:把体积最大的第三方库拆成独立 chunk,避免单一巨型 bundle 拖慢首屏;
        // 页面级路由与图标按使用方懒加载,js-yaml 仅在插件抽屉/表单中使用,
        // 单独成组避免随 axios 进入首屏预加载。
        codeSplitting: {
          groups: [
            {
              name: 'vendor-vue',
              test: /node_modules[\\/](vue|@vue|vue-router|pinia)/,
              priority: 20,
            },
            {
              name: 'vendor-antd-icons',
              test: /node_modules[\\/]@ant-design[\\/]icons-vue/,
              priority: 30,
            },
            {
              name: 'vendor-antd',
              test: /node_modules[\\/](ant-design-vue|@ant-design)/,
              priority: 20,
            },
            {
              name: 'vendor-http',
              test: /node_modules[\\/]axios/,
              priority: 20,
            },
            {
              name: 'vendor-yaml',
              test: /node_modules[\\/]js-yaml/,
              priority: 20,
            },
          ],
        },
      },
    },
  },
})
