import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  deriveCertNameFromFilename,
  inspectCertificatePem,
  inspectPrivateKeyPem,
  isLikelyBinaryContent,
  splitCombinedPem,
} from '../src/utils/pemInspector.ts';

const SAMPLE_CERT = `-----BEGIN CERTIFICATE-----
MIIBFAKECERTCONTENT==
-----END CERTIFICATE-----`;

const SAMPLE_KEY = `-----BEGIN PRIVATE KEY-----
MIIBFAKEKEYCONTENT==
-----END PRIVATE KEY-----`;

describe('pemInspector TLS 证书与私钥预检工具测试', () => {
  it('区分单证书提醒、多级证书链有效以及误贴私钥报错', () => {
    const single = inspectCertificatePem(SAMPLE_CERT);
    assert.equal(single.status, 'warning');
    assert.equal(single.certCount, 1);

    const chain = inspectCertificatePem(`${SAMPLE_CERT}\n${SAMPLE_CERT}`);
    assert.equal(chain.status, 'valid');
    assert.equal(chain.certCount, 2);

    const swapped = inspectCertificatePem(SAMPLE_KEY);
    assert.equal(swapped.status, 'error');
    assert.match(swapped.message, /私钥/);
  });

  it('识别 PKCS#8 / RSA / EC 私钥，并拦截加密私钥与误贴证书', () => {
    const pkcs8 = inspectPrivateKeyPem(SAMPLE_KEY);
    assert.equal(pkcs8.status, 'valid');
    assert.equal(pkcs8.keyType, 'PKCS#8');

    const rsa = inspectPrivateKeyPem(
      '-----BEGIN RSA PRIVATE KEY-----\nABC\n-----END RSA PRIVATE KEY-----'
    );
    assert.equal(rsa.status, 'valid');
    assert.equal(rsa.keyType, 'RSA (PKCS#1)');

    const encrypted = inspectPrivateKeyPem(
      '-----BEGIN ENCRYPTED PRIVATE KEY-----\nABC\n-----END ENCRYPTED PRIVATE KEY-----'
    );
    assert.equal(encrypted.status, 'error');
    assert.match(encrypted.message, /加密/);

    const swapped = inspectPrivateKeyPem(SAMPLE_CERT);
    assert.equal(swapped.status, 'error');
    assert.match(swapped.message, /证书/);
  });

  it('从合并 PEM 中自动拆分证书块与私钥块', () => {
    const combined = `${SAMPLE_CERT}\n${SAMPLE_CERT}\n${SAMPLE_KEY}`;
    const result = splitCombinedPem(combined);
    assert.equal(inspectCertificatePem(result.certPem).certCount, 2);
    assert.equal(inspectPrivateKeyPem(result.keyPem).status, 'valid');
  });

  it('将证书文件名清洗为合法的默认证书名称并识别二进制内容', () => {
    assert.equal(deriveCertNameFromFilename('api.Example.com.pem'), 'api.example.com');
    assert.equal(deriveCertNameFromFilename('*.galax.com.crt'), 'wildcard-galax.com');
    assert.equal(deriveCertNameFromFilename('my_cert_2026.key'), 'my-cert-2026');
    assert.equal(deriveCertNameFromFilename('---.pem'), '');

    assert.equal(isLikelyBinaryContent('abc\u0000def'), true);
    assert.equal(isLikelyBinaryContent(SAMPLE_CERT), false);
  });
});
