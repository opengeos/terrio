# Provenance: hfa_gdal_metadata.img

Generated locally with GDAL 3.12.1 (Python bindings, numpy) for `tests/hfa_band_metadata.rs`; not
downloaded. A 4 x 4 Byte ERDAS Imagine file of two bands written by GDAL's HFA driver with
`GDAL_PAM_ENABLED=NO`, so everything it holds is in the file: the dataset items in the root's
`GDAL_MetaData` table, each band's items in its layer's `GDAL_MetaData` table, its description as
the layer's name, and band 2's color table in its `Descriptor_Table`.

`GDAL_PAM_ENABLED=NO gdalinfo -json hfa_gdal_metadata.img` reports:

| | Description | Metadata (default domain) |
| --- | --- | --- |
| Dataset | | `ANOTHER=x y`, `DS_KEY=ds_value` |
| Band 1 | `band1_desc` | `EMPTY=`, `LAYER_TYPE=athematic`, `NETCDF_DIM_time=101` |
| Band 2 | `band2_desc` | `EMPTY=`, `LAYER_TYPE=thematic`, `NETCDF_DIM_time=102` (and a 4-entry color table) |

`gdal_translate hfa_gdal_metadata.img copy.tif` keeps the same items in the GeoTIFF but the empty
`EMPTY` ones.

```python
import sys

import numpy as np
from osgeo import gdal

gdal.UseExceptions()
m = gdal.GetDriverByName("MEM").Create("", 4, 4, 2, gdal.GDT_Byte)
m.SetGeoTransform([100, 1, 0, 200, 0, -1])
m.SetMetadata({"DS_KEY": "ds_value", "ANOTHER": "x y"})
for b in (1, 2):
    band = m.GetRasterBand(b)
    band.WriteArray(np.arange(16, dtype="uint8").reshape(4, 4) + b)
    band.SetDescription(f"band{b}_desc")
    band.SetMetadataItem("NETCDF_DIM_time", str(100 + b))
    band.SetMetadataItem("EMPTY", "")
band = m.GetRasterBand(2)
ct = gdal.ColorTable()
for i in range(4):
    ct.SetColorEntry(i, (i * 10, 20, 30, 255))
band.SetRasterColorTable(ct)
band.SetMetadataItem("LAYER_TYPE", "thematic")
gdal.SetConfigOption("GDAL_PAM_ENABLED", "NO")
gdal.GetDriverByName("HFA").CreateCopy(sys.argv[1], m)
```
