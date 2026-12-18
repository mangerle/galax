import { getCurrentScope, onScopeDispose, ref } from 'vue';
import { message } from 'ant-design-vue';

const COPIED_RESET_DELAY_MS = 1600;

/**
 * 剪贴板复制能力封装。
 *
 * 优先使用异步 Clipboard API；不可用或权限受限时降级到隐藏 textarea + execCommand。
 * 复制成功后暴露短暂的 `copied` 状态供按钮展示内联反馈，失败时统一提示，
 * 避免各组件重复实现降级与反馈逻辑。
 */
export function useClipboard() {
  const copied = ref(false);
  let resetTimer: ReturnType<typeof setTimeout> | null = null;

  function clearResetTimer(): void {
    if (resetTimer !== null) {
      clearTimeout(resetTimer);
      resetTimer = null;
    }
  }

  function markCopied(): void {
    copied.value = true;
    clearResetTimer();
    resetTimer = setTimeout(() => {
      copied.value = false;
      resetTimer = null;
    }, COPIED_RESET_DELAY_MS);
  }

  function fallbackCopy(text: string): boolean {
    const textarea = document.createElement('textarea');
    textarea.value = text;
    textarea.setAttribute('readonly', 'true');
    textarea.style.position = 'fixed';
    textarea.style.opacity = '0';
    document.body.appendChild(textarea);
    textarea.select();
    try {
      const success = document.execCommand('copy');
      if (!success) {
        message.error('复制失败，请手动选择文本复制');
        return false;
      }
      markCopied();
      return true;
    } catch {
      message.error('复制失败，请手动选择文本复制');
      return false;
    } finally {
      document.body.removeChild(textarea);
    }
  }

  async function copy(text: string): Promise<boolean> {
    if (navigator.clipboard && typeof navigator.clipboard.writeText === 'function') {
      try {
        await navigator.clipboard.writeText(text);
        markCopied();
        return true;
      } catch {
        return fallbackCopy(text);
      }
    }
    return fallbackCopy(text);
  }

  if (getCurrentScope()) {
    onScopeDispose(clearResetTimer);
  }

  return { copy, copied };
}
