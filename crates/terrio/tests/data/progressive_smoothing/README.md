# Progressive JPEG smoothing fixtures

Synthetic progressive 4:2:0 JPEGs with DC-only scans, whose luma block-row count is not a
multiple of the luma vertical sampling factor (a partial last iMCU row). Used by
`smoothing_partial_last_mcu_row_matches_libjpeg` in `crates/terrio/src/jpeg/tests.rs`.

- `dc_only_420_40x17.jpg`: 40 x 17 (3 luma block rows, 2 iMCU rows).
- `dc_only_420_37x40.jpg`: 37 x 40 (5 luma block rows, 3 iMCU rows).
- `*.png`: libjpeg-turbo 3.2.1 `djpeg -ppm` output at full resolution, and `*_half.png` with
  `-scale 1/2`, stored losslessly as 8-bit RGB PNG. GDAL 3.12.1 (libjpeg-turbo 3.1.2) reads the
  same full-resolution pixels.

Reproduce with NumPy and the libjpeg-turbo command-line tools:

```python
import numpy as np, subprocess
rng = np.random.default_rng(7)
# The generator draws in sequence: the fixtures are the 1st and 4th images of this loop.
for w, h in [(40, 17), (40, 20), (40, 24), (37, 40)]:
    yy, xx = np.mgrid[0:h, 0:w]
    img = np.stack([(xx * 6 + yy * 3) % 256, (yy * 9) % 256, (xx * 4 + 40) % 256], -1)
    img = np.clip(img + rng.integers(-30, 30, img.shape), 0, 255).astype(np.uint8)
    open(f"s_{w}x{h}.ppm", "wb").write(f"P6\n{w} {h}\n255\n".encode() + img.tobytes())
```

```sh
printf '0,1,2: 0-0, 0, 0;\n' > dc_only.txt
cjpeg -quality 85 -sample 2x2,1x1,1x1 -outfile base.jpg s_40x17.ppm
jpegtran -scans dc_only.txt -outfile dc_only_420_40x17.jpg base.jpg
djpeg -ppm dc_only_420_40x17.jpg > dc_only_420_40x17.ppm
djpeg -ppm -scale 1/2 dc_only_420_40x17.jpg > dc_only_420_40x17_half.ppm
python -c "from PIL import Image; [Image.open(f + '.ppm').save(f + '.png') for f in ('dc_only_420_40x17', 'dc_only_420_40x17_half')]"
```
