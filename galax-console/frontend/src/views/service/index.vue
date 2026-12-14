<template>
  <div>
    <h3 style="margin-bottom: 24px; font-weight: bold">服务列表</h3>
    
    <!-- 头部搜索表单 -->
    <a-form :model="filterState" class="search-form">
      <a-row :gutter="24">
        <a-col :span="8">
          <a-form-item label="服务名称">
            <a-input v-model:value="filterState.name" placeholder="请输入服务名称" allow-clear @pressEnter="handleSearch" />
          </a-form-item>
        </a-col>
        <a-col :span="8">
          <a-form-item label="服务发现类型">
            <a-select
              v-model:value="filterState.type"
              placeholder="请选择服务发现类型"
              allow-clear
              :options="typeOptions"
              @change="handleSearch"
            />
          </a-form-item>
        </a-col>
        <a-col :span="8" style="text-align: right">
          <a-space>
            <a-button type="primary" @click="handleSearch">查询</a-button>
            <a-button @click="handleReset">重置</a-button>
            <a-button @click="fetchServices">
              <template #icon><RedoOutlined /></template>
            </a-button>
          </a-space>
        </a-col>
      </a-row>
    </a-form>

    <!-- 服务数据表格 (参考路由列表的原生前置折叠展开列布局) -->
    <a-table
      :loading="loading"
      :dataSource="filteredDataSource"
      :columns="columns"
      :pagination="{ defaultPageSize: 20, showSizeChanger: true, pageSizeOptions: ['10', '20', '50', '100'], hideOnSinglePage: true }"
      rowKey="name"
      bordered
    >
      <!-- 展开子表格：服务实例详情 -->
      <template #expandedRowRender="{ record }">
        <div style="padding: 8px 16px; background: #fafafa">
          <h5 style="margin-bottom: 12px; font-weight: bold; color: rgba(0, 0, 0, 0.85)">
            服务实例列表
          </h5>
          <a-table
            :dataSource="record.instances || []"
            :columns="instanceColumns"
            :pagination="false"
            size="small"
            bordered
          >
            <template #bodyCell="{ column, record: instRecord }">
              <template v-if="column.key === 'healthy'">
                <a-tag v-if="instRecord.healthy" color="green">Healthy</a-tag>
                <a-tag v-else color="red">Unhealthy</a-tag>
              </template>
              <template v-else-if="column.key === 'metadata'">
                <a-space wrap v-if="instRecord.metadata && Object.keys(instRecord.metadata).length">
                  <a-tag v-for="(v, k) in instRecord.metadata" :key="k" color="cyan">
                    {{ k }}: {{ v }}
                  </a-tag>
                </a-space>
                <span v-else style="color: rgba(0, 0, 0, 0.25)">-</span>
              </template>
            </template>
          </a-table>
        </div>
      </template>

      <!-- 服务类型 Tag 渲染与操作列 (与路由配置列表保持一致) -->
      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'service_type'">
          <a-tag :color="record.service_type === 'Nacos' ? 'blue' : record.service_type === 'Dns' ? 'purple' : record.service_type === 'Eureka' ? 'green' : 'orange'">
            {{ record.service_type || 'Static' }}
          </a-tag>
        </template>
        <template v-else-if="column.key === 'lb_policy'">
          <a-badge status="processing" :text="record.lb_policy || 'round_robin'" />
        </template>
        <template v-else-if="column.key === 'protocol'">
          <a-tag :color="record.tls ? 'purple' : 'blue'">
            {{ (record.protocol || 'http').toUpperCase() }}{{ record.tls ? ' (TLS)' : ' (明文)' }}
          </a-tag>
        </template>
        <template v-else-if="column.key === 'action'">
          <a-button type="link" size="small" @click="showEditDrawer(record)">编辑</a-button>
        </template>
      </template>
    </a-table>

    <!-- 编辑服务的抽屉表单 (参考路由配置编辑抽屉) -->
    <a-drawer
      title="编辑服务级配置"
      placement="right"
      width="480"
      :open="drawerState.visible"
      @close="closeDrawer"
    >
      <a-form :model="formState" layout="vertical" ref="formRef">
        <!-- 服务名称 -->
        <a-form-item label="服务名称">
          <a-input v-model:value="formState.name" disabled />
        </a-form-item>

        <!-- 服务发现类型 -->
        <a-form-item label="服务发现类型">
          <a-input v-model:value="formState.type" disabled />
        </a-form-item>

        <!-- 服务端口 -->
        <a-form-item label="服务物理端口">
          <a-input-number v-model:value="formState.port" style="width: 100%" disabled />
        </a-form-item>

        <!-- 负载均衡策略 (lbPolicy) -->
        <a-form-item label="负载均衡算法" name="lbPolicy" required>
          <a-select v-model:value="formState.lbPolicy" placeholder="请选择负载均衡算法" style="width: 100%">
            <a-select-option value="round_robin">round_robin (普通轮询)</a-select-option>
            <a-select-option value="random">random (普通随机)</a-select-option>
            <a-select-option value="weighted_round_robin">weighted_round_robin (加权轮询)</a-select-option>
            <a-select-option value="weighted_random">weighted_random (加权随机)</a-select-option>
            <a-select-option value="least_connections">least_connections (最小连接数)</a-select-option>
            <a-select-option value="p2c">p2c (二次随机选择)</a-select-option>
          </a-select>
        </a-form-item>

        <!-- 兜底路由协议 (protocol) -->
        <a-form-item label="协议类型" name="protocol" tooltip="仅作用于由服务发现衍生出来的动态兜底路由。如果为显式自定义路由，协议直接由路由 URI 的前缀决定，不受此配置影响。">
          <a-select v-model:value="formState.protocol" placeholder="请选择协议" style="width: 100%">
            <a-select-option value="http">http (HTTP/1.1 协议)</a-select-option>
            <a-select-option value="h2">h2 (HTTP/2 协议)</a-select-option>
            <a-select-option value="websocket">websocket (WebSocket 协议)</a-select-option>
          </a-select>
        </a-form-item>

        <!-- 启用 TLS 加密 (tls) -->
        <a-form-item label="启用 TLS 加密" name="tls">
          <a-switch v-model:checked="formState.tls" />
        </a-form-item>
        <!-- 健康检查配置 -->
        <a-divider orientation="left">健康检查配置</a-divider>
        <a-form-item label="是否启用健康检查">
          <a-switch v-model:checked="formState.healthEnabled" />
        </a-form-item>
        <template v-if="formState.healthEnabled">
          <a-form-item label="检查类型">
            <a-select v-model:value="formState.healthCheck.type" placeholder="请选择检查类型" style="width: 100%">
              <a-select-option value="tcp">TCP</a-select-option>
              <a-select-option value="http">HTTP</a-select-option>
              <a-select-option value="https">HTTPS</a-select-option>
            </a-select>
          </a-form-item>
          <a-form-item label="检查路径" v-if="formState.healthCheck.type === 'http' || formState.healthCheck.type === 'https'">
            <a-input v-model:value="formState.healthCheck.path" placeholder="/health" />
          </a-form-item>
          <a-form-item label="探测间隔(秒)">
            <a-input-number v-model:value="formState.healthCheck.interval_secs" :min="1" :max="120" style="width: 100%" />
          </a-form-item>
          <a-form-item label="探测超时(毫秒)">
            <a-input-number v-model:value="formState.healthCheck.timeout_ms" :min="500" :max="30000" style="width: 100%" />
          </a-form-item>
          <a-row :gutter="16">
            <a-col :span="12">
              <a-form-item label="连续成功次数">
                <a-input-number v-model:value="formState.healthCheck.consecutive_success" :min="1" :max="10" style="width: 100%" />
              </a-form-item>
            </a-col>
            <a-col :span="12">
              <a-form-item label="连续失败次数">
                <a-input-number v-model:value="formState.healthCheck.consecutive_failure" :min="1" :max="10" style="width: 100%" />
              </a-form-item>
            </a-col>
          </a-row>
          <a-form-item label="并发探测">
            <a-switch v-model:checked="formState.healthCheck.parallel" />
          </a-form-item>
        </template>

        <!-- 超时与保活配置 -->
        <a-divider orientation="left">连接超时与 Keepalive 配置</a-divider>
        
        <a-form-item label="配置连接超时" tooltip="开启后可以针对建连、读写和空闲连接自定义超时阈值，留空将采用全局默认配置。">
          <a-switch v-model:checked="enableTimeout" />
        </a-form-item>

        <template v-if="enableTimeout">
          <a-row :gutter="16">
            <a-col :span="12">
              <a-form-item label="建连超时时间 (秒)" tooltip="建立 TCP 连接的等待超时时间。留空回落为全局静态配置，进一步回落为内置默认值 5 秒。">
                <a-input-number v-model:value="formState.timeout.connect" :min="1" style="width: 100%" placeholder="如 5" />
              </a-form-item>
            </a-col>
            <a-col :span="12">
              <a-form-item label="读响应超时时间 (秒)" tooltip="等待读取上游响应数据的超时时间。留空回落为全局静态配置，进一步回落为内置默认值(HTTP 30s / WS 300s)。">
                <a-input-number v-model:value="formState.timeout.read" :min="1" style="width: 100%" placeholder="如 30" />
              </a-form-item>
            </a-col>
          </a-row>
          <a-row :gutter="16">
            <a-col :span="12">
              <a-form-item label="写上游超时时间 (秒)" tooltip="向网络 socket 写入请求数据的超时时间。留空回落为全局静态配置，进一步回落为内置默认值(HTTP 30s / WS 300s)。">
                <a-input-number v-model:value="formState.timeout.write" :min="1" style="width: 100%" placeholder="如 30" />
              </a-form-item>
            </a-col>
            <a-col :span="12">
              <a-form-item label="连接池空闲超时 (秒)" tooltip="仅对 HTTP 生效。连接池中存活 TCP 连接的空闲清理超时。留空回落为全局静态配置，进一步回落为内置默认值 30 秒。">
                <a-input-number v-model:value="formState.timeout.idle" :min="1" style="width: 100%" placeholder="如 60" />
              </a-form-item>
            </a-col>
          </a-row>
        </template>

        <a-form-item label="配置 Keepalive" tooltip="开启后可以自定义 TCP Keepalive 探测逻辑，用来主动清理池中的死连接，防长尾延迟。">
          <a-switch v-model:checked="enableKeepalive" />
        </a-form-item>

        <template v-if="enableKeepalive">
          <a-row :gutter="16">
            <a-col :span="8">
              <a-form-item label="Keepalive 探测时间 (秒)" tooltip="仅对 HTTP 生效。连接池中空闲连接的探测空闲阈值。留空则关闭 TCP Keepalive，或回落到全局配置。">
                <a-input-number v-model:value="formState.timeout.tcpKeepalive.idle" :min="1" style="width: 100%" placeholder="如 60" />
              </a-form-item>
            </a-col>
            <a-col :span="8">
              <a-form-item label="Keepalive 探测间隔 (秒)" tooltip="TCP 探测包的发送时间间隔。留空则回落到全局配置，进一步回落为常规的 10 秒。">
                <a-input-number v-model:value="formState.timeout.tcpKeepalive.interval" :min="1" style="width: 100%" placeholder="如 10" />
              </a-form-item>
            </a-col>
            <a-col :span="8">
              <a-form-item label="Keepalive 最大失败次数" tooltip="判定连接失效的连续探测失败上限。留空则回落到全局配置，进一步回落为常规的 3 次。">
                <a-input-number v-model:value="formState.timeout.tcpKeepalive.count" :min="1" style="width: 100%" placeholder="如 3" />
              </a-form-item>
            </a-col>
          </a-row>
        </template>
      </a-form>
      <template #extra>
        <a-space>
          <a-button @click="closeDrawer">取消</a-button>
          <a-button type="primary" @click="handleDrawerSubmit">确认</a-button>
        </a-space>
      </template>
    </a-drawer>
  </div>
