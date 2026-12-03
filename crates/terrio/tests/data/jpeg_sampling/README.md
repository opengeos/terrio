# JPEG chroma sampling and restart interval fixtures

Baseline and progressive 1031 x 133 YCbCr JPEGs that GDAL's JPEG driver cannot write: it writes
4:2:0 chroma subsampling only and no restart interval. Read by the `png-jpeg-reads` suite of
`scripts/conformance.py` (`scripts/compare_png_jpeg_with_gdal.py`), which compares terrio's
reads (whole, windows, bands and every DCT-scaled overview) with GDAL's. The width gives the
1/2, 1/4 and 1/8 overviews (`width / 8 >= 128`); neither size is a multiple of an MCU.

- `*_422_*`: luma sampled 2x1 (4:2:2).
- `*_440_*`: luma sampled 1x2 (4:4:0).
- `*_444_*`: luma sampled 1x1 (4:4:4).
- `*_420_dri7_*`: 4:2:0 with a restart marker every 7 MCUs.

Written with libjpeg-turbo 3.2.1 `cjpeg` from this image:

```python
import numpy as np
w, h = 1031, 133
rng = np.random.default_rng(1500)
yy, xx = np.mgrid[0:h, 0:w]
r = xx * 255 // (w - 1)
g = yy * 255 // (h - 1)
b = ((np.hypot(xx - 515, yy - 66) // 12) % 2) * 160 + 40
img = np.stack([r, g, b], -1) + rng.integers(-3, 4, (h, w, 3))
img = np.clip(img, 0, 255).astype(np.uint8)
open("src.ppm", "wb").write(f"P6\n{w} {h}\n255\n".encode() + img.tobytes())
```

```sh
for s in 422:2x1 440:1x2 444:1x1; do
  cjpeg -quality 75 -sample ${s#*:},1x1,1x1 -outfile baseline_${s%:*}_1031x133.jpg src.ppm
  cjpeg -quality 75 -sample ${s#*:},1x1,1x1 -progressive -outfile progressive_${s%:*}_1031x133.jpg src.ppm
done
cjpeg -quality 75 -restart 7B -outfile baseline_420_dri7_1031x133.jpg src.ppm
cjpeg -quality 75 -restart 7B -progressive -outfile progressive_420_dri7_1031x133.jpg src.ppm
```
