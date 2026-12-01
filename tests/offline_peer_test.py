#!/usr/bin/env python3
"""
Offline peer regression test for npipe.

Opens idle proxied TCP connections between two clients, kicks one client
offline through the Admin API, and requires the other end of every session to
close: kicking the inlet client must close the outlet's target connections,
and kicking the outlet client must close the users' inlet connections. Idle
connections carry no traffic, so only the server can tell the other end.
After the kicked client logs in again, new connections must work.
"""

import argparse
from contextlib import ExitStack
import shutil
import socket
import socketserver
import struct
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import Dict, List

from admin_api import AdminAPI
from transport_smoke import (
    ROOT_DIR,
    _binary_path,
    _ensure_binary,
    _free_port,
    _read_text,
    _start_server,
    _stop_process,
    _wait_for_admin,
    _wait_for_inlet,
    _wait_for_log,
    _write_certificate,
    _write_server_config,
)

CLOSE_DEADLINE_SECS = 5.0
SESSIONS_PER_ROUND = 3
STALL_FLAG = 1 << 31  # 首个 u32 带这个标记时，目标端读完标记后不再读取


class MarkedEchoHandler(socketserver.BaseRequestHandler):
    """Echo server that records when each connection, keyed by its first u32, closes."""

    closed_at: Dict[int, float] = {}

    def handle(self) -> None:
        first = b""
        try:
            first = self.request.recv(4, socket.MSG_WAITALL)
            if len(first) == 4 and struct.unpack(">I", first)[0] & STALL_FLAG:
                time.sleep(CLOSE_DEADLINE_SECS * 4)  # 不读数据，让入口端流控窗口填满
                return
            self.request.sendall(first)
            while data := self.request.recv(65536):
                if len(first) < 4:
                    first += data[: 4 - len(first)]
                self.request.sendall(data)
        except OSError:
            pass
        if len(first) == 4:
            MarkedEchoHandler.closed_at[struct.unpack(">I", first)[0]] = time.monotonic()


def _open_idle(port: int, marker: int) -> socket.socket:
    """Open a proxied connection, prove one echo round trip, then leave it idle."""
    sock = socket.create_connection(("127.0.0.1", port), timeout=10)
    payload = struct.pack(">I", marker) + b"idle-session"
    sock.sendall(payload)
    received = b""
    while len(received) < len(payload):
        chunk = sock.recv(len(payload) - len(received))
        if not chunk:
            raise RuntimeError(f"session {marker} closed before its first echo")
        received += chunk
    if received != payload:
        raise RuntimeError(f"session {marker} echo mismatch")
    return sock


def _open_stalled(port: int, marker: int) -> socket.socket:
    """Open a session whose target stops reading, and push data until the inlet stops accepting it.

    The inlet's reader is then blocked on flow control (the outlet never acknowledges more data),
    which is the state a disconnect from the outlet side must still get through.
    """
    sock = socket.create_connection(("127.0.0.1", port), timeout=10)
    sock.sendall(struct.pack(">I", marker | STALL_FLAG))
    sock.settimeout(1.0)
    chunk, sent = b"\0" * 65536, 0
    try:
        while sent < 256 * 1024 * 1024:
            sent += sock.send(chunk)
    except socket.timeout:
        pass
    if sent < 4 * 1024 * 1024:
        raise RuntimeError(f"stalled session {marker} accepted only {sent} bytes")
    return sock


def _user_side_closed(sock: socket.socket, deadline: float) -> bool:
    while time.monotonic() < deadline:
        sock.settimeout(max(0.05, deadline - time.monotonic()))
        try:
            if sock.recv(65536) == b"":
                return True
        except socket.timeout:
            return False
        except OSError:
            return True
    return False


def _wait_for_relogin(log: Path, logins_before: int, timeout: float) -> None:
    deadline = time.monotonic() + timeout
    while _read_text(log).count("login successful") <= logins_before:
        if time.monotonic() > deadline:
            raise RuntimeError(f"{log.name}: client did not log in again after the kick")
        time.sleep(0.2)


