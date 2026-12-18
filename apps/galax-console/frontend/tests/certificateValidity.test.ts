import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { summarizeCertificateValidity } from '../src/utils/certificateValidity.ts';

const DAY_MS = 86_400_000;
const NOW_MS = Date.UTC(2026, 0, 1, 12, 0, 0);

function isoAfter(ms: number): string {
  return new Date(ms).toISOString();
}

describe('certificateValidity 证书有效期状态测试', () => {
  it('截止时间缺失或非法时降级为有效期未知', () => {
    assert.deepEqual(
      {
        statusText: summarizeCertificateValidity('', '', NOW_MS).statusText,
        tone: summarizeCertificateValidity('', '', NOW_MS).tone,
        endDateText: summarizeCertificateValidity('', '', NOW_MS).endDateText,
      },
      { statusText: '有效期未知', tone: 'neutral', endDateText: '-' }
    );
    const invalid = summarizeCertificateValidity('', 'not-a-date', NOW_MS);
    assert.equal(invalid.statusText, '有效期未知');
    assert.equal(invalid.tone, 'neutral');
  });

  it('按剩余天数区分有效、临期与已过期', () => {
    const valid = summarizeCertificateValidity(
      isoAfter(NOW_MS - 10 * DAY_MS),
      isoAfter(NOW_MS + 31 * DAY_MS),
      NOW_MS
    );
    assert.equal(valid.statusText, '有效');
    assert.equal(valid.tone, 'success');
    assert.notEqual(valid.startText, '-');
    assert.notEqual(valid.endText, '-');
    assert.match(valid.endDateText, /^\d{4}-\d{2}-\d{2}$/);

    const warning = summarizeCertificateValidity(
      '',
      isoAfter(NOW_MS + 10 * DAY_MS),
      NOW_MS
    );
    assert.equal(warning.statusText, '剩余 10 天');
    assert.equal(warning.tone, 'warning');

    const boundary = summarizeCertificateValidity(
      '',
      isoAfter(NOW_MS + 30 * DAY_MS),
      NOW_MS
    );
    assert.equal(boundary.statusText, '剩余 30 天');
    assert.equal(boundary.tone, 'warning');

    const expired = summarizeCertificateValidity(
      '',
      isoAfter(NOW_MS - DAY_MS),
      NOW_MS
    );
    assert.equal(expired.statusText, '已过期');
    assert.equal(expired.tone, 'danger');
  });
});
