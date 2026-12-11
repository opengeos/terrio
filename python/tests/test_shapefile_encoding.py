"""Shapefile DBF encoding overrides: ENCODING open option, pyogrio encoding=, SHAPE_ENCODING,
and .cpg edge cases (code page 65001, UTF-8 BOM, non-UTF-8 .cpg). Regression tests for #1618."""

from __future__ import annotations

import io
import struct
import warnings
import zipfile
from pathlib import Path

import pytest

import terrio
import terrio.pyogrio as tpg
import terrio.rio as trio


def _write_shapefile(
    directory: Path,
    name: str,
    text: bytes,
    *,
    cpg: bytes | None = None,
    ldid: int = 0,
    field_name: bytes = b"name",
) -> str:
    """Writes a minimal one-point Shapefile whose single DBF text cell holds raw `text` bytes."""
    header = struct.pack(">7i", 9994, 0, 0, 0, 0, 0, 64) + struct.pack(
        "<2i8d", 1000, 1, 0, 0, 0, 0, 0, 0, 0, 0
    )
    record = struct.pack(">2i", 1, 10) + struct.pack("<i2d", 1, 0, 0)
    (directory / f"{name}.shp").write_bytes(header + record)
    (directory / f"{name}.shx").write_bytes(
        header[:24] + struct.pack(">i", 54) + header[28:] + struct.pack(">2i", 50, 10)
    )
    width = len(text)
    dbf = struct.pack("<4BIHH", 3, 126, 1, 1, 1, 65, 1 + width) + bytes(17) + bytes([ldid, 0, 0])
    dbf += (
        field_name[:11].ljust(11, b"\0") + b"C" + bytes(4) + bytes([width, 0]) + bytes(14) + b"\r"
    )
    (directory / f"{name}.dbf").write_bytes(dbf + b" " + text + b"\x1a")
    if cpg is not None:
        (directory / f"{name}.cpg").write_bytes(cpg)
    return str(directory / f"{name}.shp")


def _zip_shapefile(directory: Path, stem: str, zip_name: str = "bundle.zip") -> Path:
    archive = directory / zip_name
    with zipfile.ZipFile(archive, "w") as zf:
        for ext in ("shp", "shx", "dbf", "cpg"):
            member = directory / f"{stem}.{ext}"
            if member.exists():
                zf.write(member, f"{stem}.{ext}")
    return archive


def _pyogrio_raw_field(path_or_buffer, field_index: int = 0, **kwargs):
    """Reads through `terrio.pyogrio._read.read` inside `_scope()` without requiring geopandas."""
    with tpg._scope():
        meta, _, _, fields = tpg._read(path_or_buffer, read_geometry=False, **kwargs)
    return meta, fields[field_index][0]


@pytest.fixture(autouse=True)
def _clear_shape_encoding():
    """Ensure SHAPE_ENCODING never leaks across tests."""
    tpg.set_gdal_config_options({"SHAPE_ENCODING": None})
    yield
    tpg.set_gdal_config_options({"SHAPE_ENCODING": None})


