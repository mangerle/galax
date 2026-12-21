<template>
  <div class="grpc-page">
    <a-card :bordered="false">
      <div class="page-header">
        <div>
          <h3 class="page-title">HTTP/JSON ↔ gRPC 自动转码</h3>
          <p class="page-desc">
            支持通过 gRPC Server Reflection 自动拉取或拖拽上传 .pb 描述符，同时支持 Unary 转 JSON 与 Server Streaming 转 SSE，热更新即时生效。
          </p>
        </div>
        <a-space>
          <a-button @click="loadList" :loading="loading">刷新</a-button>
          <a-button type="primary" @click="openCreate">新建转码服务</a-button>
        </a-space>
      </div>

      <a-table
        :data-source="services"
        :columns="columns"
        :loading="loading"
        row-key="id"
        size="middle"
      >
        <template #bodyCell="{ column, record }">
          <template v-if="column.key === 'enabled'">
            <a-tag :color="record.enabled ? 'success' : 'default'">
              {{ record.enabled ? '已启用' : '已禁用' }}
            </a-tag>
          </template>
          <template v-else-if="column.key === 'descriptor'">
            <a-tag color="geekblue">
              {{ record.descriptor.type === 'inline_base64' ? '内联 .pb (Base64)' : '本地文件' }}
            </a-tag>
          </template>
          <template v-else-if="column.key === 'services'">
            <span v-if="!record.services || record.services.length === 0">全部服务</span>
            <a-tag v-for="s in record.services" :key="s">{{ s }}</a-tag>
          </template>
          <template v-else-if="column.key === 'custom_bindings'">
            <span>{{ record.custom_bindings?.length || 0 }} 条</span>
          </template>
          <template v-else-if="column.key === 'actions'">
            <a-space>
              <a-button type="link" size="small" @click="openEdit(record)">编辑与预览</a-button>
              <a-popconfirm
                title="确认删除该 gRPC 转码服务？"
                ok-text="删除"
                cancel-text="取消"
                @confirm="handleDelete(record.id)"
              >
                <a-button type="link" danger size="small">删除</a-button>
              </a-popconfirm>
            </a-space>
          </template>
        </template>
      </a-table>
    </a-card>

    <a-drawer
      v-model:open="drawerVisible"
      :title="isEdit ? `编辑 gRPC 转码服务: ${form.id}` : '新建 gRPC 转码服务'"
      :width="820"
      :destroy-on-close="false"
    >
      <a-form layout="vertical">
        <a-row :gutter="16">
          <a-col :span="10">
            <a-form-item label="服务唯一 ID" required>
              <a-input
                v-model:value="form.id"
                :disabled="isEdit"
                placeholder="例如 order-grpc-transcode"
              />
            </a-form-item>
          </a-col>
          <a-col :span="10">
            <a-form-item label="上游 gRPC 地址（HTTP/2）" required>
              <a-input
                v-model:value="form.upstream"
                placeholder="lb://order-grpc 或 http://10.0.1.20:50051"
              />
            </a-form-item>
          </a-col>
          <a-col :span="4">
            <a-form-item label="启用状态">
              <a-switch v-model:checked="form.enabled" />
            </a-form-item>
          </a-col>
        </a-row>

        <a-divider orientation="left">步骤 1：获取 Protobuf 描述符（二选一）</a-divider>

        <a-tabs v-model:activeKey="sourceTab" size="small">
          <a-tab-pane key="reflect" tab="上游 Reflection 自动拉取">
            <a-space style="width: 100%" direction="vertical">
              <a-input-search
                v-model:value="reflectTarget"
                placeholder="输入直连 gRPC 节点地址，例如 http://127.0.0.1:50051"
                enter-button="一键反射同步"
                :loading="reflecting"
                @search="handleReflect"
              />
              <span class="hint-text">
                自动兼容 grpc.reflection.v1 与 v1alpha，拉取完整依赖树后自动存为内联 Base64 并热推送全集群。
              </span>
            </a-space>
          </a-tab-pane>

          <a-tab-pane key="upload" tab="拖拽上传 .pb 文件">
            <a-upload-dragger
              :before-upload="handleBeforeUpload"
              :show-upload-list="false"
              accept=".pb,.binpb,.desc"
            >
              <p class="ant-upload-text">点击或拖拽 .pb（FileDescriptorSet）文件到此区域</p>
              <p class="ant-upload-hint">
                浏览器本地转为 Base64 并实时解析方法列表，保存后自动热推送至所有数据面节点。
              </p>
            </a-upload-dragger>
          </a-tab-pane>
        </a-tabs>

        <div v-if="form.descriptorBase64" class="descriptor-ready">
          <a-tag color="success">描述符已就绪（{{ Math.round((form.descriptorBase64.length * 3) / 4 / 1024 * 10) / 10 }} KB）</a-tag>
          <a-button size="small" :loading="inspecting" @click="handleInspect">
            重新解析预览
          </a-button>
        </div>
        <div v-else-if="form.descriptorFilePath" class="descriptor-ready">
          <a-tag color="geekblue">保留本地描述符文件：{{ form.descriptorFilePath }}</a-tag>
          <a-button size="small" :loading="inspecting" @click="handleInspect">
            重新解析预览
          </a-button>
        </div>

        <a-divider orientation="left">步骤 2：实时接口预览（Unary / Server Streaming SSE）</a-divider>

        <a-table
          :data-source="inspection?.methods || []"
          :columns="methodColumns"
          :loading="inspecting"
          :pagination="{ pageSize: 6 }"
          row-key="full_method"
          size="small"
        >
          <template #bodyCell="{ column, record }">
            <template v-if="column.key === 'full_method'">
              <span class="mono">{{ record.full_method }}</span>
            </template>
            <template v-else-if="column.key === 'mode'">
              <a-tag v-if="record.is_server_streaming" color="purple">Server Streaming → SSE</a-tag>
              <a-tag v-else color="blue">Unary → JSON</a-tag>
            </template>
            <template v-else-if="column.key === 'bindings'">
              <template v-if="record.bindings.length > 0">
                <div v-for="(b, idx) in record.bindings" :key="idx" class="binding-line">
                  <a-tag color="green">{{ b.http_method }}</a-tag>
                  <span class="mono">{{ b.path }}</span>
                  <a-tag style="margin-left: 4px" :color="b.source === 'annotation' ? 'cyan' : 'orange'">
                    {{ b.source === 'annotation' ? '注解' : '自定义' }}
                  </a-tag>
                </div>
              </template>
              <a-tag v-else color="default">未绑定 HTTP</a-tag>
            </template>
            <template v-else-if="column.key === 'op'">
              <a-button type="link" size="small" @click="quickAddBinding(record)">
                + 补充映射
              </a-button>
            </template>
          </template>
        </a-table>

        <a-divider orientation="left">步骤 3：可视化补充 / 覆盖 HTTP 映射（custom_bindings）</a-divider>

        <div class="custom-bindings-box">
          <div
            v-for="(item, idx) in form.customBindings"
            :key="idx"
            class="binding-editor-row"
          >
            <a-input
              v-model:value="item.full_method"
              placeholder="package.Service/Method"
              style="flex: 2"
            />
            <a-select v-model:value="item.http_method" style="width: 96px">
              <a-select-option v-for="m in httpMethods" :key="m" :value="m">{{ m }}</a-select-option>
            </a-select>
            <a-input
              v-model:value="item.path"
              placeholder="/v1/orders/{id}"
              style="flex: 2"
            />
            <a-input
              v-model:value="item.body"
              placeholder="body (如 *)"
              style="width: 100px"
            />
            <a-button danger size="small" @click="removeBinding(idx)">删除</a-button>
          </div>
          <a-button type="dashed" block @click="addEmptyBinding">+ 手工新增一条 HTTP 映射</a-button>
        </div>
      </a-form>

      <template #footer>
        <div class="drawer-footer">
          <a-button @click="drawerVisible = false">取消</a-button>
          <a-button type="primary" :loading="saving" @click="handleSave">
            保存并热生效
          </a-button>
        </div>
      </template>
    </a-drawer>
  </div>
