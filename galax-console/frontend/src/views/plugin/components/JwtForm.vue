<template>
  <div>
    <a-form-item label="签名算法">
      <a-select v-model:value="formState.algorithm" style="width: 100%" @change="syncFormToYaml">
        <a-select-option value="HS256">HS256 (HMAC + SHA256, 对称)</a-select-option>
        <a-select-option value="HS384">HS384 (HMAC + SHA384, 对称)</a-select-option>
        <a-select-option value="HS512">HS512 (HMAC + SHA512, 对称)</a-select-option>
        <a-select-option value="RS256">RS256 (RSA + SHA256, 非对称)</a-select-option>
        <a-select-option value="RS384">RS384 (RSA + SHA384, 非对称)</a-select-option>
        <a-select-option value="RS512">RS512 (RSA + SHA512, 非对称)</a-select-option>
        <a-select-option value="ES256">ES256 (ECDSA P-256, 非对称)</a-select-option>
        <a-select-option value="ES384">ES384 (ECDSA P-384, 非对称)</a-select-option>
        <a-select-option value="PS256">PS256 (RSASSA-PSS + SHA256)</a-select-option>
        <a-select-option value="PS384">PS384 (RSASSA-PSS + SHA384)</a-select-option>
        <a-select-option value="PS512">PS512 (RSASSA-PSS + SHA512)</a-select-option>
        <a-select-option value="EdDSA">EdDSA (Ed25519, 非对称)</a-select-option>
      </a-select>
    </a-form-item>
    <a-form-item v-if="formState.algorithm.startsWith('HS')" label="HMAC 共享密钥 (secret)">
      <a-input-password v-model:value="formState.secret" placeholder="例如: your-shared-secret" @change="syncFormToYaml" />
    </a-form-item>
    <a-form-item v-else label="公钥 (PEM 格式)" tooltip="RS*/ES*/PS*/EdDSA 系列算法需配置 PEM 格式公钥">
      <a-textarea v-model:value="formState.public_key" :rows="4" placeholder="-----BEGIN PUBLIC KEY-----&#10;...&#10;-----END PUBLIC KEY-----" style="font-family: monospace; font-size: 12px" @change="syncFormToYaml" />
    </a-form-item>
    <a-row :gutter="16">
      <a-col :span="12">
        <a-form-item label="Token 请求头名">
          <a-input v-model:value="formState.header_name" placeholder="例如: Authorization" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
      <a-col :span="12">
        <a-form-item label="Token 前缀">
          <a-input v-model:value="formState.token_prefix" placeholder="例如: Bearer " @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
    </a-row>
    <a-form-item label="启用 Query 参数取值" tooltip="开启后,当请求头缺失时从 query 参数取 token">
      <a-switch v-model:checked="formState.enable_query" @change="syncFormToYaml" />
    </a-form-item>
    <a-form-item v-if="formState.enable_query" label="Query 参数名">
      <a-input v-model:value="formState.query_name" placeholder="例如: token" @change="syncFormToYaml" />
    </a-form-item>
    <a-row :gutter="16">
      <a-col :span="12">
        <a-form-item label="签发者 (iss)" tooltip="配置则校验 iss 声明,留空不校验">
          <a-input v-model:value="formState.issuer" placeholder="可选" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
      <a-col :span="12">
        <a-form-item label="受众 (aud)" tooltip="配置则校验 aud 声明,留空不校验">
          <a-input v-model:value="formState.audience" placeholder="可选" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
    </a-row>
    <a-form-item label="时钟偏差容忍 (秒)" tooltip="exp/nbf 校验的时钟偏差容忍秒数">
      <a-input-number v-model:value="formState.leeway_seconds" :min="0" style="width: 100%" @change="syncFormToYaml" />
    </a-form-item>
    <div style="font-weight: bold; margin-bottom: 12px">注入下游的 Claims：</div>
    <div class="factor-table">
      <a-row class="factor-header" :gutter="8">
        <a-col :span="10">Claim 名</a-col>
        <a-col :span="11">下游 Header 名</a-col>
        <a-col :span="3" style="text-align: center">操作</a-col>
      </a-row>
      <div v-if="formState.inject_claims.length === 0" class="factor-empty">
        <a-empty :image="Empty.PRESENTED_IMAGE_SIMPLE" description="暂无数据" />
      </div>
      <a-row v-else v-for="(item, index) in formState.inject_claims" :key="index" class="factor-row" :gutter="8">
        <a-col :span="10">
          <a-input v-model:value="item.key" placeholder="例如: sub" @change="syncFormToYaml" />
        </a-col>
        <a-col :span="11">
          <a-input v-model:value="item.value" placeholder="例如: X-Consumer" @change="syncFormToYaml" />
        </a-col>
        <a-col :span="3" style="text-align: center">
          <a-button type="link" danger @click="removeJwtClaim(index)" style="padding: 0">
            <template #icon><DeleteOutlined /></template>
          </a-button>
        </a-col>
      </a-row>
    </div>
    <div style="margin-top: 8px">
      <span class="add-param-btn" @click="addJwtClaim">
        <PlusOutlined style="margin-right: 4px" />添加 Claim 映射
      </span>
    </div>
  </div>
