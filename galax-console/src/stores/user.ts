import { defineStore } from 'pinia';
import { ref } from 'vue';

export const useUserStore = defineStore('user', () => {
  const currentUser = ref({
    username: 'admin',
    displayName: '本地体验管理员',
    avatarUrl: 'https://api.dicebear.com/7.x/bottts/svg?seed=Galax',
  });

  const updateCurrentUser = (user: any) => {
    currentUser.value = user;
  };

  return { currentUser, updateCurrentUser };
});