</template>

<script lang="ts" setup>
import { onMounted, reactive, ref } from 'vue';
import { message } from 'ant-design-vue';
import {
  grpcTranscodeApi,
  type DescriptorInspectionDto,
  type GrpcHttpBindingOverrideDto,
  type GrpcTranscodeServiceDto,
  type InspectedRpcMethodDto,
  type ProtoDescriptorSourceDto,
} from '../../api/console';

const httpMethods = ['GET', 'POST', 'PUT', 'DELETE', 'PATCH'];
// 与后端描述符字节上限对齐（16 MiB），防止超大文件在浏览器端卡顿或触发 OOM。
const MAX_DESCRIPTOR_FILE_BYTES = 16 * 1024 * 1024;
const BASE64_CHUNK_BYTES = 0x8000;

const loading = ref(false);
const saving = ref(false);
const inspecting = ref(false);
const reflecting = ref(false);
const services = ref<GrpcTranscodeServiceDto[]>([]);
const drawerVisible = ref(false);
const isEdit = ref(false);
const sourceTab = ref<'reflect' | 'upload'>('reflect');
const reflectTarget = ref('');
const inspection = ref<DescriptorInspectionDto | null>(null);

const form = reactive<{
  id: string;
  enabled: boolean;
  upstream: string;
  descriptorBase64: string;
  descriptorFilePath: string;
  services: string[];
  customBindings: GrpcHttpBindingOverrideDto[];
  maxRequestBodyBytes?: number;
  maxResponseFrameBytes?: number;
}>({
  id: '',
  enabled: true,
  upstream: '',
  descriptorBase64: '',
  descriptorFilePath: '',
  services: [],
  customBindings: [],
  maxRequestBodyBytes: undefined,
  maxResponseFrameBytes: undefined,
});

