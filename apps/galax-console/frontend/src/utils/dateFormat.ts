/** 时间格式化纯函数：统一控制台内毫秒与 Unix 秒时间戳的展示格式。 */

function pad2(value: number): string {
  return String(value).padStart(2, '0');
}

/** 将毫秒时间戳格式化为 `YYYY-MM-DD HH:mm:ss`，空值与非法值返回 `-`。 */
export function formatDateTimeMs(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms) || ms <= 0) {
    return '-';
  }
  const date = new Date(ms);
  if (Number.isNaN(date.getTime())) {
    return '-';
  }
  const datePart = `${date.getFullYear()}-${pad2(date.getMonth() + 1)}-${pad2(date.getDate())}`;
  const timePart = `${pad2(date.getHours())}:${pad2(date.getMinutes())}:${pad2(date.getSeconds())}`;
  return `${datePart} ${timePart}`;
}

/** 将 Unix 秒时间戳格式化为 `YYYY-MM-DD HH:mm:ss`，用于后端秒级时间字段。 */
export function formatDateTimeSeconds(seconds: number | null | undefined): string {
  if (seconds == null || !Number.isFinite(seconds) || seconds <= 0) {
    return '-';
  }
  return formatDateTimeMs(seconds * 1000);
}

/** 将毫秒时间戳格式化为 `HH:mm:ss`，空值与非法值返回 `-`。 */
export function formatClockTime(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms) || ms <= 0) {
    return '-';
  }
  const date = new Date(ms);
  if (Number.isNaN(date.getTime())) {
    return '-';
  }
  return `${pad2(date.getHours())}:${pad2(date.getMinutes())}:${pad2(date.getSeconds())}`;
}
