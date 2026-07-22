const http = require('http');

// Helper for making HTTP POST requests
function httpPost(url, bodyObj, headers = {}) {
  return new Promise((resolve, reject) => {
    const data = JSON.stringify(bodyObj);
    const parsedUrl = new URL(url);
    const options = {
      hostname: parsedUrl.hostname,
      port: parsedUrl.port,
      path: parsedUrl.pathname + parsedUrl.search,
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        'Content-Length': Buffer.byteLength(data),
        ...headers,
      },
    };

    const req = http.request(options, (res) => {
      let body = '';
      res.on('data', (chunk) => { body += chunk; });
      res.on('end', () => {
        resolve({
          statusCode: res.statusCode,
          headers: res.headers,
          body,
          json: () => {
            try { return JSON.parse(body); } catch (e) { return null; }
          },
        });
      });
    });

    req.on('error', reject);
    req.write(data);
    req.end();
  });
}

// 1. 测试 Streamable HTTP Mode: initialize
async function testStreamableInitialize() {
  const url = 'http://127.0.0.1:8000/mcp-servers/petstore';
  console.log(`[Client] [Streamable] 测试 initialize: ${url}...`);
  const res = await httpPost(url, {
    jsonrpc: '2.0',
    id: 1,
    method: 'initialize',
    params: { protocolVersion: '2024-11-05' },
  });

  console.log(`[Client] HTTP 状态码: ${res.statusCode}`);
  const json = res.json();
  if (res.statusCode === 200 && json && json.result && json.result.protocolVersion === '2024-11-05') {
    console.log('✅ [Streamable] initialize 测试成功！');
  } else {
    throw new Error(`initialize 测试失败: status=${res.statusCode}, body=${res.body}`);
  }
}

// 2. 测试 Streamable HTTP Mode: tools/list
async function testStreamableToolsList() {
  const url = 'http://127.0.0.1:8000/mcp-servers/petstore';
  console.log(`[Client] [Streamable] 测试 tools/list: ${url}...`);
  const res = await httpPost(url, {
    jsonrpc: '2.0',
    id: 2,
    method: 'tools/list',
  });

  console.log(`[Client] HTTP 状态码: ${res.statusCode}`);
  const json = res.json();
  if (
    res.statusCode === 200 &&
    json &&
    json.result &&
    Array.isArray(json.result.tools) &&
    json.result.tools.some((t) => t.name === 'get_pet_by_id')
  ) {
    console.log('✅ [Streamable] tools/list 测试成功！找到了工具 get_pet_by_id');
  } else {
    throw new Error(`tools/list 测试失败: status=${res.statusCode}, body=${res.body}`);
  }
}

// 3. 测试 Streamable HTTP Mode: tools/call (数据面转发到 echo-server)
async function testStreamableToolsCall() {
  const url = 'http://127.0.0.1:8000/mcp-servers/petstore';
  console.log(`[Client] [Streamable] 测试 tools/call (转发到 echo-server): ${url}...`);
  const res = await httpPost(url, {
    jsonrpc: '2.0',
    id: 3,
    method: 'tools/call',
    params: {
      name: 'get_pet_by_id',
      arguments: { size: 64 },
    },
  });

  console.log(`[Client] HTTP 状态码: ${res.statusCode}`);
  const json = res.json();
  const expectedText = 'x'.repeat(64);
  if (
    res.statusCode === 200 &&
    json &&
    json.result &&
    json.result.content &&
    json.result.content[0] &&
    json.result.content[0].text === expectedText
  ) {
    console.log('✅ [Streamable] tools/call 转发测试成功！返回 64 字节数据');
  } else {
    throw new Error(`tools/call 测试失败: status=${res.statusCode}, body=${res.body}`);
  }
}

