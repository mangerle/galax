<template>
  <div>
    <a-form-item label="限流算法">
      <a-radio-group
        v-model:value="formState.algo_type"
        button-style="solid"
        class="algo-radio"
        @change="handleAlgoChange"
      >
        <a-radio-button value="TokenBucket">令牌桶 (TokenBucket)</a-radio-button>
        <a-radio-button value="SlidingWindow">滑动窗口 (SlidingWindow)</a-radio-button>
      </a-radio-group>
    </a-form-item>

    <div v-if="formState.algo_type === 'TokenBucket'" class="dynamic-form-row">
      <a-row :gutter="[16, 0]">
        <a-col :xs="24" :sm="12">
          <a-form-item label="令牌桶容量">
            <a-input-number
              v-model:value="formState.capacity"
              class="field-full"
              :min="1"
              @change="syncFormToYaml"
            />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="每秒补充速率">
            <a-input-number
              v-model:value="formState.refill_rate"
              class="field-full"
              :min="1"
              @change="syncFormToYaml"
            />
          </a-form-item>
        </a-col>
      </a-row>
    </div>

    <div v-else class="dynamic-form-row">
      <a-row :gutter="[16, 0]">
        <a-col :xs="24" :sm="12">
          <a-form-item label="时间窗口时长 (毫秒)">
            <a-input-number
              v-model:value="formState.window_ms"
              class="field-full"
              :min="1"
              @change="syncFormToYaml"
            />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="窗口内最大请求数">
            <a-input-number
              v-model:value="formState.max_requests"
              class="field-full"
              :min="1"
              @change="syncFormToYaml"
            />
          </a-form-item>
        </a-col>
      </a-row>
    </div>

    <a-divider orientation="left">流控效果 (Behavior)</a-divider>

    <a-form-item
      label="超限/冷启动处理方式"
      tooltip="WarmUp 与 Queueing 仅适用于 TokenBucket 算法，且不支持 Redis batch 批量预支模式"
    >
      <a-select
        v-model:value="formState.behavior_type"
        class="field-full"
        @change="syncFormToYaml"
      >
        <a-select-option value="reject">快速失败 (Reject)</a-select-option>
        <a-select-option value="warm_up" :disabled="!supportsAdvancedBehavior">
          冷启动预热 (Warm Up)
        </a-select-option>
        <a-select-option value="queueing" :disabled="!supportsAdvancedBehavior">
          有界匀速排队 (Queueing)
        </a-select-option>
      </a-select>
    </a-form-item>

    <div v-if="formState.behavior_type === 'warm_up'" class="dynamic-form-row">
      <a-row :gutter="[16, 0]">
        <a-col :xs="24" :sm="12">
          <a-form-item label="预热时长 (秒)" tooltip="范围 1..3600">
            <a-input-number
              v-model:value="formState.warm_up_secs"
              class="field-full"
              :min="1"
              :max="3600"
              @change="syncFormToYaml"
            />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="冷却因子 (cold_factor)" tooltip="初始速率 = 满额速率 / cold_factor">
            <a-input-number
              v-model:value="formState.cold_factor"
              class="field-full"
              :min="2"
              :max="100"
              @change="syncFormToYaml"
            />
          </a-form-item>
        </a-col>
      </a-row>
    </div>

    <div v-else-if="formState.behavior_type === 'queueing'" class="dynamic-form-row">
      <a-row :gutter="[16, 0]">
        <a-col :xs="24" :sm="12">
          <a-form-item label="最大等待时长 (毫秒)" tooltip="范围 1..30000">
            <a-input-number
              v-model:value="formState.max_wait_ms"
              class="field-full"
              :min="1"
              :max="30000"
              @change="syncFormToYaml"
            />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="最大并发等待数" tooltip="硬上限 1..65536，超限立即快速失败">
            <a-input-number
              v-model:value="formState.max_waiting"
              class="field-full"
              :min="1"
              :max="65536"
              @change="syncFormToYaml"
            />
          </a-form-item>
        </a-col>
      </a-row>
    </div>

    <a-divider orientation="left">存储后端 (Storage)</a-divider>

    <a-form-item label="计数存储模式" tooltip="多副本集群统一配额请选择 Redis（需在 gateway.yaml 启用 redis）">
      <a-radio-group
        v-model:value="formState.storage_type"
        button-style="solid"
        class="algo-radio"
        @change="handleStorageChange"
      >
        <a-radio-button value="local">单机内存 (Local)</a-radio-button>
        <a-radio-button value="redis">分布式集群 (Redis)</a-radio-button>
      </a-radio-group>
    </a-form-item>

    <div v-if="formState.storage_type === 'redis'" class="dynamic-form-row">
      <a-row :gutter="[16, 0]">
        <a-col :xs="24" :sm="12">
          <a-form-item label="命名空间 (namespace)">
            <a-input
              v-model:value="formState.redis_namespace"
              placeholder="默认: default"
              @change="syncFormToYaml"
            />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="单次命令超时 (毫秒)" tooltip="范围 1..5000">
            <a-input-number
              v-model:value="formState.redis_timeout_ms"
              class="field-full"
              :min="1"
              :max="5000"
              @change="syncFormToYaml"
            />
          </a-form-item>
        </a-col>
      </a-row>
      <a-row :gutter="[16, 0]">
        <a-col :xs="24" :sm="12">
          <a-form-item label="故障降级策略">
            <a-select
              v-model:value="formState.redis_failure_policy"
              class="field-full"
              @change="syncFormToYaml"
            >
              <a-select-option value="fallback_local">回退单机限流 (FallbackLocal)</a-select-option>
              <a-select-option value="fail_open">故障放行 (FailOpen)</a-select-option>
              <a-select-option value="fail_closed">故障拒绝 (FailClosed)</a-select-option>
            </a-select>
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="分布式执行模式">
            <a-select
              v-model:value="formState.redis_mode_type"
              class="field-full"
              @change="handleRedisModeChange"
            >
              <a-select-option value="exact">精确原子 Lua (Exact)</a-select-option>
              <a-select-option value="batch" :disabled="formState.behavior_type !== 'reject'">
                批量预支配额 (Batch)
              </a-select-option>
            </a-select>
          </a-form-item>
        </a-col>
      </a-row>
      <a-form-item
        v-if="formState.redis_mode_type === 'batch'"
        label="单次批量预支大小 (batch_size)"
        tooltip="范围 2..10000，仅适用于 reject 流控效果"
      >
        <a-input-number
          v-model:value="formState.redis_batch_size"
          class="field-full"
          :min="2"
          :max="10000"
          @change="syncFormToYaml"
        />
      </a-form-item>
    </div>

    <a-divider orientation="left">维度与响应</a-divider>

    <a-form-item label="限流 Key 维度">
      <a-select v-model:value="formState.key_type" class="field-full" @change="syncFormToYaml">
        <a-select-option value="None">不区分请求方 (全局限流)</a-select-option>
        <a-select-option value="Ip">按客户端 IP 分别限流</a-select-option>
        <a-select-option value="Header">按特定请求头值分别限流</a-select-option>
        <a-select-option value="Expr">按 CEL 表达式动态提取 Key</a-select-option>
      </a-select>
    </a-form-item>

    <a-form-item
      v-if="formState.key_type === 'Expr'"
      label="动态 Key 表达式"
      tooltip="例如: concat(request.header[&quot;X-Tenant&quot;], &quot;:&quot;, request.path)"
      :validate-status="keyValidationError ? 'error' : undefined"
      :help="keyValidationError || undefined"
    >
      <a-input
        v-model:value="formState.key_expr"
        placeholder='concat(request.header["X-Tenant"], ":", request.path)'
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item
      v-if="formState.key_type === 'Header'"
      label="请求头名称"
      name="key_header_name"
      :rules="[{ required: true, message: '请输入请求头名称' }]"
    >
      <a-input
        v-model:value="formState.key_header_name"
        placeholder="例如: X-User-Id"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item v-if="formState.key_type === 'Ip'" label="信任 X-Forwarded-For">
      <a-switch
        v-model:checked="formState.trust_x_forwarded_for"
        @change="syncFormToYaml"
      />
      <span class="form-hint">仅当直连对端命中可信代理列表时才采信代理头</span>
    </a-form-item>

    <a-form-item
      v-if="formState.key_type === 'Ip' && formState.trust_x_forwarded_for"
      label="可信代理列表 (Trusted Proxies)"
      :validate-status="keyValidationError ? 'error' : undefined"
      :help="keyValidationError || undefined"
    >
      <a-select
        v-model:value="formState.trusted_proxies"
        mode="tags"
        class="field-full"
        placeholder="输入反代 IP 或网段并按回车，例如: 10.0.0.0/8"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="限流拦截 HTTP 状态码">
      <a-input-number
        v-model:value="formState.rejected_status"
        class="field-full"
        :min="300"
        :max="599"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="限流拦截返回响应体 (JSON)">
      <a-textarea
        v-model:value="formState.rejected_message"
        class="mono-textarea"
        :rows="3"
        @change="syncFormToYaml"
      />
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { computed, reactive } from 'vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';
import {
  createDefaultRateLimitState,
  decodeRateLimitObject,
  encodeRateLimitObject,
  RATE_LIMIT_MANAGED_KEYS,
  validateRateLimitKeyFields,
} from './rateLimitCodec';

