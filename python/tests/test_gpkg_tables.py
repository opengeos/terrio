"""Stored GeoPackage tables read with their SQLite storage classes, compared with sqlite3."""

import math
import shutil
import sqlite3
from contextlib import closing
from pathlib import Path

import pytest

import terrio

DATA = Path(__file__).resolve().parents[2] / "crates" / "terrio" / "tests" / "data"


def same(a, b):
    """Whether two values are equal and of the same storage class.

    Args:
        a: A value terrio read.
        b: The value sqlite3 read.

    Returns:
        bool: True when both have the same Python type and value (reals by their bits).
    """
    if type(a) is not type(b):
        return False
    if isinstance(a, float):
        return (
            a == b
            and math.copysign(1.0, a) == math.copysign(1.0, b)
            or (math.isnan(a) and math.isnan(b))
        )
    return a == b


def compare_with_sqlite(source, skip=()):
    """Compares every readable table of a database with what sqlite3 reads.

    Args:
        source: The database file.
        skip: Tables not compared.

    Returns:
        int: The rows compared.
    """
    db = terrio.open_gpkg_tables(source)
    compared = 0
    with closing(sqlite3.connect(source)) as reference:
        names = [
            r[0]
            for r in reference.execute(
                "SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY rowid"
            )
        ]
        assert [t["name"] for t in db.tables()] == names
        assert db.encoding == reference.execute("PRAGMA encoding").fetchone()[0]
        for table in db.tables():
            if table["kind"] != "rowid" or table["name"] in skip:
                continue
            info = reference.execute(f'PRAGMA table_xinfo("{table["name"]}")').fetchall()
            assert table["columns"] == [(c[1], c[2].upper()) for c in info]
            if any(c[6] for c in info):
                continue
            want = reference.execute(
                f'SELECT rowid, * FROM "{table["name"]}" ORDER BY rowid'
            ).fetchall()
            got = list(db.rows(table["name"]))
            assert len(got) == len(want), table["name"]
            for (rowid, values), row in zip(got, want, strict=True):
                assert rowid == row[0]
                assert len(values) == len(row) - 1
                for a, b in zip(values, row[1:], strict=True):
                    assert same(a, b), (table["name"], rowid, a, b)
            compared += len(got)
    return compared


def test_issue_reproduction(tmp_path):
    path = tmp_path / "tables.gpkg"
    with closing(sqlite3.connect(path)) as db, db:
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
    db = terrio.open_gpkg_tables(path)
    assert [t["name"] for t in db.tables()] == [
        "gpkg_contents",
        "gpkg_geometry_columns",
        "gpkg_spatial_ref_sys",
        "features",
        "extension_metadata",
    ]
    assert list(db.rows("extension_metadata")) == [(1, (b"\x00\xff",))]
    assert list(db.rows("gpkg_contents")) == [(1, ("features", "attributes", ""))]
    features = db.tables()[3]
    assert features["rowid_column"] == "fid" and features["kind"] == "rowid"
    assert list(db.rows("features")) == [(1, (1, "example"))]
    assert compare_with_sqlite(path) == 3


def test_storage_classes_match_sqlite():
    # `added_unread` has a real default in a TEXT column, which terrio refuses to format.
    assert compare_with_sqlite(DATA / "gpkg_tables" / "storage.gpkg", skip={"added_unread"}) > 1000
    db = terrio.open_gpkg_tables((DATA / "gpkg_tables" / "storage.gpkg").read_bytes())
    with pytest.raises(terrio.UnsupportedError, match="default"):
        list(db.rows("added_unread"))
    for name in ["wr", "rt", "gen"]:
        with pytest.raises(terrio.UnsupportedError):
            db.rows(name)
    with pytest.raises(terrio.InvalidArgumentError):
        db.rows("absent")


@pytest.mark.parametrize("encoding", ["UTF-8", "UTF-16le", "UTF-16be"])
def test_text_encodings_match_sqlite(encoding):
    assert compare_with_sqlite(DATA / "sqlite_encodings" / f"{encoding}.gpkg") > 0


def test_limits_and_snapshot(tmp_path):
    path = tmp_path / "storage.gpkg"
    shutil.copyfile(DATA / "gpkg_tables" / "storage.gpkg", path)
    rows = terrio.open_gpkg_tables(path, max_rows=10).rows("implicit")
    assert rows.table == "implicit"
    assert len([next(rows) for _ in range(10)]) == 10
    with pytest.raises(terrio.ResourceLimitError, match="max_rows"):
        next(rows)
    with pytest.raises(StopIteration):
        next(rows)
    with pytest.raises(terrio.ResourceLimitError, match="max_record_bytes"):
        list(terrio.open_gpkg_tables(path, max_record_bytes=1000).rows("mixed values"))
    with pytest.raises(terrio.ResourceLimitError, match="max_schema_bytes"):
        terrio.open_gpkg_tables(path, max_schema_bytes=10)
    (tmp_path / "storage.gpkg-wal").write_bytes(b"pending")
    with pytest.raises(terrio.UnsupportedError, match="write-ahead log"):
        terrio.open_gpkg_tables(path)


def test_real_geopackage_matches_sqlite(data_dir):
    path = data_dir / "countries.gpkg"
    if not path.exists():
        pytest.skip("countries.gpkg is not in TERRIO_TEST_DATA")
    assert compare_with_sqlite(path) > 100
