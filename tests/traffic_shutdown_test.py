#!/usr/bin/env python3
"""Verify traffic counters are persisted during graceful process shutdown."""

from contextlib import closing
import sqlite3
import struct
import time
import unittest

from isolated_web_server import ApiClient, IsolatedServer


def varint(value):
    encoded = bytearray()
    while value > 127:
        encoded.append((value & 127) | 128)
        value >>= 7
    encoded.append(value)
    return bytes(encoded)


def protobuf(fields):
    encoded = bytearray()
    for number, value in fields.items():
        if isinstance(value, str):
            value = value.encode()
        if isinstance(value, bytes):
            encoded.extend(varint(number * 8 + 2))
            encoded.extend(varint(len(value)))
            encoded.extend(value)
        else:
            encoded.extend(varint(number * 8))
            encoded.extend(varint(value))
    return bytes(encoded)


class TrafficWireClient:
    def __init__(self, server, username, password):
        import socket

        self.socket = socket.create_connection(("127.0.0.1", server.tcp_port), timeout=5)
        self.send(1001, {1: "traffic-shutdown-test", 2: username, 3: password}, serial=-1)
        self.player_id = self._receive(1002)[1]

    def close(self):
        self.socket.close()

    def send(self, message_id, fields, serial=0):
        body = protobuf(fields)
        packet = struct.pack(">iI", serial, message_id) + body
        self.socket.sendall(b"\x21" + struct.pack(">I", len(packet)) + packet)
        return len(body) + 13

    def _read_exact(self, size):
        result = bytearray()
        while len(result) < size:
            chunk = self.socket.recv(size - len(result))
            if not chunk:
                raise EOFError("server closed the connection")
            result.extend(chunk)
        return result

    def _receive(self, message_id):
        while True:
            header = self._read_exact(5)
            if header[0] != 33:
                raise AssertionError(f"unexpected frame header: {header!r}")
            frame = self._read_exact(struct.unpack(">I", header[1:])[0])
            if struct.unpack(">I", frame[4:8])[0] == message_id:
                data = frame[8:]
                offset = 0
                result = {}
                while offset < len(data):
                    tag, offset = self._read_varint(data, offset)
                    if tag & 7 == 0:
                        value, offset = self._read_varint(data, offset)
                    elif tag & 7 == 2:
                        size, offset = self._read_varint(data, offset)
                        value = data[offset : offset + size]
                        offset += size
                    else:
                        raise AssertionError(f"unexpected protobuf wire type: {tag & 7}")
                    result[tag >> 3] = value
                return result

    @staticmethod
    def _read_varint(data, offset):
        value = shift = 0
        while True:
            byte = data[offset]
            offset += 1
            value |= (byte & 127) << shift
            if byte < 128:
                return value, offset
            shift += 7


class TrafficShutdownTests(unittest.TestCase):
    def setUp(self):
        self.server = IsolatedServer()
        self.server.start()
        self.api = ApiClient(
            self.server.base_url,
            self.server.admin_username,
            self.server.admin_password,
        )
        self.api.login()

    def tearDown(self):
        self.server.stop()

    def stop_cleanly(self):
        process = self.server.process
        self.assertIsNotNone(process)
        started = time.monotonic()
        process.terminate()
        process.wait(timeout=15)
        self.assertLess(time.monotonic() - started, 300)
        self.assertEqual(process.returncode, 0, self.server.log_path.read_text())

    def test_sigterm_persists_exact_in_memory_traffic_once(self):
        username, password = "traffic_shutdown", "secret-traffic"
        self.assertEqual(
            self.api.post("/api/add_player", {"username": username, "password": password})[
                "code"
            ],
            0,
        )
        players = self.api.post("/api/player_list", {"page_number": 0, "page_size": 100})[
            "players"
        ]
        player_id = next(player["id"] for player in players if player["username"] == username)

        with closing(TrafficWireClient(self.server, username, password)) as client:
            self.assertEqual(client.player_id, player_id)
            messages = [
                {1: 4_000_000_001, 2: 11, 4: 1, 6: "127.0.0.1:9"},
                {1: 4_000_000_001, 2: 12, 4: 1, 6: "127.0.0.1:9"},
                {1: 4_000_000_001, 2: 13, 4: 1, 6: "127.0.0.1:9"},
            ]
            expected_in = sum(client.send(150006, message) for message in messages)

            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                detail = self.api.post("/api/player_detail", {"id": player_id})["player"]
                if detail["total_bytes_in"] == expected_in:
                    break
                time.sleep(0.05)
            self.assertEqual(detail["total_bytes_in"], expected_in)
            self.assertEqual(detail["total_bytes_out"], 0)

        hour = time.strftime("%Y-%m-%d %H", time.gmtime())
        self.stop_cleanly()

        with sqlite3.connect(self.server.temp_root / "test.db") as db:
            user_totals = db.execute(
                "SELECT total_bytes_in, total_bytes_out FROM user WHERE id = ?", (player_id,)
            ).fetchone()
            hourly = db.execute(
                "SELECT hour, bytes_in, bytes_out FROM traffic_hourly WHERE user_id = ?",
                (player_id,),
            ).fetchall()

        self.assertEqual(user_totals, (expected_in, 0))
        self.assertEqual(hourly, [(hour, expected_in, 0)])

    def test_no_traffic_and_repeated_server_stops_exit_cleanly(self):
        for _ in range(2):
            self.stop_cleanly()
            with sqlite3.connect(self.server.temp_root / "test.db") as db:
                self.assertEqual(db.execute("SELECT COUNT(*) FROM traffic_hourly").fetchone()[0], 0)
            if _ == 0:
                self.tearDown()
                self.setUp()


class NoListenerShutdownTests(unittest.TestCase):
    def test_no_listener_initialization_exits_cleanly(self):
        server = IsolatedServer(
            config_overrides={"listen_addr": "", "web_addr": "", "web_username": "", "web_password": ""}
        )
        try:
            with self.assertRaisesRegex(RuntimeError, "exited early"):
                server.start()
            self.assertEqual(server.process.wait(timeout=10), 0, server.log_path.read_text())
        finally:
            server.stop()


if __name__ == "__main__":
    unittest.main(verbosity=2)
