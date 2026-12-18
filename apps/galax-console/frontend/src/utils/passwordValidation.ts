/** 密码强度校验纯函数与表单规则工厂，与后端 `validate_password_strength` 保持一致。 */

export const PASSWORD_MIN_BYTES = 8;
export const PASSWORD_MAX_BYTES = 72;
export const PASSWORD_HINT = '8-72 位，必须同时包含字母和数字';

/** 通用表单规则结构（仅依赖校验器与触发时机，避免耦合 UI 组件类型）。 */
export interface FormValidationRule {
  trigger: string | string[];
  validator: (_rule: unknown, value?: string) => Promise<void>;
}

/**
 * 校验密码强度：UTF-8 字节长度 8-72 位，且同时包含字母与数字。
 *
 * 通过时返回 `null`，失败时返回可直接展示的中文错误文案。
 */
export function validatePasswordStrength(password: string): string | null {
  const byteLength = new TextEncoder().encode(password).length;
  if (byteLength < PASSWORD_MIN_BYTES) {
    return '密码长度至少 8 位';
  }
  if (byteLength > PASSWORD_MAX_BYTES) {
    return '密码长度不能超过 72 字节';
  }
  if (!/\p{L}/u.test(password) || !/\p{N}/u.test(password)) {
    return '密码必须同时包含字母和数字';
  }
  return null;
}

/** 创建密码强度表单校验规则；`required=false` 时允许留空（用于编辑场景不修改密码）。 */
export function createPasswordRule(
  required = true,
  requiredMessage = '请输入密码'
): FormValidationRule {
  return {
    trigger: 'blur',
    validator: (_rule, value) => {
      const password = value ?? '';
      if (!password) {
        return required ? Promise.reject(new Error(requiredMessage)) : Promise.resolve();
      }
      const error = validatePasswordStrength(password);
      return error ? Promise.reject(new Error(error)) : Promise.resolve();
    },
  };
}

/** 密码强度评估结果。 */
export type PasswordStrengthLevel = 'weak' | 'medium' | 'strong';

export interface PasswordStrengthResult {
  level: PasswordStrengthLevel;
  label: string;
  percent: number;
}

/** 综合长度、字符类别与符号评估密码强度，空密码返回 null。 */
export function evaluatePasswordStrength(password: string): PasswordStrengthResult | null {
  if (!password) {
    return null;
  }
  const byteLength = new TextEncoder().encode(password).length;
  let score = 0;
  if (byteLength >= PASSWORD_MIN_BYTES) score += 1;
  if (/\p{L}/u.test(password) && /\p{N}/u.test(password)) score += 1;
  if (byteLength >= 12) score += 1;
  if (/[^A-Za-z0-9]/.test(password)) score += 1;
  if (score <= 1) {
    return { level: 'weak', label: '弱', percent: 33 };
  }
  if (score === 2) {
    return { level: 'medium', label: '中', percent: 66 };
  }
  return { level: 'strong', label: '强', percent: 100 };
}

/** 创建确认密码校验规则，始终读取当前最新密码值进行比对。 */
export function createConfirmPasswordRule(
  getPassword: () => string,
  emptyMessage = '请再次输入密码'
): FormValidationRule {
  return {
    trigger: ['blur', 'change'],
    validator: (_rule, value) => {
      const confirmPassword = value ?? '';
      if (!confirmPassword) {
        return Promise.reject(new Error(emptyMessage));
      }
      if (confirmPassword !== getPassword()) {
        return Promise.reject(new Error('两次输入的密码不一致'));
      }
      return Promise.resolve();
    },
  };
}
