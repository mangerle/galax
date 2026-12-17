import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { createConfigStatusCoordinator } from '../src/utils/configStatusCoordinator.ts';
import type {
  ConfigApplyStatus,
  ConfigStatusReport,
} from '../src/utils/configStatusTypes.ts';

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function reportFor(nodeId: string): ConfigStatusReport {
  const status: ConfigApplyStatus = {
    state: 'applied',
    lifecycle: 'ready',
    activeGeneration: 1,
    activeRevision: 1,
    desiredRevision: 1,
    activeRoutesCount: 0,
    activeStaticSites: [],
    lastAttemptRevision: 1,
    lastSuccessRevision: 1,
    lastSuccessGeneration: 1,
    lastSuccessAtMs: 1,
    failureCount: 0,
    pendingDimensions: [],
  };
  return { nodes: [{ nodeId, status, error: null }] };
}

function createSink() {
  const state: {
    report: ConfigStatusReport | null;
    queryError: string;
    loaded: boolean;
  } = { report: null, queryError: '', loaded: false };
  return {
    state,
    currentReport: () => state.report,
    sink: {
      setReport: (report: ConfigStatusReport | null) => {
        state.report = report;
      },
      setQueryError: (message: string) => {
        state.queryError = message;
      },
      setLoaded: (loaded: boolean) => {
        state.loaded = loaded;
      },
    },
  };
}

describe('configStatusCoordinator 单飞与重置代际守卫测试', () => {
  it('重置后旧在途响应不得回写新会话状态', async () => {
    const first = deferred<ConfigStatusReport>();
    const second = deferred<ConfigStatusReport>();
    let call = 0;
    const { state, sink, currentReport } = createSink();
    const coordinator = createConfigStatusCoordinator(
      () => {
        call += 1;
        return call === 1 ? first.promise : second.promise;
      },
      (_error, fallback) => fallback,
      sink
    );

    const stale = coordinator.refresh();
    coordinator.reset();
    assert.equal(state.report, null);
    assert.equal(state.loaded, false);

    const fresh = coordinator.refresh();
    second.resolve(reportFor('new-node'));
    await fresh;
    assert.equal(currentReport()?.nodes[0].nodeId, 'new-node');
    assert.equal(state.loaded, true);

    first.resolve(reportFor('old-admin-node'));
    await stale;
    assert.equal(
      currentReport()?.nodes[0].nodeId,
      'new-node',
      '旧账户在途结果不得覆盖新账户快照'
    );
    assert.equal(state.loaded, true);
  });

  it('重置后旧在途失败不得污染错误文案且单独重置保持空态', async () => {
    const first = deferred<ConfigStatusReport>();
    const { state, sink, currentReport } = createSink();
    const coordinator = createConfigStatusCoordinator(
      () => first.promise,
      (error) => (error instanceof Error ? error.message : '未知错误'),
      sink
    );

    const stale = coordinator.refresh();
    coordinator.reset();
    first.reject(new Error('旧账户查询失败'));
    await stale;

    assert.equal(state.report, null);
    assert.equal(state.queryError, '');
    assert.equal(state.loaded, false);
  });

  it('加载器同步抛错后后续刷新仍可恢复且不锁死单飞状态', async () => {
    let calls = 0;
    const { state, sink, currentReport } = createSink();
    const coordinator = createConfigStatusCoordinator(
      () => {
        calls += 1;
        if (calls === 1) {
          throw new Error('同步配置异常');
        }
        return Promise.resolve(reportFor('node-recovered'));
      },
      (error) => (error instanceof Error ? error.message : '未知错误'),
      sink
    );

    await coordinator.refresh();
    assert.equal(state.queryError, '同步配置异常');
    assert.equal(state.loaded, true);

    await coordinator.refresh();
    assert.equal(calls, 2, '同步异常后必须允许下一次刷新真正调用加载器');
    assert.equal(state.queryError, '');
    assert.equal(currentReport()?.nodes[0].nodeId, 'node-recovered');
  });

  it('同一代际内重复刷新复用同一个在途请求', async () => {
    const pending = deferred<ConfigStatusReport>();
    let calls = 0;
    const { state, sink, currentReport } = createSink();
    const coordinator = createConfigStatusCoordinator(
      () => {
        calls += 1;
        return pending.promise;
      },
      (_error, fallback) => fallback,
      sink
    );

    const first = coordinator.refresh();
    const second = coordinator.refresh();
    assert.equal(first, second);
    await Promise.resolve();
    assert.equal(calls, 1);

    pending.resolve(reportFor('node-1'));
    await first;
    assert.equal(currentReport()?.nodes[0].nodeId, 'node-1');
    assert.equal(state.loaded, true);

    await coordinator.refresh();
    assert.equal(calls, 2, '前一次完成后应允许发起下一次刷新');
  });
});
