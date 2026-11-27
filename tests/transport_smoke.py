#!/usr/bin/env python3
"""
Transport smoke test for npipe.

This script starts np_server with a temporary SQLite database, creates test
players and two tunnels through the Admin API, then verifies negotiation and
bidirectional payload delivery between two independent np_client processes.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import json
import os
import shutil
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import Optional

import requests

from admin_api import AdminAPI


ROOT_DIR = Path(__file__).resolve().parents[1]


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def _wait_for_admin(api: AdminAPI, timeout: float) -> None:
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            response = api._session.post(
                f"{api.base_url}/api/login",
                json={"username": api.username, "password": api.password},
                timeout=1,
            )
            data = response.json()
            if data.get("code") == 0:
                api._logged_in = True
                return
        except (requests.RequestException, ValueError):
            pass
        time.sleep(0.25)
    raise RuntimeError("admin API did not become ready")


def _read_text(path: Path) -> str:
    if not path.exists():
        return ""
    return path.read_text(encoding="utf-8", errors="replace")


def _binary_path(default_name: str, override: Optional[str]) -> Path:
    if override:
        return Path(override)

    exe = ".exe" if os.name == "nt" else ""
    return ROOT_DIR / "target" / "debug" / f"{default_name}{exe}"


def _ensure_binary(path: Path, package: str, build: bool) -> None:
    if path.exists():
        return
    if not build:
        raise RuntimeError(f"{path} does not exist; run cargo build or pass --build")
    subprocess.run(
        ["cargo", "build", "-p", package],
        cwd=ROOT_DIR,
        check=True,
    )


def _write_server_config(
    path: Path,
    db_path: Path,
    tcp_port: int,
    web_port: int,
    log_dir: Path,
    max_connections: int,
    idle_timeout_secs: int,
    transport: str = "tcp",
    tls: bool = False,
) -> None:
    config = {
        "database_url": f"sqlite://{db_path.as_posix()}?mode=rwc",
        "listen_addr": f"{transport}://127.0.0.1:{tcp_port}",
        "illegal_traffic_forward": "",
        "illegal_traffic_forward_rules": [],
        "enable_tls": tls,
        "tls_cert": str(path.parent / "cert.pem"),
        "tls_key": str(path.parent / "server.key.pem"),
        "web_base_dir": "./dist",
        "web_addr": f"127.0.0.1:{web_port}",
        "web_enable_tls": False,
        "web_tls_cert": "",
        "web_tls_key": "",
        "web_tls_auto_self_signed": False,
        "web_cookie_secure": False,
        "web_username": "smoke_admin",
        "web_password": "smoke_pass",
        "transport_max_connections_per_player": max_connections,
        "transport_idle_timeout_secs": idle_timeout_secs,
        "transport_token_ttl_secs": 30,
        "quiet": False,
        "log_dir": log_dir.as_posix(),
    }
    path.write_text(json.dumps(config, ensure_ascii=False, indent=2), encoding="utf-8")


def _start_server(server_bin: Path, config_path: Path, log_path: Path) -> subprocess.Popen:
    log_file = log_path.open("w", encoding="utf-8")
    return subprocess.Popen(
        [str(server_bin), "--log-level", "debug", "-c", str(config_path)],
        cwd=ROOT_DIR,
        stdout=log_file,
        stderr=subprocess.STDOUT,
        text=True,
    )


def _stop_process(process: subprocess.Popen, timeout: float = 5) -> None:
    if process.poll() is not None:
        return
    process.terminate()
    try:
        process.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=timeout)


def _wait_for_log(path: Path, needle: str, timeout: float) -> bool:
    deadline = time.time() + timeout
    while time.time() < deadline:
        if needle in _read_text(path):
            return True
        time.sleep(0.25)
    return False


class EchoHandler(socketserver.BaseRequestHandler):
    def handle(self) -> None:
        self.request.settimeout(10)
        while data := self.request.recv(65536):
            self.request.sendall(data)


def _exchange(port: int, sequence: int) -> int:
    with socket.create_connection(("127.0.0.1", port), timeout=10) as connection:
        total = 0
        for _ in range(16):
            payload = sequence.to_bytes(4, "big") + os.urandom(65532)
            connection.sendall(payload)
            received = bytearray()
            while len(received) < len(payload):
                chunk = connection.recv(len(payload) - len(received))
                if not chunk:
                    raise RuntimeError("proxy stream ended before the complete response")
                received.extend(chunk)
            if received != payload:
                raise RuntimeError("proxy payload mismatch")
            total += len(payload)
        return total


def _wait_for_inlet(port: int, timeout: float) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.25):
                return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError(f"inlet {port} did not start")


def _write_certificate(directory: Path) -> None:
    config = directory / "openssl.cnf"
    config.write_text("""[req]
