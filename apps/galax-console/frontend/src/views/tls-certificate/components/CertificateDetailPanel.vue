<template>
  <a-form layout="vertical" class="readonly-form">
    <a-form-item label="证书名称">
      <span class="readonly-value mono-text">{{ record.id }}</span>
    </a-form-item>

    <a-form-item label="关联域名">
      <a-space v-if="record.domains.length" size="small" wrap>
        <StatusTag
          v-for="domain in record.domains"
          :key="domain"
          tone="primary"
          class="mono-text"
        >
          {{ domain }}
        </StatusTag>
      </a-space>
      <span v-else class="readonly-value muted-text">未关联域名</span>
    </a-form-item>

    <a-row :gutter="16">
      <a-col :xs="24" :sm="12">
        <a-form-item label="有效期开始">
          <span class="readonly-value mono-text">{{ validity.startText }}</span>
        </a-form-item>
      </a-col>
      <a-col :xs="24" :sm="12">
        <a-form-item label="有效期结束">
          <span class="readonly-value mono-text">{{ validity.endText }}</span>
        </a-form-item>
      </a-col>
    </a-row>

    <a-form-item label="证书状态">
      <StatusTag :tone="validity.tone" :dot="validity.tone !== 'neutral'">
        {{ validity.statusText }}
      </StatusTag>
    </a-form-item>

    <a-form-item label="证书内容 (Public Key / Certificate PEM)">
      <CodeBlock label="CERTIFICATE PEM" :code="record.cert || '暂无证书内容'" />
    </a-form-item>

    <a-form-item label="私钥内容 (Private Key PEM)">
      <a-alert
        type="info"
        show-icon
        message="出于信息安全考虑，不回显已保存的私钥内容；如需重新关联，请重新填写证书和私钥。"
      />
    </a-form-item>
  </a-form>
</template>

<script setup lang="ts">
import { computed } from 'vue';
import type { CertificateSummary } from '../../../types/console';
import { summarizeCertificateValidity } from '../../../utils/certificateValidity';
import CodeBlock from '../../../components/CodeBlock.vue';
import StatusTag from '../../../components/StatusTag.vue';

const props = defineProps<{
  record: CertificateSummary;
}>();

const validity = computed(() =>
  summarizeCertificateValidity(props.record.validityStart, props.record.validityEnd)
);
</script>
