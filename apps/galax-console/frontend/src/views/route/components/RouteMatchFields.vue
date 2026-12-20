<template>
  <div>
    <FormSection title="基础信息" description="路由名称、优先级与关联域名" storage-key="route-basic">
    <a-form-item
      name="name"
      label="路由名称"
      tooltip="路由唯一标识，不可为空且不能包含控制字符"
      :rules="[
        { required: true, message: '请输入路由名称' },
        { pattern: /^[^\x00-\x1f\x7f]+$/, message: '路由名称不能包含控制字符' },
      ]"
    >
      <a-input
        v-model:value="form.name"
        placeholder="请输入路由名称，如 custom-api"
        :disabled="isEdit"
      />
    </a-form-item>

    <a-form-item
      name="order"
      label="匹配优先级 (Order)"
      tooltip="数值越小越优先匹配。默认值为 0，可配置负数或正数（如 -10 优先于 0 优先于 10）"
    >
      <a-input-number
        v-model:value="form.order"
        class="field-full"
        placeholder="请输入优先级数值，默认 0，数值越小越优先"
      />
    </a-form-item>

    <a-form-item name="domains" label="关联域名">
      <a-select
        v-model:value="form.domains"
        mode="tags"
        class="field-full"
        placeholder="请选择或手动输入关联域名，留空表示关联所有域名"
        :options="domainOptions"
      />
      <a-alert
        v-if="hostMatcherHint"
        type="warning"
        show-icon
        class="inline-alert"
        :message="hostMatcherHint"
      />
    </a-form-item>

    </FormSection>

    <FormSection title="匹配规则" description="路径、方法、请求头、查询参数与前缀裁剪" storage-key="route-match">
    <a-form-item
      name="paths"
      label="匹配路径 (支持多路径 OR 匹配)"
      required
      :rules="[{ validator: validatePaths }]"
    >
      <div
        v-for="(_, index) in form.paths"
        :key="index"
        class="path-row"
      >
        <a-input
          v-model:value="form.paths[index]"
          class="path-input"
          placeholder="以 / 开头，支持通配符，如 /api/** 或 /user"
        />
        <a-button
          type="link"
          danger
          class="row-delete"
          :disabled="form.paths.length === 1"
          aria-label="删除路径"
          @click="form.paths.splice(index, 1)"
        >
          <template #icon><DeleteOutlined /></template>
        </a-button>
      </div>
      <a-button type="dashed" block class="add-rule-button" @click="form.paths.push('')">
        <template #icon><PlusOutlined /></template>
        添加路径
      </a-button>
      <a-alert
        v-if="aliasPathHint"
        type="warning"
        show-icon
        class="inline-alert"
        :message="aliasPathHint"
      />
    </a-form-item>

    <a-form-item name="methods" label="方法（Method）">
      <a-select
        v-model:value="form.methods"
        mode="multiple"
        class="field-full"
        placeholder="方法匹配值，可多选，不填则匹配所有 HTTP 方法"
      >
        <a-select-option value="GET">GET</a-select-option>
        <a-select-option value="POST">POST</a-select-option>
        <a-select-option value="PUT">PUT</a-select-option>
        <a-select-option value="DELETE">DELETE</a-select-option>
        <a-select-option value="PATCH">PATCH</a-select-option>
      </a-select>
    </a-form-item>

    <a-form-item label="请求头（Header）" tooltip="配置请求头匹配规则">
      <div class="factor-table">
        <a-row class="factor-header" :gutter="8">
          <a-col :span="9">Key</a-col>
          <a-col :span="6">条件</a-col>
          <a-col :span="7">值</a-col>
          <a-col :span="2" class="col-center">操作</a-col>
        </a-row>
        <a-row
          v-for="(item, index) in form.headers"
          :key="index"
          class="factor-row"
          :gutter="8"
        >
          <a-col :span="9">
            <a-input v-model:value="item.key" placeholder="请输入 Key" />
          </a-col>
          <a-col :span="6">
            <a-select v-model:value="item.matchType" class="field-full">
              <a-select-option value="PRE">前缀匹配</a-select-option>
              <a-select-option value="EQUAL">精确匹配</a-select-option>
              <a-select-option value="REGULAR">正则匹配</a-select-option>
            </a-select>
          </a-col>
          <a-col :span="7">
            <a-input v-model:value="item.matchValue" placeholder="请输入值" />
          </a-col>
          <a-col :span="2" class="col-center">
            <a-button
              type="link"
              danger
              class="row-delete"
              aria-label="删除请求头规则"
              @click="form.headers.splice(index, 1)"
            >
              <template #icon><DeleteOutlined /></template>
            </a-button>
          </a-col>
        </a-row>
      </div>
      <a-button
        type="dashed"
        block
        class="add-rule-button"
        @click="form.headers.push({ key: '', matchType: 'EQUAL', matchValue: '' })"
      >
        <template #icon><PlusOutlined /></template>
        添加请求头
      </a-button>
    </a-form-item>

    <a-form-item label="URL 参数（Query）" tooltip="配置 URL 查询参数匹配规则">
      <div class="factor-table">
        <a-row class="factor-header" :gutter="8">
          <a-col :span="9">Query Key</a-col>
          <a-col :span="6">条件</a-col>
          <a-col :span="7">值</a-col>
          <a-col :span="2" class="col-center">操作</a-col>
        </a-row>
        <a-row
          v-for="(item, index) in form.queries"
          :key="index"
          class="factor-row"
          :gutter="8"
        >
          <a-col :span="9">
            <a-input v-model:value="item.key" placeholder="请输入 Query Key" />
          </a-col>
          <a-col :span="6">
            <a-select v-model:value="item.matchType" class="field-full">
              <a-select-option value="PRE">前缀匹配</a-select-option>
              <a-select-option value="EQUAL">精确匹配</a-select-option>
              <a-select-option value="REGULAR">正则匹配</a-select-option>
            </a-select>
          </a-col>
          <a-col :span="7">
            <a-input v-model:value="item.matchValue" placeholder="请输入值" />
          </a-col>
          <a-col :span="2" class="col-center">
            <a-button
              type="link"
              danger
              class="row-delete"
              aria-label="删除查询参数规则"
              @click="form.queries.splice(index, 1)"
            >
              <template #icon><DeleteOutlined /></template>
            </a-button>
          </a-col>
        </a-row>
      </div>
      <a-button
        type="dashed"
        block
        class="add-rule-button"
        @click="form.queries.push({ key: '', matchType: 'EQUAL', matchValue: '' })"
      >
        <template #icon><PlusOutlined /></template>
        添加查询参数
      </a-button>
    </a-form-item>

    <a-form-item
      label="裁剪前缀级数 (Strip Prefix)"
      tooltip="从前向后裁剪掉请求路径的前 N 级。例如设置为 1 时，请求 /api/v1/user 转发到后端将变为 /v1/user。"
    >
      <a-input-number
        v-model:value="form.stripPrefix"
        class="field-full"
        :min="0"
        placeholder="请输入裁剪前缀级数，如 1"
      />
    </a-form-item>

    <a-form-item
      label="复杂路由规则表达式 (predicates.expr)"
      tooltip='支持 CEL 风格安全表达式（&& / || / ! / == / != / starts_with / ends_with / contains）与 request.method / path / host / header["..."] / query["..."]'
    >
      <a-textarea
        v-model:value="form.expr"
        :auto-size="{ minRows: 2, maxRows: 4 }"
        placeholder='可选，如 request.header["X-Env"] == "canary" || request.query["beta"] == "1"'
      />
    </a-form-item>

    <a-form-item
      label="裁剪指定级数 (Strip Index)"
      tooltip="裁剪掉请求路径中的第 N 级（从 1 开始计算）。例如设置为 2 时，请求 /api/v1/user 裁剪第 2 级（v1）转发到后端将变为 /api/user。"
    >
      <a-input-number
        v-model:value="form.stripIndex"
        class="field-full"
        :min="0"
        placeholder="请输入指定裁剪路径级数，如 2"
      />
    </a-form-item>
    </FormSection>
  </div>
</template>

<script setup lang="ts">
import { computed } from 'vue';
import { DeleteOutlined, PlusOutlined } from '@ant-design/icons-vue';
import FormSection from '../../../components/FormSection.vue';
import {
  describeAliasPathHint,
  describeHostMatcher,
  validateRoutePaths,
  type RouteFormState,
} from './routeFormState';

const props = defineProps<{
  form: RouteFormState;
  isEdit: boolean;
  domainOptions: Array<{ label: string; value: string }>;
}>();

const hostMatcherHint = computed(() => describeHostMatcher(props.form.hostMatcher));
const aliasPathHint = computed(() => describeAliasPathHint(props.form));

function validatePaths(_rule: unknown, value?: string[]): Promise<void> {
  const error = validateRoutePaths(value);
  return error ? Promise.reject(new Error(error)) : Promise.resolve();
}
</script>

<style scoped>
.field-full {
  width: 100%;
}

.inline-alert {
  margin-top: var(--space-2);
}

.path-row {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  margin-bottom: var(--space-2);
}

.path-input {
  flex: 1;
}

.row-delete {
  padding: 0;
}

.col-center {
  text-align: center;
}
</style>