distinguished_name=dn
prompt=no
[dn]
CN=localhost
[ca]
basicConstraints=critical,CA:TRUE
keyUsage=critical,keyCertSign,cRLSign
subjectKeyIdentifier=hash
[server]
basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectAltName=DNS:localhost,IP:127.0.0.1
""", encoding="utf-8")
    subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
        "-days", "1", "-config", str(config), "-extensions", "ca",
        "-subj", "/CN=npipe smoke CA", "-out", str(directory / "root-ca.pem"),
        "-keyout", str(directory / "root-ca.key.pem")], check=True, capture_output=True)
    subprocess.run(["openssl", "req", "-new", "-newkey", "rsa:2048", "-nodes",
        "-config", str(config), "-subj", "/CN=localhost", "-out", str(directory / "server.csr"),
        "-keyout", str(directory / "server.key.pem")], check=True, capture_output=True)
    subprocess.run(["openssl", "x509", "-req", "-in", str(directory / "server.csr"),
        "-CA", str(directory / "root-ca.pem"), "-CAkey", str(directory / "root-ca.key.pem"),
        "-CAcreateserial", "-days", "1", "-extfile", str(config), "-extensions", "server",
        "-out", str(directory / "cert.pem")], check=True, capture_output=True)


def run_smoke(args: argparse.Namespace) -> None:
    server_bin = _binary_path("np_server", args.server_bin)
    client_bin = _binary_path("np_client", args.client_bin)
    _ensure_binary(server_bin, "np_server", args.build)
    _ensure_binary(client_bin, "np_client", args.build)

    tcp_port = args.tcp_port or _free_port()
    web_port = args.web_port or _free_port()
    temp_root = Path(args.temp_dir) if args.temp_dir else Path(tempfile.mkdtemp(prefix="npipe-transport-smoke-"))
    temp_root.mkdir(parents=True, exist_ok=True)
    tls = args.tls or args.transport == "quic"

    db_path = temp_root / "smoke.db"
    config_path = temp_root / "server.json"
    server_log = temp_root / "server.log"
    client_log = temp_root / "client.log"
    server_runtime_log_dir = temp_root / "logs"
    server_runtime_log_dir.mkdir(parents=True, exist_ok=True)

    _write_server_config(
        config_path,
        db_path,
        tcp_port,
        web_port,
        server_runtime_log_dir,
        args.max_connections,
        args.idle_timeout_secs,
        args.transport,
        tls,
    )

    with ExitStack() as stack:
        if not args.keep_temp and args.temp_dir is None:
            stack.callback(shutil.rmtree, temp_root, ignore_errors=True)
        if tls:
            _write_certificate(temp_root)
        server = _start_server(server_bin, config_path, server_log)
        stack.callback(_stop_process, server)
        api = AdminAPI(
            base_url=f"http://127.0.0.1:{web_port}",
            username="smoke_admin",
            password="smoke_pass",
        )
        _wait_for_admin(api, args.startup_timeout)

        users = [args.username, f"{args.username}_out"]
        players = []
        for user in users:
            player = api.find_player_by_username(user)
            if player is None:
                result = api.add_player(user, args.password)
                if result.get("code") != 0:
                    raise RuntimeError(f"add_player failed: {result}")
                player = api.find_player_by_username(user)
            if player is None:
                raise RuntimeError(f"missing player after creation: {user}")
            players.append(player)

        echo = socketserver.ThreadingTCPServer(("127.0.0.1", 0), EchoHandler)
        echo.daemon_threads = True
        stack.callback(echo.server_close)
        threading.Thread(target=echo.serve_forever, daemon=True).start()
        stack.callback(echo.shutdown)
        inlet_ports = [_free_port()]
        while len(inlet_ports) < 2:
            port = _free_port()
            if port not in inlet_ports:
                inlet_ports.append(port)
        for index, port in enumerate(inlet_ports):
            result = api.add_tunnel(source=f"127.0.0.1:{port}",
                endpoint=f"127.0.0.1:{echo.server_address[1]}", tunnel_type=0,
                sender=players[1]["id"], receiver=players[0]["id"],
                description=f"transport-smoke-{index}")
            if result.get("code") != 0:
                raise RuntimeError(f"add_tunnel failed: {result}")

        base_cmd = [
            str(client_bin),
            "run",
            "--server",
            f"{args.transport}://127.0.0.1:{tcp_port}",
            "--password",
            args.password,
            "--transport-max-connections",
            str(args.max_connections),
            "--transport-min-connections",
            str(args.min_connections),
            "--transport-idle-timeout-secs",
            str(args.idle_timeout_secs),
            "--log-level",
            "debug",
            "--base-log-level",
            "error",
        ]
        if tls:
            base_cmd += ["--enable-tls", "--ca-cert", str(temp_root / "root-ca.pem"),
                "--tls-server-name", "localhost"]
        clients, client_logs = [], []
        for index, user in enumerate(users):
            log = client_log if index == 0 else temp_root / "outlet-client.log"
            client_logs.append(log)
            output = stack.enter_context(log.open("w", encoding="utf-8"))
            cmd = base_cmd + ["--username", user, "--log-dir", str(temp_root / f"client-{index}-logs")]
            client = subprocess.Popen(cmd, cwd=ROOT_DIR, stdout=output, stderr=subprocess.STDOUT, text=True)
            clients.append(client)
            stack.callback(_stop_process, client)
            if not _wait_for_log(log, "login successful", args.startup_timeout):
                raise RuntimeError("client did not report successful login")

            player = api.find_player_by_username(user)
            if player is None:
                raise RuntimeError("player_list did not include smoke user")
            if player.get("connection_protocol") != args.transport:
                raise RuntimeError(
                    "player_list reported unexpected connection protocol: "
                    f"{player.get('connection_protocol')!r}"
                )

        for port in inlet_ports:
            _wait_for_inlet(port, args.startup_timeout)
        with ThreadPoolExecutor(max_workers=4) as executor:
            jobs = [executor.submit(_exchange, inlet_ports[i % 2], i) for i in range(4)]
            transferred = sum(job.result() for job in jobs)
        time.sleep(args.client_run_secs)
        if any(client.poll() is not None for client in clients):
            raise RuntimeError("client exited unexpectedly")
        # 再次传输，验证空闲回收/心跳之后仍可使用转发池。
        transferred += _exchange(inlet_ports[0], 99)

        combined_logs = "\n".join([_read_text(server_log)] + [_read_text(log) for log in client_logs])
        expected = f"negotiated_max_connections:{args.max_connections}"
        if expected not in combined_logs:
            raise RuntimeError(f"missing server negotiation log: {expected}")
        expected_min = min(args.min_connections, args.max_connections)
        expected = (
            f"max_forward_paths={args.max_connections}, "
            f"min_forward_paths={expected_min}"
        )
        for log in client_logs:
            if expected not in _read_text(log):
                raise RuntimeError(f"missing client negotiation log in {log.name}: {expected}")
        if args.max_connections and "transport bind successful" not in combined_logs:
            raise RuntimeError("no forwarding path was bound")

        print("transport smoke passed")
        print(f"  transport={args.transport}, tls={tls}, payload_bytes={transferred}")
        print(f"  tcp_port={tcp_port}")
        print(f"  web_port={web_port}")
        if args.keep_temp or args.temp_dir is not None:
            print(f"  temp_dir={temp_root}")


def main() -> int:
    parser = argparse.ArgumentParser(description="Run npipe transport smoke test.")
    parser.add_argument("--server-bin", help="Path to np_server binary.")
    parser.add_argument("--client-bin", help="Path to np_client binary.")
    parser.add_argument("--build", action="store_true", help="Build missing debug binaries.")
    parser.add_argument("--tcp-port", type=int, help="TCP listen port. Defaults to a free port.")
    parser.add_argument("--web-port", type=int, help="Web listen port. Defaults to a free port.")
    parser.add_argument("--max-connections", type=int, default=4)
    parser.add_argument("--min-connections", type=int, default=2)
    parser.add_argument("--transport", choices=["tcp", "kcp", "ws", "quic"], default="tcp")
    parser.add_argument("--tls", action="store_true", help="Enable TLS; always enabled for QUIC.")
    parser.add_argument("--idle-timeout-secs", type=int, default=2)
    parser.add_argument("--startup-timeout", type=float, default=15)
    parser.add_argument("--client-run-secs", type=float, default=13,
        help="Idle wait before the final exchange; defaults to 13s to cover both cleanup loops.")
    parser.add_argument("--username", default="smoke_user")
    parser.add_argument("--password", default="smokepass1")
    parser.add_argument("--temp-dir", help="Use an explicit temp directory.")
    parser.add_argument("--keep-temp", action="store_true", help="Keep temporary logs and database.")
    args = parser.parse_args()

    try:
        run_smoke(args)
        return 0
    except Exception as exc:
        print(f"transport smoke failed: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
