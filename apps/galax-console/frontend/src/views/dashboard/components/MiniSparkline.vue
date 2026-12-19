<template>
  <div
    class="mini-sparkline"
    :class="{ 'is-idle': isIdle }"
    role="img"
    :aria-label="ariaLabel"
    :style="{ color }"
  >
    <svg
      v-if="points.length > 0"
      :viewBox="`0 0 ${WIDTH} ${HEIGHT}`"
      preserveAspectRatio="none"
      aria-hidden="true"
    >
      <template v-if="points.length >= 2">
        <path v-if="!isIdle" :d="areaPath" class="spark-area" />
        <path :d="linePath" class="spark-line" vector-effect="non-scaling-stroke" />
      </template>
      <template v-else>
        <line
          :x1="0"
          :x2="WIDTH"
          :y1="HEIGHT / 2"
          :y2="HEIGHT / 2"
          class="spark-line spark-line-single"
          vector-effect="non-scaling-stroke"
        />
        <circle :cx="points[0].x" :cy="points[0].y" r="2.5" class="spark-dot" />
      </template>
    </svg>
  </div>
</template>

<script setup lang="ts">
import { computed } from 'vue';

const WIDTH = 120;
const HEIGHT = 32;
const PADDING = 3;

const props = withDefaults(
  defineProps<{
    values: number[];
    color?: string;
    label?: string;
  }>(),
  {
    color: 'var(--color-primary)',
    label: '指标',
  }
);

const sanitizedValues = computed(() =>
  props.values.map((value) => (Number.isFinite(value) ? value : 0))
);

/** 所有采样点均为 0（无流量/无有效波动）时进入静默态，避免渲染刺眼的彩色底线。 */
const isIdle = computed(
  () => sanitizedValues.value.length > 0 && sanitizedValues.value.every((value) => value <= 0)
);

const points = computed(() => {
  const values = sanitizedValues.value;
  if (values.length === 0) {
    return [];
  }
  if (values.length === 1) {
    return [{ x: WIDTH / 2, y: HEIGHT / 2 }];
  }
  const min = Math.min(...values);
  const max = Math.max(...values);
  const span = max - min || 1;
  return values.map((value, index) => ({
    x: (index / (values.length - 1)) * WIDTH,
    y: HEIGHT - PADDING - ((value - min) / span) * (HEIGHT - PADDING * 2),
  }));
});

const linePath = computed(() => {
  if (points.value.length < 2) {
    return '';
  }
  return points.value
    .map((point, index) => `${index === 0 ? 'M' : 'L'} ${point.x.toFixed(2)} ${point.y.toFixed(2)}`)
    .join(' ');
});

const areaPath = computed(() => {
  if (points.value.length < 2) {
    return '';
  }
  return `${linePath.value} L ${WIDTH} ${HEIGHT} L 0 ${HEIGHT} Z`;
});

const ariaLabel = computed(() => `${props.label}近期趋势，共 ${props.values.length} 个采样点`);
</script>

<style scoped>
.mini-sparkline {
  width: 100%;
  height: 34px;
}

.mini-sparkline.is-idle .spark-line {
  stroke: var(--color-border-strong);
  stroke-width: 1;
  stroke-dasharray: 3, 3;
  opacity: 0.9;
}

.mini-sparkline.is-idle .spark-dot {
  fill: var(--color-border-strong);
}

.mini-sparkline svg {
  display: block;
  width: 100%;
  height: 100%;
  overflow: visible;
}

.spark-line {
  fill: none;
  stroke: currentColor;
  stroke-width: 1.5;
  stroke-linecap: round;
  stroke-linejoin: round;
}

.spark-line-single {
  opacity: 0.35;
  stroke-dasharray: 3, 3;
}

.spark-area {
  fill: currentColor;
  opacity: 0.12;
}

.spark-dot {
  fill: currentColor;
}
</style>