def test_issue_1618_matrix_encoding_and_shape_encoding(tmp_path):
    """Covers every case from issue #1618: as-is decoding, explicit encoding=, SHAPE_ENCODING,
    open_vector/open_stream ENCODING open option, and read_info()['encoding']."""
    pytest.importorskip("shapely")
    utf8 = "café".encode()
    cp1252 = "€uro".encode("cp1252")

    cases = [
        # (stem, bytes, cpg, ldid, as_is_text, as_is_info_enc, override_enc, expected_override_text)
        ("a", utf8, None, 0, "cafÃ©", "ISO-8859-1", "UTF-8", "café"),
        ("b", utf8, b"UTF-8", 0, "café", "UTF-8", "UTF-8", "café"),
        ("c", utf8, b"65001", 0, "café", "UTF-8", "UTF-8", "café"),
        ("d", utf8, b"\xef\xbb\xbfUTF-8", 0, "café", "UTF-8", "UTF-8", "café"),
        ("e", utf8, None, 0x57, "cafÃ©", "UTF-8", "UTF-8", "café"),
        ("f", cp1252, None, 0x57, "\x80uro", "UTF-8", "CP1252", "€uro"),
        ("g", cp1252, b"1252", 0, "€uro", "UTF-8", "CP1252", "€uro"),
        ("h", utf8, b"CP1252", 0, "cafÃ©", "UTF-8", "UTF-8", "café"),
        ("i", cp1252, b"UTF-8", 0, "\ufffduro", "UTF-8", "CP1252", "€uro"),
    ]

    for stem, raw, cpg, ldid, as_is, as_is_enc, override, want in cases:
        path = _write_shapefile(tmp_path, stem, raw, cpg=cpg, ldid=ldid)

        # Default detection
        meta, val = _pyogrio_raw_field(path)
        assert val == as_is, stem
        assert meta["encoding"] == as_is_enc, stem
        assert tpg.read_info(path)["encoding"] == as_is_enc, stem
        assert terrio.open_vector(path).layers[0].columns()["name"][0] == as_is, stem

        # Explicit encoding= on pyogrio raw read and read_info
        meta_ov, val_ov = _pyogrio_raw_field(path, encoding=override)
        assert val_ov == want, stem
        assert meta_ov["encoding"] == "UTF-8", stem
        assert tpg.read_info(path, encoding=override)["encoding"] == "UTF-8", stem

        # Explicit ENCODING open option on open_vector and open_stream
        ds = terrio.open_vector(path, options={"ENCODING": override})
        assert ds.layers[0].columns()["name"][0] == want, stem

        stream = terrio.open_stream(path, options={"ENCODING": override})
        assert stream.read_all().columns()["name"][0] == want, stem

        # SHAPE_ENCODING via pyogrio config options overrides .cpg and LDID
        tpg.set_gdal_config_options({"SHAPE_ENCODING": override})
        meta_cfg, val_cfg = _pyogrio_raw_field(path)
        assert val_cfg == want, stem
        assert meta_cfg["encoding"] == "UTF-8", stem
        assert tpg.read_info(path)["encoding"] == "UTF-8", stem
        tpg.set_gdal_config_options({"SHAPE_ENCODING": None})

        # Scoped SHAPE_ENCODING via terrio.rio.Env overrides .cpg and LDID
        with trio.Env(SHAPE_ENCODING=override):
            assert terrio.open_vector(path).layers[0].columns()["name"][0] == want, stem
            assert terrio.open_stream(path).read_all().columns()["name"][0] == want, stem


def test_precedence_encoding_option_beats_shape_encoding_and_empty_disables_recoding(tmp_path):
    """Explicit ENCODING overrides SHAPE_ENCODING; empty SHAPE_ENCODING disables recoding."""
    pytest.importorskip("shapely")
    utf8_path = _write_shapefile(tmp_path, "u", "café".encode(), cpg=b"1252", ldid=0x57)
    cp1252_path = _write_shapefile(tmp_path, "w", "€uro".encode("cp1252"), cpg=b"1252", ldid=0x03)

    tpg.set_gdal_config_options({"SHAPE_ENCODING": "CP1252"})
    assert _pyogrio_raw_field(utf8_path)[1] == "cafÃ©"
    assert _pyogrio_raw_field(utf8_path, encoding="UTF-8")[1] == "café"

    with trio.Env(SHAPE_ENCODING="CP1252"):
        got = terrio.open_vector(utf8_path, options={"ENCODING": "UTF-8"})
        assert got.layers[0].columns()["name"][0] == "café"
        streamed = terrio.open_stream(utf8_path, options={"ENCODING": "UTF-8"}).read_all()
        assert streamed.columns()["name"][0] == "café"

    # SHAPE_ENCODING="" disables recoding (GDAL behavior): raw bytes decoded as ISO-8859-1.
    tpg.set_gdal_config_options({"SHAPE_ENCODING": ""})
    meta_raw, val_raw = _pyogrio_raw_field(cp1252_path)
    assert val_raw == "\x80uro"
    assert meta_raw["encoding"] == "ISO-8859-1"
    assert tpg.read_info(cp1252_path)["encoding"] == "ISO-8859-1"
    # Explicit encoding= still overrides SHAPE_ENCODING="".
    meta_ov, val_ov = _pyogrio_raw_field(cp1252_path, encoding="CP1252")
    assert val_ov == "€uro"
    assert meta_ov["encoding"] == "UTF-8"
    assert tpg.read_info(cp1252_path, encoding="CP1252")["encoding"] == "UTF-8"


