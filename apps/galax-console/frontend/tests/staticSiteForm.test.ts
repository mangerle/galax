import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  buildStaticSitePayload,
  createEmptyStaticSiteForm,
  hydrateStaticSiteForm,
  validateStaticSiteCacheRules,
  RESERVED_STATIC_RESPONSE_HEADERS,
  validateStaticSiteHeaderRows,
  validateStaticSiteId,
  validateStaticSiteIndex,
  validateStaticSiteNotFound,
  validateStaticSiteRoot,
  type StaticSiteFormState,
} from '../src/views/static-site/components/staticSiteForm.ts';

function validForm(): StaticSiteFormState {
  return {
    id: ' web ',
    root: ' /data/a ',
    index: ' index.html ',
    spaFallback: true,
    precompressed: ['br', 'gzip', 'br'],
    cacheRules: [
      { prefix: ' assets/ ', value: ' public, max-age=60 ' },
      { prefix: '', value: '' },
    ],
    headerRows: [
      { name: ' X-Test ', value: ' 1 ' },
      { name: '', value: '' },
    ],
    notFound: ' 404.html ',
  };
}

describe('staticSiteForm 纯表单契约测试', () => {
  it('创建空表单与回填后端配置保持字段映射一致', () => {
    const empty = createEmptyStaticSiteForm();
    assert.equal(empty.index, 'index.html');
    assert.deepEqual(empty.cacheRules, [{ prefix: '', value: '' }]);
    assert.deepEqual(empty.headerRows, [{ name: '', value: '' }]);

    const hydrated = hydrateStaticSiteForm({
      id: 'web',
      root: '/data/a',
      index: '',
      spa_fallback: true,
      precompressed: ['gzip'],
      cache_control: [{ prefix: 'assets/', value: 'no-cache' }],
      headers: { 'X-Test': '1' },
      not_found: '404.html',
    });
    assert.equal(hydrated.index, 'index.html', '空 index 应回退默认 index.html');
    assert.equal(hydrated.spaFallback, true);
    assert.deepEqual(hydrated.precompressed, ['gzip']);
    assert.deepEqual(hydrated.cacheRules, [{ prefix: 'assets/', value: 'no-cache' }]);
    assert.deepEqual(hydrated.headerRows, [{ name: 'X-Test', value: '1' }]);
    assert.equal(hydrated.notFound, '404.html');
  });

  it('合法表单去重预压缩编码、修剪字段并跳过空行', () => {
    const result = buildStaticSitePayload(validForm());
    assert.equal(result.ok, true);
    if (!result.ok) return;
    assert.equal(result.payload.id, 'web');
    assert.equal(result.payload.root, '/data/a');
    assert.equal(result.payload.index, 'index.html');
    assert.deepEqual(result.payload.precompressed, ['br', 'gzip']);
    assert.deepEqual(result.payload.cache_control, [
      { prefix: 'assets/', value: 'public, max-age=60' },
    ]);
    assert.deepEqual(result.payload.headers, { 'X-Test': '1' });
    assert.equal(result.payload.not_found, '404.html');
  });

  it('空 not_found 不写入载荷字段', () => {
    const form = validForm();
    form.notFound = '   ';
    const result = buildStaticSitePayload(form);
    assert.equal(result.ok, true);
    if (!result.ok) return;
    assert.equal('not_found' in result.payload, false);
  });

  it('拒绝非法站点 ID、根目录与相对文件路径', () => {
    const cases: Array<[Partial<StaticSiteFormState>, string]> = [
      [{ id: '  ' }, '请输入站点 ID'],
      [{ id: 'bad/id' }, '站点 ID 仅支持字母、数字、下划线、中划线和点'],
      [{ root: '   ' }, '请输入站点根目录'],
      [{ root: ' / ' }, '站点根目录不能是文件系统根目录 /'],
      [{ index: '/index.html' }, '默认首页文件必须是相对站点根目录的路径'],
      [{ index: '../index.html' }, '默认首页文件不得包含空路径段'],
      [{ notFound: 'a//b' }, '自定义 404 页面不得包含空路径段'],
    ];
    for (const [patch, expected] of cases) {
      const result = buildStaticSitePayload({ ...validForm(), ...patch });
      assert.equal(result.ok, false, `补丁 ${JSON.stringify(patch)} 应校验失败`);
      if (!result.ok) {
        assert.match(result.warning, new RegExp(expected.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')));
      }
    }
  });

  it('拒绝非法缓存规则与响应头编辑行', () => {
    const missingValue = validForm();
    missingValue.cacheRules = [{ prefix: 'assets/', value: ' ' }];
    const missingValueResult = buildStaticSitePayload(missingValue);
    assert.equal(missingValueResult.ok, false);
    if (!missingValueResult.ok) assert.match(missingValueResult.warning, /Cache-Control 值不能为空/);

    const badPrefix = validForm();
    badPrefix.cacheRules = [{ prefix: '/assets', value: 'no-cache' }];
    const badPrefixResult = buildStaticSitePayload(badPrefix);
    assert.equal(badPrefixResult.ok, false);
    if (!badPrefixResult.ok) assert.match(badPrefixResult.warning, /路径前缀必须以相对路径书写/);

    const missingHeaderName = validForm();
    missingHeaderName.headerRows = [{ name: '', value: '1' }];
    const headerResult = buildStaticSitePayload(missingHeaderName);
    assert.equal(headerResult.ok, false);
    if (!headerResult.ok) assert.match(headerResult.warning, /响应头的名称不能为空/);
  });
});

describe('staticSiteForm 字段级校验器测试', () => {
  it('基础字段校验规则与窗口提交校验保持一致', () => {
    assert.equal(validateStaticSiteId('web-1'), null);
    assert.equal(validateStaticSiteId('  '), '请输入站点 ID');
    assert.match(validateStaticSiteId('bad/id') ?? '', /站点 ID 仅支持/);

    assert.equal(validateStaticSiteRoot('/data/a'), null);
    assert.equal(validateStaticSiteRoot(' / '), '站点根目录不能是文件系统根目录 /');

    assert.equal(validateStaticSiteIndex('index.html'), null);
    assert.match(validateStaticSiteIndex('/index.html') ?? '', /相对站点根目录/);
    assert.equal(validateStaticSiteNotFound(''), null);
    assert.match(validateStaticSiteNotFound('a//b') ?? '', /不得包含空路径段/);
  });

  it('缓存规则与响应头行校验返回首个错误', () => {
    assert.equal(validateStaticSiteCacheRules([{ prefix: '', value: '' }]), null);
    assert.match(
      validateStaticSiteCacheRules([{ prefix: 'assets/', value: ' ' }]) ?? '',
      /Cache-Control 值不能为空/
    );
    assert.equal(validateStaticSiteHeaderRows([{ name: '', value: '' }]), null);
    assert.match(
      validateStaticSiteHeaderRows([{ name: '', value: '1' }]) ?? '',
      /响应头.*名称不能为空/
    );
  });
});

describe('staticSiteForm 与后端保留头及头值校验对齐测试', () => {
  it('保留响应头清单大小写无关拒绝覆盖', () => {
    for (const reserved of RESERVED_STATIC_RESPONSE_HEADERS) {
      assert.match(
        validateStaticSiteHeaderRows([{ name: reserved.toUpperCase(), value: 'x' }]) ?? '',
        /不得覆盖框架保留头/
      );
    }
    assert.equal(validateStaticSiteHeaderRows([{ name: 'X-Custom', value: '1' }]), null);
  });

  it('拒绝非法 Header 名称、控制字符与空字节路径', () => {
    assert.match(
      validateStaticSiteHeaderRows([{ name: 'Bad Header', value: '1' }]) ?? '',
      /仅支持合法 HTTP Token/
    );
    assert.match(
      validateStaticSiteHeaderRows([{ name: 'X-Test', value: 'a\r\nInjected: 1' }]) ?? '',
      /非法控制字符/
    );
    assert.match(
      validateStaticSiteCacheRules([{ prefix: 'assets/', value: 'no-cache\nX: 1' }]) ?? '',
      /非法控制字符/
    );
    assert.match(validateStaticSiteRoot('data\0dir') ?? '', /空字节/);
    assert.match(validateStaticSiteIndex('index\0.html') ?? '', /空字节/);
  });
});
