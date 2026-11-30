#!/usr/bin/env python3
"""Concurrent username consistency checks against an isolated SQLite server."""

from concurrent.futures import ThreadPoolExecutor
import sqlite3
import unittest

import requests

from isolated_web_server import ApiClient, IsolatedServer


class AccountConsistencyTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = IsolatedServer()
        cls.server.start()
        cls.api = ApiClient(cls.server.base_url, cls.server.admin_username, cls.server.admin_password)
        cls.api.login()
        cls.cookies = cls.api.session.cookies.get_dict()

    @classmethod
    def tearDownClass(cls):
        cls.server.stop()

    def add_player(self, username):
        result = self.api.post("/api/add_player", {"username": username, "password": "pass123"})
        self.assertEqual(result.get("code"), 0, result)

    def test_concurrent_adds_and_database_constraint(self):
        username = "duplicate_add_race"

        def add(_):
            response = requests.post(
                self.server.base_url + "/api/add_player",
                cookies=self.cookies,
                json={"username": username, "password": "pass123"},
                timeout=20,
            )
            response.raise_for_status()
            return response.json()

        with ThreadPoolExecutor(max_workers=12) as workers:
            results = list(workers.map(add, range(12)))
        self.assertEqual(sum(result.get("code") == 0 for result in results), 1, results)
        self.assertTrue(
            all(result.get("code") in (0, -2) for result in results), results
        )
        self.assertTrue(
            all(result.get("code") != -2 or "already exists" in result.get("msg", "") for result in results),
            results,
        )

        with sqlite3.connect(self.server.temp_root / "test.db") as db:
            count = db.execute("SELECT COUNT(*) FROM user WHERE username = ?", (username,)).fetchone()[0]
            self.assertEqual(count, 1)
            with self.assertRaises(sqlite3.IntegrityError):
                db.execute(
                    "INSERT INTO user (id, username, password, create_time, enabled, web_access, total_bytes_in, total_bytes_out) "
                    "VALUES (?, ?, ?, CURRENT_TIMESTAMP, 1, 0, 0, 0)",
                    (99999991, username, "hash"),
                )

    def test_concurrent_renames_to_one_name_have_one_winner(self):
        suffix = "rename_race"
        usernames = [f"{suffix}_{index}" for index in range(6)]
        for username in usernames:
            self.add_player(username)
        players = self.api.post("/api/player_list", {"page_number": 0, "page_size": 100})["players"]
        ids = {player["username"]: player["id"] for player in players if player["username"] in usernames}
        self.assertEqual(set(ids), set(usernames))

        def rename(player_id):
            response = requests.post(
                self.server.base_url + "/api/rename_player",
                cookies=self.cookies,
                json={"id": player_id, "username": "one_rename_winner"},
                timeout=20,
            )
            response.raise_for_status()
            return response.json()

        with ThreadPoolExecutor(max_workers=6) as workers:
            results = list(workers.map(rename, ids.values()))
        self.assertEqual(sum(result.get("code") == 0 for result in results), 1, results)
        self.assertTrue(
            all(result.get("code") == 0 or "already exists" in result.get("msg", "") for result in results),
            results,
        )
        with sqlite3.connect(self.server.temp_root / "test.db") as db:
            rows = db.execute(
                "SELECT id FROM user WHERE username = ?", ("one_rename_winner",)
            ).fetchall()
        self.assertEqual(len(rows), 1)


if __name__ == "__main__":
    unittest.main(verbosity=2)
