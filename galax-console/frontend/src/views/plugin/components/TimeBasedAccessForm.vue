<template>
  <div>
    <a-row :gutter="16">
      <a-col :span="12">
        <a-form-item label="时区 (Timezone)" tooltip="时段判断所依据的目标时区，如 Asia/Shanghai, UTC, America/New_York">
          <a-select v-model:value="timezone" style="width: 100%" @change="syncFormToYaml">
            <a-select-option value="Asia/Shanghai">Asia/Shanghai (中国标准时间 UTC+8)</a-select-option>
            <a-select-option value="UTC">UTC (协调世界时)</a-select-option>
            <a-select-option value="America/New_York">America/New_York (美东时间)</a-select-option>
            <a-select-option value="Europe/London">Europe/London (伦敦时间)</a-select-option>
            <a-select-option value="Asia/Tokyo">Asia/Tokyo (东京时间 UTC+9)</a-select-option>
          </a-select>
        </a-form-item>
      </a-col>
      <a-col :span="12">
        <a-form-item label="拦截状态码" tooltip="不在允许时段内时的响应 HTTP 状态码（默认 403）">
          <a-input-number v-model:value="rejectStatus" :min="400" :max="599" style="width: 100%" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
    </a-row>

    <a-form-item label="拦截提示消息" tooltip="拦截时返回给客户端的错误描述文本">
      <a-input v-model:value="rejectMessage" placeholder="Access denied outside allowed time window" @change="syncFormToYaml" />
    </a-form-item>

    <div style="margin-bottom: 16px; display: flex; justify-content: space-between; align-items: center">
      <span style="font-weight: 600">允许访问的时段列表 (多时段为 OR 关系)</span>
      <a-button type="dashed" size="small" @click="addWindow">
        <template #icon><PlusOutlined /></template> 添加开放时段
      </a-button>
    </div>

    <div v-if="windows.length === 0" style="text-align: center; color: rgba(0,0,0,0.45); margin: 24px 0">
      暂未配置时段限制（若时段列表为空则默认全时段开放）
    </div>

    <div
      v-for="(w, idx) in windows"
      :key="idx"
      style="border: 1px solid #f0f0f0; border-radius: 8px; padding: 12px; margin-bottom: 12px; background: #fafafa"
    >
      <div style="display: flex; justify-content: space-between; align-items: center; margin-bottom: 8px">
        <span style="font-weight: 500">开放时段 #{{ idx + 1 }}</span>
        <a-button type="link" danger size="small" @click="removeWindow(idx)">
          <template #icon><DeleteOutlined /></template> 删除
        </a-button>
      </div>

      <a-row :gutter="12">
        <a-col :span="12">
          <a-form-item label="适用星期 (留空表示每天适用)" style="margin-bottom: 8px">
            <a-select
              v-model:value="w.days_of_week"
              mode="multiple"
              placeholder="全周每天适用"
              style="width: 100%"
              @change="syncFormToYaml"
            >
              <a-select-option :value="1">周一 (Mon)</a-select-option>
              <a-select-option :value="2">周二 (Tue)</a-select-option>
              <a-select-option :value="3">周三 (Wed)</a-select-option>
              <a-select-option :value="4">周四 (Thu)</a-select-option>
              <a-select-option :value="5">周五 (Fri)</a-select-option>
              <a-select-option :value="6">周六 (Sat)</a-select-option>
              <a-select-option :value="7">周日 (Sun)</a-select-option>
            </a-select>
          </a-form-item>
        </a-col>

        <a-col :span="6">
          <a-form-item label="开始时间 (HH:MM)" style="margin-bottom: 8px">
            <a-input v-model:value="w.start_time" placeholder="09:00" @change="syncFormToYaml" />
          </a-form-item>
        </a-col>

        <a-col :span="6">
          <a-form-item label="结束时间 (HH:MM)" style="margin-bottom: 8px">
            <a-input v-model:value="w.end_time" placeholder="18:00" @change="syncFormToYaml" />
          </a-form-item>
        </a-col>
      </a-row>
    </div>
  </div>
</template>

<script lang="ts" setup>
import { ref, watch } from 'vue';
import { PlusOutlined, DeleteOutlined } from '@ant-design/icons-vue';
import * as jsYaml from 'js-yaml';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

interface UiWindow {
  days_of_week: number[];
  start_time: string;
  end_time: string;
}

const timezone = ref('Asia/Shanghai');
const rejectStatus = ref(403);
const rejectMessage = ref('Access denied outside allowed time window');
const windows = ref<UiWindow[]>([]);

const addWindow = () => {
  windows.value.push({
    days_of_week: [1, 2, 3, 4, 5],
    start_time: '09:00',
    end_time: '18:00',
  });
  syncFormToYaml();
};

const removeWindow = (idx: number) => {
  windows.value.splice(idx, 1);
  syncFormToYaml();
};

const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    if (obj && typeof obj === 'object') {
      timezone.value = obj.timezone ?? 'Asia/Shanghai';
      rejectStatus.value = obj.reject_status ?? 403;
      rejectMessage.value = obj.reject_message ?? 'Access denied outside allowed time window';
      if (Array.isArray(obj.allow_windows)) {
        windows.value = obj.allow_windows.map((w: any) => ({
          days_of_week: Array.isArray(w.days_of_week) ? w.days_of_week : [],
          start_time: w.start_time ?? '09:00',
          end_time: w.end_time ?? '18:00',
        }));
      }
    }
  } catch (e) {
    // 忽略错误
  }
};

const syncFormToYaml = () => {
  const allowList = windows.value.map((w) => ({
    days_of_week: w.days_of_week.length > 0 ? w.days_of_week : undefined,
    start_time: w.start_time || '00:00',
    end_time: w.end_time || '23:59',
  }));

  const obj = {
    allow_windows: allowList,
    timezone: timezone.value || 'Asia/Shanghai',
    reject_status: rejectStatus.value || 403,
    reject_message: rejectMessage.value || 'Access denied outside allowed time window',
  };

  emit('update:modelValue', jsYaml.dump(obj));
};

watch(
  () => props.modelValue,
  (val) => {
    if (!val) {
      windows.value = [
        { days_of_week: [1, 2, 3, 4, 5], start_time: '09:00', end_time: '18:00' },
      ];
      syncFormToYaml();
      return;
    }
    syncYamlToForm(val);
  },
  { immediate: true }
);
</script>
