#!/usr/bin/env python3
"""最小 WebSocket 客户端(stdlib):验证回显,退出码 0 表示成功。"""
import base64
import hashlib
import os
import socket
import struct
import sys

GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


def connect(host, port, path="/"):
    s = socket.create_connection((host, port), timeout=5)
    key = base64.b64encode(os.urandom(16)).decode()
    req = (f"GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\n"
           f"Upgrade: websocket\r\nConnection: Upgrade\r\n"
           f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n")
    s.sendall(req.encode())
    buf = b""
    while b"\r\n\r\n" not in buf:
        buf += s.recv(4096)
    head, rest = buf.split(b"\r\n\r\n", 1)
    status = head.split(b"\r\n")[0]
    if b" 101 " not in status:
        raise RuntimeError(f"handshake failed: {status.decode()}")
    return s, rest


def send_frame(s, payload: bytes, opcode=0x1):
    mask = os.urandom(4)
    length = len(payload)
    if length < 126:
        hdr = bytes([0x80 | opcode, 0x80 | length])
    elif length < 65536:
        hdr = bytes([0x80 | opcode, 0x80 | 126]) + struct.pack(">H", length)
    else:
        hdr = bytes([0x80 | opcode, 0x80 | 127]) + struct.pack(">Q", length)
    masked = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
    s.sendall(hdr + mask + masked)


def recv_frame(s):
    hdr = s.recv(2)
    if len(hdr) < 2:
        raise RuntimeError("conn closed")
    opcode = hdr[0] & 0x0F
    length = hdr[1] & 0x7F
    if length == 126:
        length = struct.unpack(">H", s.recv(2))[0]
    elif length == 127:
        length = struct.unpack(">Q", s.recv(8))[0]
    payload = b""
    while len(payload) < length:
        chunk = s.recv(length - len(payload))
        if not chunk:
            raise RuntimeError("conn closed mid-frame")
        payload += chunk
    return opcode, payload


def main():
    host, port, path = "127.0.0.1", int(sys.argv[1]), sys.argv[2] if len(sys.argv) > 2 else "/"
    msg = sys.argv[3] if len(sys.argv) > 3 else "ping-e2e"
    s, rest = connect(host, port, path)
    if rest:
        raise RuntimeError(f"unexpected early data: {rest[:50]!r}")
    send_frame(s, msg.encode())
    opcode, payload = recv_frame(s)
    if opcode != 1 or payload.decode() != msg:
        raise RuntimeError(f"echo mismatch: op={opcode} payload={payload!r}")
    send_frame(s, b"", 0x8)  # close
    print(f"WS OK: {host}:{port}{path} echo -> {payload.decode()}")
    s.close()


if __name__ == "__main__":
    main()
