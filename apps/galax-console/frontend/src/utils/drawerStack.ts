/**
 * 抽屉打开层级栈：用于嵌套抽屉（如详情抽屉内再打开插件配置抽屉）时，
 * 精确识别当前处于最顶层的抽屉，确保全局快捷键（Ctrl/Cmd + Enter）仅作用于顶层抽屉。
 */
const activeDrawerStack: number[] = [];
let nextDrawerId = 1;

/** 分配唯一抽屉标识。 */
export function allocateDrawerId(): number {
  return nextDrawerId++;
}

/** 将抽屉推入栈顶（若已在栈中则移至栈顶）。 */
export function pushDrawerToStack(id: number): void {
  const index = activeDrawerStack.indexOf(id);
  if (index !== -1) {
    activeDrawerStack.splice(index, 1);
  }
  activeDrawerStack.push(id);
}

/** 将抽屉从栈中移除。 */
export function removeDrawerFromStack(id: number): void {
  const index = activeDrawerStack.indexOf(id);
  if (index !== -1) {
    activeDrawerStack.splice(index, 1);
  }
}

/** 判断指定抽屉是否处于当前打开栈的最顶层。 */
export function isTopDrawer(id: number): boolean {
  return activeDrawerStack.length > 0 && activeDrawerStack[activeDrawerStack.length - 1] === id;
}

/** 仅用于测试重置模块级栈状态。 */
export function resetDrawerStackForTest(): void {
  activeDrawerStack.length = 0;
}
