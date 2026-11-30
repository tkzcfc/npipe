#!/usr/bin/env python3
"""Server lifecycle/security regressions, using loopback and a temporary SQLite DB.

Run after `cargo build -p np_server`: python3 tests/server_hardening_test.py
The small wire codec below deliberately sends packets a normal client cannot emit.
"""

from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import random
import socket
import socketserver
import sqlite3
import struct
import threading
import time
import unittest

import requests

from isolated_web_server import ApiClient, IsolatedServer, free_port


def varint(value):
    result = bytearray()
    while value > 127:
        result.append((value & 127) | 128)
        value >>= 7
    result.append(value)
    return bytes(result)


def protobuf(fields):
    result = bytearray()
    for number, value in fields.items():
        if isinstance(value, str):
            value = value.encode()
        if isinstance(value, bytes):
            result.extend(varint(number * 8 + 2) + varint(len(value)) + value)
        else:
            result.extend(varint(number * 8) + varint(value))
    return bytes(result)


def decode_protobuf(data):
    offset = 0

    def read_varint():
        nonlocal offset
        value = shift = 0
        while True:
            byte = data[offset]
            offset += 1
            value |= (byte & 127) << shift
            if byte < 128:
                return value
            shift += 7

    fields = {}
    while offset < len(data):
        tag = read_varint()
        if tag & 7 == 0:
            value = read_varint()
        elif tag & 7 == 2:
            size = read_varint()
            value = data[offset:offset + size]
            offset += size
        else:
            raise AssertionError(f"unexpected protobuf wire type: {tag & 7}")
        fields[tag >> 3] = value
    return fields


class WireClient:
    def __init__(self, server, username, password):
        self.socket = socket.create_connection(("127.0.0.1", server.tcp_port), timeout=5)
        self.send(1001, {1: "hardening-test", 2: username, 3: password}, serial=-1)
        self.player_id = decode_protobuf(self.receive(1002))[1]

    def close(self):
        self.socket.close()

    def send(self, message_id, fields=None, serial=0):
        payload = struct.pack(">iI", serial, message_id) + protobuf(fields or {})
        self.socket.sendall(b"\x21" + struct.pack(">I", len(payload)) + payload)

    def read_exact(self, size):
        result = bytearray()
        while len(result) < size:
            chunk = self.socket.recv(size - len(result))
            if not chunk:
                raise EOFError("connection closed")
            result.extend(chunk)
        return result

    def receive(self, message_id, timeout=5):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.socket.settimeout(max(0.001, deadline - time.monotonic()))
            header = self.read_exact(5)
            assert header[0] == 33, header
            frame = self.read_exact(struct.unpack(">I", header[1:])[0])
            if struct.unpack(">I", frame[4:8])[0] == message_id:
                return bytes(frame[8:])
        raise TimeoutError(f"message {message_id} not received")


class EchoHandler(socketserver.BaseRequestHandler):
    def handle(self):
        self.request.settimeout(5)
        try:
            while data := self.request.recv(65536):
                self.request.sendall(data)
        except OSError:
            pass


class ServerHardeningTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = IsolatedServer(config_overrides={
            "authentication_timeout_secs": 2,
            "frame_timeout_secs": 1,
            "max_inflight_connections": 8,
        })
        cls.server.start()
        cls.api = ApiClient(cls.server.base_url, cls.server.admin_username, cls.server.admin_password)
        cls.api.login()
        cls.users = [("hardening_a", "secret-a"), ("hardening_b", "secret-b")]
        for username, password in cls.users:
            result = cls.api.post("/api/add_player", {"username": username, "password": password})
            assert result["code"] == 0, result
        players = cls.api.post("/api/player_list", {"page_number": 0, "page_size": 100})["players"]
        cls.ids = {p["username"]: p["id"] for p in players}
        cls.echo = socketserver.ThreadingTCPServer(("127.0.0.1", 0), EchoHandler)
        cls.echo.daemon_threads = True
        cls.echo_thread = threading.Thread(target=cls.echo.serve_forever, daemon=True)
        cls.echo_thread.start()

    @classmethod
    def tearDownClass(cls):
        cls.echo.shutdown()
        cls.echo.server_close()
        cls.echo_thread.join(timeout=5)
        cls.server.stop()

    def setUp(self):
        self.tunnel_ids = []

    def tearDown(self):
        for tunnel_id in self.tunnel_ids:
            self.api.post("/api/remove_tunnel", {"id": tunnel_id})

    def post(self, path, payload):
        result = self.api.post(path, payload)
        self.assertEqual(result.get("code"), 0, result)
        return result

    def tunnel_config(self, description, sender=None, receiver=None, enabled=1):
        return {
            "source": f"127.0.0.1:{free_port()}",
            "endpoint": f"127.0.0.1:{self.echo.server_address[1]}",
            "sender": self.ids[self.users[1][0]] if sender is None else sender,
            "receiver": self.ids[self.users[0][0]] if receiver is None else receiver,
            "tunnel_type": 0, "enabled": enabled, "description": description,
            "username": "", "password": "", "is_compressed": 0,
            "encryption_method": "", "custom_mapping": {},
        }

    def add_tunnel(self, config):
        self.post("/api/add_tunnel", config)
        tunnels = self.api.post("/api/tunnel_list", {"page_number": 0, "page_size": 100})["tunnels"]
        tunnel_id = next(t["id"] for t in tunnels if t["description"] == config["description"])
        self.tunnel_ids.append(tunnel_id)
        return tunnel_id

    def test_concurrent_crud_keeps_database_and_cache_identical(self):
        configs = [self.tunnel_config(f"concurrent-{i}", enabled=0) for i in range(30)]
        ids = [self.add_tunnel(config) for config in configs]
        operations = []
        for i, (tunnel_id, config) in enumerate(zip(ids, configs)):
            if i % 3 == 0:
                operations.append(("/api/remove_tunnel", {"id": tunnel_id}))
            else:
                operations.append(("/api/update_tunnel", {**config, "id": tunnel_id, "description": f"edited-{i}"}))
                operations.append(("/api/update_tunnel_status", {"id": tunnel_id, "enabled": 1}))
        random.Random(19).shuffle(operations)
        cookies = self.api.session.cookies.get_dict()

        def apply(operation):
            path, payload = operation
            response = requests.post(self.server.base_url + path, json=payload, cookies=cookies, timeout=20)
            response.raise_for_status()
            result = response.json()
            self.assertEqual(result.get("code"), 0, (path, payload, result))

        with ThreadPoolExecutor(max_workers=12) as workers:
            list(workers.map(apply, operations))
        self.tunnel_ids = [t for i, t in enumerate(ids) if i % 3 != 0]
        cached = self.api.post("/api/tunnel_list", {"page_number": 0, "page_size": 100})["tunnels"]
        with sqlite3.connect(self.server.temp_root / "test.db") as db:
            stored = db.execute("SELECT id, description, enabled, sender, receiver FROM tunnel").fetchall()
        columns = ("id", "description", "enabled", "sender", "receiver")
        self.assertEqual(sorted(tuple(t[c] for c in columns) for t in cached), sorted(stored))
        self.assertEqual({t["id"] for t in cached}, set(self.tunnel_ids))
        self.assertTrue(all(t["description"].startswith("edited-") for t in cached))

    def test_conflicting_adds_and_concurrent_disable_leave_no_listener(self):
        config = self.tunnel_config("listen-race", sender=0, receiver=0)
        cookies = self.api.session.cookies.get_dict()

        def add(index):
            return requests.post(self.server.base_url + "/api/add_tunnel", cookies=cookies,
                json={**config, "description": f"listen-race-{index}"}, timeout=20).json()

        with ThreadPoolExecutor(max_workers=4) as workers:
            results = list(workers.map(add, range(4)))
        tunnels = self.api.post("/api/tunnel_list", {"page_number": 0, "page_size": 100})["tunnels"]
        self.tunnel_ids = [t["id"] for t in tunnels]
        self.assertEqual(sum(r.get("code") == 0 for r in results), 1, results)
        tunnel_id = self.tunnel_ids[0]

        def toggle(enabled):
            return requests.post(self.server.base_url + "/api/update_tunnel_status", cookies=cookies,
                json={"id": tunnel_id, "enabled": enabled}, timeout=20).json()

        with ThreadPoolExecutor(max_workers=6) as workers:
            results = list(workers.map(toggle, [0, 1] * 6))
        self.assertTrue(all(r.get("code") == 0 for r in results), results)
        self.post("/api/update_tunnel_status", {"id": tunnel_id, "enabled": 0})
        with self.assertRaises(OSError):
            socket.create_connection(("127.0.0.1", int(config["source"].split(":")[1])), timeout=1)

    def test_disabled_tunnel_rejects_both_proxy_directions(self):
        with closing(WireClient(self.server, *self.users[0])) as inlet, closing(WireClient(self.server, *self.users[1])) as outlet:
            config = self.tunnel_config("disabled-relay")
            tunnel_id = self.add_tunnel(config)
            message = {1: tunnel_id, 2: 81, 4: 1, 6: config["endpoint"]}
            inlet.send(150006, message)
            self.assertEqual(decode_protobuf(outlet.receive(150006))[2], 81)
            self.post("/api/update_tunnel_status", {"id": tunnel_id, "enabled": 0})
            inlet.send(150006, message)
            with self.assertRaises(socket.timeout):
                outlet.receive(150006, timeout=0.3)
            outlet.send(150009, {1: tunnel_id, 2: 81, 3: b"forbidden"})
            with self.assertRaises(socket.timeout):
                inlet.receive(150009, timeout=0.3)

    def test_server_outlet_reconfiguration_returns_data_to_new_receiver(self):
        with closing(WireClient(self.server, *self.users[0])) as old, closing(WireClient(self.server, *self.users[1])) as new:
            config = self.tunnel_config("receiver-change", sender=0)
            tunnel_id = self.add_tunnel(config)

            def exchange(client, session_id):
                client.send(150006, {1: tunnel_id, 2: session_id, 4: 1, 6: config["endpoint"]})
                self.assertEqual(decode_protobuf(client.receive(150007)).get(3), 1)
                client.send(150008, {1: tunnel_id, 2: session_id, 3: b"receiver-owned-payload"})
                self.assertEqual(decode_protobuf(client.receive(150009))[3], b"receiver-owned-payload")

            exchange(old, 100)
            self.post("/api/update_tunnel", {**config, "id": tunnel_id, "receiver": new.player_id})
            exchange(new, 101)
            with self.assertRaises(socket.timeout):
                old.receive(150009, timeout=0.3)

    def test_00_connection_deadlines_release_slots(self):
        sockets = []
        try:
            for i in range(8):
                connection = socket.create_connection(("127.0.0.1", self.server.tcp_port), timeout=5)
                connection.settimeout(4)
                if i % 2:
                    connection.sendall(b"\x21\x00")
                sockets.append(connection)
            for connection in sockets:
                self.assertEqual(connection.recv(1), b"")
        finally:
            for connection in sockets:
                connection.close()
        with closing(WireClient(self.server, *self.users[0])) as client:
            client.socket.sendall(b"\x21\x00\x00\x00\x08\x00")
            client.socket.settimeout(3)
            self.assertEqual(client.socket.recv(1), b"")

    def test_malformed_serials_close_and_clear_online_state(self):
        for serial in [0, 1, -(2 ** 31)]:
            with closing(WireClient(self.server, *self.users[0])) as client:
                client.send(2 ** 32 - 1, serial=serial)
                client.socket.settimeout(3)
                self.assertEqual(client.socket.recv(1), b"")
            deadline = time.monotonic() + 3
            while True:
                players = self.api.post("/api/player_list", {"page_number": 0, "page_size": 100})["players"]
                player = next(p for p in players if p["id"] == client.player_id)
                if not player["online"]:
                    break
                if time.monotonic() >= deadline:
                    self.fail("malformed frame left player online after connection closed")
                time.sleep(0.05)

    def test_spoofed_proxy_headers_cannot_reset_login_rate_limit(self):
        for i in range(6):
            response = requests.post(self.server.base_url + "/api/login",
                json={"username": "spoof-target", "password": "wrong"},
                headers={"Forwarded": f"for=198.51.100.{i + 1}", "X-Forwarded-For": f"203.0.113.{i + 1}"}, timeout=5)
            self.assertEqual(response.status_code, 429 if i == 5 else 200)


if __name__ == "__main__":
    unittest.main(verbosity=2)
