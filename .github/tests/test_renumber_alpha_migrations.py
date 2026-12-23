"""An alpha database keeps its data and starts again once main has taken its migration numbers."""

import contextlib
import fcntl
import importlib.util
import io
from pathlib import Path
import re
import sqlite3
import stat
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
_spec = importlib.util.spec_from_file_location(
    "renumber_alpha_migrations", ROOT / "desktop/scripts/renumber_alpha_migrations.py")
renumber_alpha = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(renumber_alpha)

SQLITE_DIR = ROOT / "backend-rs/src/db/sqlite"
# The alpha's own migrations, by name: the numbers in this checkout keep moving with main.
ALPHA = ["revolut_webview_session", "enable_banking_continuity", "sync_history", "sync_connection"]
# Alpha 8 and 10 were built on main's V22, alpha 11 on its V24.
LAST_SHARED = 22
ALPHA_11 = (24, 4)


def scripts():
    """(version, slug, SQL) of every migration of this checkout, in order."""
    found = [(1, "baseline", (SQLITE_DIR / "schema.sql").read_text())]
    for path in (SQLITE_DIR / "migrations").glob("V*.sql"):
        version, slug = re.match(r"V(\d+)__(.+)\.sql", path.name).groups()
        found.append((int(version), slug, path.read_text()))
    return sorted(found)


def connect(path):
    conn = sqlite3.connect(path, isolation_level=None)
    # The app registers these on its connections; the CHECK constraints call them.
    conn.create_function("dec_cmp", 2, lambda a, b: (float(a) > float(b)) - (float(a) < float(b)), deterministic=True)
    conn.create_function("dec_add", 2, lambda a, b: str(float(a) + float(b)), deterministic=True)
    return contextlib.closing(conn)


def migrate(conn, migrations):
    """The rules of `migrate_with`: refuse a changed checksum, then apply what is missing."""
    conn.execute(
        "CREATE TABLE IF NOT EXISTS picsou_sqlite_migrations (version TEXT PRIMARY KEY, description TEXT NOT NULL,"
        " checksum TEXT NOT NULL, applied_at TEXT NOT NULL DEFAULT 'then', execution_time_ms INTEGER NOT NULL)")
    applied = dict(conn.execute("SELECT version, checksum FROM picsou_sqlite_migrations"))
    known = {str(version): renumber_alpha.checksum(sql) for version, _, sql in migrations}
    for version, digest in applied.items():
        if known.get(version) != digest:
            raise ValueError(f"checksum mismatch for migration V{version}")
    for version, slug, sql in migrations:
        if str(version) not in applied:
            conn.executescript(sql)
            conn.execute(
                "INSERT INTO picsou_sqlite_migrations (version, description, checksum, execution_time_ms)"
                " VALUES (?, ?, ?, 0)", (str(version), slug, known[str(version)]))


