import { ref } from 'vue';

/** 全局路由切换进度条可见状态。 */
export const routeNavigating = ref(false);

export function startRouteProgress(): void {
  routeNavigating.value = true;
}

export function finishRouteProgress(): void {
  routeNavigating.value = false;
}
