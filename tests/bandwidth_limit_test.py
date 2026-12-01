#!/usr/bin/env python3
"""
Tunnel bandwidth limit regression test for npipe.

Starts a temporary server and two clients, then checks:
- a tunnel created without an explicit limit inherits its owner's default limit;
- changing a player's default does not touch existing tunnels;
- upload and download through a client-to-client tunnel are both held to the limit;
- a server-only tunnel (both ends on the server) is held to the limit;
- changing a tunnel's limit takes effect on an open connection without dropping it.
"""

import argparse
from contextlib import ExitStack
import shutil
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import List

from admin_api import AdminAPI
from transport_smoke import (
    ROOT_DIR,
    _binary_path,
    _ensure_binary,
    _free_port,
    _start_server,
    _stop_process,
    _wait_for_admin,
    _wait_for_inlet,
    _wait_for_log,
    _write_server_config,
)

KIB = 1024
CHUNK = 64 * KIB


class TrafficHandler(socketserver.BaseRequestHandler):
    """First byte selects the mode: b"U" counts what it reads, b"D" sends forever."""

    uploaded = 0
    lock = threading.Lock()

    def handle(self) -> None:
        try:
            mode = self.request.recv(1)
            if mode == b"U":
                while data := self.request.recv(CHUNK):
                    with TrafficHandler.lock:
                        TrafficHandler.uploaded += len(data)
            elif mode == b"D":
                chunk = b"\0" * CHUNK
                while True:
                    self.request.sendall(chunk)
        except OSError:
            pass


def _upload_rate(sock: socket.socket, total: int, warmup: int = 0) -> float:
    """Rate measured where the target receives it; socket buffers would inflate a sender-side figure."""
    with TrafficHandler.lock:
        TrafficHandler.uploaded = 0
    stop = threading.Event()

    def send() -> None:
        chunk = b"\0" * CHUNK
        try:
            while not stop.is_set():
                sock.sendall(chunk)
        except OSError:
            pass

    sender = threading.Thread(target=send, daemon=True)
    sender.start()
    start = None
    deadline = time.monotonic() + 60
    while True:
        with TrafficHandler.lock:
            received = TrafficHandler.uploaded
        if start is None and received > warmup:
            start, first = time.monotonic(), received
        if start is not None and received - first >= total:
            rate = (received - first) / (time.monotonic() - start)
            break
        if time.monotonic() > deadline:
            raise RuntimeError(f"upload stalled at {received} bytes")
        time.sleep(0.01)
    stop.set()
    return rate


def _download_rate(sock: socket.socket, total: int, warmup: int = 0) -> float:
    received = 0
    skipped = 0
    start = None
    while received < total:
        data = sock.recv(CHUNK)
        if not data:
            raise RuntimeError("download connection closed early")
        if start is None:
            # 跳过预热数据后从下一段开始计时，排除建连耗时和流控窗口内的突发
            skipped += len(data)
            if skipped > warmup:
                start = time.monotonic()
            continue
        received += len(data)
    return received / (time.monotonic() - start)


def _check_rate(label: str, rate: float, limit_kib: int) -> None:
    limit = limit_kib * KIB
    print(f"  {label}: {rate / KIB:.0f} KiB/s (limit {limit_kib} KiB/s)")
    # 上限给突发量和计时误差留余量；下限防止限速把速度压得远低于设定值。
    if not 0.6 * limit <= rate <= 1.25 * limit:
        raise RuntimeError(f"{label}: {rate / KIB:.0f} KiB/s is not close to {limit_kib} KiB/s")


def _ok(result: dict, action: str) -> dict:
    if result.get("code") not in (0, None):
        raise RuntimeError(f"{action} failed: {result}")
    return result


def _tunnel(api: AdminAPI, description: str) -> dict:
    tunnel = api.find_tunnel_by_description(description)
    if tunnel is None:
        raise RuntimeError(f"tunnel {description} not found")
    return tunnel