function currentDescriptor(): ProtoDescriptorSourceDto | null {
  if (form.descriptorBase64.trim()) {
    return { type: 'inline_base64', content: form.descriptorBase64.trim() };
  }
  if (form.descriptorFilePath.trim()) {
    return { type: 'file', path: form.descriptorFilePath.trim() };
  }
  return null;
}

function encodeBytesToBase64(bytes: Uint8Array): string {
  const chunks: string[] = [];
  for (let offset = 0; offset < bytes.length; offset += BASE64_CHUNK_BYTES) {
    const slice = bytes.subarray(offset, offset + BASE64_CHUNK_BYTES);
    chunks.push(String.fromCharCode(...slice));
  }
  return btoa(chunks.join(''));
}

const columns = [
  { title: '服务 ID', dataIndex: 'id', key: 'id' },
  { title: '状态', key: 'enabled', width: 90 },
  { title: '上游目标', dataIndex: 'upstream', key: 'upstream' },
  { title: '描述符来源', key: 'descriptor', width: 140 },
  { title: '白名单服务', key: 'services' },
  { title: '自定义映射', key: 'custom_bindings', width: 100 },
  { title: '操作', key: 'actions', width: 150 },
];

const methodColumns = [
  { title: 'RPC 方法', key: 'full_method', ellipsis: true },
  { title: '转码模式', key: 'mode', width: 170 },
  { title: 'HTTP 绑定', key: 'bindings' },
  { title: '操作', key: 'op', width: 95 },
];

async function loadList(): Promise<void> {
  loading.value = true;
  try {
    services.value = await grpcTranscodeApi.list();
  } catch (error) {
    message.error(`加载 gRPC 转码服务列表失败: ${(error as Error).message}`);
  } finally {
    loading.value = false;
  }
}

function openCreate(): void {
  isEdit.value = false;
  form.id = '';
  form.enabled = true;
  form.upstream = '';
  form.descriptorBase64 = '';
  form.descriptorFilePath = '';
  form.services = [];
  form.customBindings = [];
  form.maxRequestBodyBytes = undefined;
  form.maxResponseFrameBytes = undefined;
  reflectTarget.value = '';
  inspection.value = null;
  drawerVisible.value = true;
}

async function openEdit(record: GrpcTranscodeServiceDto): Promise<void> {
  isEdit.value = true;
  form.id = record.id;
  form.enabled = record.enabled;
  form.upstream = record.upstream;
  if (record.descriptor.type === 'inline_base64') {
    form.descriptorBase64 = record.descriptor.content;
    form.descriptorFilePath = '';
  } else {
    form.descriptorBase64 = '';
    form.descriptorFilePath = record.descriptor.path;
  }
  form.services = [...(record.services || [])];
  form.customBindings = (record.custom_bindings || []).map((b) => ({ ...b }));
  form.maxRequestBodyBytes = record.max_request_body_bytes;
  form.maxResponseFrameBytes = record.max_response_frame_bytes;
  reflectTarget.value =
    record.upstream.startsWith('http://') || record.upstream.startsWith('https://')
      ? record.upstream
      : '';
  inspection.value = null;
  drawerVisible.value = true;
  if (currentDescriptor()) {
    await handleInspect();
  }
}

function handleBeforeUpload(file: File): boolean {
  if (file.size > MAX_DESCRIPTOR_FILE_BYTES) {
    message.error('描述符文件超过 16 MiB 上限，请精简依赖后重试');
    return false;
  }
  const reader = new FileReader();
  reader.onload = async () => {
    const buf = reader.result as ArrayBuffer;
    const bytes = new Uint8Array(buf);
    form.descriptorBase64 = encodeBytesToBase64(bytes);
    form.descriptorFilePath = '';
    message.success(`已读取描述符文件 ${file.name}`);
    await handleInspect();
  };
  reader.onerror = () => {
    message.error('读取 .pb 文件失败');
  };
  reader.readAsArrayBuffer(file);
  return false;
}

