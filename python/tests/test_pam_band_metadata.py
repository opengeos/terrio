"""Band metadata from PAM .aux.xml sidecars, as GDAL 3.13.2 reads them."""

import numpy as np
import pytest

import terrio

GT = (100.0, 1.0, 0.0, 200.0, 0.0, -1.0)

# The sidecar GDAL 3.13.2 writes for a read-only file given these items, with a named domain.
AUX = """<PAMDataset>
  <Metadata>
    <MDI key="DS_KEY">ds_value</MDI>
  </Metadata>
  <Metadata domain="CUSTOM"><MDI key="C_KEY">c &amp; value</MDI></Metadata>
  <PAMRasterBand band="1">
    <Description>band1_desc</Description>
    <UnitType>m</UnitType>
    <Offset>10</Offset>
    <Scale>0.5</Scale>
    <Metadata>
      <MDI key="NETCDF_DIM_time">101</MDI>
    </Metadata>
  </PAMRasterBand>
  <PAMRasterBand band="2">
    <Description>band2_desc</Description>
    <Metadata>
      <MDI key="NETCDF_DIM_time">102</MDI>
    </Metadata>
  </PAMRasterBand>
</PAMDataset>
"""


@pytest.mark.parametrize("name", ["pam.tif", "pam.png"])
def test_sidecar_band_metadata_matches_gdal(tmp_path, name):
    """Descriptions, scales, offsets, units and items from the sidecar, lazy and eager.

    Args:
        tmp_path: The test's directory.
        name: The raster's file name, whose extension picks the format.
    """
    path = tmp_path / name
    data = np.ones((2, 4, 4), dtype="uint8")
    terrio.Raster.from_array(data, GT).write(str(path))
    (tmp_path / f"{name}.aux.xml").write_text(AUX)
    for raster in (terrio.open_raster(str(path), lazy=True), terrio.open_raster(str(path))):
        assert ("DS_KEY", "ds_value") in raster.metadata
        assert (0, "CUSTOM", [("C_KEY", "c & value")]) in raster.metadata_domains
        first, second = raster.band_metadata
        assert first["description"] == "band1_desc"
        assert (first["scale"], first["offset"], first["unit"]) == (0.5, 10.0, "m")
        assert first["items"] == {"NETCDF_DIM_time": "101"}
        assert second["description"] == "band2_desc"
        assert "scale" not in second and "unit" not in second
        assert second["items"] == {"NETCDF_DIM_time": "102"}


def test_png_write_keeps_band_metadata(tmp_path):
    """A PNG's sidecar keeps the band metadata Raster.write is given.

    Args:
        tmp_path: The test's directory.
    """
    path = tmp_path / "out.png"
    data = np.ones((1, 4, 4), dtype="uint8")
    terrio.Raster.from_array(data, GT).write(
        str(path),
        band_metadata=[
            {
                "description": "elevation",
                "scale": 0.5,
                "offset": 10.0,
                "unit": "m",
                "items": {"K": "v"},
            }
        ],
    )
    aux = (tmp_path / "out.png.aux.xml").read_text()
    assert "<Description>elevation</Description>" in aux
    (band,) = terrio.open_raster(str(path)).band_metadata
    assert (band["description"], band["scale"], band["offset"], band["unit"]) == (
        "elevation",
        0.5,
        10.0,
        "m",
    )
    assert band["items"] == {"K": "v"}
