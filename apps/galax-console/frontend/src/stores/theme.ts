import { defineStore } from 'pinia';
import { computed, nextTick, ref } from 'vue';

/** 控制台主题模式。 */
export type ThemeMode = 'light' | 'dark';

const THEME_STORAGE_KEY = 'galax-console-theme';

function readInitialTheme(): ThemeMode {
  try {
    const stored = localStorage.getItem(THEME_STORAGE_KEY);
    if (stored === 'light' || stored === 'dark') {
      return stored;
    }
  } catch {
    // 存储不可用时回退到系统偏好
  }
  if (typeof window !== 'undefined' && window.matchMedia?.('(prefers-color-scheme: dark)').matches) {
    return 'dark';
  }
  return 'light';
}

function applyThemeAttribute(mode: ThemeMode): void {
  if (typeof document === 'undefined') {
    return;
  }
  document.documentElement.dataset.theme = mode;
  document.documentElement.style.colorScheme = mode;
}

/** 明暗主题状态（持久化到 localStorage 并同步 html[data-theme]）。 */
export const useThemeStore = defineStore('theme', () => {
  const mode = ref<ThemeMode>(readInitialTheme());
  applyThemeAttribute(mode.value);
  let switchToken = 0;

  const isDark = computed(() => mode.value === 'dark');

  function setMode(next: ThemeMode): void {
    if (next === mode.value) {
      return;
    }
    const token = ++switchToken;
    const root = typeof document !== 'undefined' ? document.documentElement : null;
    root?.classList.add('theme-switching');
    mode.value = next;
    try {
      localStorage.setItem(THEME_STORAGE_KEY, next);
    } catch {
      // 隐私模式下仅保留内存状态
    }
    // 等待 ConfigProvider 与 AntD cssinjs 完成新主题提交后再切换自定义变量，
    // 避免一帧内出现自定义变量已变、组件 token 仍是旧主题的混合画面。
    void nextTick(() => {
      if (token !== switchToken) {
        return;
      }
      applyThemeAttribute(next);
      if (!root) {
        return;
      }
      requestAnimationFrame(() => {
        requestAnimationFrame(() => {
          if (token === switchToken) {
            root.classList.remove('theme-switching');
          }
        });
      });
    });
  }

  function toggle(): void {
    setMode(mode.value === 'dark' ? 'light' : 'dark');
  }

  return { mode, isDark, setMode, toggle };
});
