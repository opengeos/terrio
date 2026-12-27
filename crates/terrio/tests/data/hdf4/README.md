# HDF4 fixtures

Small files that exercise the HDF4 driver (`src/drivers/hdf4/`), all of made-up numbers.

| Files | Made by |
|---|---|
| `hdf4_data`, `hdf4_old`, `hdf4_tables`, `hdf4_colours`, `hdf4_images`, `hdf4_outside`, `eos` | `make_hdf4.c`, with the HDF4 and HDF-EOS2 libraries |
| `hdf4_szip` | the same library built with szip |
| `grids` | `make_grids.c`, with the HDF-EOS2 library |
| `by_gdal`, `by_gdal_bands` | GDAL 3.13.4's `HDF4Image` driver, with `RANK=3` and `RANK=2`: 30 by 20 pixels, three bands, each counting up from 100 times its number |

A `.tsv` file says what HDF4's own library reads in the `.hdf` file next to it: for each dataset its path,
shape, and the 64-bit FNV-1a hash of its values as little-endian bytes. `expected.txt` is the list of
subdatasets of `grids.hdf`, names and descriptions, that `gdalinfo` 3.13.4 prints.
