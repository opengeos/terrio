"""A row writer (`GeoTiffWriter`, `CogWriter`) over an existing file writes beside it and
renames over it on `close`: one dropped before (an exception in the loop that writes the rows)
leaves the file, and its `.aux.xml`, as they were; a finished one replaces both."""

import os

import numpy as np
import pytest

from terrio import _terrio
from terrio.rio.transform import from_origin

T = from_origin(500000, 4100000, 30, 30)
ROWS, WIDTH = 64, 32


def _write(writer, path, value, rows=ROWS, close=True):
    w = getattr(_terrio, writer)(
        str(path), WIDTH, ROWS, 1, "uint8", T.to_gdal(), compress="deflate"
    )
    w.write(np.full((rows, WIDTH), value, "uint8"))
    if close:
        w.close()
    return w


@pytest.mark.parametrize("writer", ["GeoTiffWriter", "CogWriter"])
@pytest.mark.parametrize("sidecar", [False, True])
@pytest.mark.parametrize("existing", [False, True])
def test_a_writer_left_unfinished_keeps_the_file_it_replaces(tmp_path, writer, sidecar, existing):
    out = tmp_path / "out.tif"
    aux = tmp_path / "out.tif.aux.xml"
    _write(writer, tmp_path / "fresh.tif", 7)
    new = (tmp_path / "fresh.tif").read_bytes()
    if existing:
        _write(writer, out, 1)
    old = out.read_bytes() if existing else None
    if sidecar:
        aux.write_text("<PAMDataset/>")
    before = sorted(os.listdir(tmp_path))
    try:
        w = _write(writer, out, 7, rows=ROWS // 2, close=False)
        raise RuntimeError("the loop that writes the rows fails")
    except RuntimeError:
        pass
    del w
    if existing:
        assert out.read_bytes() == old
        assert sorted(os.listdir(tmp_path)) == before
    _write(writer, out, 7)
    assert out.read_bytes() == new
    # A finished write over a file (the one an unfinished write left, when none was there)
    # replaces its sidecar.
    assert not aux.exists()
    assert sorted(os.listdir(tmp_path)) == sorted((set(before) | {"out.tif"}) - {"out.tif.aux.xml"})


@pytest.mark.skipif(os.name == "nt", reason="symlinks need a privilege on Windows")
@pytest.mark.parametrize("writer", ["GeoTiffWriter", "CogWriter"])
def test_a_writer_over_a_symlink_replaces_its_target(tmp_path, writer):
    target, link = tmp_path / "target.tif", tmp_path / "link.tif"
    _write(writer, target, 1)
    old = target.read_bytes()
    link.symlink_to("target.tif")
    _write(writer, link, 7, rows=ROWS // 2, close=False)
    assert target.read_bytes() == old
    _write(writer, link, 7)
    assert link.is_symlink()
    _write(writer, tmp_path / "fresh.tif", 7)
    assert target.read_bytes() == (tmp_path / "fresh.tif").read_bytes()


OLD_AUX = (
    '<PAMDataset><Metadata><MDI key="OLD">yes</MDI></Metadata><PAMRasterBand band="1">'
    "<Description>old</Description><NoDataValue>5</NoDataValue><Offset>10</Offset><Scale>2</Scale>"
    '<Metadata><MDI key="STATISTICS_MEAN">42</MDI></Metadata></PAMRasterBand></PAMDataset>'
)


@pytest.mark.parametrize("writer", ["GeoTiffWriter", "CogWriter"])
def test_a_writer_over_a_file_drops_its_old_sidecar_values(tmp_path, writer):
    """The old file's nodata, scale, offset, statistics and metadata are not the new file's."""
    import terrio.rio as rio

    def read(path):
        with rio.open(path) as d:
            return (d.nodata, d.scales, d.offsets, d.descriptions, d.tags(1), d.tags(), d.read())

    px = (np.arange(ROWS * WIDTH) % 7).astype("uint8").reshape(ROWS, WIDTH)

    def write(path):
        w = getattr(_terrio, writer)(str(path), WIDTH, ROWS, 1, "uint8", T.to_gdal())
        w.write(px)
        w.close()

    write(tmp_path / "fresh.tif")
    out = tmp_path / "out.tif"
    _write(writer, out, 1)
    (tmp_path / "out.tif.aux.xml").write_text(OLD_AUX)
    assert read(out)[0] == 5
    write(out)
    assert not (tmp_path / "out.tif.aux.xml").exists()
    fresh, now = read(tmp_path / "fresh.tif"), read(out)
    assert now[:6] == fresh[:6]
    np.testing.assert_array_equal(now[6], fresh[6])