</template>

<script lang="ts" setup>
import { reactive, watch } from 'vue';
import { Empty } from 'ant-design-vue';
import { DeleteOutlined, PlusOutlined } from '@ant-design/icons-vue';
import * as jsYaml from 'js-yaml';

// JWT 表单组件:通过 v-model 与父组件交换 YAML 字符串,自管 formState 与双向同步
const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive({
  algorithm: 'HS256',
  secret: '',
  public_key: '',
  header_name: 'Authorization',
  token_prefix: 'Bearer ',
  query_name: '',
  enable_query: false,
  issuer: '',
  audience: '',
  leeway_seconds: 60,
  inject_claims: [] as { key: string; value: string }[]
});

// YAML -> 表单
const syncYamlToForm = (yamlStr: string) => {
  try {
    const obj = jsYaml.load(yamlStr) as any;
    formState.algorithm = obj?.algorithm ?? 'HS256';
    formState.secret = obj?.secret ?? '';
    formState.public_key = obj?.public_key ?? '';
    formState.header_name = obj?.header_name ?? 'Authorization';
    formState.token_prefix = obj?.token_prefix ?? 'Bearer ';
    formState.query_name = obj?.query_name ?? '';
    formState.enable_query = !!obj?.query_name;
    formState.issuer = obj?.issuer ?? '';
    formState.audience = obj?.audience ?? '';
    formState.leeway_seconds = obj?.leeway_seconds ?? 60;
    formState.inject_claims = Object.entries(obj?.inject_claims || {}).map(([k, v]) => ({ key: k, value: String(v) }));
  } catch (e) {
    // YAML 无效,保持当前表单状态
  }
};

// 表单 -> YAML
const syncFormToYaml = () => {
  const obj: any = {
    algorithm: formState.algorithm,
    header_name: formState.header_name,
    token_prefix: formState.token_prefix,
    leeway_seconds: formState.leeway_seconds
  };
  if (formState.algorithm.startsWith('HS')) {
    if (formState.secret) obj.secret = formState.secret;
  } else {
    if (formState.public_key) obj.public_key = formState.public_key;
  }
  if (formState.enable_query && formState.query_name) {
    obj.query_name = formState.query_name;
  }
  if (formState.issuer) obj.issuer = formState.issuer;
  if (formState.audience) obj.audience = formState.audience;
  const claimsMap: Record<string, string> = {};
  formState.inject_claims.forEach(item => {
    if (item.key.trim()) {
      claimsMap[item.key.trim()] = item.value;
    }
  });
  if (Object.keys(claimsMap).length > 0) {
    obj.inject_claims = claimsMap;
  }
  emit('update:modelValue', jsYaml.dump(obj));
};

// 外部 YAML 变化(YAML tab 编辑、初始加载)同步到表单;空配置则回填默认 YAML
watch(
  () => props.modelValue,
  (val) => {
    if (!val) {
      syncFormToYaml();
      return;
    }
    syncYamlToForm(val);
  },
  { immediate: true }
);

const addJwtClaim = () => {
  formState.inject_claims.push({ key: '', value: '' });
  syncFormToYaml();
};

const removeJwtClaim = (index: number) => {
  formState.inject_claims.splice(index, 1);
  syncFormToYaml();
};
</script>

<style scoped>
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

.factor-empty {
  padding: 16px 0;
  text-align: center;
  background: #fff;
}

.factor-empty :deep(.ant-empty-image) {
  height: 40px;
  margin-bottom: 8px;
}

.add-param-btn {
  color: #1890ff;
  cursor: pointer;
  font-size: 14px;
  display: inline-flex;
  align-items: center;
  user-select: none;
}

.add-param-btn:hover {
  color: #40a9ff;
}
</style>