async function handleReflect(): Promise<void> {
  const target = reflectTarget.value.trim() || form.upstream.trim();
  if (!target) {
    message.warning('请先填写上游直连 gRPC 地址（http://host:port 或 https://host:port）');
    return;
  }
  reflecting.value = true;
  try {
    const res = await grpcTranscodeApi.reflect({
      upstream: target,
      services: form.services,
      custom_bindings: form.customBindings,
    });
    form.descriptorBase64 = res.descriptor_base64;
    form.descriptorFilePath = '';
    if (!form.upstream.trim()) {
      form.upstream = target;
    }
    inspection.value = res.inspection;
    message.success(
      `反射同步成功（${res.reflection_version}），共拉取 ${res.file_count} 个 proto 文件、${res.inspection.methods.length} 个 RPC 方法`
    );
  } catch (error) {
    message.error(`反射同步失败: ${(error as Error).message}`);
  } finally {
    reflecting.value = false;
  }
}

async function handleInspect(): Promise<void> {
  const descriptor = currentDescriptor();
  if (!descriptor) {
    message.warning('请先上传 .pb 文件或通过 Reflection 拉取描述符');
    return;
  }
  inspecting.value = true;
  try {
    inspection.value = await grpcTranscodeApi.inspect({
      descriptor,
      services: form.services,
      custom_bindings: form.customBindings,
    });
  } catch (error) {
    message.error(`解析描述符失败: ${(error as Error).message}`);
  } finally {
    inspecting.value = false;
  }
}

function quickAddBinding(method: InspectedRpcMethodDto): void {
  const defaultPath = `/v1/${method.method_name.replace(/([a-z0-9])([A-Z])/g, '$1-$2').toLowerCase()}`;
  form.customBindings.push({
    full_method: method.full_method,
    http_method: method.is_server_streaming ? 'GET' : 'POST',
    path: defaultPath,
    body: method.is_server_streaming ? null : '*',
    response_body: null,
  });
}

function addEmptyBinding(): void {
  form.customBindings.push({
    full_method: '',
    http_method: 'POST',
    path: '/v1/',
    body: '*',
    response_body: null,
  });
}

function removeBinding(idx: number): void {
  form.customBindings.splice(idx, 1);
}

async function handleSave(): Promise<void> {
  const descriptor = currentDescriptor();
  if (!form.id.trim() || !form.upstream.trim() || !descriptor) {
    message.warning('请完整填写服务 ID、上游地址并上传或同步 Protobuf 描述符');
    return;
  }
  saving.value = true;
  const payload: GrpcTranscodeServiceDto = {
    id: form.id.trim(),
    enabled: form.enabled,
    upstream: form.upstream.trim(),
    descriptor,
    services: form.services,
    custom_bindings: form.customBindings
      .filter((b) => b.full_method.trim() && b.path.trim())
      .map((b) => ({
        full_method: b.full_method.trim(),
        http_method: b.http_method.trim().toUpperCase(),
        path: b.path.trim(),
        body: b.body && b.body.trim() ? b.body.trim() : null,
        response_body: b.response_body && b.response_body.trim() ? b.response_body.trim() : null,
      })),
    max_request_body_bytes: form.maxRequestBodyBytes,
    max_response_frame_bytes: form.maxResponseFrameBytes,
  };
  try {
    if (isEdit.value) {
      await grpcTranscodeApi.update(payload.id, payload);
      message.success('已更新 gRPC 转码服务并触发热生效');
    } else {
      await grpcTranscodeApi.create(payload);
      message.success('已创建 gRPC 转码服务并触发热生效');
    }
    drawerVisible.value = false;
    await loadList();
  } catch (error) {
    message.error(`保存失败: ${(error as Error).message}`);
  } finally {
    saving.value = false;
  }
}

async function handleDelete(id: string): Promise<void> {
  try {
    await grpcTranscodeApi.remove(id);
    message.success('已删除 gRPC 转码服务');
    await loadList();
  } catch (error) {
    message.error(`删除失败: ${(error as Error).message}`);
  }
}

onMounted(() => {
  void loadList();
});
</script>

<style scoped>
.page-header {
  display: flex;
  justify-content: space-between;
  align-items: flex-start;
  margin-bottom: 16px;
}

.page-title {
  margin: 0 0 4px;
  font-size: 16px;
  font-weight: 600;
}

.page-desc,
.hint-text {
  margin: 0;
  color: rgba(0, 0, 0, 0.55);
  font-size: 13px;
}

.descriptor-ready {
  margin-top: 12px;
  display: flex;
  align-items: center;
  gap: 10px;
}

.mono {
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 12px;
}

.binding-line {
  display: flex;
  align-items: center;
  margin-bottom: 4px;
}

.custom-bindings-box {
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.binding-editor-row {
  display: flex;
  gap: 8px;
  align-items: center;
}

.drawer-footer {
  display: flex;
  justify-content: flex-end;
  gap: 8px;
}
</style>
