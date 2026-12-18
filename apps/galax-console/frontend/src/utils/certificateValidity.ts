import { formatDateTimeMs } from './dateFormat.ts';

/** 证书临期判定阈值（天）：剩余天数不超过该值时提示临期。 */
export const CERT_EXPIRY_WARNING_DAYS = 30;

const DAY_MS = 86_400_000;

/** 证书有效期摘要：主表展示到期日期与状态标签，详情展示完整起止时间。 */
export interface CertificateValiditySummary {
  /** 有效期开始时间（本地时区格式化） */
  startText: string;
  /** 有效期结束时间（本地时区格式化） */
  endText: string;
  /** 有效期结束日期（YYYY-MM-DD），用于列表紧凑展示 */
  endDateText: string;
  /** 状态文案：有效 / 剩余 N 天 / 已过期 / 有效期未知 */
  statusText: string;
  /** 状态语义色调 */
  tone: 'success' | 'warning' | 'danger' | 'neutral';
}

function parseTimestamp(raw: string): number | null {
  const value = raw.trim();
  if (!value) {
    return null;
  }
  const ms = Date.parse(value);
  return Number.isFinite(ms) ? ms : null;
}

function formatTime(raw: string): string {
  const ms = parseTimestamp(raw);
  if (ms === null) {
    return raw.trim() || '-';
  }
  return formatDateTimeMs(ms);
}

/**
 * 汇总证书有效期：后端返回 ISO-8601 UTC 时间字符串，这里统一格式化为本地时间并计算到期状态。
 * 无法解析截止时间时降级为中性「有效期未知」，不阻断列表与详情渲染。
 */
export function summarizeCertificateValidity(
  start: string,
  end: string,
  nowMs: number = Date.now()
): CertificateValiditySummary {
  const startText = formatTime(start);
  const endText = formatTime(end);
  const endMs = parseTimestamp(end);
  if (endMs === null) {
    return {
      startText,
      endText,
      endDateText: endText === '-' ? '-' : endText.slice(0, 10),
      statusText: '有效期未知',
      tone: 'neutral',
    };
  }

  const endDateText = formatDateTimeMs(endMs).slice(0, 10);
  if (endMs < nowMs) {
    return { startText, endText, endDateText, statusText: '已过期', tone: 'danger' };
  }
  const remainingDays = Math.ceil((endMs - nowMs) / DAY_MS);
  if (remainingDays <= CERT_EXPIRY_WARNING_DAYS) {
    return {
      startText,
      endText,
      endDateText,
      statusText: `剩余 ${remainingDays} 天`,
      tone: 'warning',
    };
  }
  return { startText, endText, endDateText, statusText: '有效', tone: 'success' };
}
