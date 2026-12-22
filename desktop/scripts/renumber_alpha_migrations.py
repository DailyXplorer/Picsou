#!/usr/bin/env python3
"""Move an alpha database to the migration numbers of this checkout.

The alpha ships migrations that are not on main yet. Each time main takes their numbers, they move
up, and a database that applied them under the old ones stops at startup (checksum mismatch). This
script finds every applied migration by its checksum, gives it the number it has in this checkout
and leaves the migrations main added in between for the app to apply at its next start.

Run it once, with Picsou Alpha quit, before opening a build made from this checkout:

    python3 desktop/scripts/renumber_alpha_migrations.py --dry-run
    python3 desktop/scripts/renumber_alpha_migrations.py

Only the version column of the migration history changes. A copy of the database is made next to it
first. A database whose history holds a migration this checkout does not know is left untouched.

The app then applies main's migrations after the alpha's own. That is safe only while main does not
rebuild a table the alpha extends (`account`, `requisition`, `revolut_session`): the rebuild would
drop the alpha's columns. The schema comparison in the tests fails when that happens.
"""

from __future__ import annotations

import argparse
import contextlib
import fcntl
import hashlib
import os
from pathlib import Path
import re
import sqlite3
import sys
import time

REPO_ROOT = Path(__file__).resolve().parents[2]
SQLITE_DIR = REPO_ROOT / "backend-rs/src/db/sqlite"
DEFAULT_DB = Path.home() / "Library/Application Support/com.picsou.desktop.alpha/picsou.db"
HISTORY = "picsou_sqlite_migrations"


class RenumberError(RuntimeError):
    """The database was left as it was."""


def checksum(sql: str) -> str:
    """Same digest as `sha256_checksum` in backend-rs/src/db/sqlite/migrate.rs."""
    digest = hashlib.sha256()
    # Rust's `lines()` splits on LF only and drops one CR before it.
    lines = sql.removeprefix("\ufeff").split("\n")
    if lines[-1] == "":
        lines.pop()
    for line in lines:
        digest.update(line.removesuffix("\r").encode() + b"\n")
    return digest.hexdigest()


def local_versions(sqlite_dir: Path = SQLITE_DIR) -> dict[str, str]:
    """Checksum of each migration of this checkout -> its version."""
    files = {"1": sqlite_dir / "schema.sql"}
    for path in (sqlite_dir / "migrations").glob("V*.sql"):
        files[re.match(r"V(\d+)__", path.name)[1]] = path
    return {checksum(path.read_bytes().decode()): version for version, path in files.items()}


def plan(applied: dict[str, tuple[str, str]], local: dict[str, str]) -> dict[str, str]:
    """Old version -> new version, for the applied migrations whose number changed."""
    unknown = [f"V{v} ({name})" for v, (name, digest) in applied.items() if digest not in local]
    if unknown:
        raise RenumberError(
            "this checkout does not know " + ", ".join(unknown)
            + ": the database comes from another branch or a newer build"
        )
    return {v: local[digest] for v, (_, digest) in applied.items() if local[digest] != v}


@contextlib.contextmanager
def app_lock(db: Path):
    """Hold the lock the app takes on its database, so neither can run during the other."""
    descriptor = os.open(f"{db}.lock", os.O_RDWR | os.O_CREAT, 0o600)
    try:
        try:
            fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise RenumberError("Picsou is running on this database: quit it from the menu bar") from None
        yield
    finally:
        os.close(descriptor)


def back_up(conn: sqlite3.Connection, db: Path) -> Path:
    target = db.with_name(f"{db.name}.before-renumber-{time.time_ns()}")
    # Created private before any row is written: the copy holds the same bank data.
    os.close(os.open(target, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600))
    # The backup API reads the write-ahead log too, which copying the file alone would lose.
    with contextlib.closing(sqlite3.connect(target)) as copy:
        conn.backup(copy)
    return target


def renumber(db: Path, *, dry_run: bool = False, sqlite_dir: Path = SQLITE_DIR) -> tuple[dict[str, str], Path | None]:
    """Returns the numbers that changed and the copy made before the change."""
    if not db.is_file():
        raise RenumberError(f"no database at {db}")
    local = local_versions(sqlite_dir)
    with app_lock(db), contextlib.closing(sqlite3.connect(db, isolation_level=None)) as conn:
        try:
            rows = conn.execute(f"SELECT version, description, checksum FROM {HISTORY}").fetchall()
        except sqlite3.DatabaseError as error:
            raise RenumberError(f"no Picsou migration history in {db}: {error}") from None
        moves = plan({version: (name, digest) for version, name, digest in rows}, local)
        if dry_run or not moves:
            return moves, None
        copy = back_up(conn, db)
        conn.execute("BEGIN IMMEDIATE")
        try:
            # version is the primary key and the old and new ranges overlap: go through free names.
            for old in moves:
                conn.execute(f"UPDATE {HISTORY} SET version = ? WHERE version = ?", (f"moving-{old}", old))
            for old, new in moves.items():
                conn.execute(f"UPDATE {HISTORY} SET version = ? WHERE version = ?", (new, f"moving-{old}"))
            conn.execute("COMMIT")
        except BaseException:
            conn.execute("ROLLBACK")
            raise
        return moves, copy


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--db", type=Path, default=DEFAULT_DB, help="database to convert (default: Picsou Alpha's)")
    parser.add_argument("--dry-run", action="store_true", help="print the changes without writing")
    args = parser.parse_args(argv)
    try:
        moves, copy = renumber(args.db, dry_run=args.dry_run)
    except RenumberError as error:
        print(f"Nothing changed: {error}", file=sys.stderr)
        return 1
    if not moves:
        print("Nothing to change: the database already has the numbers of this checkout.")
        return 0
    for old, new in sorted(moves.items(), key=lambda move: int(move[0])):
        print(f"V{old} -> V{new}")
    print("Dry run: nothing written." if copy is None else f"Copy of the previous database: {copy}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
