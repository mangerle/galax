<template>
  <div>
    <h3 style="margin-bottom: 24px; font-weight: bold">路由配置</h3>
    
    <!-- 头部搜索过滤表单 (去除匹配类型搜索项，重构为 3 列 8 栅格等宽对称排版) -->
    <a-form :model="filterState" class="search-form">
      <a-row :gutter="24">
        <a-col :span="8">
          <a-form-item label="路由名称">
            <a-select
              v-model:value="filterState.names"
              mode="multiple"
              placeholder="请选择路由"
              allow-clear
              style="width: 100%"
              :options="nameOptions"
            />
          </a-form-item>
        </a-col>
        <a-col :span="8">
          <a-form-item label="关联域名">
            <a-select
              v-model:value="filterState.domains"
              mode="multiple"
              placeholder="请选择域名"
              allow-clear
              style="width: 100%"
              :options="domainOptions"
            />
          </a-form-item>
        </a-col>
        <a-col :span="8">
          <a-form-item label="目标服务">
            <a-select
              v-model:value="filterState.services"
              mode="multiple"
              placeholder="请选择服务"
              allow-clear
              style="width: 100%"
              :options="serviceOptions"
            />
          </a-form-item>
        </a-col>
      </a-row>
      
      <a-row gutter="24">
        <a-col :span="24" style="text-align: right; margin-bottom: 12px">
          <a-space>
            <a-button type="primary" @click="handleSearch">筛选</a-button>
            <a-button @click="handleReset">重置</a-button>
            <a-button type="primary" @click="showCreateDrawer">创建路由</a-button>
            <a-button @click="fetchRoutes">
              <template #icon><RedoOutlined /></template>
            </a-button>
          </a-space>
        </a-col>
      </a-row>
    </a-form>

    <!-- 路由展示表格 -->
    <a-table
      :loading="loading"
      :dataSource="filteredDataSource"
      :columns="columns"
      :pagination="false"
      bordered
    >
      <template #expandedRowRender="{ record }">
        <div style="padding: 8px 16px; background: #fafafa">
          <h5 style="margin-bottom: 12px; font-weight: bold">已启用策略插件：</h5>
          <a-table
            :dataSource="getEnabledPlugins(record)"
            :columns="pluginColumns"
            :pagination="false"
            size="small"
            bordered
          >
            <template #emptyText>
              <span style="color: rgba(0, 0, 0, 0.45)">该路由暂未开启任何策略插件</span>
            </template>
          </a-table>
        </div>
      </template>
      
      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'domains'">
          <span>{{ record.domains?.join(', ') || '-' }}</span>
        </template>
        <template v-else-if="column.key === 'paths'">
          <span>{{ record.paths?.join(', ') || '-' }}</span>
        </template>
        <template v-else-if="column.key === 'services'">
          <span>{{ record.services?.map((s: any) => `${s.name}:${s.port} (${s.weight || 100}%)`).join(', ') || '-' }}</span>
        </template>
        <template v-else-if="column.key === 'status'">
          <a-tag color="green">{{ record.status || '已生效' }}</a-tag>
        </template>
        <template v-else-if="column.key === 'action'">
          <a-space>
            <a-button type="link" size="small" @click="showEditDrawer(record)">编辑</a-button>
            <a-popconfirm
              title="确定删除此路由吗？"
              ok-text="确认"
              cancel-text="取消"
              @confirm="handleDelete(record.name)"
            >
              <a-button type="link" size="small" danger>删除</a-button>
            </a-popconfirm>
          </a-space>
        </template>
      </template>
    </a-table>

    <!-- 创建/编辑路由的抽屉表单 -->
    <a-drawer
      :title="drawerState.isEdit ? '编辑路由' : '创建路由'"
      placement="right"
      width="640"
      :open="drawerState.visible"
      @close="closeDrawer"
    >
      <a-form :model="formState" layout="vertical" ref="formRef">
        <!-- 路由名称 -->
        <a-form-item
          name="name"
          label="路由名称"
          tooltip="英文、数字、中划线组成，且不能以中划线开头 or 结尾，长度在 63 个字符以内"
          :rules="[
            { required: true, message: '请输入路由名称' },
            { pattern: /^[a-z0-9][a-z0-9.-]*$/, message: '仅支持小写英文、数字和中划线' }
          ]"
        >
          <a-input v-model:value="formState.name" placeholder="请输入路由名称，如 custom-api" :disabled="drawerState.isEdit" />
        </a-form-item>

        <!-- 关联域名 -->
        <a-form-item
          name="domains"
          label="关联域名"
        >
          <a-select
            v-model:value="formState.domains"
            mode="multiple"
            placeholder="请选择关联域名，留空表示关联所有域名"
            style="width: 100%"
          >
            <a-select-option value="galax.com">galax.com</a-select-option>
            <a-select-option value="api.galax.com">api.galax.com</a-select-option>
          </a-select>
        </a-form-item>

        <!-- 路径匹配模式 -->
        <a-form-item label="路径匹配配置" required>
          <div style="display: flex; gap: 8px; align-items: center">
            <a-select v-model:value="formState.matchType" style="width: 140px">
              <a-select-option value="PRE">前缀匹配</a-select-option>
              <a-select-option value="EQUAL">精确匹配</a-select-option>
              <a-select-option value="REGULAR">正则匹配</a-select-option>
            </a-select>
            <a-input v-model:value="formState.matchValue" placeholder="以 / 开头，例如: /api/v1" style="flex: 1" />
            <a-checkbox v-model:checked="formState.ignoreCase">大小写不敏感</a-checkbox>
          </div>
        </a-form-item>

        <!-- 方法 (Method) -->
        <a-form-item name="methods" label="方法（Method）">
          <a-select
            v-model:value="formState.methods"
            mode="multiple"
            placeholder="方法匹配值，可多选，不填则匹配所有的HTTP方法"
            style="width: 100%"
          >
            <a-select-option value="GET">GET</a-select-option>
            <a-select-option value="POST">POST</a-select-option>
            <a-select-option value="PUT">PUT</a-select-option>
            <a-select-option value="DELETE">DELETE</a-select-option>
            <a-select-option value="PATCH">PATCH</a-select-option>
          </a-select>
        </a-form-item>

        <!-- 请求头 (Header) -->
        <a-form-item label="请求头（Header）" tooltip="配置请求头匹配规则">
          <div class="factor-table">
            <a-row class="factor-header" :gutter="8">
              <a-col :span="9">Key</a-col>
              <a-col :span="6">条件</a-col>
              <a-col :span="7">值</a-col>
              <a-col :span="2" style="text-align: center">操作</a-col>
            </a-row>
            <div v-if="formState.headers.length === 0" class="factor-empty">
              <a-empty :image="Empty.PRESENTED_IMAGE_SIMPLE" description="暂无数据" />
            </div>
            <a-row v-else v-for="(item, index) in formState.headers" :key="index" class="factor-row" :gutter="8">
              <a-col :span="9">
                <a-input v-model:value="item.key" placeholder="请输入 Key" />
              </a-col>
              <a-col :span="6">
                <a-select v-model:value="item.matchType" style="width: 100%">
                  <a-select-option value="PRE">前缀匹配</a-select-option>
                  <a-select-option value="EQUAL">精确匹配</a-select-option>
                  <a-select-option value="REGULAR">正则匹配</a-select-option>
                </a-select>
              </a-col>
              <a-col :span="7">
                <a-input v-model:value="item.matchValue" placeholder="请输入值" />
              </a-col>
              <a-col :span="2" style="text-align: center">
                <a-button type="link" danger @click="removeHeader(index)" style="padding: 0">
                  <template #icon><DeleteOutlined /></template>
                </a-button>
              </a-col>
            </a-row>
          </div>
          <div style="margin-top: 8px">
            <span class="add-param-btn" @click="addHeader">
              <PlusOutlined style="margin-right: 4px" />参数
            </span>
          </div>
        </a-form-item>

        <!-- 请求参数 (Query) -->
        <a-form-item label="请求参数（Query）" tooltip="配置 URL 查询参数匹配规则">
          <div class="factor-table">
            <a-row class="factor-header" :gutter="8">
              <a-col :span="9">Key</a-col>
              <a-col :span="6">条件</a-col>
              <a-col :span="7">值</a-col>
              <a-col :span="2" style="text-align: center">操作</a-col>
            </a-row>
            <div v-if="formState.urlParams.length === 0" class="factor-empty">
              <a-empty :image="Empty.PRESENTED_IMAGE_SIMPLE" description="暂无数据" />
            </div>
            <a-row v-else v-for="(item, index) in formState.urlParams" :key="index" class="factor-row" :gutter="8">
              <a-col :span="9">
                <a-input v-model:value="item.key" placeholder="请输入 Key" />
              </a-col>
              <a-col :span="6">
                <a-select v-model:value="item.matchType" style="width: 100%">
                  <a-select-option value="PRE">前缀匹配</a-select-option>
                  <a-select-option value="EQUAL">精确匹配</a-select-option>
                  <a-select-option value="REGULAR">正则匹配</a-select-option>
                </a-select>
              </a-col>
              <a-col :span="7">
                <a-input v-model:value="item.matchValue" placeholder="请输入值" />
              </a-col>
              <a-col :span="2" style="text-align: center">
                <a-button type="link" danger @click="removeUrlParam(index)" style="padding: 0">
                  <template #icon><DeleteOutlined /></template>
                </a-button>
              </a-col>
            </a-row>
          </div>
          <div style="margin-top: 8px">
            <span class="add-param-btn" @click="addUrlParam">
              <PlusOutlined style="margin-right: 4px" />参数
            </span>
          </div>
        </a-form-item>

        <!-- 目标服务选择 -->
        <a-form-item label="目标服务" name="serviceName" required :rules="[{ required: true, message: '请选择目标服务' }]">
          <a-select
            v-model:value="formState.serviceName"
            placeholder="请选择目标服务"
            style="width: 100%"
            @change="handleServiceChange"
          >
            <a-select-option value="galax-portal-service">galax-portal-service (port: 80)</a-select-option>
            <a-select-option value="galax-auth-service">galax-auth-service (port: 8080)</a-select-option>
            <a-select-option value="ai-core-service">ai-core-service (port: 443)</a-select-option>
          </a-select>
        </a-form-item>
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
import { message, Empty } from 'ant-design-vue';
import { RedoOutlined, PlusOutlined, DeleteOutlined } from '@ant-design/icons-vue';
import request from '../../utils/request';

