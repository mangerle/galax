#!/usr/bin/env python3
"""Galax e2e 测试上游:单端口同时提供 HTTP 回显与 WebSocket 回显。

用法:python3 upstream.py <instance_id> <port>
- HTTP:任意方法回显 JSON {instance, port, method, path, headers, body}
  - /slow     : sleep 2s 后返回(测超时)
  - /status/500 : 返回 500
  - /count    : 返回本实例累计请求数
  - /large?n=  : 返回 n 字节响应体(测响应体大小限制等)
- WebSocket:任意路径 Upgrade 后回显文本/二进制帧,响应 ping,正确关闭
"""
import base64
import hashlib
import json
import socket
import struct
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


class UpstreamHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    # ---------- HTTP ----------
    def _reply(self, status=200, payload=None):
        if payload is None:
            payload = {
                "instance": self.server.instance_id,
                "port": self.server.server_port,
                "method": self.command,
                "path": self.path,
                "headers": dict(self.headers),
            }
        data = json.dumps(payload, ensure_ascii=False).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.send_header("X-Upstream-Id", self.server.instance_id)
        self.send_header("X-Request-Count", str(self.server.counter))
        self.end_headers()
        self.wfile.write(data)

    def _read_body(self):
        try:
            length = int(self.headers.get("Content-Length", 0))
        except ValueError:
            length = 0
        if length <= 0:
            return ""
        if length > 10 * 1024 * 1024:
            return "<too-large>"
        return self.rfile.read(length).decode("utf-8", "replace")

    def do_GET(self):
        if (self.headers.get("Upgrade") or "").lower() == "websocket":
            return self._websocket()
        self.server.counter += 1
        path = self.path.split("?")[0]
        if path.startswith("/slow"):
            time.sleep(2)
        if path.startswith("/status/500"):
            return self._reply(500)
        if path.startswith("/count"):
            return self._reply(200, {"instance": self.server.instance_id,
                                     "counter": self.server.counter})
        if path.startswith("/large"):
            n = int(self.path.split("n=")[1].split("&")[0]) if "n=" in self.path else 1024
            self.server.counter += 1
            data = ("A" * n).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", str(len(data)))
            self.send_header("X-Upstream-Id", self.server.instance_id)
            self.end_headers()
            self.wfile.write(data)
            return
        self._reply()

    def do_POST(self):
        self.server.counter += 1
        body = self._read_body()
        payload = {
            "instance": self.server.instance_id,
            "port": self.server.server_port,
            "method": self.command,
            "path": self.path,
            "headers": dict(self.headers),
            "body": body,
        }
        self._reply(200, payload)

    do_PUT = do_POST
    do_PATCH = do_POST
    do_DELETE = do_GET
    do_HEAD = do_GET
    do_OPTIONS = do_GET

    # ---------- WebSocket (RFC 6455) ----------
    def _ws_frame_header(self, opcode, length):
        b0 = 0x80 | opcode  # FIN + opcode
        if length < 126:
            return bytes([b0, length])
        if length < 65536:
            return bytes([b0, 126]) + struct.pack(">H", length)
        return bytes([b0, 127]) + struct.pack(">Q", length)

    def _websocket(self):
        key = self.headers.get("Sec-WebSocket-Key", "")
        accept = base64.b64encode(hashlib.sha1((key + GUID).encode()).digest()).decode()
        self.server.counter += 1
        self.send_response(101)
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", accept)
        self.end_headers()
        self.wfile.flush()
        try:
            while True:
                hdr = self.rfile.read(2)
                if len(hdr) < 2:
                    break
                b1, b2 = hdr[0], hdr[1]
                opcode = b1 & 0x0F
                masked = b2 & 0x80
                length = b2 & 0x7F
                if length == 126:
                    ext = self.rfile.read(2)
                    if len(ext) < 2:
                        break
                    length = struct.unpack(">H", ext)[0]
                elif length == 127:
                    ext = self.rfile.read(8)
                    if len(ext) < 8:
                        break
                    length = struct.unpack(">Q", ext)[0]
                mask = self.rfile.read(4) if masked else b""
                raw = self.rfile.read(length)
                if len(raw) < length:
                    break
                payload = bytearray(raw)
                if masked:
                    for i in range(len(payload)):
                        payload[i] ^= mask[i % 4]
                if opcode == 0x8:  # close
                    self.wfile.write(bytes([0x88, 0x00]))
                    self.wfile.flush()
                    break
                elif opcode == 0x9:  # ping -> pong
                    self.wfile.write(self._ws_frame_header(0xA, len(payload)) + bytes(payload))
                    self.wfile.flush()
                elif opcode == 0xA:  # pong
                    continue
                else:  # text(1) / binary(2) -> echo
                    self.wfile.write(self._ws_frame_header(opcode, len(payload)) + bytes(payload))
                    self.wfile.flush()
        except (ConnectionError, OSError):
            pass
        finally:
            try:
                self.connection.close()
            except OSError:
                pass


class UpstreamServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, addr, instance_id):
        super().__init__(addr, UpstreamHandler)
        self.instance_id = instance_id
        self.counter = 0


def main():
    instance_id, port = sys.argv[1], int(sys.argv[2])
    srv = UpstreamServer(("0.0.0.0", port), instance_id)
    print(f"upstream {instance_id} listening on {port}", flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()
