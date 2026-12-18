<template>
  <div>
    <!-- 1. 控制策略模式 -->
    <a-form-item
      label="控制策略模式 (Policy)"
      tooltip="白名单模式仅在规则范围内开放；黑名单模式在规则范围内阻断访问（如停机维护或夜间封禁）"
    >
      <a-radio-group
        v-model:value="formState.policy"
        button-style="solid"
        class="policy-radio"
        @change="syncFormToYaml"
      >
        <a-radio-button value="allow">允许访问模式 (白名单)</a-radio-button>
        <a-radio-button value="deny">禁止访问模式 (黑名单/维护期)</a-radio-button>
      </a-radio-group>
    </a-form-item>

    <!-- 2. 时间规则列表 -->
    <div class="section-row">
      <span class="section-row-title">时间匹配规则列表 (多条规则为 OR 关系)</span>
      <a-button type="primary" size="small" @click="addRule">
        <template #icon><PlusOutlined /></template>
        添加时间规则
      </a-button>
    </div>

    <a-alert
      v-if="formState.rules.length === 0"
      class="rules-alert"
      message="黑名单模式未添加规则时允许所有访问；白名单模式必须至少添加一条规则，空规则列表会校验失败。"
      type="info"
      show-icon
    />

    <div v-for="(rule, idx) in formState.rules" :key="idx" class="rule-card">
      <div class="rule-card-header">
        <span class="rule-card-title">规则 #{{ idx + 1 }}</span>
        <a-button type="link" danger size="small" class="row-delete" @click="removeRule(idx)">
          删除此规则
        </a-button>
      </div>

      <a-form-item label="时间规则类型" class="rule-type-item">
        <a-select
          v-model:value="rule.type"
          class="field-full"
          :options="ruleTypeOptions"
          @change="handleRuleTypeChange(rule)"
        />
      </a-form-item>

      <!-- 1. 周期性时段 (Weekly / Daily) -->
      <template v-if="rule.type === 'weekly'">
        <a-form-item label="适用星期 (留空表示每天适用)" class="semi-tight-item">
          <a-select
            v-model:value="rule.days_of_week"
            mode="multiple"
            class="field-full"
            placeholder="留空表示每天全天适用"
            :options="weekdayOptions"
            @change="syncFormToYaml"
          />
        </a-form-item>
        <a-row :gutter="[12, 0]">
          <a-col :xs="24" :sm="12">
            <a-form-item label="每日开始时刻" class="tight-item">
              <TimePicker
                v-model:value="rule.start_time"
                value-format="HH:mm"
                format="HH:mm"
                placeholder="请选择开始时刻"
                class="field-full"
                @change="syncFormToYaml"
              />
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12">
            <a-form-item label="每日结束时刻 (支持跨午夜)" class="tight-item">
              <TimePicker
                v-model:value="rule.end_time"
                value-format="HH:mm"
                format="HH:mm"
                placeholder="请选择结束时刻"
                class="field-full"
                @change="syncFormToYaml"
              />
            </a-form-item>
          </a-col>
        </a-row>
      </template>

      <!-- 2. 某个具体日期时间段 (Date Range) -->
      <template v-else-if="rule.type === 'date_range'">
        <a-form-item label="起止日期时间范围" class="tight-item">
          <RangePicker
            v-model:value="rule.date_range"
            show-time
            value-format="YYYY-MM-DD HH:mm:ss"
            format="YYYY-MM-DD HH:mm:ss"
            class="field-full"
            @change="syncFormToYaml"
          />
        </a-form-item>
      </template>

      <!-- 3. 某个具体时间之后 (After) -->
      <template v-else-if="rule.type === 'after'">
        <a-form-item label="生效起始日期时间点 (在此时间之后生效)" class="tight-item">
          <DatePicker
            v-model:value="rule.time"
            show-time
            value-format="YYYY-MM-DD HH:mm:ss"
            format="YYYY-MM-DD HH:mm:ss"
            placeholder="请在日历中选择起始时间点"
            class="field-full"
            @change="syncFormToYaml"
          />
        </a-form-item>
      </template>

      <!-- 4. 某个具体时间之前 (Before) -->
      <template v-else-if="rule.type === 'before'">
        <a-form-item label="失效截止日期时间点 (在此时间之前生效)" class="tight-item">
          <DatePicker
            v-model:value="rule.time"
            show-time
            value-format="YYYY-MM-DD HH:mm:ss"
            format="YYYY-MM-DD HH:mm:ss"
            placeholder="请在日历中选择截止时间点"
            class="field-full"
            @change="syncFormToYaml"
          />
        </a-form-item>
      </template>

      <!-- 5. 特定某一天的时段 (Specific Date) -->
      <template v-else-if="rule.type === 'specific_date'">
        <a-form-item label="指定具体日期" class="semi-tight-item">
          <DatePicker
            v-model:value="rule.date"
            value-format="YYYY-MM-DD"
            format="YYYY-MM-DD"
            placeholder="请选择日期"
            class="field-full"
            @change="syncFormToYaml"
          />
        </a-form-item>
        <a-row :gutter="[12, 0]">
          <a-col :xs="24" :sm="12">
            <a-form-item label="当天开始时刻" class="tight-item">
              <TimePicker
                v-model:value="rule.start_time"
                value-format="HH:mm"
                format="HH:mm"
                placeholder="请选择开始时刻"
                class="field-full"
                @change="syncFormToYaml"
              />
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12">
            <a-form-item label="当天结束时刻" class="tight-item">
              <TimePicker
                v-model:value="rule.end_time"
                value-format="HH:mm"
                format="HH:mm"
                placeholder="请选择结束时刻"
                class="field-full"
                @change="syncFormToYaml"
              />
            </a-form-item>
          </a-col>
        </a-row>
      </template>
    </div>

    <!-- 3. 拦截响应与时区设置 -->
    <a-divider orientation="left" class="section-divider">拦截响应与时区设置</a-divider>

    <a-form-item
      label="时区 (Timezone)"
      tooltip="计算访问时间所依据的标准时区，例如 Asia/Shanghai, UTC, America/New_York"
    >
      <a-input
        v-model:value="formState.timezone"
        placeholder="Asia/Shanghai"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-row :gutter="[16, 0]">
      <a-col :xs="24" :sm="8">
        <a-form-item label="拒绝状态码" tooltip="被拦截时返回的 HTTP 状态码（默认 403 或 503）">
          <a-input-number
            v-model:value="formState.reject_status"
            class="field-full"
            :min="400"
            :max="599"
            @change="syncFormToYaml"
          />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="16">
        <a-form-item label="拒绝提示消息" tooltip="拦截响应 JSON 中的错误说明">
          <a-input
            v-model:value="formState.reject_message"
            placeholder="Access denied by time-based access policy"
            @change="syncFormToYaml"
          />
        </a-form-item>
      </a-col>
    </a-row>
  </div>