def _run_round(kicked: str, api: AdminAPI, players: Dict[str, dict], inlet_port: int,
               client_logs: Dict[str, Path], round_index: int, startup_timeout: float) -> None:
    markers = [round_index * 100 + i for i in range(SESSIONS_PER_ROUND)]
    sockets = [_open_idle(inlet_port, marker) for marker in markers]
    if kicked == "outlet":
        sockets.append(_open_stalled(inlet_port, round_index * 100 + 50))
    try:
        logins_before = _read_text(client_logs[kicked]).count("login successful")
        kicked_at = time.monotonic()
        result = api._post("/api/kick_player", {"id": players[kicked]["id"]})
        if result.get("code") != 0:
            raise RuntimeError(f"kick_player failed: {result}")
        deadline = kicked_at + CLOSE_DEADLINE_SECS

        if kicked == "inlet":
            # 入口端离线：出口端到目标的连接只能靠服务端通知关闭。
            while (any(m not in MarkedEchoHandler.closed_at for m in markers)
                   and time.monotonic() < deadline):
                time.sleep(0.05)
            open_markers = [m for m in markers if m not in MarkedEchoHandler.closed_at]
            if open_markers:
                raise RuntimeError(f"inlet kicked: {len(open_markers)} target connections still "
                                   f"open {CLOSE_DEADLINE_SECS}s later")
            slowest = max(MarkedEchoHandler.closed_at[m] for m in markers) - kicked_at
            closed_side = "target"
        else:
            # 出口端离线：入口端的用户连接只能靠服务端通知关闭。
            # 最后一条会话的目标不读数据，入口端读取在等流控许可，断开也必须送达。
            open_count = sum(not _user_side_closed(sock, deadline) for sock in sockets)
            if open_count:
                raise RuntimeError(f"outlet kicked: {open_count} user connections still open "
                                   f"{CLOSE_DEADLINE_SECS}s later")
            slowest = time.monotonic() - kicked_at
            closed_side = "user"
        print(f"  round {round_index}: kicked {kicked}; {len(sockets)} {closed_side}-side "
              f"connections closed within {slowest:.2f}s")
    finally:
        for sock in sockets:
            sock.close()

    _wait_for_relogin(client_logs[kicked], logins_before, startup_timeout)
    _wait_for_inlet(inlet_port, startup_timeout)
    _open_idle(inlet_port, round_index * 100 + 99).close()


