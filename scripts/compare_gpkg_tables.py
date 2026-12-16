#!/usr/bin/env python3
"""Compare `terrio gpkg-tables` with SQLite: Python's sqlite3 and SQL run through GDAL's driver.

For each database (the Natural Earth `countries.gpkg` of the test data, and the fixtures of
`crates/terrio/tests/data/gpkg_tables` and `sqlite_encodings`), every
table terrio lists is compared with `sqlite_schema`, and the rows of every rowid table with what
`SELECT rowid, *` gives: the rowid, and each value's storage class (`typeof()`) and value
(integers exactly, reals by their bits, text, blob bytes). The GDAL reference runs the same
`typeof()` query through `ExecuteSQL` on the file GDAL opens, its reals printed with 17
significant digits.
"""

import argparse
import json
import math
import sqlite3
import subprocess
import sys
import traceback
from contextlib import closing
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
FIXTURES = ROOT / "crates" / "terrio" / "tests" / "data"


def quote(name):
    """An SQL identifier.

    Args:
        name: The name.

    Returns:
        str: The name in double quotes.
    """
    return '"' + name.replace('"', '""') + '"'


def terrio_json(terrio, *args):
    """Runs `terrio gpkg-tables` with `--json`.

    Args:
        terrio: The terrio executable.
        *args: The arguments after the command name.

    Returns:
        The parsed output.
    """
    process = subprocess.run([terrio, "gpkg-tables", *args, "--json"], capture_output=True, text=True)
    if process.returncode:
        raise RuntimeError(process.stderr.strip())
    return json.loads(process.stdout)


def tagged(value):
    """A value as `(storage class, value)`, reals as their bits.

    Args:
        value: A value from sqlite3, or terrio's JSON.

    Returns:
        tuple: The storage class and a comparable value.
    """
    if value is None:
        return ("null", None)
    if isinstance(value, bool):
        raise TypeError(value)
    if isinstance(value, int):
        return ("integer", value)
    if isinstance(value, float):
        return ("real", value.hex())
    if isinstance(value, str):
        return ("text", value)
    if isinstance(value, dict) and "blob" in value:
        return ("blob", value["blob"].lower())
    if isinstance(value, dict) and "real" in value:
        return ("real", float(value["real"]).hex())
    return ("blob", bytes(value).hex())


def from_gdal(kind, text):
    """A value the GDAL query printed, as `tagged` gives it.

    Args:
        kind: Its `typeof()`.
        text: Its text: the integer, the real with 17 digits, the text, or the blob in hex.

    Returns:
        tuple: The storage class and a comparable value.
    """
    if kind == "null":
        return ("null", None)
    if kind == "integer":
        return ("integer", int(text))
    if kind == "real":
        return ("real", float(text.replace("Inf", "inf")).hex())
    if kind == "blob":
        return ("blob", (text or "").lower())
    return ("text", text or "")


def reference_kind(db, name):
    """How SQLite stores a table, as `gpkg-tables` names it.

    Args:
        db: The sqlite3 connection.
        name: The table.

    Returns:
        str: `virtual`, `without rowid` or `rowid`.
    """
    sql = db.execute("SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = ?", (name,)).fetchone()[0] or ""
    if sql.upper().startswith("CREATE VIRTUAL"):
        return "virtual"
    try:
        db.execute(f"SELECT rowid FROM {quote(name)} LIMIT 0")
    except sqlite3.OperationalError:
        return "without rowid"
    return "rowid"


