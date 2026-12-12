# Provenance: cog_copy fixtures

Generated locally with GDAL 3.8.4 (Python bindings, numpy); not downloaded. 256 x 192 Byte,
64-pixel DEFLATE tiles, EPSG:32631, overviews by 2 and 4 (AVERAGE), internal masks
(`GDAL_TIFF_INTERNAL_MASK=YES`) hiding every seventh pixel of a diagonal pattern.

| Fixture | Contents |
| --- | --- |
| `mask_after_overviews.tif` | per-dataset mask written after the overviews, which therefore have no mask of their own |
| `overview_mask_only.tif` | no mask on the full resolution; the first overview has a mask of its own |
