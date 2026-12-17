import { defineStore } from 'pinia';
import { ref } from 'vue';
import type { UserInfo } from '../types/console';
import { useConfigStatusStore } from './configStatus';

const DEFAULT_USER: UserInfo = {
  username: '',
  displayName: '',
  avatarUrl: '',
  type: '',
  gatewayProtocol: 'http',
  gatewayPort: 8000,
};

export const useUserStore = defineStore('user', () => {
  const currentUser = ref<UserInfo>({ ...DEFAULT_USER });
  // 当前用户信息是否已从后端加载(刷新后由路由守卫恢复,避免 isAdmin 误判)
  const initialized = ref(false);

  const updateCurrentUser = (user: Partial<UserInfo>) => {
    currentUser.value = {
      username: user.username || '',
      displayName: user.displayName || user.username || '',
      avatarUrl: user.avatarUrl || '',
      type: user.type || '',
      gatewayProtocol: user.gatewayProtocol || 'http',
      gatewayPort: user.gatewayPort || 8000,
    };
  };

  /** 重置为未登录态(登出或 token 失效时调用)。 */
  const reset = () => {
    currentUser.value = { ...DEFAULT_USER };
    initialized.value = false;
    // 账号切换/登出时同步清空配置生效状态快照，避免上一账户（如管理员）的敏感详情残留。
    useConfigStatusStore().reset();
  };

  const isAdmin = () => currentUser.value.type === 'admin';

  return { currentUser, initialized, updateCurrentUser, reset, isAdmin };
});
