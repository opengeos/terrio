# Regenerate the stored-table fixtures and what SQLite reads from them:
#   python3 generate.py [DIRECTORY]
# The files are written by Python's sqlite3, independently of terrio; `expected.json` holds every
# row SQLite's `SELECT rowid, *` gives, each value tagged with its storage class.

import json
import math
import pathlib
import sqlite3
import sys

out = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else pathlib.Path(__file__).parent


def connect(name):
    path = out / name
    path.unlink(missing_ok=True)
    db = sqlite3.connect(path)
    db.execute("PRAGMA page_size=512")
    return db


# The reproduction of issue #623, on 512-byte pages.
with connect("tables.gpkg") as db:
    db.executescript("""
        CREATE TABLE gpkg_contents
          (table_name TEXT, data_type TEXT, description TEXT);
        CREATE TABLE gpkg_geometry_columns
          (table_name TEXT, column_name TEXT, geometry_type_name TEXT,
           srs_id INTEGER, z INTEGER, m INTEGER);
        CREATE TABLE gpkg_spatial_ref_sys
          (srs_id INTEGER, organization TEXT,
           organization_coordsys_id INTEGER, definition TEXT);
        CREATE TABLE features (fid INTEGER PRIMARY KEY, name TEXT);
        INSERT INTO gpkg_contents VALUES ('features', 'attributes', '');
        INSERT INTO features VALUES (1, 'example');
        CREATE TABLE extension_metadata (value BLOB);
        INSERT INTO extension_metadata VALUES (X'00ff');
    """)
db.close()

# Every storage class, its encodings and the ways SQLite reads them.
with connect("storage.gpkg") as db:
    db.executescript("""
        CREATE TABLE "mixed values"(id INTEGER PRIMARY KEY, a, r REAL, n NUMERIC, t TEXT, b BLOB);
        CREATE TABLE implicit(x TEXT);
        CREATE INDEX implicit_x ON implicit(x);
        CREATE VIEW a_view AS SELECT 1 AS one;
        CREATE TABLE negative(id INTEGER PRIMARY KEY AUTOINCREMENT, v INTEGER);
        CREATE TABLE added(id INTEGER PRIMARY KEY, a TEXT);
        CREATE TABLE added_unread(id INTEGER PRIMARY KEY, a TEXT);
        CREATE TABLE wr(k TEXT PRIMARY KEY, v) WITHOUT ROWID;
        CREATE VIRTUAL TABLE rt USING rtree(id, minx, maxx);
        CREATE TABLE gen(a INTEGER, b INTEGER GENERATED ALWAYS AS (a * 2) VIRTUAL);
        CREATE TABLE st(id INTEGER PRIMARY KEY, x REAL, y ANY) STRICT;
    """)
    rows = [
        (-5, None, 1.0, "12", 123, b""),
        (1, 0, 3, "1.5", "it's é水😀", b"\x00\xff"),
        (2, 1, -0.0, "x", "", bytes(range(256)) * 12),
        (3, 255, 1e300, 7.0, "long " * 1000, None),
        (4, 65535, float("inf"), str(2**70), None, b"blob"),
        (5, 2**31, float("-inf"), None, "end", b"\x01"),
        (6, 2**47, 5e-324, "0x10", "a\x00b", None),
        (7, 2**48, 1.5, " 4 ", "t", None),
        (8, 2**63 - 1, 2.0**53, "-0", "t", None),
        (9, -(2**63), None, "9223372036854775808", "t", None),
        (10, 1.5, None, None, None, None),
        (11, "text", None, None, None, None),
        (12, b"bytes", None, None, None, None),
    ]
    db.executemany('INSERT INTO "mixed values" VALUES(?, ?, ?, ?, ?, ?)', rows)
    db.executemany("INSERT INTO implicit VALUES(?)", [(f"row {i:04}",) for i in range(1500)])
    db.execute("DELETE FROM implicit WHERE rowid % 7 = 0")
    db.executemany("INSERT INTO negative VALUES(?, ?)", [(-10, 1), (-1, 2), (0, 3), (5, 4)])
    db.executemany("INSERT INTO added VALUES(?, ?)", [(1, "old"), (2, None)])
    for column in [
        "n INTEGER DEFAULT 5",
        "r REAL DEFAULT 5",
        "t TEXT DEFAULT 'x''y'",
        "b BLOB DEFAULT X'01FF'",
        "nt TEXT DEFAULT 7",
        "tr INTEGER DEFAULT TRUE",
        "neg INTEGER DEFAULT -3",
        "nr NUMERIC DEFAULT 2.0",
        "tn INTEGER DEFAULT ' 12 '",
        "tf REAL DEFAULT '12'",
        "tx NUMERIC DEFAULT 'abc'",
        "nul TEXT",
    ]:
        db.execute(f"ALTER TABLE added ADD COLUMN {column}")
    db.execute("INSERT INTO added VALUES(3, 'new', 1, 2, 'z', X'00', 'w', 0, 9, 1.5, 4, 5, 6, 'set')")
    db.execute("INSERT INTO added_unread VALUES(1, 'old')")
    db.execute("ALTER TABLE added_unread ADD COLUMN n TEXT DEFAULT 1.5")
    db.execute("INSERT INTO wr VALUES('k', 1)")
    db.execute("INSERT INTO rt VALUES(1, 0.5, 1.5)")
    db.execute("INSERT INTO gen(a) VALUES(2)")
    db.executemany("INSERT INTO st VALUES(?, ?, ?)", [(1, 2, 2), (2, 2.5, "2"), (3, None, b"\x02")])
