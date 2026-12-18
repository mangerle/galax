import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  buildNodeStatusLines,
  configAlertLevel,
  configShortState,
  configSummaryMessage,
  formatApplyFailure,
  stateLabel,
} from '../src/utils/configStatus.ts';
import type {
  ConfigApplyStatus,
  ConfigStatusReport,
} from '../src/utils/configStatusTypes.ts';

function status(overrides: Partial<ConfigApplyStatus> = {}): ConfigApplyStatus {
  return {
    state: 'applied',
    lifecycle: 'ready',
    activeGeneration: 3,
    activeRevision: 2,
    desiredRevision: 2,
    activeRoutesCount: 1,
    activeStaticSites: [],
    lastAttemptRevision: 2,
    lastSuccessRevision: 2,
    lastSuccessGeneration: 3,
    lastSuccessAtMs: 1_700_000_000_000,
    failureCount: 0,
    pendingDimensions: [],
    ...overrides,
  };
}

function report(nodes: ConfigStatusReport['nodes']): ConfigStatusReport {
  return { nodes };
}

describe('configStatus 状态展示纯函数测试', () => {
  it('新状态枚举具备中文标签与摘要映射', () => {
    assert.equal(stateLabel('publishing'), '发布中');
    assert.equal(stateLabel('draining'), '停机中');
    assert.equal(stateLabel('applied'), '已生效');
    assert.equal(configShortState(report([{ nodeId: 'n1', status: status() }]), ''), '配置已生效');
    assert.equal(
      configShortState(report([{ nodeId: 'n1', status: status({ state: 'publishing' }) }]), ''),
      '配置发布中'
    );
    assert.equal(
      configShortState(report([{ nodeId: 'n1', status: status({ state: 'draining' }) }]), ''),
      '节点停机中'
    );
  });

  it('按节点状态计算告警级别与摘要文案', () => {
    const applied = report([{ nodeId: 'n1', status: status() }]);
    assert.equal(configAlertLevel(applied, ''), 'success');
    assert.equal(configSummaryMessage(applied, ''), '所有目标节点的配置均已生效');

    const publishing = report([{ nodeId: 'n1', status: status({ state: 'publishing' }) }]);
    assert.equal(configAlertLevel(publishing, ''), 'warning');
    assert.equal(configSummaryMessage(publishing, ''), '配置正在发布中，请稍候');

    const draining = report([{ nodeId: 'n1', status: status({ state: 'draining' }) }]);
    assert.equal(configSummaryMessage(draining, ''), '网关节点正在优雅停机');

    const failed = report([{ nodeId: 'n1', status: status({ state: 'failed' }) }]);
    assert.equal(configAlertLevel(failed, ''), 'error');
    assert.equal(
      configSummaryMessage(failed, ''),
      '配置发布失败，网关已保留最后一次成功代际继续服务'
    );

    assert.equal(configAlertLevel(null, '节点查询失败'), 'error');
    assert.equal(configSummaryMessage(null, '节点查询失败'), '无法获取节点配置生效状态');
    assert.equal(configAlertLevel(report([]), ''), 'neutral');
    assert.equal(configShortState(report([]), ''), '暂无在线节点');
    assert.equal(configSummaryMessage(report([]), ''), '暂无在线网关节点');
  });

  it('节点详情格式化包含 pending 原因、首次未发布文案与失败实体', () => {
    const lines = buildNodeStatusLines(
      report([
        {
          nodeId: 'n1',
          status: status({
            state: 'pending',
            pendingReason: 'discovery_sync_failed',
            pendingDimensions: ['Discovery'],
            lastSuccessRevision: null,
            lastSuccessGeneration: null,
            lastSuccessAtMs: null,
            lastFailure: {
              category: 'discovery_sync',
              message: '发现源同步失败',
              attemptedRevision: 4,
              occurredAtMs: 1_700_000_001_000,
              entities: [
                { entityType: 'config', entityId: 'global', reason: '构建失败' },
              ],
            },
          }),
          error: null,
        },
        { nodeId: 'n2', status: null, error: '节点离线' },
      ]),
      ''
    );
    assert.equal(lines.length, 2);
    assert.match(lines[0].headline, /尚未完成首次成功发布/);
    assert.match(lines[0].headline, /待收敛原因: 服务发现源同步失败/);
    assert.match(lines[0].headline, /待收敛维度: 服务发现/);
    assert.match(lines[0].failure, /发现源同步失败/);
    assert.match(lines[0].failure, /配置 \[global\]：构建失败/);
    assert.equal(lines[1].headline, '节点 [n2] 状态查询失败');
    assert.equal(lines[1].failure, '节点离线');
  });

  it('失败详情使用分类中文标签并保留实体明细', () => {
    const text = formatApplyFailure({
      category: 'static_site_root_not_found',
      message: '静态站点 [web] 的 root 目录不存在',
      attemptedRevision: 5,
      occurredAtMs: 1_700_000_000_000,
      entities: [
        {
          entityType: 'static_site',
          entityId: 'web',
          reason: '目录不存在',
          detail: '/data/a',
        },
      ],
    });
    assert.match(text, /静态站点 root 不存在/);
    assert.match(text, /静态站点 \[web\]：目录不存在（配置值: \/data\/a）/);
  });
});