def run_transport(args: argparse.Namespace, transport: str) -> None:
    server_bin = _binary_path("np_server", args.server_bin)
    client_bin = _binary_path("np_client", args.client_bin)
    _ensure_binary(server_bin, "np_server", args.build)
    _ensure_binary(client_bin, "np_client", args.build)

    tls = transport == "quic"
    server_port, web_port = _free_port(), _free_port()
    temp_root = Path(tempfile.mkdtemp(prefix=f"npipe-offline-{transport}-"))
    server_log = temp_root / "server.log"
    log_dir = temp_root / "logs"
    log_dir.mkdir()
    _write_server_config(temp_root / "server.json", temp_root / "offline.db", server_port, web_port,
                         log_dir, args.max_connections, 60, transport, tls)
    keep_logs = [args.keep_temp]

    def remove_temp() -> None:
        if keep_logs[0]:
            print(f"  logs kept in {temp_root}", file=sys.stderr)
        else:
            shutil.rmtree(temp_root, ignore_errors=True)

    with ExitStack() as stack:
        stack.callback(remove_temp)
        if tls:
            _write_certificate(temp_root)
        server = _start_server(server_bin, temp_root / "server.json", server_log)
        stack.callback(_stop_process, server)
        api = AdminAPI(base_url=f"http://127.0.0.1:{web_port}", username="smoke_admin",
                       password="smoke_pass")
        _wait_for_admin(api, args.startup_timeout)

        users = {"inlet": "offline_inlet", "outlet": "offline_outlet"}
        players = {}
        for side, user in users.items():
            result = api.add_player(user, args.password)
            if result.get("code") != 0:
                raise RuntimeError(f"add_player failed: {result}")
            players[side] = api.find_player_by_username(user)

        echo = socketserver.ThreadingTCPServer(("127.0.0.1", 0), MarkedEchoHandler)
        echo.daemon_threads = True
        threading.Thread(target=echo.serve_forever, daemon=True).start()
        stack.callback(echo.server_close)
        stack.callback(echo.shutdown)

        inlet_port = _free_port()
        result = api.add_tunnel(source=f"127.0.0.1:{inlet_port}",
                                endpoint=f"127.0.0.1:{echo.server_address[1]}", tunnel_type=0,
                                sender=players["outlet"]["id"], receiver=players["inlet"]["id"],
                                description="offline-peer")
        if result.get("code") != 0:
            raise RuntimeError(f"add_tunnel failed: {result}")

        client_logs: Dict[str, Path] = {}
        clients: List[subprocess.Popen] = []
        for side, user in users.items():
            client_logs[side] = temp_root / f"{side}-client.log"
            output = stack.enter_context(client_logs[side].open("w", encoding="utf-8"))
            cmd = [
                str(client_bin), "run", "--server", f"{transport}://127.0.0.1:{server_port}",
                "--username", user, "--password", args.password,
                "--transport-max-connections", str(args.max_connections),
                "--transport-min-connections", str(min(args.max_connections, 2)),
                "--transport-idle-timeout-secs", "60",
                "--log-level", "debug", "--base-log-level", "error",
                "--log-dir", str(temp_root / f"{side}-logs"),
            ]
            if tls:
                cmd += ["--enable-tls", "--ca-cert", str(temp_root / "root-ca.pem"),
                        "--tls-server-name", "localhost"]
            client = subprocess.Popen(cmd, cwd=ROOT_DIR, stdout=output, stderr=subprocess.STDOUT,
                                      text=True)
            clients.append(client)
            stack.callback(_stop_process, client)
            if not _wait_for_log(client_logs[side], "login successful", args.startup_timeout):
                raise RuntimeError(f"{side} client did not log in")
        _wait_for_inlet(inlet_port, args.startup_timeout)

        try:
            round_index = 0
            for _ in range(args.rounds):
                for kicked in args.kick:
                    round_index += 1
                    _run_round(kicked, api, players, inlet_port, client_logs, round_index,
                               args.startup_timeout)
                    if any(client.poll() is not None for client in clients):
                        raise RuntimeError("a client exited unexpectedly")
        except Exception:
            keep_logs[0] = True
            raise

        print(f"offline peer test passed: transport={transport}, "
              f"max_connections={args.max_connections}, rounds={round_index}")


def main() -> int:
    parser = argparse.ArgumentParser(description="Kick a client offline and check its peers.")
    parser.add_argument("--server-bin", help="Path to np_server binary.")
    parser.add_argument("--client-bin", help="Path to np_client binary.")
    parser.add_argument("--build", action="store_true", help="Build missing debug binaries.")
    parser.add_argument("--transports", nargs="+", choices=["tcp", "kcp", "ws", "quic"],
                        default=["tcp", "kcp", "ws", "quic"])
    parser.add_argument("--max-connections", type=int, default=4,
                        help="0 keeps every session on the control connection.")
    parser.add_argument("--rounds", type=int, default=2, help="Kicks per side.")
    parser.add_argument("--kick", nargs="+", choices=["inlet", "outlet"],
                        default=["inlet", "outlet"], help="Which client to kick offline.")
    parser.add_argument("--password", default="offlinepass1")
    parser.add_argument("--startup-timeout", type=float, default=30)
    parser.add_argument("--keep-temp", action="store_true", help="Keep temporary logs and database.")
    args = parser.parse_args()

    for transport in args.transports:
        try:
            run_transport(args, transport)
        except Exception as exc:
            print(f"offline peer test failed ({transport}): {exc}", file=sys.stderr)
            return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
