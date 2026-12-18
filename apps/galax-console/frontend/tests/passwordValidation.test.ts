import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  createConfirmPasswordRule,
  createPasswordRule,
  evaluatePasswordStrength,
  validatePasswordStrength,
} from '../src/utils/passwordValidation.ts';

describe('passwordValidation 密码规则契约测试', () => {
  it('密码强度与后端保持一致：8-72 字节且同时包含字母和数字', () => {
    assert.equal(validatePasswordStrength('Abcdef12'), null);
    assert.equal(validatePasswordStrength('abc123'), '密码长度至少 8 位');
    assert.equal(validatePasswordStrength('abcdefgh'), '密码必须同时包含字母和数字');
    assert.equal(validatePasswordStrength('12345678'), '密码必须同时包含字母和数字');
    assert.equal(
      validatePasswordStrength(`A1${'x'.repeat(72)}`),
      '密码长度不能超过 72 字节'
    );
  });

  it('必填与选填密码规则按预期接受或拒绝输入', async () => {
    const requiredRule = createPasswordRule(true, '请输入新密码');
    const optionalRule = createPasswordRule(false);

    await assert.rejects(requiredRule.validator({}, ''), /请输入新密码/);
    await assert.rejects(requiredRule.validator({}, 'short1'), /至少 8 位/);
    await requiredRule.validator({}, 'Abcdef12');
    await optionalRule.validator({}, '');
    await assert.rejects(optionalRule.validator({}, 'abcdefgh'), /必须同时包含字母和数字/);
  });

  it('密码强度评估按长度、字符类别与符号分级', () => {
    assert.equal(evaluatePasswordStrength(''), null);
    assert.equal(evaluatePasswordStrength('abc')?.level, 'weak');
    assert.equal(evaluatePasswordStrength('abcdefgh')?.level, 'weak');
    assert.equal(evaluatePasswordStrength('Abcdef12')?.level, 'medium');
    assert.equal(evaluatePasswordStrength('Abcdef12!')?.level, 'strong');
    assert.equal(evaluatePasswordStrength('Abcdef123456')?.level, 'strong');
    assert.equal(evaluatePasswordStrength('Abcdef12!')?.label, '强');
    assert.equal(evaluatePasswordStrength('Abcdef12!')?.percent, 100);
  });

  it('确认密码规则能够识别空值与不一致', async () => {
    let password = 'Abcdef12';
    const rule = createConfirmPasswordRule(() => password, '请再次输入新密码');

    await assert.rejects(rule.validator({}, ''), /请再次输入新密码/);
    await assert.rejects(rule.validator({}, 'Abcdef13'), /两次输入的密码不一致/);
    await rule.validator({}, 'Abcdef12');
    password = 'NewPass99';
    await assert.rejects(rule.validator({}, 'Abcdef12'), /两次输入的密码不一致/);
    await rule.validator({}, 'NewPass99');
  });
});
