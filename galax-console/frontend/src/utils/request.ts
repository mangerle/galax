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

export default request;