db.close()


def cell(value):
    """A value as expected.json holds it: tagged with its storage class, numbers as text.

    Args:
        value: A value as Python's sqlite3 reads it.

    Returns:
        A JSON value: null, or a one-key object `integer`, `real`, `text` or `blob`.
    """
    if value is None:
        return None
    if isinstance(value, int):
        return {"integer": str(value)}
    if isinstance(value, float):
        return {"real": repr(value) if math.isfinite(value) else ("inf" if value > 0 else "-inf")}
    if isinstance(value, str):
        return {"text": value}
    return {"blob": value.hex()}


def describe(path):
    """What SQLite reads from a fixture: its tables, their kinds, columns and rows.

    Args:
        path: The database file.

    Returns:
        A JSON-ready dictionary.
    """
    db = sqlite3.connect(path)
    tables = []
    for name, sql in db.execute("SELECT name, sql FROM sqlite_schema WHERE type = 'table' ORDER BY rowid"):
        upper = " ".join(sql.upper().split())
        if upper.startswith("CREATE VIRTUAL TABLE"):
            tables.append({"name": name, "kind": "virtual"})
            continue
        info = db.execute(f'PRAGMA table_xinfo("{name}")').fetchall()
        columns = [[c[1], c[2].upper()] for c in info]
        table = {"name": name, "columns": columns}
        if "WITHOUT ROWID" in upper:
            table["kind"] = "without rowid"
        else:
            table["kind"] = "rowid"
            keys = [c for c in info if c[5]]
            alias = len(keys) == 1 and keys[0][2].upper() == "INTEGER"
            table["rowid_column"] = keys[0][0] if alias else None
            if any(c[6] for c in info):
                table["refused"] = True
            else:
                try:
                    table["rows"] = [[r[0], [cell(v) for v in r[1:]]] for r in db.execute(f'SELECT rowid, * FROM "{name}" ORDER BY rowid')]
                except sqlite3.Error:
                    table["refused"] = True
        tables.append(table)
    encoding = db.execute("PRAGMA encoding").fetchone()[0]
    db.close()
    return {"encoding": encoding, "sqlite": sqlite3.sqlite_version, "tables": tables}


expected = {name: describe(out / name) for name in ["tables.gpkg", "storage.gpkg"]}
(out / "expected.json").write_text(json.dumps(expected, indent=1, ensure_ascii=False) + "\n")