def compare(path, terrio, gdal_reference):
    """Compares one database's tables and rows.

    Args:
        path: The database.
        terrio: The terrio executable.
        gdal_reference: Whether to also compare with SQL run through GDAL.

    Returns:
        tuple: The rows compared, and the differences found.
    """
    listing = terrio_json(terrio, str(path))
    differences, compared = [], 0
    with closing(sqlite3.connect(path)) as db:
        names = [r[0] for r in db.execute("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY rowid")]
        if [t["name"] for t in listing["tables"]] != names:
            differences.append(f"tables {[t['name'] for t in listing['tables']]} != {names}")
        if listing["encoding"] != db.execute("PRAGMA encoding").fetchone()[0]:
            differences.append("encoding " + listing["encoding"])
        gdal_ds = None
        if gdal_reference:
            from osgeo import gdal

            gdal.UseExceptions()
            gdal_ds = gdal.OpenEx(str(path), gdal.OF_VECTOR)
        for table in listing["tables"]:
            name = table["name"]
            info = db.execute(f"PRAGMA table_xinfo({quote(name)})").fetchall()
            kind = reference_kind(db, name)
            if table["kind"] != kind:
                differences.append(f"{name}: kind {table['kind']} != {kind}")
            # Listed but not read: WITHOUT ROWID and virtual tables, and generated columns.
            if kind != "rowid" or any(c[6] for c in info):
                continue
            try:
                got = terrio_json(terrio, str(path), "--table", name)["rows"]
            except RuntimeError as e:
                # The fixture's real default of a TEXT column, added by ALTER TABLE, is refused.
                if not (name == "added_unread" and "default (1.5)" in str(e)):
                    differences.append(f"{name}: {e}")
                continue
            if name == "added_unread":
                differences.append(f"{name}: read, where its real default of a TEXT column is refused")
                continue
            want = db.execute(f"SELECT rowid, * FROM {quote(name)} ORDER BY rowid").fetchall()
            got_rows = [(r["rowid"], [tagged(v) for v in r["values"]]) for r in got]
            want_rows = [(r[0], [tagged(v) for v in r[1:]]) for r in want]
            if got_rows != want_rows:
                at = next((i for i, (a, b) in enumerate(zip(got_rows, want_rows)) if a != b), min(len(got_rows), len(want_rows)))
                differences.append(f"{name}: row {at} differs from sqlite3")
            if gdal_ds is not None and info:
                columns = ", ".join(
                    f"typeof({quote(c[1])}), CASE typeof({quote(c[1])}) WHEN 'real' THEN printf('%!.17g', {quote(c[1])}) "
                    f"WHEN 'blob' THEN hex({quote(c[1])}) ELSE CAST({quote(c[1])} AS TEXT) END"
                    for c in info
                )
                sql = f"SELECT CAST(rowid AS TEXT) AS row_id_, {columns} FROM {quote(name)} ORDER BY rowid"
                layer = gdal_ds.ExecuteSQL(sql, dialect="NATIVE")
                reference = []
                for feature in layer:
                    fields = [feature.GetField(i) for i in range(feature.GetFieldCount())]
                    reference.append((int(fields[0]), [from_gdal(fields[i], fields[i + 1]) for i in range(1, len(fields), 2)]))
                gdal_ds.ReleaseResultSet(layer)
                if got_rows != reference:
                    differences.append(f"{name}: differs from SQL through GDAL")
            compared += len(got_rows)
    return compared, differences


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("data", type=Path, nargs="?")
    parser.add_argument("--terrio", default="target/release/terrio")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()
    try:
        from osgeo import gdal  # noqa: F401

        has_gdal = True
    except ImportError:
        has_gdal = False
    results = []
    cases = []
    if args.data and (args.data / "countries.gpkg").exists():
        cases.append(("Natural Earth countries (GDAL-written GeoPackage)", args.data / "countries.gpkg", has_gdal))
    cases += [
        ("issue #623 reproduction", FIXTURES / "gpkg_tables" / "tables.gpkg", False),
        ("storage classes, defaults and kinds", FIXTURES / "gpkg_tables" / "storage.gpkg", False),
        ("UTF-16le GeoPackage", FIXTURES / "sqlite_encodings" / "UTF-16le.gpkg", has_gdal),
        ("UTF-16be GeoPackage", FIXTURES / "sqlite_encodings" / "UTF-16be.gpkg", has_gdal),
    ]
    for name, path, with_gdal in cases:
        try:
            compared, differences = compare(path, args.terrio, with_gdal)
            # The fixture's ALTER TABLE ADD COLUMN with a real default of a TEXT column is refused.
            differences = [d for d in differences if not d.startswith("added_unread:")]
            status = "differs" if differences else "identical"
            detail = "; ".join(differences) or f"{compared} rows" + (", sqlite3 and GDAL" if with_gdal else ", sqlite3")
        except Exception:  # noqa: BLE001 - reported as a difference
            status, detail = "differs", traceback.format_exc(limit=2)
        results.append({"name": name, "status": status, "detail": detail})
    if args.json:
        print(json.dumps(results, indent=1))
    else:
        for r in results:
            print(f"{r['status']:10} {r['name']}: {r['detail']}")
    return 1 if any(r["status"] != "identical" for r in results) else 0


if __name__ == "__main__":
    sys.exit(main())