</template>

<script lang="ts" setup>
import { reactive } from 'vue';
import { DatePicker, RangePicker, TimePicker } from 'ant-design-vue';
import { PlusOutlined } from '@ant-design/icons-vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

interface RuleItem {
  type: 'weekly' | 'date_range' | 'after' | 'before' | 'specific_date';
  time?: string;
  start_time?: string;
  end_time?: string;
  days_of_week?: number[];
  date?: string;
  date_range?: [string, string];
}

const ruleTypeOptions = [
  { label: '周期性时段 (每周几几点到几点 / 每天几点到几点)', value: 'weekly' },
  { label: '某个具体日期时间段 (如 8月15日 02:00 ~ 06:00)', value: 'date_range' },
  { label: '某个具体时间之后 (如 2026-10-01 00:00:00 之后)', value: 'after' },
  { label: '某个具体时间之前 (如 2026-10-07 23:59:59 之前)', value: 'before' },
  { label: '特定某天的某个时间段 (如 10月1日 08:00 ~ 12:00)', value: 'specific_date' },
];

const weekdayOptions = [
  { label: '周一 (Mon)', value: 1 },
  { label: '周二 (Tue)', value: 2 },
  { label: '周三 (Wed)', value: 3 },
  { label: '周四 (Thu)', value: 4 },
  { label: '周五 (Fri)', value: 5 },
  { label: '周六 (Sat)', value: 6 },
  { label: '周日 (Sun)', value: 7 },
];

const DEFAULT_REJECT_MESSAGE = 'Access denied by time-based access policy';

const formState = reactive<{
  policy: 'allow' | 'deny';
  rules: RuleItem[];
  timezone: string;
  reject_status: number;
  reject_message: string;
}>({
  policy: 'allow',
  rules: [
    {
      type: 'weekly',
      days_of_week: [1, 2, 3, 4, 5],
      start_time: '09:00',
      end_time: '18:00',
    },
  ],
  timezone: 'Asia/Shanghai',
  reject_status: 403,
  reject_message: DEFAULT_REJECT_MESSAGE,
});

