const http = require('http');
const WebSocket = require('ws');

// 1. 测试 HTTP 转发与负载均衡
// 路由为 /user1/** 经 strip_prefix=1 转发到 echo-server 的 /{size}
// 返回 200，内容为对应长度的 'x' 字符
function testHttp() {
  return new Promise((resolve, reject) => {
    const url = 'http://127.0.0.1:8000/user1/64';
    console.log(`[Client] 发起 HTTP 请求到网关: ${url}...`);
    http.get(url, (res) => {
      let data = '';
      res.on('data', (chunk) => { data += chunk; });
      res.on('end', () => {
        console.log(`[Client] HTTP 状态码: ${res.statusCode}, 响应长度: ${data.length}`);
        const expectedBody = 'x'.repeat(64);
        if (res.statusCode === 200 && data === expectedBody) {
          console.log('✅ HTTP 转发测试成功！');
          resolve();
        } else {
          reject(new Error(`HTTP 转发测试失败：status=${res.statusCode}, data_len=${data.length}, 期待长度=64`));
        }
      });
    }).on('error', (err) => {
      reject(err);
    });
  });
}

// 2. 测试 WebSocket 转发与握手
// 路由为 /websocket，通过协议升级后连接到支持 WS 的 echo-server 后端
function testWebSocket() {
  return new Promise((resolve, reject) => {
    const url = 'ws://127.0.0.1:8000/websocket';
    console.log(`[Client] 连接 WebSocket 到网关: ${url}...`);
    const ws = new WebSocket(url);
    let received = false;

    ws.on('open', () => {
      console.log('[Client] WS 连接已建立，正在发送测试消息...');
      ws.send('Benchmark Forward Test');
    });

    ws.on('message', (data) => {
      const msgStr = data.toString();
      console.log(`[Client] 收到网关返回的 WS 消息: "${msgStr}"`);
      if (msgStr === 'Echo: Benchmark Forward Test') {
        console.log('✅ WebSocket 转发测试成功！');
        received = true;
        ws.close();
      } else {
        reject(new Error(`WS 收到非预期的响应: "${msgStr}"`));
      }
    });

    ws.on('close', () => {
      if (received) {
        resolve();
      } else {
        reject(new Error('WS 连接在接收到 expected echo 响应前被意外关闭'));
      }
    });

    ws.on('error', (err) => {
      reject(err);
    });
  });
}

async function main() {
  try {
    console.log('[Client] 开始进行网关转发功能集成测试...');
    await testHttp();
    await testWebSocket();
    console.log('🎉 恭喜，所有转发集成测试（HTTP/WebSocket）全部顺利通过！');
    process.exit(0);
  } catch (err) {
    console.error('❌ 测试失败:', err);
    process.exit(1);
  }
}

main();
