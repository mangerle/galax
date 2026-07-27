import { defineStore } from 'pinia';
import { ref } from 'vue';

export const useUserStore = defineStore('user', () => {
  const currentUser = ref({
    username: '',
    displayName: '',
    avatarUrl: '',
    type: '',
  });
  // 当前用户信息是否已从后端加载(刷新后由路由守卫恢复,避免 isAdmin 误判)
  const initialized = ref(false);

  const updateCurrentUser = (user: any) => {
    currentUser.value = {
      username: user.username || '',
      displayName: user.displayName || user.username || '',
      avatarUrl: user.avatarUrl || '',
      type: user.type || '',
    };
  };

  /// 重置为未登录态(登出或 token 失效时调用)。
  const reset = () => {
    currentUser.value = {
      username: '',
      displayName: '',
      avatarUrl: '',
      type: '',
    };
    initialized.value = false;
  };

  const isAdmin = () => currentUser.value.type === 'admin';

  return { currentUser, initialized, updateCurrentUser, reset, isAdmin };
});
