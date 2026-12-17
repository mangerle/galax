import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { serializeFormState } from '../src/utils/formSnapshot.ts';

describe('formSnapshot 表单脏值快照测试', () => {
  it('对象键顺序变化不会产生不同快照', () => {
    assert.equal(
      serializeFormState({ name: 'web', nested: { a: 1, b: 2 } }),
      serializeFormState({ nested: { b: 2, a: 1 }, name: 'web' })
    );
  });

  it('字段值或数组顺序变化能够被识别', () => {
    const baseline = serializeFormState({ paths: ['/a', '/b'], enabled: true });
    assert.notEqual(baseline, serializeFormState({ paths: ['/a'], enabled: true }));
    assert.notEqual(baseline, serializeFormState({ paths: ['/b', '/a'], enabled: true }));
    assert.notEqual(baseline, serializeFormState({ paths: ['/a', '/b'], enabled: false }));
  });
});
