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
  const token = localStorage.getItem('token') || 'mock-token-123456';
  if (token) {
    config.headers = {
      Authorization: token,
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
      if (data && data.data) {
        return Promise.resolve(data.data);
      }
      return Promise.resolve(data);
    }
    return Promise.resolve(response);
  },
  (error) => {
    if (error.response) {
      const { status } = error.response;
      if (status === 401) {
        localStorage.removeItem('token');
        window.location.href = '/login';
        return;
      }
    }
    return Promise.reject(error);
  }
);

export default request;
