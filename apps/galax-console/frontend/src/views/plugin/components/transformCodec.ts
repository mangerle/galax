/** RequestTransform / ResponseTransform 共享转换规则纯函数编解码工具。 */

export type TransformAction = 'set' | 'remove' | 'rename' | 'sm4_encrypt' | 'sm4_decrypt';
export type Sm4Mode = 'gcm' | 'cbc';
export type Sm4HeaderAction = 'encrypt' | 'decrypt';

export interface UiTransformOperation {
  action: TransformAction;
  path?: string;
  valueStr?: string;
  from?: string;
  to?: string;
  mode?: Sm4Mode;
  key?: string;
}

export interface UiSm4HeaderOp {
  name: string;
  action: Sm4HeaderAction;
  mode: Sm4Mode;
  key: string;
}

function isTransformAction(val: unknown): val is TransformAction {
  return (
    val === 'set' ||
    val === 'remove' ||
    val === 'rename' ||
    val === 'sm4_encrypt' ||
    val === 'sm4_decrypt'
  );
}

function normalizeSm4Mode(val: unknown): Sm4Mode {
  return val === 'cbc' ? 'cbc' : 'gcm';
}

export function decodeTransformOperations(raw: unknown): UiTransformOperation[] {
  if (!Array.isArray(raw)) {
    return [];
  }
  return raw
    .filter(
      (op): op is Record<string, unknown> =>
        Boolean(op) && typeof op === 'object' && isTransformAction((op as Record<string, unknown>).action)
    )
    .map((op) => {
      let valueStr = '';
      if (op.value !== undefined) {
        valueStr = typeof op.value === 'string' ? op.value : JSON.stringify(op.value);
      }
      return {
        action: op.action as TransformAction,
        path: typeof op.path === 'string' ? op.path : '',
        valueStr,
        from: typeof op.from === 'string' ? op.from : '',
        to: typeof op.to === 'string' ? op.to : '',
        mode: normalizeSm4Mode(op.mode),
        key: typeof op.key === 'string' ? op.key : '',
      };
    });
}

export function encodeTransformOperations(
  operations: UiTransformOperation[]
): Record<string, unknown>[] {
  return operations.map((op) => {
    if (op.action === 'set') {
      let val: unknown = op.valueStr ?? '';
      try {
        if (
          op.valueStr?.startsWith('{') ||
          op.valueStr?.startsWith('[') ||
          op.valueStr === 'true' ||
          op.valueStr === 'false'
        ) {
          val = JSON.parse(op.valueStr);
        }
      } catch {
        val = op.valueStr;
      }
      return {
        action: 'set',
        path: op.path || '$.field',
        value: val,
      };
    }
    if (op.action === 'remove') {
      return {
        action: 'remove',
        path: op.path || '$.field',
      };
    }
    if (op.action === 'sm4_encrypt' || op.action === 'sm4_decrypt') {
      return {
        action: op.action,
        path: op.path || '$.secret',
        mode: normalizeSm4Mode(op.mode),
        key: op.key ?? '',
      };
    }
    return {
      action: 'rename',
      from: op.from || 'oldField',
      to: op.to || 'newField',
    };
  });
}

export function decodeSm4Headers(raw: unknown): UiSm4HeaderOp[] {
  if (!Array.isArray(raw)) {
    return [];
  }
  return raw
    .filter((item): item is Record<string, unknown> => Boolean(item) && typeof item === 'object')
    .map((item) => ({
      name: typeof item.name === 'string' ? item.name : '',
      action: item.action === 'decrypt' ? 'decrypt' : 'encrypt',
      mode: normalizeSm4Mode(item.mode),
      key: typeof item.key === 'string' ? item.key : '',
    }));
}

export function encodeSm4Headers(items: UiSm4HeaderOp[]): Record<string, unknown>[] {
  return items
    .filter((item) => item.name.trim().length > 0)
    .map((item) => ({
      name: item.name.trim(),
      action: item.action === 'decrypt' ? 'decrypt' : 'encrypt',
      mode: normalizeSm4Mode(item.mode),
      key: item.key,
    }));
}
