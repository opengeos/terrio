# Training Models

How to feed a model with terrio: image patches from GeoTIFFs, time series from STAC items, and
embeddings from GeoParquet. The examples use [PyTorch](https://pytorch.org); the parts that read
the data return NumPy arrays, which other frameworks take too.

## Patches from GeoTIFFs

[`terrio.rio`](rasterio.md) has rasterio's API. A window read decodes only the tiles it covers,
from a local file or, by range requests, from a [remote one](remote-data.md).

```python
import functools
import glob

import numpy as np
import torch
from torch.utils.data import DataLoader, Dataset
import terrio.rio as rio
from terrio.rio.windows import Window

SIZE = 256


@functools.lru_cache(maxsize=32)  # the files each worker keeps open
def open_image(path):
    return rio.open(path)


class Patches(Dataset):
    """Patches at random places of images of one size."""

    def __init__(self, paths, length, seed=0):
        with rio.open(paths[0]) as src:
            height, width = src.shape
        rng = np.random.default_rng(seed)
        self.paths = paths
        self.image = rng.integers(len(paths), size=length)
        self.row = rng.integers(height - SIZE + 1, size=length)
        self.col = rng.integers(width - SIZE + 1, size=length)

    def __len__(self):
        return len(self.image)

    def __getitem__(self, i):
        src = open_image(self.paths[self.image[i]])
        window = Window(self.col[i], self.row[i], SIZE, SIZE)
        return torch.from_numpy(src.read(window=window).astype("float32"))


if __name__ == "__main__":
    paths = sorted(glob.glob("images/*.tif"))  # or a list of URLs
    patches = Patches(paths, length=10_000)
    for batch in DataLoader(patches, batch_size=32, num_workers=8):
        ...
```

- `open_image` opens each file once in each worker, which keeps it open from one patch to the next.
  A file opened before, in `__init__` for example, can be sent to the workers too: each opens it
  again.
- terrio can be used in the main process before the workers start, also with `fork`.

### Workers, threads and memory

Reads of 256 x 256 patches at random places of 24 Cloud Optimized GeoTIFFs (4096 x 4096 pixels, 4
bands of `uint16`, DEFLATE, tiles of 512 pixels) on a local disk, with 16 cores:

| Settings | Workers | Patches per second | Memory of all processes |
|---|---|---|---|
| Default | 4 | 178 | 1.0 GB |
| Default | 8 | 213 | 1.6 GB |
| One thread per worker (`RAYON_NUM_THREADS=1`) | 4 | 120 | 0.8 GB |
| One thread per worker | 8 | 200 | 1.4 GB |
| `TERRIO_CACHEMAX=256M` | 8 | 218 | 3.5 GB |

- Keep the default number of threads unless the workers already use every core.
- The [cache of decoded tiles](remote-data.md#decoded-block-cache) (64 MiB for each worker) is
  enough for random patches, which seldom share a tile. A cache four times larger gives the same
  speed and takes more than twice the memory.
- A patch decodes every tile it touches whole: 2.2 tiles of 512 pixels on average for 256 x 256
  pixels at a random place, or 4 tiles of 256 pixels, which hold less than half as many pixels.

## Time series from STAC items

[`open_stac`](xarray.md#stac-items-as-a-cube) makes one lazy cube of the items of a search, on one
grid. A sample is a small area at all dates:

```python
import json
import urllib.request

import terrio.xarray as txr


def search(bbox, dates):  # the first 100 items
    query = {"collections": ["sentinel-2-l2a"], "bbox": bbox, "datetime": dates, "limit": 100}
    request = urllib.request.Request(
        "https://earth-search.aws.element84.com/v1/search",
        json.dumps(query).encode(),
        {"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(request) as response:
        return json.load(response)["features"]


place = (5.700, 45.180, 5.733, 45.203)
items = search(place, "2024-06-01T00:00:00Z/2024-08-31T23:59:59Z")
bands = ["red", "green", "blue", "nir"]
cube = txr.open_stac(items, bands, geometry=place, merge_days=True, chunks=True)
sample = cube.to_array("band").transpose("time", "band", "y", "x").compute()
```

`sample` has 37 dates, 4 bands and 265 x 269 pixels. Only the tiles over the place are fetched. For
samples read more than once, write the cube to a local Zarr store first, in chunks of one size:

```python
import xarray as xr

cube.chunk({"time": 16, "y": 128, "x": 128}).to_zarr("cube.zarr")
cube = xr.open_zarr("cube.zarr", decode_coords="all", mask_and_scale=False)[bands]
```

`[bands]` puts the bands back in their order, as a Zarr store lists them by name. `decode_coords`
keeps the CRS, and `mask_and_scale=False` the stored type (nodata becomes NaN without it).

## Embeddings from GeoParquet

`pyogrio.read_arrow` reads the columns asked for only, as Arrow arrays. A column of lists of one
length becomes a matrix without making Python objects of its values:

```python
import pyarrow.compute as pc
from terrio import pyogrio

meta, table = pyogrio.read_arrow("embeddings.parquet", columns=["embedding"], read_geometry=False)
column = table["embedding"].combine_chunks()
if len(pc.unique(pc.list_value_length(column))) != 1:  # a missing list has no length
    raise ValueError("every row needs an embedding of the same length")
matrix = column.flatten().to_numpy().reshape(len(column), -1)
```

- In `read_arrow`, `bbox=(xmin, ymin, xmax, ymax)` keeps the rows of an area, and skips the row
  groups outside it.
- Keep the check of the lengths: without it, a missing embedding can shift the values of the rows
  after it without an error.
- `terrio.convert("embeddings.parquet", "area.parquet", spat=(xmin, ymin, xmax, ymax))` writes the
  rows of an area to a file whose columns have the same types: a list of `float32` stays one.