const loading = ref(false);
const rawDataSource = ref<any[]>([]);
const filteredDataSource = ref<any[]>([]);
const enabledWasmPlugins = ref<any[]>([]);

const nameOptions = ref<{ label: string; value: string }[]>([]);
const domainOptions = ref<{ label: string; value: string }[]>([]);
const serviceOptions = ref<{ label: string; value: string }[]>([]);

const filterState = reactive({
  names: [] as string[],
  domains: [] as string[],
  services: [] as string[]
});

const columns = [
  { title: '路由名称', dataIndex: 'name', key: 'name', width: 180 },
  { title: '关联域名', dataIndex: 'domains', key: 'domains' },
  { title: '匹配路径', dataIndex: 'paths', key: 'paths', width: 150 },
  { title: '目标服务', dataIndex: 'services', key: 'services' },
  { title: '路由状态', dataIndex: 'status', key: 'status', width: 100 },
  { title: '操作', key: 'action', width: 120 }
];

const pluginColumns = [
  { title: '策略插件名称', dataIndex: 'title', key: 'title', width: 200 },
  { title: '插件功能描述', dataIndex: 'description', key: 'description' }
];

const drawerState = reactive({
  visible: false,
  isEdit: false,
  editName: ''
});

const formRef = ref();
const formState = reactive({
  name: '',
  domains: [] as string[],
  matchType: 'PRE',
  matchValue: '',
  ignoreCase: false,
  methods: [] as string[],
  headers: [] as { key: string; matchType: string; matchValue: string }[],
  urlParams: [] as { key: string; matchType: string; matchValue: string }[],
  serviceName: '',
  servicePort: 80
});

