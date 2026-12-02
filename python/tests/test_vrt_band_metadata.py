"""Band metadata a VRT declares, as GDAL 3.13.2 reports it with GDAL_PAM_ENABLED=NO."""

import numpy as np

import terrio

GT = (100.0, 1.0, 0.0, 200.0, 0.0, -1.0)

VRT = """<VRTDataset rasterXSize="4" rasterYSize="4">
  <Metadata domain="CUSTOM_DS"><MDI key="DOMAIN_KEY">dv</MDI></Metadata>
  <Metadata><MDI key="DS_KEY">ds_value</MDI></Metadata>
  <VRTRasterBand dataType="Float32" band="1">
    <Metadata domain="CUSTOM"><MDI key="C_KEY">c &amp; value</MDI></Metadata>
    <Metadata><MDI key="NETCDF_DIM_time">101</MDI></Metadata>
    <Description>band1_desc</Description>
    <UnitType>m</UnitType>
    <Offset>10</Offset>
    <Scale>0.5</Scale>
    <SimpleSource>
      <SourceFilename relativeToVRT="1">source.tif</SourceFilename>
      <SourceBand>1</SourceBand>
    </SimpleSource>
  </VRTRasterBand>
  <VRTRasterBand dataType="Float32" band="2">
    <SimpleSource>
      <SourceFilename relativeToVRT="1">source.tif</SourceFilename>
      <SourceBand>1</SourceBand>
    </SimpleSource>
  </VRTRasterBand>
</VRTDataset>
"""


def test_vrt_band_metadata_matches_gdal(tmp_path):
    """The VRT's own band elements and domains, not its source's.

    Args:
        tmp_path: The test's directory.
    """
    data = np.ones((1, 4, 4), dtype="float32")
    terrio.Raster.from_array(data, GT).write(
        str(tmp_path / "source.tif"),
        band_metadata=[{"description": "source", "scale": 9.0, "unit": "ft"}],
    )
    path = tmp_path / "meta.vrt"
    path.write_text(VRT)
    for raster in (terrio.open_raster(str(path), lazy=True), terrio.open_raster(str(path))):
        first, second = raster.band_metadata
        assert first["description"] == "band1_desc"
        assert (first["scale"], first["offset"], first["unit"]) == (0.5, 10.0, "m")
        assert first["items"] == {"NETCDF_DIM_time": "101"}
        assert second["description"] is None and second["items"] == {}
        assert not {"scale", "offset", "unit"} & second.keys()
        assert sorted(raster.metadata_domains) == [
            (0, "CUSTOM_DS", [("DOMAIN_KEY", "dv")]),
            (1, "CUSTOM", [("C_KEY", "c & value")]),
        ]
