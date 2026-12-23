<template>
  <div>
    <FormSection title="超时与连接策略" description="覆写上游建连、读写、空闲超时与 TCP Keepalive" storage-key="route-timeout">
      <UpstreamTimeoutForm
        v-model:enabled="form.timeoutEnabled"
        v-model:keepalive-enabled="form.keepaliveEnabled"
        :model-value="form.timeout"
        enable-hint="开启后可针对建连、读写和空闲连接自定义超时阈值，留空将采用服务级或全局默认配置"
      />
    </FormSection>

    <FormSection
      v-if="form.upstreamType !== 'static'"
      title="上游重试与弹性策略"
      description="配置路由级建连/超时/HTTP/gRPC 状态码重试与退避预算（优先于服务级配置）"
      storage-key="route-retry"
    >
      <UpstreamRetryForm
        v-model:enabled="form.retryEnabled"
        :model-value="form.retry"
      />
    </FormSection>

    <FormSection title="目标服务" description="选择服务发现、静态直连或静态站点上游" storage-key="route-upstream">
    <a-form-item label="目标服务类型">
      <a-radio-group v-model:value="form.upstreamType">
        <a-radio value="lb">服务发现 (负载均衡)</a-radio>
        <a-radio value="direct">静态直连 (物理地址/外部域名)</a-radio>
        <a-radio value="static">静态站点 (本地静态资源)</a-radio>
      </a-radio-group>
    </a-form-item>

    <a-form-item
      v-if="form.upstreamType === 'static'"
      label="静态站点"
      name="staticSiteName"
      required
      :rules="[{ required: true, message: '请选择静态站点' }]"
      tooltip="站点由「静态站点」管理页统一维护；静态响应不经过响应类插件，前置鉴权/限流等请求插件照常生效"
    >
      <a-select
        v-model:value="form.staticSiteName"
        class="field-full"
        placeholder="请选择静态站点"
        :not-found-content="staticSites.length ? undefined : '暂无静态站点，请先到「静态站点」页面创建'"
      >
        <a-select-option v-for="site in staticSites" :key="site" :value="site">
          {{ site }}
        </a-select-option>
      </a-select>
    </a-form-item>

    <a-form-item
      v-if="form.upstreamType === 'static'"
      label="静态站点挂载语义 (static_mount)"
      name="staticMount"
      tooltip="root（默认）：等价 Nginx root，文件路径为完整请求路径；alias：等价 Nginx alias，先自动裁剪匹配到的路由挂载前缀再映射到站点文件（例如路径 /test/** 时 /test 映射为站点根 /，/test/a.js 映射为 /a.js）。alias 会在 strip_prefix/strip_index 之前生效。"
    >
      <a-radio-group v-model:value="form.staticMount">
        <a-radio value="root">Root 语义（完整请求路径映射）</a-radio>
        <a-radio value="alias">Alias 语义（自动裁剪挂载前缀）</a-radio>
      </a-radio-group>
    </a-form-item>

    <a-form-item
      v-if="form.upstreamType === 'lb'"
      label="目标微服务"
      name="serviceName"
      required
      :rules="[{ required: true, message: '请选择目标微服务' }]"
    >
      <a-select
        v-model:value="form.serviceName"
        class="field-full"
        placeholder="请选择目标微服务"
      >
        <a-select-option v-for="svc in services" :key="svc.name" :value="svc.name">
          {{ svc.name }}
        </a-select-option>
      </a-select>
    </a-form-item>

    <a-form-item
      v-if="form.upstreamType === 'direct'"
      label="目标直连地址"
      name="directHost"
      required
      :rules="[{ required: true, message: '请输入直连物理地址或域名' }]"
      tooltip="支持具体的后端节点 IP:Port（如 192.168.1.10:8080）或外部域名（如 http://api.external.com）"
    >
      <a-input v-model:value="form.directHost" placeholder="例如: 127.0.0.1:8080">
        <template #addonBefore>
          <a-select v-model:value="form.directProtocol" class="protocol-select">
            <a-select-option value="http://">http://</a-select-option>
            <a-select-option value="https://">https://</a-select-option>
            <a-select-option value="h2c://">h2c://</a-select-option>
            <a-select-option value="h2://">h2://</a-select-option>
            <a-select-option value="ws://">ws://</a-select-option>
            <a-select-option value="wss://">wss://</a-select-option>
          </a-select>
        </template>
      </a-input>
    </a-form-item>

    <a-form-item v-if="form.upstreamType === 'lb'" label="协议类型" name="scheme">
      <a-select v-model:value="form.scheme" class="field-full" placeholder="请选择协议">
        <a-select-option value="http">http (HTTP/1.1 协议)</a-select-option>
        <a-select-option value="h2">h2 (HTTP/2 协议)</a-select-option>
        <a-select-option value="websocket">websocket (WebSocket 协议)</a-select-option>
      </a-select>
    </a-form-item>

    <a-form-item v-if="form.upstreamType === 'lb'" label="启用 TLS 加密" name="tls">
      <a-switch v-model:checked="form.tls" />
    </a-form-item>

    <a-form-item
      v-if="
        (form.upstreamType === 'lb' && form.scheme === 'h2') ||
        (form.upstreamType === 'direct' &&
          (form.directProtocol === 'h2c://' || form.directProtocol === 'h2://'))
      "
      label="启用 gRPC-Web 桥接 (grpc_web)"
      name="grpcWeb"
      tooltip="开启后支持浏览器直连 application/grpc-web[+proto] 与 application/grpc-web-text 流式 Base64 桥接到上游 HTTP/2 gRPC 服务"
    >
      <a-switch v-model:checked="form.grpcWeb" />
    </a-form-item>
    </FormSection>
  </div>
</template>

<script setup lang="ts">
import UpstreamRetryForm from '../../../components/UpstreamRetryForm.vue';
import UpstreamTimeoutForm from '../../../components/UpstreamTimeoutForm.vue';
import FormSection from '../../../components/FormSection.vue';
import type { RouteFormState } from './routeFormState';

defineProps<{
  form: RouteFormState;
  services: Array<{ name: string }>;
  staticSites: string[];
}>();
</script>

<style scoped>
.field-full {
  width: 100%;
}

.protocol-select {
  width: 108px;
}
</style>
