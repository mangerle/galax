<template>
  <div>
    <a-row :gutter="[16, 0]">
      <a-col :xs="24" :sm="12">
        <a-form-item
          label="实例元数据标签键 (meta_key)"
          required
          tooltip="上游物理实例 metadata 中对应的流量标签键名，默认为 lane"
        >
          <a-input v-model:value="formState.meta_key" placeholder="默认: lane" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item
          label="默认流量标签 (default_tag)"
          tooltip="未命中任何染色规则时使用的默认标签，留空表示路由至基线无标签实例"
        >
          <a-input
            v-model:value="formState.default_tag"
            placeholder="留空表示基线节点"
            @change="syncFormToYaml"
          />
        </a-form-item>
      </a-col>
    </a-row>

    <a-form-item
      label="透传与提取请求头 (routing_headers)"
      tooltip="用于提取上游既有流量标签并向下游透传的请求头列表"
    >
      <a-select
        v-model:value="formState.routing_headers"
        mode="tags"
        class="field-full"
        placeholder="默认: x-traffic-lane, x-traffic-color, x-gray-version, baggage"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-row :gutter="[16, 0]">
      <a-col :xs="24" :sm="12">
        <a-form-item label="自动注入透传头 (inject_headers)">
          <a-switch v-model:checked="formState.inject_headers" @change="syncFormToYaml" />
          <span class="form-hint">向转发请求注入染色头与 W3C Baggage</span>
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="无可用节点自动兜底 (auto_fallback)">
          <a-switch v-model:checked="formState.auto_fallback" @change="syncFormToYaml" />
          <span class="form-hint">关闭时回退链全空将返回 503</span>
        </a-form-item>
      </a-col>
    </a-row>

    <a-form-item
      label="全局默认级联回退链 (default_fallback_chain)"
      tooltip="当前标签未命中可用实例且未配置专属回退链时的降级标签顺序"
    >
      <a-select
        v-model:value="formState.default_fallback_chain"
        mode="tags"
        class="field-full"
        placeholder="输入降级标签并回车，如 staging、baseline"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="标签专属回退链 (fallback_chains)">
      <div
        v-for="(item, idx) in formState.fallbackChains"
        :key="idx"
        class="inline-item-row"
      >
        <a-input
          v-model:value="item.source"
          class="chain-source-input"
          placeholder="源标签 (如 dev-a)"
          @change="syncFormToYaml"
        />
        <a-select
          v-model:value="item.targets"
          mode="tags"
          class="flex-fill"
          placeholder="降级顺序标签列表"
          @change="syncFormToYaml"
        />
        <a-button danger type="text" @click="removeFallbackChain(idx)">删除</a-button>
      </div>
      <a-button type="dashed" block class="add-rule-button" @click="addFallbackChain">
        <template #icon><PlusOutlined /></template>
        添加专属回退链
      </a-button>
    </a-form-item>

    <a-form-item label="流量染色与路由规则 (rules)">
      <div v-for="(rule, rIdx) in formState.rules" :key="rIdx" class="rule-card route-rule-card">
        <div class="rule-card-header">
          <span class="rule-card-title">规则 #{{ rIdx + 1 }}</span>
          <a-button danger type="link" size="small" class="row-delete" @click="removeRule(rIdx)">
            删除规则
          </a-button>
        </div>

        <a-row :gutter="[12, 0]">
          <a-col :xs="24" :sm="12">
            <a-form-item label="规则名称">
              <a-input
                v-model:value="rule.name"
                placeholder="可选，如灰度环境规则"
                @change="syncFormToYaml"
              />
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12">
            <a-form-item label="目标标签" required>
              <a-input
                v-model:value="rule.target_tag"
                placeholder="必填，如 canary"
                @change="syncFormToYaml"
              />
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12">
            <a-form-item label="优先级 (order)">
              <a-input-number
                v-model:value="rule.order"
                class="field-full"
                placeholder="数值越小越优先"
                @change="syncFormToYaml"
              />
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12">
            <a-form-item label="命中比例 (%)">
              <a-input-number
                v-model:value="rule.percentage"
                class="field-full"
                :min="0"
                :max="100"
                placeholder="留空表示全量命中"
                @change="syncFormToYaml"
              />
            </a-form-item>
          </a-col>
        </a-row>

        <MatchConditionList
          title="Header 匹配条件 (AND)"
          key-placeholder="Header 名"
          :items="rule.headers"
          @change="syncFormToYaml"
        />
        <MatchConditionList
          title="Query 匹配条件 (AND)"
          key-placeholder="Query 参数名"
          :items="rule.query"
          @change="syncFormToYaml"
        />
        <MatchConditionList
          title="Cookie 匹配条件 (AND)"
          key-placeholder="Cookie 名"
          :items="rule.cookies"
          @change="syncFormToYaml"
        />
      </div>

      <a-button type="dashed" block class="add-rule-button" @click="addRule">
        <template #icon><PlusOutlined /></template>
        添加流量路由规则
      </a-button>
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { reactive } from 'vue';
import { PlusOutlined } from '@ant-design/icons-vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';
import MatchConditionList from './MatchConditionList.vue';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const DEFAULT_ROUTING_HEADERS = ['x-traffic-lane', 'x-traffic-color', 'x-gray-version', 'baggage'];