const fetchRoutes = async () => {
  loading.value = true;
  try {
    const res = await request.get('/v1/routes') as any[];
    rawDataSource.value = res || [];

    nameOptions.value = rawDataSource.value.map((item) => ({ label: item.name, value: item.name }));
    
    const domains = new Set<string>();
    const services = new Set<string>();
    rawDataSource.value.forEach((item) => {
      item.domains?.forEach((d: string) => domains.add(d));
      item.services?.forEach((s: any) => services.add(s.name));
    });
    domainOptions.value = Array.from(domains).map((d) => ({ label: d, value: d }));
    serviceOptions.value = Array.from(services).map((s) => ({ label: s, value: s }));

    const plugins = await request.get('/v1/wasm-plugins') as any[];
    enabledWasmPlugins.value = plugins || [];

    handleSearch();
  } catch (error) {
    message.error('加载路由列表失败');
  } finally {
    loading.value = false;
  }
};

const handleSearch = () => {
  let list = [...rawDataSource.value];
  if (filterState.names.length > 0) {
    list = list.filter((r) => filterState.names.includes(r.name));
  }
  if (filterState.domains.length > 0) {
    list = list.filter((r) => r.domains?.some((d: string) => filterState.domains.includes(d)));
  }
  if (filterState.services.length > 0) {
    list = list.filter((r) => r.services?.some((s: any) => filterState.services.includes(s.name)));
  }
  filteredDataSource.value = list;
};

const handleReset = () => {
  filterState.names = [];
  filterState.domains = [];
  filterState.services = [];
  handleSearch();
};

const getEnabledPlugins = (record: any) => {
  if (record.name === 'route-auth') {
    return enabledWasmPlugins.value.filter((p) => p.name === 'mock-auth');
  }
  if (record.name === 'route-portal') {
    return enabledWasmPlugins.value.filter((p) => p.name === 'cors');
  }
  return [];
};

const handleDelete = (name: string) => {
  rawDataSource.value = rawDataSource.value.filter((r) => r.name !== name);
  message.success('删除路由成功');
  handleSearch();
};

