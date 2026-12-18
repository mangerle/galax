<template>
  <!-- 当前登录用户自助修改密码弹窗 -->
  <a-modal
    v-model:open="open"
    title="修改密码"
    ok-text="确认修改"
    cancel-text="取消"
    :confirm-loading="passwordSubmitting"
    @ok="handlePasswordSubmit"
    @cancel="closePasswordModal"
  >
    <a-form ref="passwordFormRef" :model="passwordForm" layout="vertical">
      <a-form-item
        label="原密码"
        name="oldPassword"
        :rules="[{ required: true, message: '请输入原密码' }]"
      >
        <a-input-password
          v-model:value="passwordForm.oldPassword"
          placeholder="请输入当前密码"
          autocomplete="current-password"
        />
      </a-form-item>
      <a-form-item
        label="新密码"
        name="newPassword"
        :rules="[newPasswordRule]"
      >
        <a-input-password
          v-model:value="passwordForm.newPassword"
          :placeholder="passwordHint"
          autocomplete="new-password"
        />
        <PasswordStrengthMeter :password="passwordForm.newPassword" />
      </a-form-item>
      <a-form-item
        label="确认新密码"
        name="confirmPassword"
        :rules="[confirmPasswordRule]"
      >
        <a-input-password
          v-model:value="passwordForm.confirmPassword"
          placeholder="请再次输入新密码"
          autocomplete="new-password"
        />
      </a-form-item>
    </a-form>
  </a-modal>
</template>

<script lang="ts" setup>
import { reactive, ref } from 'vue';
import { useRouter } from 'vue-router';
import { message } from 'ant-design-vue';
import { userApi } from '../../api/console';
import PasswordStrengthMeter from '../../components/PasswordStrengthMeter.vue';
import { getErrorMessage } from '../../utils/request';
import { useUserStore } from '../../stores/user';
import {
  createConfirmPasswordRule,
  createPasswordRule,
  PASSWORD_HINT,
} from '../../utils/passwordValidation';

const open = defineModel<boolean>('open', { default: false });
const router = useRouter();
const userStore = useUserStore();
const passwordSubmitting = ref(false);
const passwordFormRef = ref();
const passwordForm = reactive({
  oldPassword: '',
  newPassword: '',
  confirmPassword: '',
});
const passwordHint = PASSWORD_HINT;
const newPasswordRule = createPasswordRule(true, '请输入新密码');
const confirmPasswordRule = createConfirmPasswordRule(
  () => passwordForm.newPassword,
  '请再次输入新密码'
);

const closePasswordModal = () => {
  open.value = false;
  passwordForm.oldPassword = '';
  passwordForm.newPassword = '';
  passwordForm.confirmPassword = '';
};

const handlePasswordSubmit = async () => {
  try {
    await passwordFormRef.value.validate();
  } catch {
    return;
  }
  passwordSubmitting.value = true;
  try {
    await userApi.changeOwnPassword({
      oldPassword: passwordForm.oldPassword,
      newPassword: passwordForm.newPassword,
    });
    closePasswordModal();
    localStorage.removeItem('token');
    userStore.reset();
    message.success('密码修改成功，请使用新密码重新登录');
    router.push('/login');
  } catch (error) {
    message.error(getErrorMessage(error, '修改密码失败'));
  } finally {
    passwordSubmitting.value = false;
  }
};
</script>