interface MatchConditionItem {
  key: string;
  match: 'exact' | 'prefix' | 'regex';
  value: string;
}

interface RoutingRuleFormItem {
  name: string;
  target_tag: string;
  order: number;
  percentage?: number;
  headers: MatchConditionItem[];
  query: MatchConditionItem[];
  cookies: MatchConditionItem[];
}

interface FallbackChainItem {
  source: string;
  targets: string[];
}

const formState = reactive({
  meta_key: 'lane',
  default_tag: '',
  routing_headers: [...DEFAULT_ROUTING_HEADERS] as string[],
  inject_headers: true,
  auto_fallback: true,
  default_fallback_chain: [] as string[],
  fallbackChains: [] as FallbackChainItem[],
  rules: [] as RoutingRuleFormItem[],
});

function parseMatchMap(raw: unknown): MatchConditionItem[] {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return [];
  const list: MatchConditionItem[] = [];
  for (const [key, entry] of Object.entries(raw as Record<string, unknown>)) {
    if (entry && typeof entry === 'object' && !Array.isArray(entry)) {
      const m = entry as { match?: string; value?: string };
      const matchType = m.match === 'prefix' || m.match === 'regex' ? m.match : 'exact';
      list.push({ key, match: matchType, value: String(m.value ?? '') });
    }
  }
  return list;
}