def test_cpg_bom_codepage_65001_non_utf8_and_unknown_cpg(tmp_path):
    """Covers .cpg with 65001, CP65001, BOM + UTF-8, BOM-only, non-UTF-8 bytes, and unknown cp."""
    pytest.importorskip("shapely")
    utf8 = "café".encode()
    cp1252 = "€uro".encode("cp1252")

    for stem, cpg in [
        ("cp65001", b"CP65001\r\n"),
        ("ansi65001", b"ANSI 65001"),
        ("bom65001", b"\xef\xbb\xbf65001\n"),
    ]:
        path = _write_shapefile(tmp_path, stem, utf8, cpg=cpg)
        assert terrio.open_vector(path).layers[0].columns()["name"][0] == "café"
        assert _pyogrio_raw_field(path)[1] == "café"
        assert tpg.read_info(path)["encoding"] == "UTF-8"

    # BOM-only .cpg is empty and falls back to LDID 0x03 (Windows-1252).
    bom_only = _write_shapefile(tmp_path, "bom_only", cp1252, cpg=b"\xef\xbb\xbf", ldid=0x03)
    assert _pyogrio_raw_field(bom_only)[1] == "€uro"
    assert tpg.read_info(bom_only)["encoding"] == "UTF-8"

    # Non-UTF-8 .cpg with valid LDID 0x03 matches GDAL: unrecognized bytes stay unrecoded
    # (ISO-8859-1) rather than falling back to LDID, while a valid leading code page decodes.
    bad_utf8 = _write_shapefile(tmp_path, "bad_utf8", cp1252, cpg=b"\xff\xfe", ldid=0x03)
    assert _pyogrio_raw_field(bad_utf8)[1] == "\x80uro"
    assert tpg.read_info(bad_utf8)["encoding"] == "ISO-8859-1"

    prefix_bad = _write_shapefile(tmp_path, "prefix_bad", cp1252, cpg=b"1252\xff", ldid=0x57)
    assert _pyogrio_raw_field(prefix_bad)[1] == "€uro"
    assert tpg.read_info(prefix_bad)["encoding"] == "UTF-8"

    # Unrecognized .cpg leaves text unrecoded (ISO-8859-1) unless overridden.
    unknown = _write_shapefile(tmp_path, "unk", utf8, cpg=b"NO_SUCH_CP")
    assert _pyogrio_raw_field(unknown)[1] == "cafÃ©"
    assert tpg.read_info(unknown)["encoding"] == "ISO-8859-1"
    assert _pyogrio_raw_field(unknown, encoding="UTF-8")[1] == "café"
    assert tpg.read_info(unknown, encoding="UTF-8")["encoding"] == "UTF-8"