// 4. 测试 SSE Mode: GET 连接握手 + SSE POST 发送 tools/call
function testSseMode() {
  return new Promise((resolve, reject) => {
    const sseUrl = 'http://127.0.0.1:8000/mcp-servers/petstore/sse';
    console.log(`[Client] [SSE] 正在建连 GET ${sseUrl}...`);

    const parsed = new URL(sseUrl);
    const req = http.get(
      {
        hostname: parsed.hostname,
        port: parsed.port,
        path: parsed.pathname,
        headers: { Accept: 'text/event-stream' },
      },
      (res) => {
        if (res.statusCode !== 200) {
          reject(new Error(`SSE GET 建连失败: status=${res.statusCode}`));
          return;
        }
        console.log('[Client] [SSE] 握手成功，HTTP 200 text/event-stream！');

        let session_id = null;
        let buf = '';

        res.on('data', (chunk) => {
          buf += chunk.toString();
          const lines = buf.split('\n');
          buf = lines.pop(); // keep partial line in buffer

          let currentEvent = null;
          let currentData = '';

          for (const line of lines) {
            const trimmed = line.trimEnd();
            if (trimmed.startsWith('event: ')) {
              currentEvent = trimmed.slice(7).trim();
            } else if (trimmed.startsWith('data: ')) {
              currentData = trimmed.slice(6);
            } else if (trimmed === '') {
              // End of SSE frame
              if (currentEvent === 'endpoint' && currentData) {
                console.log(`[Client] [SSE] 收到 endpoint 事件: ${currentData}`);
                const match = currentData.match(/session_id=([a-f0-9-]+)/);
                if (match) {
                  session_id = match[1];
                  console.log(`[Client] [SSE] 解析得到 session_id: ${session_id}`);
                  // 收到 session_id 后，发起 SSE POST tools/call 请求
                  triggerSsePostCall(session_id).catch(reject);
                }
              } else if (currentEvent === 'message' && currentData) {
                console.log(`[Client] [SSE] 收到 message 事件响应: ${currentData}`);
                try {
                  const msgJson = JSON.parse(currentData);
                  const expectedText = 'x'.repeat(32);
                  if (
                    msgJson &&
                    msgJson.result &&
                    msgJson.result.content &&
                    msgJson.result.content[0] &&
                    msgJson.result.content[0].text === expectedText
                  ) {
                    console.log('✅ [SSE] POST tools/call 异步响应接收成功！返回 32 字节数据');
                    req.destroy(); // 关闭 SSE 连接
                    resolve();
                  } else {
                    reject(new Error(`SSE 消息内容非预期: ${currentData}`));
                  }
                } catch (e) {
                  reject(new Error(`解析 SSE JSON-RPC 消息失败: ${e.message}`));
                }
              }
              currentEvent = null;
              currentData = '';
            }
          }
        });

        res.on('error', reject);
      }
    );

    req.on('error', reject);
  });
}

// 辅助: 向已建连的 SSE 会话发送 POST tools/call
async function triggerSsePostCall(sessionId) {
  const postUrl = `http://127.0.0.1:8000/mcp-servers/petstore/sse?session_id=${sessionId}`;
  console.log(`[Client] [SSE] 发起 POST 请求: ${postUrl}...`);
  const res = await httpPost(postUrl, {
    jsonrpc: '2.0',
    id: 4,
    method: 'tools/call',
    params: {
      name: 'get_pet_by_id',
      arguments: { size: 32 },
    },
  });

  console.log(`[Client] [SSE] POST 响应状态码: ${res.statusCode}`);
  if (res.statusCode === 202) {
    console.log('✅ [SSE] POST 成功返回 HTTP 202 Accepted！');
  } else {
    throw new Error(`SSE POST 错误: status=${res.statusCode}, body=${res.body}`);
  }
}

async function main() {
  try {
    console.log('==========================================');
    console.log('MCP 协议全功能集成测试开始');
    console.log('==========================================');
    await testStreamableInitialize();
    await testStreamableToolsList();
    await testStreamableToolsCall();
    await testSseMode();
    console.log('==========================================');
    console.log('🎉 恭喜！Galax 网关 MCP 测试全部顺利通过！');
    console.log('==========================================');
    process.exit(0);
  } catch (err) {
    console.error('❌ MCP 测试失败:', err);
    process.exit(1);
  }
}

main();