function serializeMatchMap(
  items: MatchConditionItem[]
): Record<string, { match: string; value: string }> | undefined {
  const result: Record<string, { match: string; value: string }> = {};
  for (const item of items) {
    const key = item.key.trim();
    if (!key) continue;
    result[key] = { match: item.match, value: item.value };
  }
  return Object.keys(result).length > 0 ? result : undefined;
}

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: [
      'meta_key',
      'default_tag',
      'default_lane',
      'routing_headers',
      'lane_headers',
      'inject_headers',
      'auto_fallback',
      'default_fallback_chain',
      'fallback_chains',
      'rules',
    ],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      formState.meta_key = typeof obj.meta_key === 'string' && obj.meta_key ? obj.meta_key : 'lane';
      const rawDefaultTag = obj.default_tag ?? obj.default_lane;
      formState.default_tag = typeof rawDefaultTag === 'string' ? rawDefaultTag : '';
      const rawHeaders = obj.routing_headers ?? obj.lane_headers;
      formState.routing_headers = Array.isArray(rawHeaders)
        ? (rawHeaders as string[])
        : [...DEFAULT_ROUTING_HEADERS];
      formState.inject_headers = obj.inject_headers !== false;
      formState.auto_fallback = obj.auto_fallback !== false;
      formState.default_fallback_chain = Array.isArray(obj.default_fallback_chain)
        ? (obj.default_fallback_chain as string[])
        : [];
      const chains: FallbackChainItem[] = [];
      if (
        obj.fallback_chains &&
        typeof obj.fallback_chains === 'object' &&
        !Array.isArray(obj.fallback_chains)
      ) {
        for (const [source, targets] of Object.entries(obj.fallback_chains as Record<string, unknown>)) {
          chains.push({
            source,
            targets: Array.isArray(targets) ? (targets as string[]) : [],
          });
        }
      }
      formState.fallbackChains = chains;
      const rules: RoutingRuleFormItem[] = [];
      if (Array.isArray(obj.rules)) {
        for (const item of obj.rules) {
          if (!item || typeof item !== 'object') continue;
          const r = item as Record<string, unknown>;
          rules.push({
            name: typeof r.name === 'string' ? r.name : '',
            target_tag: String(r.target_tag ?? r.target_lane ?? ''),
            order: typeof r.order === 'number' ? r.order : 0,
            percentage: typeof r.percentage === 'number' ? r.percentage : undefined,
            headers: parseMatchMap(r.headers),
            query: parseMatchMap(r.query),
            cookies: parseMatchMap(r.cookies),
          });
        }
      }
      formState.rules = rules;
    },
    toObject: () => {
      const payload: Record<string, unknown> = {
        meta_key: formState.meta_key.trim() || 'lane',
        inject_headers: formState.inject_headers,
        auto_fallback: formState.auto_fallback,
      };
      if (formState.default_tag.trim()) {
        payload.default_tag = formState.default_tag.trim();
      }
      if (formState.routing_headers.length > 0) {
        payload.routing_headers = formState.routing_headers;
      }
      if (formState.default_fallback_chain.length > 0) {
        payload.default_fallback_chain = formState.default_fallback_chain;
      }
      const fallbackChains: Record<string, string[]> = {};
      for (const item of formState.fallbackChains) {
        const src = item.source.trim();
        if (src && item.targets.length > 0) {
          fallbackChains[src] = item.targets;
        }
      }
      if (Object.keys(fallbackChains).length > 0) {
        payload.fallback_chains = fallbackChains;
      }
      const rules = formState.rules
        .filter((r) => r.target_tag.trim() !== '')
        .map((r) => {
          const ruleObj: Record<string, unknown> = {
            target_tag: r.target_tag.trim(),
            order: r.order || 0,
          };
          if (r.name.trim()) ruleObj.name = r.name.trim();
          if (r.percentage !== undefined && r.percentage !== null) {
            ruleObj.percentage = r.percentage;
          }
          const headers = serializeMatchMap(r.headers);
          if (headers) ruleObj.headers = headers;
          const query = serializeMatchMap(r.query);
          if (query) ruleObj.query = query;
          const cookies = serializeMatchMap(r.cookies);
          if (cookies) ruleObj.cookies = cookies;
          return ruleObj;
        });
      if (rules.length > 0) {
        payload.rules = rules;
      }
      return payload;
    },
  }
);

const addFallbackChain = () => {
  formState.fallbackChains.push({ source: '', targets: [] });
  syncFormToYaml();
};

const removeFallbackChain = (idx: number) => {
  formState.fallbackChains.splice(idx, 1);
  syncFormToYaml();
};

const addRule = () => {
  formState.rules.push({
    name: '',
    target_tag: '',
    order: formState.rules.length * 10,
    percentage: undefined,
    headers: [],
    query: [],
    cookies: [],
  });
  syncFormToYaml();
};

const removeRule = (idx: number) => {
  formState.rules.splice(idx, 1);
  syncFormToYaml();
};
</script>

<style scoped>
.chain-source-input {
  flex: none;
  width: 160px;
}

.flex-fill {
  flex: 1;
  min-width: 0;
}

.route-rule-card {
  background: var(--color-bg-container);
}
</style>
