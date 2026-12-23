<template>
  <div>
    <a-form-item
      label="签名算法"
      tooltip="默认国密 hmac_sm3（使用 X-Body-Sm3）；存量 hmac_sha256 接入方须显式选择 hmac_sha256；sm2 模式使用 PEM 公钥验签"
    >
      <a-select v-model:value="formState.algorithm" @change="syncFormToYaml" class="field-full">
        <a-select-option value="hmac_sm3">hmac_sm3 (国密 HMAC-SM3，默认)</a-select-option>
        <a-select-option value="hmac_sha256">hmac_sha256 (HMAC-SHA256)</a-select-option>
        <a-select-option value="sm2">sm2 (国密 SM2-with-SM3 非对称)</a-select-option>
      </a-select>
    </a-form-item>

    <a-form-item label="允许的时钟偏差 (单位: 秒)">
      <a-input-number v-model:value="formState.clock_skew_seconds" :min="1" @change="syncFormToYaml" class="field-full"/>
    </a-form-item>

    <a-row :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item
          :label="`强制校验请求体摘要 (${activeDigestHeader})`"
          :tooltip="`开启后 POST/PUT/PATCH/DELETE 等带请求体方法必须携带 ${activeDigestHeader} 头参与签名完整性保护`"
        >
          <a-switch v-model:checked="formState.require_body_sha256" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item
          label="请求体摘要缓冲上限 (字节)"
          :tooltip="`声明 ${activeDigestHeader} 时请求体的最大内存缓冲大小（默认 10MiB = 10485760）`"
        >
          <a-input-number v-model:value="formState.max_body_buffer_bytes" :min="1" @change="syncFormToYaml" class="field-full"/>
        </a-form-item>
      </a-col>
    </a-row>

    <template v-if="formState.algorithm === 'sm2'">
      <div class="form-section-title">App Key 与 SM2 公钥 (PEM) 映射：</div>
      <div class="factor-table">
        <a-row class="factor-header" :gutter="8">
          <a-col :span="8">App Key</a-col>
          <a-col :span="13">SM2 公钥 (PEM)</a-col>
          <a-col :span="3" class="col-center">操作</a-col>
        </a-row>
        <div v-if="formState.public_keys.length === 0" class="factor-empty">
          <a-empty :image="Empty.PRESENTED_IMAGE_SIMPLE" description="暂无数据" />
        </div>
        <a-row
          v-else
          v-for="(item, index) in formState.public_keys"
          :key="index"
          class="factor-row"
          :gutter="8"
        >
          <a-col :span="8">
            <a-input v-model:value="item.key" placeholder="例如: gov_app_01" @change="syncFormToYaml" />
          </a-col>
          <a-col :span="13">
            <a-textarea
              v-model:value="item.value"
              :rows="3"
              placeholder="-----BEGIN PUBLIC KEY-----&#10;...&#10;-----END PUBLIC KEY-----"
              @change="syncFormToYaml"
              class="mono-textarea"
            />
          </a-col>
          <a-col :span="3" class="col-center">
            <a-button type="link" danger @click="removePublicKeyItem(index)" class="row-delete">
              <template #icon><DeleteOutlined /></template>
            </a-button>
          </a-col>
        </a-row>
      </div>
      <div>
        <a-button type="dashed" block class="add-rule-button" @click="addPublicKeyItem">
          <template #icon><PlusOutlined /></template>
          添加 SM2 公钥项
        </a-button>
      </div>
    </template>

    <template v-else>
      <div class="form-section-title">App Key 与 Secret 映射：</div>
      <div class="factor-table">
        <a-row class="factor-header" :gutter="8">
          <a-col :span="10">App Key</a-col>
          <a-col :span="11">Secret</a-col>
          <a-col :span="3" class="col-center">操作</a-col>
        </a-row>
        <div v-if="formState.app_secrets.length === 0" class="factor-empty">
          <a-empty :image="Empty.PRESENTED_IMAGE_SIMPLE" description="暂无数据" />
        </div>
        <a-row
          v-else
          v-for="(item, index) in formState.app_secrets"
          :key="index"
          class="factor-row"
          :gutter="8"
        >
          <a-col :span="10">
            <a-input v-model:value="item.key" placeholder="例如: my_app_key" @change="syncFormToYaml" />
          </a-col>
          <a-col :span="11">
            <a-input v-model:value="item.value" placeholder="例如: my_app_secret" @change="syncFormToYaml" />
          </a-col>
          <a-col :span="3" class="col-center">
            <a-button type="link" danger @click="removeAppSecretItem(index)" class="row-delete">
              <template #icon><DeleteOutlined /></template>
            </a-button>
          </a-col>
        </a-row>
      </div>
      <div>
        <a-button type="dashed" block class="add-rule-button" @click="addAppSecretItem">
          <template #icon><PlusOutlined /></template>
          添加秘钥项
        </a-button>
      </div>
    </template>
  </div>
</template>

<script lang="ts" setup>
import { computed, reactive } from 'vue';
import { Empty } from 'ant-design-vue';
import { DeleteOutlined, PlusOutlined } from '@ant-design/icons-vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';
import {
  API_SIGNATURE_MANAGED_KEYS,
  createDefaultApiSignatureState,
  decodeApiSignatureObject,
  digestHeaderLabel,
  encodeApiSignatureObject,
} from './apiSignatureCodec';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive(createDefaultApiSignatureState());
const activeDigestHeader = computed(() => digestHeaderLabel(formState.algorithm));

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: API_SIGNATURE_MANAGED_KEYS,
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      decodeApiSignatureObject(formState, obj);
    },
    toObject: () => encodeApiSignatureObject(formState),
  }
);

const addAppSecretItem = () => {
  formState.app_secrets.push({ key: '', value: '' });
  syncFormToYaml();
};

const removeAppSecretItem = (index: number) => {
  formState.app_secrets.splice(index, 1);
  syncFormToYaml();
};

const addPublicKeyItem = () => {
  formState.public_keys.push({ key: '', value: '' });
  syncFormToYaml();
};

const removePublicKeyItem = (index: number) => {
  formState.public_keys.splice(index, 1);
  syncFormToYaml();
};
</script>
