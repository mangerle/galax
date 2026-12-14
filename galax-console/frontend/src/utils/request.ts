import axios from 'axios';

// ==================== 1. 已安全移出 Mock 数据 ====================

// ==================== 2. 已移除 Mock 拦截适配器 ====================

// ==================== 3. 创建 Axios 实例并应用适配器 ====================
const request = axios.create({
  timeout: 5 * 1000,
  baseURL: '/api',
  headers: {
    'Content-Type': 'application/json',
  },
});

request.interceptors.request.use((config) => {
  const token = localStorage.getItem('token');
  if (token) {
    config.headers = {
      Authorization: `Bearer ${token}`,
      ...config.headers,
    } as any;
  }
  return config;
});

request.interceptors.response.use(
  (response) => {
    const { status, data } = response;
    const statusCategory = Math.floor(status / 100);
    if (statusCategory === 2) {
      if (data && typeof data === 'object' && 'data' in data) {
        return Promise.resolve(data.data);
      }
      return Promise.resolve(data);
    }
    return Promise.resolve(response);
  },
  (error) => {
    if (error.response) {
      const { status, data } = error.response;
      if (data && typeof data === 'object' && typeof data.message === 'string' && data.message) {
        error.message = data.message;
      }
      if (status === 401) {
        localStorage.removeItem('token');
        // 登录页的 401 是密码错误,不跳转,让 error 传递给调用方显示提示
        if (!window.location.pathname.includes('/login')) {
          window.location.href = '/login';
          // 跳转后仍须 reject:旧实现裸 return 让 await 调用方拿到 undefined,
          // 后续代码可能把 401 当作请求成功继续执行(如路由守卫误判已初始化)
          return Promise.reject(error);
        }
      }
    }
    return Promise.reject(error);
  }
);

/// 从 Axios 或标准 Error 中提取可读的后端错误描述。
export function getErrorMessage(error: unknown, fallback = '操作失败'): string {
  if (error && typeof error === 'object') {
    const errObj = error as { response?: { data?: { message?: string } }; message?: string };
    const backendMsg = errObj.response?.data?.message;
    if (typeof backendMsg === 'string' && backendMsg.trim()) {
      return backendMsg;
    }
    if (typeof errObj.message === 'string' && errObj.message.trim()) {
      return errObj.message;
    }
  }
  return fallback;
}

export default request;
