/**
 * 运行态查询错误识别纯函数。
 *
 * 控制台在没有任何在线网关节点时会对运行态接口返回 503 及明确中文文案，
 * 这属于“等待节点上线”的正常空态而非系统故障，前端据此切换为中性引导展示。
 */
export function isNoOnlineNodeError(error: unknown): boolean {
  if (!error || typeof error !== 'object') {
    return false;
  }
  const candidate = error as {
    response?: { status?: number; data?: { message?: string } };
    message?: string;
  };
  const status = candidate.response?.status;
  const message = candidate.response?.data?.message || candidate.message || '';
  return status === 503 && message.includes('没有在线的网关节点');
}
