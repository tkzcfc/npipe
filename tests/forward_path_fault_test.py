#!/usr/bin/env python3
"""
Forward path fault-injection test for npipe.

Each np_client reaches np_server through a local TCP relay, so the test can
cut one forward connection while a proxied TCP stream is active. After the cut
the stream must terminate on both ends, and the bytes delivered before that
must be a contiguous prefix of what was sent: a session may lose its tail but
must never skip bytes and continue on another path.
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
from typing import Dict, List, Optional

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
    _write_server_config,
)

WORDS_PER_CHUNK = 4096  # 16 KiB per send
CUT_DEADLINE_SECS = 10.0


# ─── TCP relay ────────────────────────────────────────────────────────────────

class RelayConnection:
    """One client connection piped to the server; counts bytes in both directions."""

    def __init__(self, index: int, downstream: socket.socket, upstream: socket.socket):
        self.index = index
        self.downstream = downstream
        self.upstream = upstream
        self.bytes = 0
        self.closed = threading.Event()
        self._lock = threading.Lock()

    def start(self) -> None:
        for source, target in ((self.downstream, self.upstream), (self.upstream, self.downstream)):
            threading.Thread(target=self._pump, args=(source, target), daemon=True).start()

    def _pump(self, source: socket.socket, target: socket.socket) -> None:
        try:
            while data := source.recv(65536):
                target.sendall(data)
                with self._lock:
                    self.bytes += len(data)
        except OSError:
            pass
        self.cut()

    def byte_count(self) -> int:
        with self._lock:
            return self.bytes

    def cut(self) -> None:
        """Drop the connection; bytes still buffered in the relay are lost."""
        if self.closed.is_set():
            return
        self.closed.set()
        for sock in (self.downstream, self.upstream):
            try:
                sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            sock.close()


class Relay:
    def __init__(self, upstream_port: int):
        self.upstream_port = upstream_port
        self.listener = socket.create_server(("127.0.0.1", 0))
        self.port = self.listener.getsockname()[1]
        self.connections: List[RelayConnection] = []
        self._lock = threading.Lock()
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self) -> None:
        while True:
            try:
                downstream, _ = self.listener.accept()
            except OSError:
                return
            try:
                upstream = socket.create_connection(("127.0.0.1", self.upstream_port), timeout=5)
                upstream.settimeout(None)
            except OSError:
                downstream.close()
                continue
            with self._lock:
                connection = RelayConnection(len(self.connections), downstream, upstream)
                self.connections.append(connection)
            connection.start()

    def live_forward_connections(self) -> List[RelayConnection]:
        # 客户端先建立控制连接，之后的都是转发连接。
        with self._lock:
            return [c for c in self.connections[1:] if not c.closed.is_set()]

    def close(self) -> None:
        self.listener.close()
        with self._lock:
            connections = list(self.connections)
        for connection in connections:
            connection.cut()


# ─── Echo target and sequenced stream ─────────────────────────────────────────

class TrackingEchoHandler(socketserver.BaseRequestHandler):
    """Echo server that records when each target-side connection ends.

    Connections are keyed by the first u32 they receive, which identifies the
    sequenced stream of a round.
    """

    closed_at: Dict[int, float] = {}

    def handle(self) -> None:
        first = b""
        try:
            while data := self.request.recv(65536):
                if len(first) < 4:
                    first += data[: 4 - len(first)]
                self.request.sendall(data)
        except OSError:
            pass
        if len(first) == 4:
            TrackingEchoHandler.closed_at[struct.unpack(">I", first)[0]] = time.monotonic()


class SequencedStream:
    """Sends consecutive big-endian u32 counters and verifies the echoed bytes."""

    def __init__(self, port: int, base: int, pace: float = 0.005):
        self.base = base
        self.pace = pace
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=10)
        self.sock.settimeout(None)
        self.received_bytes = 0
        self.error: Optional[str] = None
        self.ended_at: Optional[float] = None
        self.stop = threading.Event()
        self._sender = threading.Thread(target=self._send, daemon=True)
        self._receiver = threading.Thread(target=self._receive, daemon=True)
        self._sender.start()
        self._receiver.start()

    def _send(self) -> None:
        counter = self.base
        try:
            while not self.stop.is_set():
                chunk = struct.pack(f">{WORDS_PER_CHUNK}I", *range(counter, counter + WORDS_PER_CHUNK))
                self.sock.sendall(chunk)
                counter += WORDS_PER_CHUNK
                if self.pace:
                    time.sleep(self.pace)
        except OSError:
            pass

    def _receive(self) -> None:
        expected = self.base
        pending = b""
        try:
            while data := self.sock.recv(65536):
                self.received_bytes += len(data)
                pending += data
                whole = len(pending) // 4 * 4
                for (value,) in struct.iter_unpack(">I", pending[:whole]):
                    if value != expected:
                        self.error = f"stream skipped bytes: expected counter {expected}, got {value}"
                        return
                    expected += 1
                pending = pending[whole:]
        except OSError:
            pass
        finally:
            self.ended_at = time.monotonic()
            self.stop.set()

    def wait_received(self, amount: int, timeout: float) -> None:
        deadline = time.monotonic() + timeout
        while self.received_bytes < amount:
            if self.ended_at is not None or time.monotonic() > deadline:
                raise RuntimeError(f"stream echoed only {self.received_bytes} bytes before the cut")
            time.sleep(0.05)

    def wait_ended(self, timeout: float) -> bool:
        self._receiver.join(timeout)
        return self.ended_at is not None

    def close(self) -> None:
        self.stop.set()
        self.sock.close()


def _echo_once(port: int) -> None:
    payload = bytes(range(256)) * 256
    with socket.create_connection(("127.0.0.1", port), timeout=10) as sock:
        sock.sendall(payload)
        received = bytearray()
        while len(received) < len(payload):
            chunk = sock.recv(65536)
            if not chunk:
                raise RuntimeError("tunnel closed during the recovery exchange")
            received.extend(chunk)
    if received != payload:
        raise RuntimeError("recovery exchange payload mismatch")


def _carrier(relay: Relay, sample_secs: float = 1.0) -> RelayConnection:
    """The forward connection that moved the most bytes while the stream ran."""
    before = {c.index: c.byte_count() for c in relay.live_forward_connections()}
    time.sleep(sample_secs)
    deltas = [(c.byte_count() - before.get(c.index, 0), c) for c in relay.live_forward_connections()]
    if not deltas:
        raise RuntimeError("client has no live forward connection")
    delta, connection = max(deltas, key=lambda item: item[0])
    if delta < 64 * 1024:
        raise RuntimeError(f"no forward connection carried the stream (max {delta} bytes)")
    return connection


SERVER_TERMINATION_LOG = "terminate proxy session"


def _run_round(side: str, relay: Relay, inlet_port: int, round_index: int, server_log: Path,
               bulk: bool = False) -> None:
    terminations_before = _read_text(server_log).count(SERVER_TERMINATION_LOG)
    base = round_index << 24  # 每轮的计数起点不同，用来在目标端认出这条连接
    stream = SequencedStream(inlet_port, base, pace=0 if bulk else 0.005)
    try:
        stream.wait_received(256 * 1024, timeout=10)
        carrier = _carrier(relay)
        cut_at = time.monotonic()
        carrier.cut()

        if not stream.wait_ended(CUT_DEADLINE_SECS):
            raise RuntimeError(f"{side} cut: user connection still open {CUT_DEADLINE_SECS}s after the cut")
        if stream.error:
            raise RuntimeError(f"{side} cut: {stream.error}")

        deadline = cut_at + CUT_DEADLINE_SECS
        while base not in TrackingEchoHandler.closed_at and time.monotonic() < deadline:
            time.sleep(0.05)
        if base not in TrackingEchoHandler.closed_at:
            raise RuntimeError(f"{side} cut: target connection still open {CUT_DEADLINE_SECS}s after the cut")
        target_closed = TrackingEchoHandler.closed_at[base] - cut_at

        # 服务端必须自己终止断开路径上的会话，而不是把它迁到别的转发连接。
        while (_read_text(server_log).count(SERVER_TERMINATION_LOG) <= terminations_before
               and time.monotonic() < deadline):
            time.sleep(0.05)
        if _read_text(server_log).count(SERVER_TERMINATION_LOG) <= terminations_before:
            raise RuntimeError(f"{side} cut: server did not terminate the sessions of the closed path")
        print(f"  round {round_index} ({side}): cut connection #{carrier.index} after "
              f"{stream.received_bytes} echoed bytes; user side closed in "
              f"{stream.ended_at - cut_at:.2f}s, target side in {target_closed:.2f}s")
    finally:
        stream.close()

    # 路径池应能恢复，新会话照常可用。
    _echo_once(inlet_port)


def run_test(args: argparse.Namespace) -> None:
    server_bin = _binary_path("np_server", args.server_bin)
    client_bin = _binary_path("np_client", args.client_bin)
    _ensure_binary(server_bin, "np_server", args.build)
    _ensure_binary(client_bin, "np_client", args.build)

    server_port, web_port = _free_port(), _free_port()
    temp_root = Path(tempfile.mkdtemp(prefix="npipe-forward-fault-"))
    server_log = temp_root / "server.log"
    log_dir = temp_root / "logs"
    log_dir.mkdir()
    _write_server_config(temp_root / "server.json", temp_root / "fault.db", server_port, web_port,
                         log_dir, args.max_connections, 60, args.transport)

    keep_logs = [args.keep_temp]

    def remove_temp() -> None:
        if keep_logs[0]:
            print(f"  logs kept in {temp_root}", file=sys.stderr)
        else:
            shutil.rmtree(temp_root, ignore_errors=True)

    with ExitStack() as stack:
        stack.callback(remove_temp)
        server = _start_server(server_bin, temp_root / "server.json", server_log)
        stack.callback(_stop_process, server)
        api = AdminAPI(base_url=f"http://127.0.0.1:{web_port}", username="smoke_admin",
                       password="smoke_pass")
        _wait_for_admin(api, args.startup_timeout)

        users = {"inlet": "fault_inlet", "outlet": "fault_outlet"}
        players = {}
        for side, user in users.items():
            result = api.add_player(user, args.password)
            if result.get("code") != 0:
                raise RuntimeError(f"add_player failed: {result}")
            players[side] = api.find_player_by_username(user)

        echo = socketserver.ThreadingTCPServer(("127.0.0.1", 0), TrackingEchoHandler)
        echo.daemon_threads = True
        threading.Thread(target=echo.serve_forever, daemon=True).start()
        stack.callback(echo.server_close)
        stack.callback(echo.shutdown)

        inlet_port = _free_port()
        result = api.add_tunnel(source=f"127.0.0.1:{inlet_port}",
                                endpoint=f"127.0.0.1:{echo.server_address[1]}", tunnel_type=0,
                                sender=players["outlet"]["id"], receiver=players["inlet"]["id"],
                                description="forward-path-fault")
        if result.get("code") != 0:
            raise RuntimeError(f"add_tunnel failed: {result}")

        relays, client_logs, clients = {}, {}, []
        for side, user in users.items():
            relay = Relay(server_port)
            stack.callback(relay.close)
            relays[side] = relay
            client_logs[side] = temp_root / f"{side}-client.log"
            output = stack.enter_context(client_logs[side].open("w", encoding="utf-8"))
            client = subprocess.Popen([
                str(client_bin), "run", "--server", f"{args.transport}://127.0.0.1:{relay.port}",
                "--username", user, "--password", args.password,
                "--transport-max-connections", str(args.max_connections),
                "--transport-min-connections", str(args.min_connections),
                "--transport-idle-timeout-secs", "60",
                "--log-level", "debug", "--base-log-level", "error",
                "--log-dir", str(temp_root / f"{side}-logs"),
            ], cwd=ROOT_DIR, stdout=output, stderr=subprocess.STDOUT, text=True)
            clients.append(client)
            stack.callback(_stop_process, client)
            if not _wait_for_log(client_logs[side], "warm-up complete", args.startup_timeout):
                raise RuntimeError(f"{side} client did not finish forward path warm-up")
        _wait_for_inlet(inlet_port, args.startup_timeout)

        try:
            round_index = 0
            for _ in range(args.rounds):
                for side in args.sides:
                    round_index += 1
                    _run_round(side, relays[side], inlet_port, round_index, server_log, args.bulk)
                    if any(client.poll() is not None for client in clients):
                        raise RuntimeError("a client exited unexpectedly")
        except Exception:
            keep_logs[0] = True
            raise

        terminated = _read_text(server_log).count(SERVER_TERMINATION_LOG)
        print("forward path fault test passed")
        print(f"  transport={args.transport}, bulk={args.bulk}, rounds={round_index}, "
              f"server-terminated sessions={terminated}")


def main() -> int:
    parser = argparse.ArgumentParser(description="Cut forward connections under load.")
    parser.add_argument("--server-bin", help="Path to np_server binary.")
    parser.add_argument("--client-bin", help="Path to np_client binary.")
    parser.add_argument("--build", action="store_true", help="Build missing debug binaries.")
    parser.add_argument("--transport", choices=["tcp", "ws"], default="tcp",
                        help="Only TCP-based transports can pass through the relay.")
    parser.add_argument("--max-connections", type=int, default=4)
    parser.add_argument("--min-connections", type=int, default=2)
    parser.add_argument("--rounds", type=int, default=3, help="Cuts per side.")
    parser.add_argument("--sides", nargs="+", choices=["inlet", "outlet"],
                        default=["inlet", "outlet"], help="Which client's forward path to cut.")
    parser.add_argument("--bulk", action="store_true",
                        help="Send without pacing so the inlet's flow-control window is full at the cut.")
    parser.add_argument("--password", default="faultpass1")
    parser.add_argument("--startup-timeout", type=float, default=20)
    parser.add_argument("--keep-temp", action="store_true", help="Keep temporary logs and database.")
    args = parser.parse_args()
    if args.max_connections < 2:
        parser.error("--max-connections must be at least 2 so another path exists after a cut")

    try:
        run_test(args)
        return 0
    except Exception as exc:
        print(f"forward path fault test failed: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
