#!/usr/bin/env python3
"""Cross-platform short-path AF_UNIX client/server helper (Fix #4).

On Linux/macOS uses stdlib `socket.AF_UNIX`.
On Windows CPython (where `socket.AF_UNIX` is missing in 3.12 on hosted runners),
uses Win32 `ws2_32.dll` `socket(AF_UNIX=1, SOCK_STREAM=1, 0)` via ctypes directly,
never relying on `stat.S_ISSOCK()` (which returns False for Win32 AF_UNIX reparse points).
"""
import ctypes
from ctypes import wintypes
import os
import socket
import sys

AF_UNIX_WIN = 1
SOCK_STREAM_WIN = 1
SOL_SOCKET_WIN = 0xFFFF
SO_RCVTIMEO_WIN = 0x1006
SO_SNDTIMEO_WIN = 0x1005
INVALID_SOCKET = ctypes.c_size_t(-1).value
SOCKET_ERROR = -1


class SockAddrUn(ctypes.Structure):
    _fields_ = [
        ("sun_family", ctypes.c_ushort),
        ("sun_path", ctypes.c_char * 108),
    ]


class WSAData(ctypes.Structure):
    _fields_ = [
        ("wVersion", wintypes.WORD),
        ("wHighVersion", wintypes.WORD),
        ("iMaxSockets", ctypes.c_ushort),
        ("iMaxUdpDg", ctypes.c_ushort),
        ("lpVendorInfo", ctypes.c_char_p),
        ("szDescription", ctypes.c_char * 257),
        ("szSystemStatus", ctypes.c_char * 129),
    ]


_WSA_INITIALIZED = False


def _ws2():
    global _WSA_INITIALIZED
    ws2 = ctypes.WinDLL("ws2_32")
    if not _WSA_INITIALIZED:
        data = WSAData()
        rc = ws2.WSAStartup(0x0202, ctypes.byref(data))
        if rc != 0:
            raise OSError(f"WSAStartup failed with code {rc}")
        _WSA_INITIALIZED = True
    ws2.socket.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_int]
    ws2.socket.restype = ctypes.c_size_t
    ws2.connect.argtypes = [ctypes.c_size_t, ctypes.c_void_p, ctypes.c_int]
    ws2.connect.restype = ctypes.c_int
    ws2.send.argtypes = [ctypes.c_size_t, ctypes.c_char_p, ctypes.c_int, ctypes.c_int]
    ws2.send.restype = ctypes.c_int
    ws2.recv.argtypes = [ctypes.c_size_t, ctypes.c_void_p, ctypes.c_int, ctypes.c_int]
    ws2.recv.restype = ctypes.c_int
    ws2.setsockopt.argtypes = [ctypes.c_size_t, ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_int]
    ws2.setsockopt.restype = ctypes.c_int
    ws2.closesocket.argtypes = [ctypes.c_size_t]
    ws2.closesocket.restype = ctypes.c_int
    ws2.WSAGetLastError.argtypes = []
    ws2.WSAGetLastError.restype = ctypes.c_int
    return ws2


class WinAfUnixSocket:
    """Minimal file-like Win32 AF_UNIX stream socket compatible with ui-test-actions."""

    def __init__(self, path: str):
        path_bytes = path.encode("utf-8")
        if len(path_bytes) >= 108:
            raise ValueError(f"Win32 AF_UNIX socket path exceeds 107 bytes ({len(path_bytes)}): {path}")
        self._ws2 = _ws2()
        self._fd = self._ws2.socket(AF_UNIX_WIN, SOCK_STREAM_WIN, 0)
        if self._fd == INVALID_SOCKET:
            raise OSError(f"ws2_32.socket(AF_UNIX) failed: WSA error {self._ws2.WSAGetLastError()}")
        addr = SockAddrUn()
        addr.sun_family = AF_UNIX_WIN
        addr.sun_path = path_bytes
        rc = self._ws2.connect(self._fd, ctypes.byref(addr), ctypes.sizeof(addr))
        if rc == SOCKET_ERROR:
            err = self._ws2.WSAGetLastError()
            self.close()
            raise OSError(f"ws2_32.connect({path!r}) failed: WSA error {err}")
        self.settimeout(30.0)

    def settimeout(self, seconds: float) -> None:
        ms = wintypes.DWORD(max(1, int(seconds * 1000)))
        self._ws2.setsockopt(self._fd, SOL_SOCKET_WIN, SO_RCVTIMEO_WIN, ctypes.byref(ms), ctypes.sizeof(ms))
        self._ws2.setsockopt(self._fd, SOL_SOCKET_WIN, SO_SNDTIMEO_WIN, ctypes.byref(ms), ctypes.sizeof(ms))

    def sendall(self, data: bytes) -> None:
        view = memoryview(data)
        sent = 0
        while sent < len(view):
            chunk = bytes(view[sent:])
            n = self._ws2.send(self._fd, chunk, len(chunk), 0)
            if n == SOCKET_ERROR or n == 0:
                raise OSError(f"ws2_32.send failed: WSA error {self._ws2.WSAGetLastError()}")
            sent += n

    def recv(self, bufsize: int = 4096) -> bytes:
        buf = ctypes.create_string_buffer(bufsize)
        n = self._ws2.recv(self._fd, buf, bufsize, 0)
        if n == SOCKET_ERROR:
            raise OSError(f"ws2_32.recv failed: WSA error {self._ws2.WSAGetLastError()}")
        return buf.raw[:n]

    def close(self) -> None:
        if self._fd != INVALID_SOCKET:
            self._ws2.closesocket(self._fd)
            self._fd = INVALID_SOCKET

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        self.close()


def connect_unix(path: str, timeout: float = 30.0):
    """Connect to an AF_UNIX stream socket on Linux, macOS, or Windows (including CPython without socket.AF_UNIX)."""
    if hasattr(socket, "AF_UNIX"):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(timeout)
        try:
            s.connect(path)
        except BaseException:
            s.close()
            raise
        return s
    if os.name == "nt":
        return WinAfUnixSocket(path)
    raise RuntimeError("AF_UNIX sockets are not supported on this platform")


def main() -> None:
    if len(sys.argv) < 3:
        sys.exit("Usage: win_af_unix.py <socket-path> <payload-line>")
    sock_path, payload = sys.argv[1], sys.argv[2]
    with connect_unix(sock_path) as s:
        s.sendall((payload + "\n").encode("utf-8"))
        chunks = []
        while True:
            data = s.recv(4096)
            if not data:
                break
            chunks.append(data)
            if b"\n" in data:
                break
    sys.stdout.buffer.write(b"".join(chunks))


if __name__ == "__main__":
    main()
