import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  extractYamlErrorLine,
  highlightYamlLine,
  highlightYamlLines,
} from '../src/utils/yamlHighlight.ts';

describe('yamlHighlight 轻量语法高亮与错误行提取测试', () => {
  it('正确高亮键名、数值、布尔、字符串与注释并对 HTML 特殊字符转义', () => {
    const keyNum = highlightYamlLine('timeout_ms: 3000');
    assert.match(keyNum, /class="yaml-key">timeout_ms<\/span>/);
    assert.match(keyNum, /class="yaml-number">3000<\/span>/);

    const keyBool = highlightYamlLine('enabled: true');
    assert.match(keyBool, /class="yaml-bool">true<\/span>/);

    const escaped = highlightYamlLine('header: "<script>alert(1)</script>"');
    assert.ok(!escaped.includes('<script>'));
    assert.ok(escaped.includes('&lt;script&gt;'));

    const comment = highlightYamlLine('# 注释行');
    assert.match(comment, /class="yaml-comment"># 注释行<\/span>/);
  });

  it('拆分为对应行数并在空行保留占位避免塌陷', () => {
    const lines = highlightYamlLines('a: 1\n\nb: "ok"');
    assert.equal(lines.length, 3);
    assert.equal(lines[1], '&nbsp;');
  });

  it('从 js-yaml 异常 mark 提取 1-based 行号，无效异常返回 null', () => {
    assert.equal(extractYamlErrorLine({ mark: { line: 4 } }), 5);
    assert.equal(extractYamlErrorLine({ mark: { line: 0 } }), 1);
    assert.equal(extractYamlErrorLine(new Error('plain')), null);
    assert.equal(extractYamlErrorLine(null), null);
  });
});
