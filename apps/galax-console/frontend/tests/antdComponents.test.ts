import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { describe, it } from 'node:test';
import { ANTD_COMPONENT_KEYS } from '../src/plugins/antdRegistry.ts';

function collectFiles(dir: string, extension: string): string[] {
  const result: string[] = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const fullPath = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      result.push(...collectFiles(fullPath, extension));
    } else if (entry.isFile() && entry.name.endsWith(extension)) {
      result.push(fullPath);
    }
  }
  return result;
}

function kebabToPascal(tagSuffix: string): string {
  return tagSuffix
    .split('-')
    .map((part) => part.charAt(0).toUpperCase() + part.slice(1))
    .join('');
}

describe('antdComponents 注册表契约测试', () => {
  it('模板中全部 <a-*> 组件标签均已在注册键清单中声明', () => {
    const sourceRoot = path.resolve(process.cwd(), 'src');
    const registered = new Set<string>(ANTD_COMPONENT_KEYS);
    const missing: string[] = [];

    for (const file of collectFiles(sourceRoot, '.vue')) {
      const source = fs.readFileSync(file, 'utf8').replace(/<!--[\s\S]*?-->/g, '');
      const relative = path.relative(sourceRoot, file);
      for (const match of source.matchAll(/<a-([a-z0-9-]+)(?=[\s/>])/g)) {
        const componentKey = kebabToPascal(match[1]);
        if (!registered.has(componentKey)) {
          missing.push(`${relative}: a-${match[1]} (${componentKey})`);
        }
      }
    }

    assert.deepEqual(missing, [], `存在未注册的 Ant Design Vue 组件: ${missing.join(', ')}`);
  });

  it('注册键清单不存在重复项', () => {
    const unique = new Set<string>(ANTD_COMPONENT_KEYS);
    assert.equal(unique.size, ANTD_COMPONENT_KEYS.length, '组件注册键清单存在重复项');
  });
});