// RateLimit 表单组件:通过 v-model 与父组件交换 YAML 字符串
const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive(createDefaultRateLimitState());

const keyValidationError = computed(() => validateRateLimitKeyFields(formState));

const supportsAdvancedBehavior = computed(
  () =>
    formState.algo_type === 'TokenBucket' &&
    !(formState.storage_type === 'redis' && formState.redis_mode_type === 'batch')
);

function handleAlgoChange(): void {
  if (formState.algo_type !== 'TokenBucket' && formState.behavior_type !== 'reject') {
    formState.behavior_type = 'reject';
  }
  syncFormToYaml();
}

function handleRedisModeChange(): void {
  if (formState.redis_mode_type === 'batch' && formState.behavior_type !== 'reject') {
    formState.behavior_type = 'reject';
  }
  syncFormToYaml();
}

function handleStorageChange(): void {
  if (
    formState.storage_type === 'redis' &&
    formState.redis_mode_type === 'batch' &&
    formState.behavior_type !== 'reject'
  ) {
    formState.behavior_type = 'reject';
  }
  syncFormToYaml();
}

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: RATE_LIMIT_MANAGED_KEYS,
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      decodeRateLimitObject(formState, obj);
    },
    toObject: () => encodeRateLimitObject(formState),
  }
);
</script>

<style scoped>
.algo-radio {
  display: flex;
  width: 100%;
}

.algo-radio :deep(.ant-radio-button-wrapper) {
  flex: 1;
  text-align: center;
}

.mono-textarea {
  font-family: var(--font-mono);
  font-size: var(--font-size-xs);
}
</style>
