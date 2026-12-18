import { message } from 'ant-design-vue';

/**
 * 剪贴板复制能力封装。
 *
 * 优先使用异步 Clipboard API；不可用或权限受限时降级到隐藏 textarea + execCommand，
 * 统一给出成功/失败提示，避免各组件重复实现降级逻辑。
 */
export function useClipboard() {
  function fallbackCopy(text: string): boolean {
    const textarea = document.createElement('textarea');
    textarea.value = text;
    textarea.setAttribute('readonly', 'true');
    textarea.style.position = 'fixed';
    textarea.style.opacity = '0';
    document.body.appendChild(textarea);
    textarea.select();
    try {
      const copied = document.execCommand('copy');
      if (!copied) {
        message.error('复制失败，请手动选择文本复制');
        return false;
      }
      message.success('已复制到剪贴板');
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
        message.success('已复制到剪贴板');
        return true;
      } catch {
        return fallbackCopy(text);
      }
    }
    return fallbackCopy(text);
  }

  return { copy };
}