def test_encoding_override_across_zip_buffer_spatial_filter_and_field_names(tmp_path):
    """Encoding overrides work on ZIP archives, BytesIO buffers, spatial filters, paging,
    and non-ASCII DBF field names without requiring geopandas."""
    pytest.importorskip("shapely")
    cp1252_val = "€uro".encode("cp1252")
    cp1252_col = "pr€is".encode("cp1252")
    path = _write_shapefile(
        tmp_path, "euro", cp1252_val, cpg=b"UTF-8", ldid=0x57, field_name=cp1252_col
    )
    archive = _zip_shapefile(tmp_path, "euro")

    # Non-ASCII DBF field name decoded via encoding=
    info = tpg.read_info(path, encoding="CP1252")
    assert list(info["fields"]) == ["pr€is"]
    assert info["encoding"] == "UTF-8"

    # ZIP archive path and BytesIO buffer via pyogrio raw reader and open_vector
    meta_zip, val_zip = _pyogrio_raw_field(str(archive), encoding="win1252")
    assert list(meta_zip["fields"]) == ["pr€is"]
    assert val_zip == "€uro"

    meta_buf, val_buf = _pyogrio_raw_field(io.BytesIO(archive.read_bytes()), encoding="1252")
    assert list(meta_buf["fields"]) == ["pr€is"]
    assert val_buf == "€uro"

    ds_zip = terrio.open_vector(f"/vsizip/{archive}/euro.shp", options={"ENCODING": "cp1252"})
    assert ds_zip.layers[0].columns()["pr€is"][0] == "€uro"

    # Spatially filtered open_vector and open_stream
    ds_bbox = terrio.open_vector(path, bbox=(-1.0, -1.0, 1.0, 1.0), options={"ENCODING": "CP1252"})
    assert ds_bbox.layers[0].columns()["pr€is"][0] == "€uro"
    stream_bbox = terrio.open_stream(
        path, bbox=(-1.0, -1.0, 1.0, 1.0), options={"ENCODING": "CP1252"}
    )
    assert stream_bbox.read_all().columns()["pr€is"][0] == "€uro"


def test_multi_shapefile_zip_reports_selected_layer_encoding(tmp_path):
    """A ZIP holding multiple shapefiles reports each selected layer's own encoding."""
    pytest.importorskip("shapely")
    _write_shapefile(tmp_path, "aa_raw", "café".encode(), cpg=None, ldid=0)
    _write_shapefile(tmp_path, "bb_utf8", "café".encode(), cpg=b"UTF-8", ldid=0)
    archive = tmp_path / "multi.zip"
    with zipfile.ZipFile(archive, "w") as zf:
        for stem in ("aa_raw", "bb_utf8"):
            for ext in ("shp", "shx", "dbf", "cpg"):
                member = tmp_path / f"{stem}.{ext}"
                if member.exists():
                    zf.write(member, f"{stem}.{ext}")

    with warnings.catch_warnings():
        warnings.simplefilter("ignore")
        assert tpg.read_info(str(archive))["encoding"] == "ISO-8859-1"
    assert tpg.read_info(str(archive), layer="aa_raw")["encoding"] == "ISO-8859-1"
    assert tpg.read_info(str(archive), layer="bb_utf8")["encoding"] == "UTF-8"
    assert tpg.read_info(str(archive), layer="aa_raw", encoding="UTF-8")["encoding"] == "UTF-8"


@pytest.mark.parametrize(
    ("alias", "raw", "expected"),
    [
        ("utf-8", "café".encode(), "café"),
        ("utf8", "café".encode(), "café"),
        ("65001", "café".encode(), "café"),
        ("cp1252", "€uro".encode("cp1252"), "€uro"),
        ("windows-1252", "€uro".encode("cp1252"), "€uro"),
        ("win1252", "€uro".encode("cp1252"), "€uro"),
        ("latin-1", "Zürich".encode("latin-1"), "Zürich"),
        ("iso-8859-1", "Zürich".encode("latin-1"), "Zürich"),
        ("cp1251", "Привет".encode("cp1251"), "Привет"),
        ("koi8-r", "Привет".encode("koi8-r"), "Привет"),
        ("cp932", "日本".encode("cp932"), "日本"),
        ("windows-31j", "日本".encode("cp932"), "日本"),
        ("gbk", "中文".encode("gbk"), "中文"),
    ],
)
def test_encoding_aliases(tmp_path, alias, raw, expected):
    path = _write_shapefile(tmp_path, "alias", raw, cpg=None, ldid=0)
    ds = terrio.open_vector(path, options={"ENCODING": alias})
    assert ds.layers[0].columns()["name"][0] == expected
    assert _pyogrio_raw_field(path, encoding=alias)[1] == expected


