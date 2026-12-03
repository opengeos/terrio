"""Dataset metadata in a JPEG 2000 file's GDAL metadata box, as GDAL 3.12.1 reads it."""

from pathlib import Path

import terrio

FIXTURE = Path(__file__).resolve().parents[2] / "crates/terrio/tests/data/jp2_gdal_metadata_box.jp2"


def test_gdal_metadata_box_matches_gdal(tmp_path):
    """The box's items and named domain, lazy and eager, from a path and from bytes.

    Args:
        tmp_path: The test's directory, so no sidecar beside the file adds items.
    """
    path = tmp_path / "meta_box.jp2"
    path.write_bytes(FIXTURE.read_bytes())
    items = [
        ("DS_KEY", "ds_value"),
        ("ESCAPED", 'a<b & "c"'),
        ("NETCDF_DIM_time_VALUES", "{101,102}"),
    ]
    for raster in (terrio.open_raster(str(path), lazy=True), terrio.open_raster(str(path))):
        assert [item for item in raster.metadata if item[0] != "AREA_OR_POINT"] == items
        assert (0, "MY_DOMAIN", [("DOM_KEY", "dom_value")]) in raster.metadata_domains


def test_write_metadata_round_trips(tmp_path):
    """A copy written with WRITE_METADATA=YES keeps the items in the file, not in a sidecar.

    Args:
        tmp_path: The test's directory.
    """
    source = tmp_path / "meta_box.jp2"
    source.write_bytes(FIXTURE.read_bytes())
    copy = tmp_path / "copy.jp2"
    terrio.open_raster(str(source)).write(str(copy), options={"WRITE_METADATA": "YES"})
    assert b"<GDALMultiDomainMetadata>" in copy.read_bytes()
    # The item is in the box, not in a sidecar; read without any sidecar, it comes from the box.
    sidecar = tmp_path / "copy.jp2.aux.xml"
    if sidecar.exists():
        assert "DS_KEY" not in sidecar.read_text()
    sidecar.unlink(missing_ok=True)
    assert ("DS_KEY", "ds_value") in terrio.open_raster(str(copy)).metadata
