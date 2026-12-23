import assert from 'node:assert/strict';
import test from 'node:test';
import {
  auditMethodTone,
  auditStatusMeta,
  buildAuditQueryParams,
  formatAuditAction,
  nextAuditBeforeId,
  resolveAuditTimeBounds,
} from '../src/utils/auditLog.ts';

test('formatAuditAction 正确映射已知动作并兜底未知动作', () => {
  assert.deepEqual(formatAuditAction('login_success'), { label: '登录成功', tone: 'success' });
  assert.deepEqual(formatAuditAction('login_failed'), { label: '登录失败', tone: 'danger' });
  assert.deepEqual(formatAuditAction('setup_init'), { label: '初始化管理员', tone: 'warning' });
  assert.deepEqual(formatAuditAction('config_change:POST'), {
    label: '配置变更 · 创建/提交',
    tone: 'primary',
  });
  assert.deepEqual(formatAuditAction('user_management:DELETE'), {
    label: '用户管理 · 删除',
    tone: 'violet',
  });
  assert.deepEqual(formatAuditAction('user_self_service:PUT'), {
    label: '个人账号操作 · 更新',
    tone: 'info',
  });
  assert.deepEqual(formatAuditAction('config_change'), {
    label: '配置变更',
    tone: 'primary',
  });
  assert.deepEqual(formatAuditAction('custom_event'), {
    label: 'custom_event',
    tone: 'neutral',
  });
  assert.deepEqual(formatAuditAction(''), {
    label: '未知操作',
    tone: 'neutral',
  });
});

test('auditStatusMeta 与 auditMethodTone 按语义正确分类', () => {
  assert.equal(auditStatusMeta(201).tone, 'success');
  assert.equal(auditStatusMeta(403).tone, 'warning');
  assert.equal(auditStatusMeta(502).tone, 'danger');
  assert.equal(auditStatusMeta(101).tone, 'neutral');

  assert.equal(auditMethodTone('post'), 'success');
  assert.equal(auditMethodTone('PUT'), 'primary');
  assert.equal(auditMethodTone('PATCH'), 'primary');
  assert.equal(auditMethodTone('DELETE'), 'danger');
  assert.equal(auditMethodTone('GET'), 'neutral');
});

test('resolveAuditTimeBounds 正确计算快捷时间区间边界', () => {
  assert.deepEqual(resolveAuditTimeBounds('all', 100_000), {});
  assert.deepEqual(resolveAuditTimeBounds('1h', 10_000), {
    startAt: 6_400,
    endAt: 10_000,
  });
  assert.deepEqual(resolveAuditTimeBounds('24h', 1_000), {
    startAt: 0,
    endAt: 1_000,
  });
});

test('buildAuditQueryParams 与 nextAuditBeforeId 过滤空值并计算游标', () => {
  const params = buildAuditQueryParams(
    {
      username: '  admin  ',
      action: 'config_change',
      method: 'POST',
      status: 'failed',
      timeRange: '7d',
    },
    1_000_000,
    51,
    120
  );
  assert.deepEqual(params, {
    limit: 51,
    username: 'admin',
    action: 'config_change',
    method: 'POST',
    status: 'failed',
    start_at: 1_000_000 - 7 * 24 * 3600,
    end_at: 1_000_000,
    before_id: 120,
  });

  const minimal = buildAuditQueryParams(
    {
      username: '   ',
      action: undefined,
      method: undefined,
      status: undefined,
      timeRange: 'all',
    },
    1_000_000,
    999
  );
  assert.deepEqual(minimal, { limit: 500 });

  assert.equal(
    nextAuditBeforeId([
      {
        id: 20,
        username: 'a',
        action: 'login_success',
        method: 'POST',
        path: '/api/session/login',
        statusCode: 200,
        detail: '',
        createdAt: 10,
      },
      {
        id: 11,
        username: 'b',
        action: 'login_failed',
        method: 'POST',
        path: '/api/session/login',
        statusCode: 401,
        detail: '',
        createdAt: 9,
      },
    ]),
    11
  );
  assert.equal(nextAuditBeforeId([]), undefined);
});
