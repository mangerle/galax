/**
 * TLS 证书与私钥 PEM 文本预检、智能分拣及文件名推导工具。
 *
 * 设计初衷：后端 `pem.rs` 会在提交时执行 OpenSSL 强校验，但前端缺乏前置反馈会导致
 * 贴反证书/私钥、误传加密私钥或二进制 `.pfx`/`.der` 文件等低级错误只能在提交后暴露。
 * 此模块以纯函数实现零依赖的前置预检，提交前即给出精准中文引导。
 */

export type PemCheckStatus = 'empty' | 'valid' | 'warning' | 'error';

export interface CertPemInspection {
  status: PemCheckStatus;
  certCount: number;
  message: string;
}

export interface KeyPemInspection {
  status: PemCheckStatus;
  keyType: string;
  message: string;
}

export interface SplitPemResult {
  certPem: string;
  keyPem: string;
}

const CERT_BLOCK_RE = /-----BEGIN CERTIFICATE-----[\s\S]*?-----END CERTIFICATE-----/g;
const KEY_BLOCK_RE =
  /-----BEGIN (?:(RSA |EC |ENCRYPTED )?PRIVATE KEY)-----[\s\S]*?-----END (?:(?:RSA |EC |ENCRYPTED )?PRIVATE KEY)-----/g;
const CERT_NAME_VALID_RE = /^[a-z0-9](?:[a-z0-9.-]*[a-z0-9])?$/;

/** 单文件导入体积上限（256 KB，足以覆盖常规完整证书链与私钥）。 */
export const MAX_PEM_FILE_BYTES = 256 * 1024;

/** 检测文本是否疑似二进制文件（如 .pfx / .p12 / .jks / .der），防止乱码写入文本框。 */
export function isLikelyBinaryContent(content: string): boolean {
  if (!content) return false;
  if (content.includes('\u0000')) {
    return true;
  }
  const sampleLen = Math.min(content.length, 512);
  let suspicious = 0;
  for (let i = 0; i < sampleLen; i += 1) {
    const code = content.charCodeAt(i);
    if ((code < 9 || (code > 13 && code < 32)) || code === 0xfffd) {
      suspicious += 1;
    }
  }
  return suspicious / sampleLen > 0.1;
}

/** 预检公钥证书 PEM 内容。 */
export function inspectCertificatePem(raw: string): CertPemInspection {
  const trimmed = raw.trim();
  if (!trimmed) {
    return { status: 'empty', certCount: 0, message: '' };
  }
  const certMatches = trimmed.match(CERT_BLOCK_RE) ?? [];
  if (certMatches.length === 0) {
    if (/-----BEGIN [A-Z ]*PRIVATE KEY-----/.test(trimmed)) {
      return {
        status: 'error',
        certCount: 0,
        message: '检测到私钥内容，请将其粘贴或导入到下方的「私钥内容」栏',
      };
    }
    return {
      status: 'error',
      certCount: 0,
      message: '未识别到完整的 CERTIFICATE PEM 块，请确认包含 BEGIN / END 边界行',
    };
  }
  if (certMatches.length === 1) {
    return {
      status: 'warning',
      certCount: 1,
      message: '已识别 1 张证书（公网站点建议按“叶子证书 + 中间 CA”顺序附带完整链）',
    };
  }
  return {
    status: 'valid',
    certCount: certMatches.length,
    message: `已识别 ${certMatches.length} 级证书链（叶子证书 + ${certMatches.length - 1} 级中间证书）`,
  };
}

/** 预检私钥 PEM 内容。 */
export function inspectPrivateKeyPem(raw: string, optional = false): KeyPemInspection {
  const trimmed = raw.trim();
  if (!trimmed) {
    return {
      status: 'empty',
      keyType: '',
      message: optional ? '留空将沿用已保存的私钥' : '',
    };
  }
  if (/-----BEGIN ENCRYPTED PRIVATE KEY-----/.test(trimmed) || /Proc-Type:\s*4,ENCRYPTED/i.test(trimmed)) {
    return {
      status: 'error',
      keyType: 'ENCRYPTED',
      message: '暂不支持带密码加密的私钥，请先解密为明文 PEM 后再导入',
    };
  }
  const keyMatch = /-----BEGIN (RSA |EC )?PRIVATE KEY-----[\s\S]*?-----END (?:RSA |EC )?PRIVATE KEY-----/.exec(
    trimmed
  );
  if (!keyMatch) {
    if (/-----BEGIN CERTIFICATE-----/.test(trimmed)) {
      return {
        status: 'error',
        keyType: '',
        message: '检测到证书内容，请将其粘贴或导入到上方的「证书内容」栏',
      };
    }
    return {
      status: 'error',
      keyType: '',
      message: '未识别到完整的明文 PRIVATE KEY PEM 块（支持 PKCS#8 / RSA / EC）',
    };
  }
  const prefix = (keyMatch[1] ?? '').trim();
  const keyType = prefix === 'RSA' ? 'RSA (PKCS#1)' : prefix === 'EC' ? 'EC (SEC1)' : 'PKCS#8';
  return {
    status: 'valid',
    keyType,
    message: `已识别有效明文私钥（${keyType}）`,
  };
}

/**
 * 从单个（或合并的）PEM 文本中自动分拣出证书块与私钥块，
 * 支持用户直接拖入包含完整证书链与私钥的合并 `.pem` 文件。
 */
export function splitCombinedPem(raw: string): SplitPemResult {
  const certMatches = raw.match(CERT_BLOCK_RE) ?? [];
  const keyMatches = raw.match(KEY_BLOCK_RE) ?? [];
  return {
    certPem: certMatches.join('\n').trim(),
    keyPem: (keyMatches[0] ?? '').trim(),
  };
}

/**
 * 根据上传的文件名清洗推导出合法的默认证书名称（符合小写字母/数字/中划线/点号规则）。
 */
export function deriveCertNameFromFilename(filename: string): string {
  const base = filename
    .trim()
    .toLowerCase()
    .replace(/\.(?:pem|crt|cer|key|txt|fullchain)+$/i, '')
    .replace(/^\*\./, 'wildcard-')
    .replace(/[^a-z0-9.-]+/g, '-')
    .replace(/^[.-]+|[.-]+$/g, '');
  if (!base || !CERT_NAME_VALID_RE.test(base)) {
    return '';
  }
  return base;
}
