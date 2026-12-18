<template>
  <div v-if="strength" class="password-strength" aria-live="polite">
    <div class="strength-track" aria-hidden="true">
      <span
        v-for="index in 3"
        :key="index"
        class="strength-segment"
        :class="[{ 'is-active': index <= activeSegments }, `level-${strength.level}`]"
      ></span>
    </div>
    <span class="strength-label" :class="`level-${strength.level}`">
      密码强度：{{ strength.label }}
    </span>
  </div>
</template>

<script setup lang="ts">
import { computed } from 'vue';
import {
  evaluatePasswordStrength,
  type PasswordStrengthLevel,
} from '../utils/passwordValidation';

const props = defineProps<{
  password: string;
}>();

const strength = computed(() => evaluatePasswordStrength(props.password));

const SEGMENT_COUNT: Record<PasswordStrengthLevel, number> = {
  weak: 1,
  medium: 2,
  strong: 3,
};

const activeSegments = computed(() =>
  strength.value ? SEGMENT_COUNT[strength.value.level] : 0
);
</script>

<style scoped>
.password-strength {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  margin-top: var(--space-2);
}

.strength-track {
  display: inline-flex;
  flex: 1;
  gap: 4px;
  max-width: 180px;
}

.strength-segment {
  flex: 1;
  height: 4px;
  background: var(--color-bg-muted);
  border-radius: var(--radius-pill);
  transition: background-color var(--transition-fast);
}

.strength-segment.level-weak.is-active {
  background: var(--color-danger);
}

.strength-segment.level-medium.is-active {
  background: var(--color-warning);
}

.strength-segment.level-strong.is-active {
  background: var(--color-success);
}

.strength-label {
  font-size: var(--font-size-xs);
  line-height: 16px;
}

.strength-label.level-weak {
  color: var(--color-danger-text);
}

.strength-label.level-medium {
  color: var(--color-warning-text);
}

.strength-label.level-strong {
  color: var(--color-success-text);
}
</style>
