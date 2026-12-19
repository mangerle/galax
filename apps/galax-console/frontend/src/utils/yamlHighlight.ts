/**
 * 轻量级 YAML 语法高亮与错误行提取纯函数。
 *
 * 设计初衷：网关插件配置 YAML 通常为几十到百余行，直接引入 Monaco/CodeMirror 会增加数 MB 打包体积；
 * 使用纯正则逐行着色 + 透明 textarea 叠加方案，零外部依赖即可提供行号、语法高亮与错误行定位。
 */

function escapeHtml(raw: string): string {
  return raw
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;');
}

function highlightScalar(rawValue: string): string {
  const trimmed = rawValue.trim();
  if (!trimmed) {
    return escapeHtml(rawValue);
  }
  // 行尾注释拆分（引号外出现的 #）
  const commentMatch = /^([^"'#]*?)(\s+#.*)$/.exec(rawValue);
  if (commentMatch) {
    return `${highlightScalar(commentMatch[1])}<span class="yaml-comment">${escapeHtml(commentMatch[2])}</span>`;
  }
  if (/^(true|false|yes|no|null|~)$/i.test(trimmed)) {
    return `<span class="yaml-bool">${escapeHtml(rawValue)}</span>`;
  }
  if (/^-?\d+(?:\.\d+)?$/.test(trimmed)) {
    return `<span class="yaml-number">${escapeHtml(rawValue)}</span>`;
  }
  if (
    (trimmed.startsWith('"') && trimmed.endsWith('"')) ||
    (trimmed.startsWith("'") && trimmed.endsWith("'"))
  ) {
    return `<span class="yaml-string">${escapeHtml(rawValue)}</span>`;
  }
  return `<span class="yaml-value">${escapeHtml(rawValue)}</span>`;
}

/** 将单行 YAML 渲染为带语义 class 的安全 HTML 片段（所有用户输入均先经过 HTML 转义）。 */
export function highlightYamlLine(line: string): string {
  if (!line) {
    return '&nbsp;';
  }
  // 整行注释
  if (/^\s*#/.test(line)) {
    return `<span class="yaml-comment">${escapeHtml(line)}</span>`;
  }
  // 键值对（支持列表项前缀 `- key: value`）
  const kvMatch = /^(\s*(?:-\s+)?)([^:#\n]+?)(:)(\s*)(.*)$/.exec(line);
  if (kvMatch) {
    const [, prefix, key, colon, space, rest] = kvMatch;
    const prefixHtml = prefix.includes('-')
      ? `${escapeHtml(prefix.replace('-', ''))}<span class="yaml-punct">-</span> `
      : escapeHtml(prefix);
    const valueHtml = rest ? highlightScalar(rest) : '';
    return `${prefixHtml}<span class="yaml-key">${escapeHtml(key)}</span><span class="yaml-punct">${colon}</span>${escapeHtml(space)}${valueHtml}`;
  }
  // 纯列表标量项 `- value`
  const listMatch = /^(\s*)(-)(\s+)(.*)$/.exec(line);
  if (listMatch) {
    const [, indent, dash, space, value] = listMatch;
    return `${escapeHtml(indent)}<span class="yaml-punct">${dash}</span>${escapeHtml(space)}${highlightScalar(value)}`;
  }
  return highlightScalar(line);
}

/** 将完整 YAML 文本拆分为高亮 HTML 行数组。 */
export function highlightYamlLines(source: string): string[] {
  const lines = source.split('\n');
  return lines.map((line) => highlightYamlLine(line));
}

/**
 * 从 `js-yaml` 抛出的异常对象中提取 1-based 错误行号。
 * 无法识别时返回 null。
 */
export function extractYamlErrorLine(error: unknown): number | null {
  if (!error || typeof error !== 'object') {
    return null;
  }
  const mark = (error as { mark?: { line?: unknown } }).mark;
  if (mark && typeof mark.line === 'number' && Number.isInteger(mark.line) && mark.line >= 0) {
    return mark.line + 1;
  }
  return null;
}
