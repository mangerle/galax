<template>
  <div>
    <a-divider orientation="left">OIDC 客户端配置</a-divider>

    <a-form-item label="Issuer 地址" tooltip="OIDC 提供方基地址，用于自动发现 /.well-known/openid-configuration 与校验 iss">
      <a-input
        v-model:value="formState.issuer"
        placeholder="https://idp.example.com"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-row :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item label="Client ID">
          <a-input
            v-model:value="formState.client_id"
            placeholder="galax-app"
            @change="syncFormToYaml"
          />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="Client Secret">
          <a-input-password
            v-model:value="formState.client_secret"
            placeholder="输入 OAuth2 客户端密钥"
            @change="syncFormToYaml"
          />
        </a-form-item>
      </a-col>
    </a-row>

    <a-form-item label="回调完整 URL (redirect_uri)" tooltip="需与 IdP 中登记的回调地址完全一致">
      <a-input
        v-model:value="formState.redirect_uri"
        placeholder="https://app.example.com/__galax/oidc/callback"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-row :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item label="回调拦截路径 (callback_path)">
          <a-input
            v-model:value="formState.callback_path"
            placeholder="/__galax/oidc/callback"
            @change="syncFormToYaml"
          />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="登出路径 (logout_path)">
          <a-input
            v-model:value="formState.logout_path"
            placeholder="/__galax/oidc/logout（留空关闭）"
            @change="syncFormToYaml"
          />
        </a-form-item>
      </a-col>
    </a-row>

    <a-form-item label="Scopes" tooltip="必须包含 openid">
      <a-select
        v-model:value="formState.scopes"
        mode="tags"
        class="field-full"
        placeholder="输入 Scope 并回车，例如 openid / profile / email"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-row :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item label="未登录处理策略">
          <a-select v-model:value="formState.unauth_action" class="field-full" @change="syncFormToYaml">
            <a-select-option value="auto">自动（浏览器 302 / API 401）</a-select-option>
            <a-select-option value="redirect">始终 302 跳转登录</a-select-option>
            <a-select-option value="deny">始终返回 401</a-select-option>
          </a-select>
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="Token 端点认证方式">
          <a-select
            v-model:value="formState.token_auth_method"
            class="field-full"
            @change="syncFormToYaml"
          >
            <a-select-option value="client_secret_basic">Basic 认证 (推荐)</a-select-option>
            <a-select-option value="client_secret_post">Form Post 参数</a-select-option>
          </a-select>
        </a-form-item>
      </a-col>
    </a-row>

    <a-row :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item label="启用 PKCE (S256)">
          <a-switch v-model:checked="formState.pkce_enabled" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="允许非回环明文 HTTP" tooltip="生产环境务必保持关闭，仅限内网/开发联调">
          <a-switch v-model:checked="formState.allow_plain_http" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
    </a-row>

    <a-divider orientation="left">会话与 Cookie 安全</a-divider>

    <a-form-item label="会话加密主密钥 (session_secret)" tooltip="AES-256-GCM 加密密钥，至少 16 字节（建议 32+ 随机字符）">
      <a-input-password
        v-model:value="formState.session_secret"
        placeholder="至少 16 字节随机字符串"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item label="会话存储后端">
      <a-radio-group
        v-model:value="formState.session_store_type"
        button-style="solid"
        class="store-radio"
        @change="syncFormToYaml"
      >
        <a-radio-button value="cookie">无状态加密 Cookie</a-radio-button>
        <a-radio-button value="redis">有状态 Redis 会话</a-radio-button>
      </a-radio-group>
    </a-form-item>

    <a-row v-if="formState.session_store_type === 'redis'" :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item label="Redis 会话命名空间">
          <a-input
            v-model:value="formState.redis_namespace"
            placeholder="默认: default"
            @change="syncFormToYaml"
          />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="Redis 超时 (毫秒)" tooltip="范围 10..5000">
          <a-input-number
            v-model:value="formState.redis_timeout_ms"
            class="field-full"
            :min="10"
            :max="5000"
            @change="syncFormToYaml"
          />
        </a-form-item>
      </a-col>
    </a-row>

    <a-row :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item label="Cookie 名称">
          <a-input
            v-model:value="formState.cookie_name"
            placeholder="galax_oidc_session"
            @change="syncFormToYaml"
          />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="SameSite 属性">
          <a-select v-model:value="formState.cookie_same_site" class="field-full" @change="syncFormToYaml">
            <a-select-option value="lax">Lax (推荐)</a-select-option>
            <a-select-option value="strict">Strict</a-select-option>
            <a-select-option value="none">None (须开启 Secure)</a-select-option>
          </a-select>
        </a-form-item>
      </a-col>
    </a-row>

    <a-row :gutter="16">
      <a-col :xs="24" :sm="8">
        <a-form-item label="Secure Cookie">
          <a-switch v-model:checked="formState.cookie_secure" @change="syncFormToYaml" />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="8">
        <a-form-item label="会话有效期 (秒)">
          <a-input-number
            v-model:value="formState.session_ttl_secs"
            class="field-full"
            :min="60"
            :max="604800"
            @change="syncFormToYaml"
          />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="8">
        <a-form-item label="事务超时 (秒)">
          <a-input-number
            v-model:value="formState.transaction_ttl_secs"
            class="field-full"
            :min="30"
            :max="1800"
            @change="syncFormToYaml"
          />
        </a-form-item>
      </a-col>
    </a-row>

    <a-divider orientation="left">身份透传与排除路径</a-divider>

    <a-form-item label="免登录放行路径 (exclude_paths)" tooltip="支持精确路径或前缀通配（如 /public/*）">
      <a-select
        v-model:value="formState.exclude_paths"
        mode="tags"
        class="field-full"
        placeholder="输入路径并回车，例如 /health 或 /public/*"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <div class="form-section-title">注入上游的 Claims：</div>
    <div class="factor-table">
      <a-row class="factor-header" :gutter="8">
        <a-col :span="10">Claim 名</a-col>
        <a-col :span="11">上游 Header 名</a-col>
        <a-col :span="3" class="col-center">操作</a-col>
      </a-row>
      <div v-if="formState.inject_claims.length === 0" class="factor-empty">
        <a-empty :image="Empty.PRESENTED_IMAGE_SIMPLE" description="暂无数据" />
      </div>
      <a-row
        v-for="(item, index) in formState.inject_claims"
        v-else
        :key="index"
        class="factor-row"
        :gutter="8"
      >
        <a-col :span="10">
          <a-input v-model:value="item.key" placeholder="例如: sub" @change="syncFormToYaml" />
        </a-col>
        <a-col :span="11">
          <a-input v-model:value="item.value" placeholder="例如: X-User-Id" @change="syncFormToYaml" />
        </a-col>
        <a-col :span="3" class="col-center">
          <a-button type="link" danger class="row-delete" @click="removeClaim(index)">
            <template #icon><DeleteOutlined /></template>
          </a-button>
        </a-col>
      </a-row>
    </div>
    <a-button type="dashed" block class="add-rule-button" @click="addClaim">
      <template #icon><PlusOutlined /></template>
      添加 Claim 映射
    </a-button>

    <a-row :gutter="16" class="token-header-row">
      <a-col :xs="24" :sm="12">
        <a-form-item label="透传 Access Token 头名">
          <a-input
            v-model:value="formState.inject_access_token_header"
            placeholder="可选，如 X-Access-Token"
            @change="syncFormToYaml"
          />
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="透传 ID Token 头名">
          <a-input
            v-model:value="formState.inject_id_token_header"
            placeholder="可选，如 X-Id-Token"
            @change="syncFormToYaml"
          />
        </a-form-item>
      </a-col>
    </a-row>

    <a-form-item label="登出后跳转地址 (post_logout_redirect_uri)">
      <a-input
        v-model:value="formState.post_logout_redirect_uri"
        placeholder="可选，如 https://app.example.com/signed-out"
        @change="syncFormToYaml"
      />
    </a-form-item>

    <a-form-item
      label="国密 SM2 公钥 PEM (sm2_public_key)"
      tooltip="可选；当政企统一认证平台签发 alg=SM2 的 id_token 时使用该公钥验签"
    >
      <a-textarea
        v-model:value="formState.sm2_public_key"
        :rows="4"
        placeholder="-----BEGIN PUBLIC KEY-----&#10;...&#10;-----END PUBLIC KEY-----"
        @change="syncFormToYaml"
        class="mono-textarea"
      />
    </a-form-item>
  </div>