def schema(conn):
    tables = [name for (name,) in conn.execute(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")]
    # Column order differs between a fresh and an upgraded table, and the app names its columns.
    columns = {t: sorted(row[1:] for row in conn.execute(f'PRAGMA table_info("{t}")')) for t in tables}
    indexes = conn.execute("SELECT name, tbl_name FROM sqlite_master WHERE type = 'index' ORDER BY name").fetchall()
    return columns, indexes


class RenumberAlphaMigrationsTest(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.db = Path(folder.name) / "picsou.db"
        self.current = scripts()

    def alpha(self, steps, last_shared=LAST_SHARED):
        """A database of the alpha: the shared migrations, then its first `steps` own ones."""
        by_slug = {slug: sql for _, slug, sql in self.current}
        shared = [m for m in self.current if m[0] <= last_shared]
        own = [(last_shared + 1 + i, slug, by_slug[slug]) for i, slug in enumerate(ALPHA[:steps])]
        with connect(self.db) as conn:
            conn.execute("PRAGMA journal_mode = WAL")
            migrate(conn, shared + own)
            conn.executescript(
                "INSERT INTO family_member (id, display_name, is_managed) VALUES (1, 'Alice', 0), (2, 'Bob', 0);"
                "INSERT INTO account (id, member_id, name, type, provider, currency, current_balance, is_manual)"
                " VALUES (10, 1, 'Livret', 'SAVINGS', 'Test Bank', 'EUR', '100', 0),"
                " (20, 2, 'Courant', 'CHECKING', 'Test Bank', 'EUR', '200', 0);"
                "INSERT INTO sidecar_session (bank, member_id, session_state) VALUES ('BNP', 1, 'state-a');"
                "UPDATE account SET eb_savings_key = 'key-a' WHERE id = 10;")
            if steps >= 3:
                conn.execute("INSERT INTO sync_history (member_id, source, occurred_at, kind)"
                             " VALUES (1, 'bnp', '2026-01-01T08:00:00Z', 'synced')")

    def data(self, conn):
        history = conn.execute("SELECT member_id, source, occurred_at, kind FROM sync_history").fetchall()
        return (
            conn.execute("SELECT id, member_id, name, current_balance, eb_savings_key FROM account ORDER BY id").fetchall(),
            conn.execute("SELECT bank, member_id, session_state FROM sidecar_session").fetchall(),
            history,
        )

    def test_an_alpha_database_starts_again_with_its_data(self):
        # Alpha 8 stops before the sync history, alpha 10 has it, alpha 11 names its connections too.
        for last_shared, steps in ((LAST_SHARED, 2), (LAST_SHARED, 3), ALPHA_11):
            with self.subTest(last_shared=last_shared, steps=steps):
                self.db.unlink(missing_ok=True)
                self.alpha(steps, last_shared)
                with connect(self.db) as conn, self.assertRaisesRegex(ValueError, "checksum mismatch"):
                    migrate(conn, self.current)

                moves, copy = renumber_alpha.renumber(self.db)

                numbers = {slug: str(version) for version, slug, _ in self.current}
                self.assertEqual(moves, {str(last_shared + 1 + i): numbers[s] for i, s in enumerate(ALPHA[:steps])})
                self.assertEqual(stat.S_IMODE(copy.stat().st_mode), 0o600)
                with connect(self.db) as conn, connect(":memory:") as fresh:
                    migrate(conn, self.current)
                    migrate(fresh, self.current)
                    self.assertEqual(schema(conn), schema(fresh))
                    self.assertEqual(conn.execute("PRAGMA foreign_key_check").fetchall(), [])
                    accounts, sessions, history = self.data(conn)
                self.assertEqual(accounts, [(10, 1, "Livret", "100", "key-a"), (20, 2, "Courant", "200", None)])
                self.assertEqual(sessions, [("BNP", 1, "state-a")])
                self.assertEqual(len(history), 1 if steps >= 3 else 0)
                # A second run finds nothing left to move and makes no copy.
                self.assertEqual(renumber_alpha.renumber(self.db), ({}, None))

    def test_the_copy_is_the_database_from_before(self):
        self.alpha(3)
        _, copy = renumber_alpha.renumber(self.db)
        with connect(copy) as conn:
            versions = {v for (v,) in conn.execute("SELECT version FROM picsou_sqlite_migrations")}
            self.assertEqual(versions, {str(v) for v in range(1, LAST_SHARED + 4)})
            self.assertEqual(len(self.data(conn)[2]), 1)

    def test_a_public_or_current_database_is_left_alone(self):
        for last in (LAST_SHARED, self.current[-1][0]):
            with self.subTest(last=last):
                self.db.unlink(missing_ok=True)
                with connect(self.db) as conn:
                    migrate(conn, [m for m in self.current if m[0] <= last])
                before = self.db.read_bytes()
                self.assertEqual(renumber_alpha.renumber(self.db), ({}, None))
                self.assertEqual(self.db.read_bytes(), before)

    def test_an_unknown_migration_changes_nothing(self):
        self.alpha(3)
        with connect(self.db) as conn:
            conn.execute("INSERT INTO picsou_sqlite_migrations VALUES ('99', 'other branch', 'feed', 'then', 0)")
        with self.assertRaisesRegex(renumber_alpha.RenumberError, r"V99 \(other branch\)"):
            renumber_alpha.renumber(self.db)
        with connect(self.db) as conn:
            slug = conn.execute("SELECT description FROM picsou_sqlite_migrations WHERE version = '23'").fetchone()
        self.assertEqual(slug, (ALPHA[0],))
        self.assertEqual(list(self.db.parent.glob("*.before-renumber-*")), [])

    def test_a_running_app_is_not_touched(self):
        self.alpha(3)
        with open(f"{self.db}.lock", "w") as held:
            fcntl.flock(held, fcntl.LOCK_SH)
            with self.assertRaisesRegex(renumber_alpha.RenumberError, "Picsou is running"):
                renumber_alpha.renumber(self.db)

    def test_a_dry_run_and_a_missing_database_write_nothing(self):
        self.alpha(2)
        moves, copy = renumber_alpha.renumber(self.db, dry_run=True)
        self.assertEqual((sorted(moves), copy), (["23", "24"], None))
        with connect(self.db) as conn:
            self.assertEqual(conn.execute("SELECT max(CAST(version AS INT)) FROM picsou_sqlite_migrations").fetchone(), (24,))
        missing = self.db.with_name("none.db")
        with contextlib.redirect_stderr(io.StringIO()) as output:
            self.assertEqual(renumber_alpha.main(["--db", str(missing)]), 1)
        self.assertIn("Nothing changed", output.getvalue())
        self.assertFalse(missing.exists() or Path(f"{missing}.lock").exists())


if __name__ == "__main__":
    unittest.main()
