<template>
  <div class="match-condition-group">
    <div class="match-condition-label">{{ title }}</div>
    <div v-for="(cond, idx) in items" :key="idx" class="match-condition-row">
      <a-input
        v-model:value="cond.key"
        class="condition-key-input"
        :placeholder="keyPlaceholder"
        @change="emit('change')"
      />
      <a-select
        v-model:value="cond.match"
        class="condition-match-select"
        @change="emit('change')"
      >
        <a-select-option value="exact">精确</a-select-option>
        <a-select-option value="prefix">前缀</a-select-option>
        <a-select-option value="regex">正则</a-select-option>
      </a-select>
      <a-input
        v-model:value="cond.value"
        class="condition-value-input"
        placeholder="匹配值"
        @change="emit('change')"
      />
      <a-button danger type="text" class="condition-delete" @click="remove(idx)">删除</a-button>
    </div>
    <a-button type="dashed" size="small" @click="add">+ 添加条件</a-button>
  </div>
</template>

<script setup lang="ts">
interface MatchConditionItem {
  key: string;
  match: 'exact' | 'prefix' | 'regex';
  value: string;
}

const props = defineProps<{
  title: string;
  keyPlaceholder: string;
  items: MatchConditionItem[];
}>();

const emit = defineEmits<{
  (e: 'change'): void;
}>();

function add(): void {
  props.items.push({ key: '', match: 'exact', value: '' });
  emit('change');
}

function remove(index: number): void {
  props.items.splice(index, 1);
  emit('change');
}
</script>

<style scoped>
.match-condition-group {
  margin-top: var(--space-3);
}

.match-condition-label {
  margin-bottom: var(--space-1);
  font-size: var(--font-size-xs);
  color: var(--color-text-tertiary);
}

.match-condition-row {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  margin-bottom: var(--space-2);
}

.condition-key-input {
  width: 35%;
}

.condition-match-select {
  flex: none;
  width: 108px;
}

.condition-value-input {
  flex: 1;
  min-width: 0;
}

.condition-delete {
  flex: none;
  padding: 0 var(--space-1);
}
</style>