</template>

<script lang="ts" setup>
import { DeleteOutlined, PlusOutlined } from '@ant-design/icons-vue';
import { Empty } from 'ant-design-vue';
import { reactive } from 'vue';
import { usePluginYamlForm } from '../../../composables/usePluginYamlForm';
import {
  createDefaultOidcAuthState,
  decodeOidcAuthObject,
  encodeOidcAuthObject,
  OIDC_AUTH_MANAGED_KEYS,
} from './oidcAuthCodec';

const props = defineProps<{ modelValue: string }>();
const emit = defineEmits<{ (e: 'update:modelValue', value: string): void }>();

const formState = reactive(createDefaultOidcAuthState());

const { syncFormToYaml } = usePluginYamlForm(
  () => props.modelValue,
  (val) => emit('update:modelValue', val),
  {
    managedKeys: OIDC_AUTH_MANAGED_KEYS,
    fromObject: (obj, isEmpty) => {
      if (isEmpty) return;
      decodeOidcAuthObject(formState, obj);
    },
    toObject: () => encodeOidcAuthObject(formState),
  }
);

function addClaim(): void {
  formState.inject_claims.push({ key: '', value: '' });
  syncFormToYaml();
}

function removeClaim(index: number): void {
  formState.inject_claims.splice(index, 1);
  syncFormToYaml();
}
</script>

<style scoped>
.store-radio {
  display: flex;
  width: 100%;
}

.store-radio :deep(.ant-radio-button-wrapper) {
  flex: 1;
  text-align: center;
}

.form-section-title {
  margin-bottom: var(--space-2);
  font-size: var(--font-size-sm);
  font-weight: 500;
}

.token-header-row {
  margin-top: var(--space-4);
}
</style>
