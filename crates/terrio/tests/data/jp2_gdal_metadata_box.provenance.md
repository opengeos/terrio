# Provenance: jp2_gdal_metadata_box.jp2

Generated locally with GDAL 3.12.1 (Python bindings, numpy) for `tests/jp2_gdal_metadata_box.rs`;
not downloaded. An 8 x 8 UInt16 JPEG 2000 file of two bands written by GDAL's JP2OpenJPEG driver
with `WRITE_METADATA=YES` and `GDAL_PAM_ENABLED=NO`: the dataset's metadata is in a top-level
`xml ` box holding a `<GDALMultiDomainMetadata>` document, and the band descriptions and items,
which GDAL keeps in a `.aux.xml` sidecar, are not kept at all.

`GDAL_PAM_ENABLED=NO gdalinfo -json -mdd all jp2_gdal_metadata_box.jp2` reports the dataset items
`DS_KEY=ds_value`, `ESCAPED=a<b & "c"` and `NETCDF_DIM_time_VALUES={101,102}`, the `MY_DOMAIN`
domain's `DOM_KEY=dom_value`, and no band description or default-domain band item.

```python
import sys

import numpy as np
from osgeo import gdal

gdal.UseExceptions()
m = gdal.GetDriverByName("MEM").Create("", 8, 8, 2, gdal.GDT_UInt16)
m.SetGeoTransform([100, 1, 0, 200, 0, -1])
m.SetMetadata({"DS_KEY": "ds_value", "NETCDF_DIM_time_VALUES": "{101,102}", "ESCAPED": "a<b & \"c\""})
m.SetMetadataItem("DOM_KEY", "dom_value", "MY_DOMAIN")
for b in (1, 2):
    band = m.GetRasterBand(b)
    band.WriteArray(np.arange(64, dtype="uint16").reshape(8, 8) * b)
    band.SetDescription(f"band{b}_desc")
    band.SetMetadataItem("NETCDF_DIM_time", str(100 + b))
gdal.SetConfigOption("GDAL_PAM_ENABLED", "NO")
gdal.GetDriverByName("JP2OpenJPEG").CreateCopy(sys.argv[1], m, options=["WRITE_METADATA=YES"])
```