def test_invalid_explicit_encoding_raises_error(tmp_path):
    pytest.importorskip("shapely")
    path = _write_shapefile(tmp_path, "bad", b"hello", cpg=b"UTF-8")

    for bad in ("NO_SUCH_ENCODING", "", "   ", "1252garbage", "UTF-8-BOGUS", "shift_jis"):
        with pytest.raises(terrio.InvalidArgumentError, match="unsupported shapefile encoding"):
            terrio.open_vector(path, options={"ENCODING": bad})
        with pytest.raises(terrio.InvalidArgumentError, match="unsupported shapefile encoding"):
            terrio.open_stream(path, options={"ENCODING": bad})
        with pytest.raises(ValueError, match="unsupported shapefile encoding"):
            _pyogrio_raw_field(path, encoding=bad)
        with pytest.raises(ValueError, match="unsupported shapefile encoding"):
            tpg.read_info(path, encoding=bad)

    with pytest.raises(ValueError, match="'encoding' parameter must be a str"):
        tpg.read_info(path, encoding=1252)


def test_read_dataframe_encoding_override_and_shape_encoding(tmp_path):
    """End-to-end `terrio.pyogrio.read_dataframe` tests (requires geopandas)."""
    pytest.importorskip("geopandas")
    utf8 = "café".encode()
    cp1252 = "€uro".encode("cp1252")
    cp1252_col = "pr€is".encode("cp1252")

    raw_path = _write_shapefile(tmp_path, "raw", utf8, cpg=None, ldid=0)
    assert tpg.read_dataframe(raw_path, read_geometry=False)["name"][0] == "cafÃ©"
    assert tpg.read_dataframe(raw_path, read_geometry=False, encoding="UTF-8")["name"][0] == "café"

    tpg.set_gdal_config_options({"SHAPE_ENCODING": "UTF-8"})
    assert tpg.read_dataframe(raw_path, read_geometry=False)["name"][0] == "café"
    tpg.set_gdal_config_options({"SHAPE_ENCODING": ""})
    assert tpg.read_dataframe(raw_path, read_geometry=False)["name"][0] == "cafÃ©"
    assert tpg.read_dataframe(raw_path, read_geometry=False, encoding="UTF-8")["name"][0] == "café"
    tpg.set_gdal_config_options({"SHAPE_ENCODING": None})

    euro_path = _write_shapefile(
        tmp_path, "euro", cp1252, cpg=b"UTF-8", ldid=0x57, field_name=cp1252_col
    )
    archive = _zip_shapefile(tmp_path, "euro")

    for kwargs in [
        {"read_geometry": True},
        {"bbox": (-1.0, -1.0, 1.0, 1.0)},
        {"skip_features": 0, "max_features": 1},
        {"use_arrow": True},
    ]:
        gdf = tpg.read_dataframe(euro_path, encoding="windows-1252", **kwargs)
        assert list(gdf.columns) == ["pr€is", "geometry"]
        assert gdf["pr€is"].iloc[0] == "€uro"

    assert tpg.read_dataframe(str(archive), encoding="win1252")["pr€is"].iloc[0] == "€uro"
    assert (
        tpg.read_dataframe(io.BytesIO(archive.read_bytes()), encoding="1252")["pr€is"].iloc[0]
        == "€uro"
    )

    with pytest.raises(ValueError, match="unsupported shapefile encoding"):
        tpg.read_dataframe(raw_path, read_geometry=False, encoding="NO_SUCH_ENCODING")
    with pytest.raises(ValueError, match="'encoding' parameter must be a str"):
        tpg.read_dataframe(raw_path, read_geometry=False, encoding=1252)


def test_shapefile_without_dbf_falls_back_to_utf8_encoding(tmp_path):
    """A `.shp` without a `.dbf` has no declared DBF encoding and must not panic."""
    pytest.importorskip("shapely")
    shp = _write_shapefile(tmp_path, "nodbf", b"hello", cpg=None, ldid=0)
    Path(shp).with_suffix(".dbf").unlink()
    info = tpg.read_info(shp)
    assert info["encoding"] == "UTF-8"
    assert info["features"] == 1