const addHeader = () => {
  formState.headers.push({ key: '', matchType: 'EQUAL', matchValue: '' });
};

const removeHeader = (index: number) => {
  formState.headers.splice(index, 1);
};

const addUrlParam = () => {
  formState.urlParams.push({ key: '', matchType: 'EQUAL', matchValue: '' });
};

const removeUrlParam = (index: number) => {
  formState.urlParams.splice(index, 1);
};

const handleServiceChange = (val: string) => {
  formState.servicePort = val === 'galax-auth-service' ? 8080 : val === 'ai-core-service' ? 443 : 80;
};

const showCreateDrawer = () => {
  drawerState.visible = true;
  drawerState.isEdit = false;
  
  formState.name = '';
  formState.domains = ['galax.com'];
  formState.matchType = 'PRE';
  formState.matchValue = '/api';
  formState.ignoreCase = false;
  formState.methods = [];
  formState.headers = [];
  formState.urlParams = [];
  formState.serviceName = 'galax-portal-service';
  formState.servicePort = 80;
};

const showEditDrawer = (record: any) => {
  drawerState.visible = true;
  drawerState.isEdit = true;
  drawerState.editName = record.name;
  
  formState.name = record.name;
  formState.domains = record.domains ? [...record.domains] : [];
  formState.matchType = record.routePredicates || 'PRE';
  formState.matchValue = record.paths ? record.paths[0] : '';
  formState.ignoreCase = false;
  formState.methods = record.methods ? [...record.methods] : [];
  formState.headers = record.headers ? JSON.parse(JSON.stringify(record.headers)) : [];
  formState.urlParams = record.urlParams ? JSON.parse(JSON.stringify(record.urlParams)) : [];
  
  if (record.services && record.services.length > 0) {
    formState.serviceName = record.services[0].name;
    formState.servicePort = record.services[0].port;
  } else {
    formState.serviceName = '';
    formState.servicePort = 80;
  }
};

const closeDrawer = () => {
  drawerState.visible = false;
};

const handleDrawerSubmit = async () => {
  try {
    await formRef.value.validate();

    const payload = {
      name: formState.name,
      domains: [...formState.domains],
      paths: [formState.matchValue],
      routePredicates: formState.matchType,
      status: '已生效',
      methods: [...formState.methods],
      headers: JSON.parse(JSON.stringify(formState.headers)),
      urlParams: JSON.parse(JSON.stringify(formState.urlParams)),
      services: [
        {
          name: formState.serviceName,
          port: formState.servicePort,
          weight: 100
        }
      ]
    };
    
    if (drawerState.isEdit) {
      const index = rawDataSource.value.findIndex((r) => r.name === drawerState.editName);
      if (index > -1) {
        rawDataSource.value[index] = {
          ...rawDataSource.value[index],
          ...payload
        };
      }
      message.success('修改路由成功');
    } else {
      if (rawDataSource.value.some((r) => r.name === formState.name)) {
        message.error('路由名称已存在');
        return;
      }
      rawDataSource.value.push(payload);
      message.success('创建路由成功');
    }
    
    closeDrawer();
    handleSearch();
  } catch (err) {
    console.error(err);
  }
};

onMounted(() => {
  fetchRoutes();
});
</script>

<style scoped>
.search-form {
  background: #fafafa;
  padding: 24px 24px 0 24px;
  border-radius: 8px;
  margin-bottom: 24px;
  border: 1px solid #f0f0f0;
}

/* 完美还原 React 版 FactorGroup 的表格样式 */
.factor-table {
  border: 1px solid #f0f0f0;
  border-radius: 4px;
  overflow: hidden;
  margin-bottom: 8px;
}

.factor-header {
  background: #fafafa;
  padding: 8px 12px;
  font-weight: bold;
  border-bottom: 1px solid #e8e8e8;
  font-size: 13px;
  color: rgba(0, 0, 0, 0.85);
}

.factor-row {
  padding: 8px 12px;
  border-bottom: 1px solid #f0f0f0;
  align-items: center;
}

.factor-row:last-child {
  border-bottom: none;
}

/* 暂无数据面板微调，保持其轻量与紧凑 */
.factor-empty {
  padding: 16px 0;
  text-align: center;
  background: #fff;
}

.factor-empty :deep(.ant-empty-image) {
  height: 40px;
  margin-bottom: 8px;
}

/* 还原极简蓝色 '+ 参数' 按钮布局 */
.add-param-btn {
  color: #1890ff;
  cursor: pointer;
  font-size: 14px;
  display: inline-flex;
  align-items: center;
  user-select: none;
  transition: color 0.3s;
}

.add-param-btn:hover {
  color: #40a9ff;
}
</style>