const parseRuleType = (raw: unknown): RuleItem['type'] => {
  if (
    raw === 'weekly' ||
    raw === 'date_range' ||
    raw === 'after' ||
    raw === 'before' ||
    raw === 'specific_date'
  ) {
    return raw;
  }
  return 'weekly';
};

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: [
      'policy',
      'timezone',
      'rules',
      'reject_status',
      'reject_message',
      'time_windows',
      'allow_windows',
    ],
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      formState.policy = obj.policy === 'deny' ? 'deny' : 'allow';

      if (Array.isArray(obj.rules)) {
        formState.rules = obj.rules
          .filter((r): r is Record<string, unknown> => Boolean(r) && typeof r === 'object')
          .map((r) => {
            const type = parseRuleType(r.type);
            const startTime = typeof r.start_time === 'string' ? r.start_time : undefined;
            const endTime = typeof r.end_time === 'string' ? r.end_time : undefined;
            const ruleObj: RuleItem = {
              type,
              time: typeof r.time === 'string' ? r.time : undefined,
              start_time: startTime,
              end_time: endTime,
              days_of_week: Array.isArray(r.days_of_week) ? r.days_of_week.map(Number) : [],
              date: typeof r.date === 'string' ? r.date : undefined,
            };
            if (type === 'date_range' && startTime && endTime) {
              ruleObj.date_range = [startTime, endTime];
            }
            return ruleObj;
          });
      } else if (Array.isArray(obj.time_windows) || Array.isArray(obj.allow_windows)) {
        // 向后兼容旧格式
        const raw = (Array.isArray(obj.time_windows) ? obj.time_windows : obj.allow_windows) as unknown[];
        formState.rules = raw
          .filter((w): w is Record<string, unknown> => Boolean(w) && typeof w === 'object')
          .map((w) => ({
            type: 'weekly' as const,
            days_of_week: Array.isArray(w.days_of_week) ? w.days_of_week.map(Number) : [],
            start_time: typeof w.start_time === 'string' && w.start_time ? w.start_time : '09:00',
            end_time: typeof w.end_time === 'string' && w.end_time ? w.end_time : '18:00',
          }));
      } else {
        formState.rules = [];
      }

      formState.timezone =
        typeof obj.timezone === 'string' && obj.timezone ? obj.timezone : 'Asia/Shanghai';
      formState.reject_status = Number(
        obj.reject_status ?? (formState.policy === 'deny' ? 503 : 403)
      );
      formState.reject_message =
        typeof obj.reject_message === 'string' && obj.reject_message
          ? obj.reject_message
          : DEFAULT_REJECT_MESSAGE;
    },
    toObject: () => ({
      policy: formState.policy || 'allow',
      timezone: formState.timezone || 'Asia/Shanghai',
      rules: formState.rules.map((r) => {
        const item: Record<string, unknown> = { type: r.type };
        if (r.type === 'weekly') {
          item.days_of_week = r.days_of_week || [];
          item.start_time = r.start_time || '00:00';
          item.end_time = r.end_time || '23:59';
        } else if (r.type === 'date_range') {
          if (r.date_range && r.date_range.length === 2) {
            item.start_time = r.date_range[0];
            item.end_time = r.date_range[1];
          } else {
            item.start_time = r.start_time || '';
            item.end_time = r.end_time || '';
          }
        } else if (r.type === 'after' || r.type === 'before') {
          item.time = r.time || '';
        } else if (r.type === 'specific_date') {
          item.date = r.date || '';
          item.start_time = r.start_time || '00:00';
          item.end_time = r.end_time || '23:59';
        }
        return item;
      }),
      reject_status: formState.reject_status || 403,
      reject_message: formState.reject_message || DEFAULT_REJECT_MESSAGE,
    }),
  }
);

const addRule = () => {
  formState.rules.push({
    type: 'weekly',
    days_of_week: [1, 2, 3, 4, 5],
    start_time: '09:00',
    end_time: '18:00',
  });
  syncFormToYaml();
};

const removeRule = (idx: number) => {
  formState.rules.splice(idx, 1);
  syncFormToYaml();
};

const handleRuleTypeChange = (rule: RuleItem) => {
  if (rule.type === 'weekly') {
    rule.days_of_week = [1, 2, 3, 4, 5];
    rule.start_time = '09:00';
    rule.end_time = '18:00';
  } else if (rule.type === 'date_range') {
    rule.date_range = ['2026-08-15 02:00:00', '2026-08-15 06:00:00'];
    rule.start_time = '2026-08-15 02:00:00';
    rule.end_time = '2026-08-15 06:00:00';
  } else if (rule.type === 'after') {
    rule.time = '2026-10-01 00:00:00';
  } else if (rule.type === 'before') {
    rule.time = '2026-10-07 23:59:59';
  } else if (rule.type === 'specific_date') {
    rule.date = '2026-10-01';
    rule.start_time = '08:00';
    rule.end_time = '12:00';
  }
  syncFormToYaml();
};
</script>

<style scoped>
.policy-radio {
  display: flex;
  width: 100%;
}

.policy-radio :deep(.ant-radio-button-wrapper) {
  flex: 1;
  text-align: center;
}

.rules-alert {
  margin-bottom: var(--space-4);
}

.rule-type-item {
  margin-bottom: var(--space-3);
}

.semi-tight-item {
  margin-bottom: var(--space-2);
}

.tight-item {
  margin-bottom: 0;
}
</style>
