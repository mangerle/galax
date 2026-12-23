import assert from 'node:assert/strict';
import test from 'node:test';
import {
  filterClusterNodes,
  formatHeartbeatAge,
  formatNodeUptime,
  parseNodeMetadata,
  syncStateMeta,
  type ClusterNodeOverviewItem,
} from '../src/utils/clusterNodes.ts';

function sampleNode(overrides: Partial<ClusterNodeOverviewItem> = {}): ClusterNodeOverviewItem {
  return {
    nodeId: '10.0.0.1:8000',
    apiUrl: 'http://10.0.0.1:9000',
    version: '1.5.0',
    startedAt: 1_000,
    lastHeartbeatAt: 1_990,
    metadata: '',
    online: true,
    configSyncState: 'synced',
    configStatus: null,
    configError: null,
    ...overrides,
  };
}

test('syncStateMeta 返回完整中文标签与状态点属性', () => {
  assert.deepEqual(syncStateMeta('synced'), { label: '已同步', tone: 'success', dot: true });
  assert.deepEqual(syncStateMeta('pending'), { label: '同步中', tone: 'info', dot: true });
  assert.deepEqual(syncStateMeta('lagging'), { label: '版本滞后', tone: 'warning', dot: true });
  assert.deepEqual(syncStateMeta('failed'), { label: '发布失败', tone: 'danger', dot: true });
  assert.deepEqual(syncStateMeta('unreachable'), { label: '状态不可达', tone: 'danger', dot: true });
  assert.deepEqual(syncStateMeta('offline'), { label: '离线', tone: 'neutral', dot: false });
});

test('formatNodeUptime 与 formatHeartbeatAge 处理边界值与时间单位', () => {
  assert.equal(formatNodeUptime(0, 100_000), '-');
  assert.equal(formatNodeUptime(100, 130_000), '30 秒');
  assert.equal(formatNodeUptime(100, 225_000), '2 分 5 秒');
  assert.equal(formatNodeUptime(100, 100_000 + 3660_000), '1 小时 1 分');
  assert.equal(formatNodeUptime(100, 100_000 + 90_000_000), '1 天 1 小时');

  assert.equal(formatHeartbeatAge(0, 100_000), '-');
  assert.equal(formatHeartbeatAge(100, 103_000), '刚刚');
  assert.equal(formatHeartbeatAge(100, 125_000), '25 秒前');
  assert.equal(formatHeartbeatAge(100, 280_000), '3 分钟前');
  assert.equal(formatHeartbeatAge(100, 100_000 + 7_200_000), '2 小时前');
  assert.equal(formatHeartbeatAge(100, 100_000 + 172_800_000), '2 天前');
});

test('filterClusterNodes 按关键词、在线态和同步态精准筛选', () => {
  const list = [
    sampleNode({ nodeId: '10.0.0.1:8000', version: '1.5.0', metadata: 'zone=a', online: true, configSyncState: 'synced' }),
    sampleNode({ nodeId: '10.0.0.2:8000', version: '1.4.0', metadata: 'zone=b', online: true, configSyncState: 'lagging' }),
    sampleNode({ nodeId: '10.0.0.3:8000', version: '1.5.0', metadata: 'zone=c', online: false, configSyncState: 'offline' }),
  ];

  assert.equal(
    filterClusterNodes(list, { keyword: 'ZONE=B', online: undefined, syncState: undefined }).length,
    1
  );
  assert.equal(
    filterClusterNodes(list, { keyword: '', online: 'online', syncState: undefined }).length,
    2
  );
  assert.equal(
    filterClusterNodes(list, { keyword: '', online: 'offline', syncState: undefined })[0]?.nodeId,
    '10.0.0.3:8000'
  );
  assert.equal(
    filterClusterNodes(list, { keyword: '', online: undefined, syncState: 'lagging' })[0]?.nodeId,
    '10.0.0.2:8000'
  );
});

test('parseNodeMetadata 支持 JSON、键值对与非法文本兜底', () => {
  assert.deepEqual(parseNodeMetadata('   '), []);
  assert.deepEqual(parseNodeMetadata('{"zone":"az1","weight":2,"empty":null}'), [
    { key: 'zone', value: 'az1' },
    { key: 'weight', value: '2' },
    { key: 'empty', value: '' },
  ]);
  assert.deepEqual(parseNodeMetadata('zone=az1, rack=r2; note'), [
    { key: 'zone', value: 'az1' },
    { key: 'rack', value: 'r2' },
    { key: 'raw', value: 'note' },
  ]);
  assert.deepEqual(parseNodeMetadata('{invalid-json'), [
    { key: 'raw', value: '{invalid-json' },
  ]);
});
