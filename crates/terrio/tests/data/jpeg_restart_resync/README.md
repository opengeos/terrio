# JPEG restart resynchronization fixtures

64 x 48 baseline and progressive 4:2:0 JPEGs with a restart marker after every MCU, corrupted
so that libjpeg must resynchronize (`jpeg_resync_to_restart` in libjpeg-turbo's
`src/jdmarker.c`). Used by `restart_resync_matches_libjpeg` in
`crates/terrio/src/jpeg/tests.rs`, and compared with GDAL by the `png-jpeg-reads` suite of
`scripts/conformance.py` (`scripts/compare_png_jpeg_with_gdal.py`, which also applies the same
corruptions to the 1031 x 133 restart-interval files in `../jpeg_sampling`).

`corrupt_restart` and `RESYNC_CASES` in `scripts/compare_png_jpeg_with_gdal.py` define each
file: a restart interval cut short by the following segment, or one restart marker renumbered.

- `baseline_truncated_eoi`: the sixth restart interval cut halfway, then `EOI`.
- `baseline_truncated_at_marker_eoi`: the scan's data cut at its fifth restart marker, then `EOI`.
- `baseline_rst_two_ahead`, `baseline_rst_one_behind`, `baseline_rst_four_ahead`: the third
  restart marker (`RST2`) renumbered `RST4`, `RST1` and `RST6`.
- `progressive_dc_truncated_dht`: the DC first scan's fifth interval cut halfway, then `DHT`.
- `progressive_ac_refine_truncated_sos`: the luma AC refinement scan's twentieth interval cut
  halfway, then the next scan's `SOS`.
- `progressive_ac_refine_truncated_eoi`: the last scan's thirtieth interval cut halfway, then
  `EOI`.
- `progressive_ac_first_rst_two_ahead`, `progressive_ac_first_rst_one_behind`: the tenth restart
  marker (`RST1`) of the luma AC 1-5 first scan renumbered `RST3` and `RST0`.
- `*.png`: libjpeg-turbo 3.2.1 `djpeg -ppm` output, stored losslessly as 8-bit RGB PNG. GDAL
  3.12.1 decodes the same pixels.

Reproduce from the repository root with NumPy, Pillow, GDAL's Python bindings and the terrio
Python package (which the comparison script imports), and the libjpeg-turbo 3.2.1 tools:

```python
import importlib.util, subprocess
import numpy as np
from PIL import Image

spec = importlib.util.spec_from_file_location("cmp", "scripts/compare_png_jpeg_with_gdal.py")
cmp = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cmp)

w, h = 64, 48
rng = np.random.default_rng(1495)
yy, xx = np.mgrid[0:h, 0:w]
img = np.stack([xx * 255 // (w - 1), yy * 255 // (h - 1), ((np.hypot(xx - 32, yy - 24) // 6) % 2) * 160 + 40], -1)
img = np.clip(img + rng.integers(-8, 9, (h, w, 3)), 0, 255).astype(np.uint8)
open("src.ppm", "wb").write(f"P6\n{w} {h}\n255\n".encode() + img.tobytes())
subprocess.run(["cjpeg", "-quality", "75", "-restart", "1B", "-outfile", "baseline.jpg", "src.ppm"], check=True)
subprocess.run(["cjpeg", "-quality", "75", "-restart", "1B", "-progressive", "-outfile", "progressive.jpg", "src.ppm"], check=True)
for name, progressive, scan, marker, change in cmp.RESYNC_CASES:
    base = open("progressive.jpg" if progressive else "baseline.jpg", "rb").read()
    open(f"{name}.jpg", "wb").write(cmp.corrupt_restart(base, scan, marker, change))
    # djpeg exits with status 2 after its "Corrupt JPEG data" warning.
    ppm = subprocess.run(["djpeg", "-ppm", f"{name}.jpg"], capture_output=True).stdout.split(b"\n", 3)[3]
    Image.fromarray(np.frombuffer(ppm, np.uint8).reshape(h, w, 3)).save(f"{name}.png", optimize=True)
```
