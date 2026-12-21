"""A row writer (`GeoTiffWriter`, `CogWriter`) over an existing file writes beside it and
renames over it on `close`: one dropped before (an exception in the loop that writes the rows)
leaves the file, and its `.aux.xml`, as they were."""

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
    assert aux.exists() == sidecar
    assert sorted(os.listdir(tmp_path)) == sorted(before + ([] if existing else ["out.tif"]))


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