def _set_tunnel_limit(api: AdminAPI, tunnel_id: int, limit_kib: int) -> None:
    detail = api._post("/api/tunnel_detail", {"id": tunnel_id})["tunnel"]
    request = {key: detail[key] for key in (
        "id", "source", "endpoint", "sender", "receiver", "description", "tunnel_type",
        "password", "username", "encryption_method", "custom_mapping")}
    request.update(enabled=int(detail["enabled"]), is_compressed=int(detail["is_compressed"]),
                   bandwidth_limit=limit_kib)
    _ok(api._post("/api/update_tunnel", request), "update_tunnel")


def run(args: argparse.Namespace) -> None:
    server_bin = _binary_path("np_server", args.server_bin)
    client_bin = _binary_path("np_client", args.client_bin)
    _ensure_binary(server_bin, "np_server", args.build)
    _ensure_binary(client_bin, "np_client", args.build)

    limit = args.limit_kib
    total = limit * KIB * args.seconds
    warmup = args.warmup_mib * KIB * KIB
    server_port, web_port = _free_port(), _free_port()
    temp_root = Path(tempfile.mkdtemp(prefix="npipe-bandwidth-"))
    log_dir = temp_root / "logs"
    log_dir.mkdir()
    _write_server_config(temp_root / "server.json", temp_root / "bandwidth.db", server_port,
                         web_port, log_dir, 4, 60, args.transport)
    keep = [args.keep_temp]

    with ExitStack() as stack:
        stack.callback(lambda: shutil.rmtree(temp_root, ignore_errors=True) if not keep[0]
                       else print(f"  logs kept in {temp_root}", file=sys.stderr))
        server = _start_server(server_bin, temp_root / "server.json", temp_root / "server.log")
        stack.callback(_stop_process, server)
        api = AdminAPI(base_url=f"http://127.0.0.1:{web_port}", username="smoke_admin",
                       password="smoke_pass")
        _wait_for_admin(api, args.startup_timeout)

        target = socketserver.ThreadingTCPServer(("127.0.0.1", 0), TrafficHandler)
        target.daemon_threads = True
        threading.Thread(target=target.serve_forever, daemon=True).start()
        stack.callback(target.server_close)
        stack.callback(target.shutdown)
        endpoint = f"127.0.0.1:{target.server_address[1]}"

        try:
            users = {"inlet": "bw_inlet", "outlet": "bw_outlet"}
            _ok(api._post("/api/add_player", {"username": users["outlet"], "password": args.password,
                                              "default_bandwidth_limit": limit}), "add_player")
            _ok(api.add_player(users["inlet"], args.password), "add_player")
            players = {side: api.find_player_by_username(name) for side, name in users.items()}
            if players["outlet"].get("default_bandwidth_limit") != limit:
                raise RuntimeError(f"player default not stored: {players['outlet']}")

            # 不指定限速：沿用隧道所属玩家（sender）的默认值。
            relay_port, local_port = _free_port(), _free_port()
            _ok(api.add_tunnel(source=f"127.0.0.1:{relay_port}", endpoint=endpoint, tunnel_type=0,
                               sender=players["outlet"]["id"], receiver=players["inlet"]["id"],
                               description="bw-relay"), "add_tunnel")
            relay = _tunnel(api, "bw-relay")
            if relay.get("bandwidth_limit") != limit:
                raise RuntimeError(f"tunnel did not inherit the default limit: {relay}")

            # 修改玩家默认值不影响已有隧道。
            _ok(api._post("/api/update_player_bandwidth_limit",
                          {"id": players["outlet"]["id"], "default_bandwidth_limit": 0}),
                "update_player_bandwidth_limit")
            if _tunnel(api, "bw-relay").get("bandwidth_limit") != limit:
                raise RuntimeError("changing the player default changed an existing tunnel")

            server_req = {"source": f"127.0.0.1:{local_port}", "endpoint": endpoint,
                          "tunnel_type": 0, "sender": 0, "receiver": 0, "description": "bw-server",
                          "enabled": 1, "username": "", "password": "", "is_compressed": 0,
                          "encryption_method": "None", "custom_mapping": {},
                          "bandwidth_limit": limit}
            _ok(api._post("/api/add_tunnel", server_req), "add_tunnel")

            clients: List[subprocess.Popen] = []
            for side, user in users.items():
                log = temp_root / f"{side}-client.log"
                output = stack.enter_context(log.open("w", encoding="utf-8"))
                client = subprocess.Popen([
                    str(client_bin), "run", "--server", f"{args.transport}://127.0.0.1:{server_port}",
                    "--username", user, "--password", args.password,
                    "--log-level", "info", "--base-log-level", "error",
                    "--log-dir", str(temp_root / f"{side}-logs"),
                ], cwd=ROOT_DIR, stdout=output, stderr=subprocess.STDOUT, text=True)
                clients.append(client)
                stack.callback(_stop_process, client)
                if not _wait_for_log(log, "login successful", args.startup_timeout):
                    raise RuntimeError(f"{side} client did not log in")
            _wait_for_inlet(relay_port, args.startup_timeout)
            _wait_for_inlet(local_port, args.startup_timeout)

            for label, port in (("relay", relay_port), ("server", local_port)):
                with socket.create_connection(("127.0.0.1", port), timeout=30) as sock:
                    sock.sendall(b"U")
                    _check_rate(f"{label} upload", _upload_rate(sock, total, warmup), limit)
                with socket.create_connection(("127.0.0.1", port), timeout=30) as sock:
                    sock.sendall(b"D")
                    _check_rate(f"{label} download", _download_rate(sock, total, warmup), limit)

            # 运行中修改限速：同一连接继续传输，速度跟着变化。
            faster = limit * 4
            with socket.create_connection(("127.0.0.1", relay_port), timeout=30) as sock:
                sock.sendall(b"D")
                _check_rate("before change", _download_rate(sock, total, warmup), limit)
                _set_tunnel_limit(api, relay["id"], faster)
                # 排空按旧速率已在途的数据。旧版客户端靠服务端推迟确认限速，
                # 改限速前已排期的确认（最多一个 4 MiB 窗口）仍按旧速率陆续放出，要等它们放完。
                drain = faster * KIB // 2
                if warmup:
                    drain += faster * KIB * (4 * KIB * KIB) // (limit * KIB)
                _download_rate(sock, drain)
                _check_rate("after change", _download_rate(sock, faster * KIB * args.seconds),
                            faster)
            if any(client.poll() is not None for client in clients):
                raise RuntimeError("a client exited unexpectedly")
        except Exception:
            keep[0] = True
            raise

    print(f"bandwidth limit test passed: transport={args.transport}, limit={limit} KiB/s")


def main() -> int:
    parser = argparse.ArgumentParser(description="Check tunnel bandwidth limits end to end.")
    parser.add_argument("--server-bin", help="Path to np_server binary.")
    parser.add_argument("--client-bin", help="Path to np_client binary.")
    parser.add_argument("--build", action="store_true", help="Build missing debug binaries.")
    parser.add_argument("--transport", choices=["tcp", "kcp", "ws"], default="tcp")
    parser.add_argument("--limit-kib", type=int, default=512, help="Limit under test, KiB/s.")
    parser.add_argument("--seconds", type=int, default=4, help="Transfer length per check.")
    parser.add_argument("--warmup-mib", type=int, default=0,
                        help="Bytes excluded before timing. Clients that predate bandwidth limits are "
                             "only held back by the server delaying flow-control acks, so the first "
                             "4 MiB window per session passes at full speed; use 5 for them.")
    parser.add_argument("--password", default="bandwidth1")
    parser.add_argument("--startup-timeout", type=float, default=30)
    parser.add_argument("--keep-temp", action="store_true", help="Keep temporary logs and database.")
    args = parser.parse_args()
    try:
        run(args)
    except Exception as exc:
        print(f"bandwidth limit test failed: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
