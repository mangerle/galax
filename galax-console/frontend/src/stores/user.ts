import { defineStore } from 'pinia';
import { ref } from 'vue';

export const useUserStore = defineStore('user', () => {
  const currentUser = ref({
    username: '',
    displayName: '',
    avatarUrl: '',
    type: '',
    // 网关数据面监听协议/端口(供 MCP 接入地址等外部端点拼接)
    gatewayProtocol: 'http',
    gatewayPort: 8000,
  });
  // 当前用户信息是否已从后端加载(刷新后由路由守卫恢复,避免 isAdmin 误判)
  const initialized = ref(false);

  const updateCurrentUser = (user: any) => {
    currentUser.value = {
      username: user.username || '',
      displayName: user.displayName || user.username || '',
      avatarUrl: user.avatarUrl || '',
      type: user.type || '',
      gatewayProtocol: user.gatewayProtocol || 'http',
      gatewayPort: user.gatewayPort || 8000,
    };
  };

  /// 重置为未登录态(登出或 token 失效时调用)。
  const reset = () => {
    currentUser.value = {
      username: '',
      displayName: '',
      avatarUrl: '',
      type: '',
      gatewayProtocol: 'http',
      gatewayPort: 8000,
    };
    initialized.value = false;
  };

  const isAdmin = () => currentUser.value.type === 'admin';

  return { currentUser, initialized, updateCurrentUser, reset, isAdmin };
});