</template>

<script lang="ts" setup>
import { onMounted, reactive, ref } from 'vue';
import { message } from 'ant-design-vue';
import { RedoOutlined } from '@ant-design/icons-vue';
import { serviceApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import type { ServiceSummary } from '../../types/console';

const loading = ref(false);
const rawDataSource = ref<ServiceSummary[]>([]);
const filteredDataSource = ref<ServiceSummary[]>([]);

const filterState = reactive({
  name: '',
  type: undefined,
});

const typeOptions = [
  { label: 'Static (静态配置)', value: 'Static' },
  { label: 'Nacos (Nacos服务发现)', value: 'Nacos' },
  { label: 'Eureka (Eureka服务发现)', value: 'Eureka' },
  { label: 'Dns (DNS域名发现)', value: 'Dns' },
];

const columns = [
  {
    title: '服务名称',
    dataIndex: 'name',
    key: 'name',
  },
  {
    title: '服务类型',
    dataIndex: 'service_type',
    key: 'service_type',
    width: 150,
  },
  {
    title: '服务端口',
    dataIndex: 'port',
    key: 'port',
    width: 100,
  },
  {
    title: '负载均衡算法',
    dataIndex: 'lb_policy',
    key: 'lb_policy',
    width: 200,
  },
  {
    title: '兜底路由协议',
    dataIndex: 'protocol',
    key: 'protocol',
    width: 180,
  },
  {
    title: '操作',
    key: 'action',
    width: 150,
    align: 'center',
  },
];

const instanceColumns = [
  {
    title: '实例 IP',
    dataIndex: 'ip',
    key: 'ip',
  },
  {
    title: '端口',
    dataIndex: 'port',
    key: 'port',
    width: 90,
  },
  {
    title: '权重',
    dataIndex: 'weight',
    key: 'weight',
    width: 90,
  },
  {
    title: '健康状态',
    dataIndex: 'healthy',
    key: 'healthy',
    width: 110,
  },
  {
    title: '协议',
    dataIndex: 'protocol',
    key: 'protocol',
    width: 100,
  },
  {
    title: '元数据',
    dataIndex: 'metadata',
    key: 'metadata',
  },
];

const drawerState = reactive({
  visible: false,
  isEdit: false,
  editName: '',
});

const enableTimeout = ref(false);
const enableKeepalive = ref(false);
const formRef = ref();
const formState = reactive({
  name: '',
  type: 'Static',
  port: 80,
  lbPolicy: 'round_robin',
  protocol: 'http',
  tls: false,
  healthEnabled: false,
  healthCheck: {
    type: 'http',
    path: '/health',
    interval_secs: 10,
    timeout_ms: 2000,
    consecutive_success: 2,
    consecutive_failure: 3,
    parallel: false,
  },
  timeout: {
    connect: null as number | null,
    read: null as number | null,
    write: null as number | null,
    idle: null as number | null,
    tcpKeepalive: {
      idle: null as number | null,
      interval: null as number | null,
      count: null as number | null
    }
  },
});

const fetchServices = async () => {
  loading.value = true;
  try {
    rawDataSource.value = (await serviceApi.list()) || [];
    handleSearch();
  } catch (error) {
    message.error(getErrorMessage(error, '加载服务列表失败'));
  } finally {
    loading.value = false;
  }
};

const handleSearch = () => {
  let list = [...rawDataSource.value];
  if (filterState.name) {
    list = list.filter((svc) => svc.name.toLowerCase().includes(filterState.name.toLowerCase()));
  }
  if (filterState.type) {
    list = list.filter((svc) => svc.service_type === filterState.type);
  }
  filteredDataSource.value = list;
};

const handleReset = () => {
  filterState.name = '';
  filterState.type = undefined;
  handleSearch();
};

const showEditDrawer = (record: any) => {
  drawerState.visible = true;
  drawerState.isEdit = true;
  drawerState.editName = record.name;
  
  formState.name = record.name;
  formState.type = record.service_type || 'Static';
  formState.port = record.port || 80;
  formState.lbPolicy = record.lb_policy || 'round_robin';
  formState.protocol = record.protocol || 'http';
  formState.tls = !!record.tls;
  // 健康检查配置
  if (record.health_check) {
    formState.healthEnabled = true;
    formState.healthCheck = {
      type: record.health_check.type || 'http',
      path: record.health_check.path || '/health',
      interval_secs: record.health_check.interval_secs || 10,
      timeout_ms: record.health_check.timeout_ms || 2000,
      consecutive_success: record.health_check.consecutive_success || 2,
      consecutive_failure: record.health_check.consecutive_failure || 3,
      parallel: record.health_check.parallel || false,
    };
  } else {
    formState.healthEnabled = false;
  }
  
  // 超时与保活配置加载
  if (record.timeout) {
    enableTimeout.value = !!(record.timeout.connect || record.timeout.read || record.timeout.write || record.timeout.idle);
    enableKeepalive.value = !!(record.timeout.tcp_keepalive && record.timeout.tcp_keepalive.idle);
    formState.timeout = {
      connect: record.timeout.connect ?? null,
      read: record.timeout.read ?? null,
      write: record.timeout.write ?? null,
      idle: record.timeout.idle ?? null,
      tcpKeepalive: {
        idle: record.timeout.tcp_keepalive?.idle ?? null,
        interval: record.timeout.tcp_keepalive?.interval ?? null,
        count: record.timeout.tcp_keepalive?.count ?? null
      }
    };
  } else {
    enableTimeout.value = false;
    enableKeepalive.value = false;
    formState.timeout = {
      connect: null,
      read: null,
      write: null,
      idle: null,
      tcpKeepalive: {
        idle: null,
        interval: null,
        count: null
      }
    };
  }
};

const closeDrawer = () => {
  drawerState.visible = false;
};

const handleDrawerSubmit = async () => {
  try {
    await formRef.value.validate();
    
    const payload = {
      lb_policy: formState.lbPolicy,
      protocol: formState.protocol,
      tls: formState.tls,
      health_check: formState.healthEnabled ? formState.healthCheck : null,
      timeout: (() => {
        const t = formState.timeout;
        const hasT = enableTimeout.value && (t.connect || t.read || t.write || t.idle);
        const hasK = enableKeepalive.value && t.tcpKeepalive.idle;
        if (!hasT && !hasK) {
          return null;
        }
        const res: any = {};
        if (enableTimeout.value) {
          if (t.connect !== null && t.connect !== undefined) res.connect = t.connect;
          if (t.read !== null && t.read !== undefined) res.read = t.read;
          if (t.write !== null && t.write !== undefined) res.write = t.write;
          if (t.idle !== null && t.idle !== undefined) res.idle = t.idle;
        }
        if (enableKeepalive.value) {
          res.tcp_keepalive = {};
          if (t.tcpKeepalive.idle !== null && t.tcpKeepalive.idle !== undefined) res.tcp_keepalive.idle = t.tcpKeepalive.idle;
          if (t.tcpKeepalive.interval !== null && t.tcpKeepalive.interval !== undefined) res.tcp_keepalive.interval = t.tcpKeepalive.interval;
          if (t.tcpKeepalive.count !== null && t.tcpKeepalive.count !== undefined) res.tcp_keepalive.count = t.tcpKeepalive.count;
        }
        return res;
      })(),
    };
    
    await serviceApi.updateConfig(drawerState.editName, payload as any);
    message.success('服务级配置修改成功');
    
    closeDrawer();
    fetchServices();
  } catch (err: unknown) {
    message.error(getErrorMessage(err, '修改服务配置失败'));
  }
};

onMounted(() => {
  fetchServices();
});
</script>

<style scoped>
.search-form {
  background: #fafafa;
  padding: 16px 24px 0 24px;
  border-radius: 8px;
  margin-bottom: 24px;
  border: 1px solid #f0f0f0;
}
</style>
