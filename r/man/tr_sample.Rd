% SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
% SPDX-License-Identifier: MIT
\name{tr_sample}
\alias{tr_sample}
\title{Sample Raster Pixel Values at Positions}
\usage{
tr_sample(
  x,
  y,
  position_crs = NULL,
  bands = NULL,
  overview = NULL,
  resampling = "nearest",
  unscale = TRUE,
  bind = FALSE,
  layer = NULL
)
}
\arguments{
\item{x}{A \code{terrio_rast} or raster file path / URL.}

\item{y}{Positions to query: a \code{terrio_vect} (or \code{sf}, \code{sfc}, \code{SpatVector},
'wk' vector, \code{nanoarrow_array_stream}, raw bytes, WKT/GeoJSON string, or
vector file path / URL -- queried at point coordinates, or at centroids of
non-point geometries, omitting features with missing or empty geometries as
\code{gdal raster pixel-info} in GDAL 3.13.3 does); or a \code{data.frame} or matrix
with columns named \code{"x"} and \code{"y"}, an unnamed 2-column numeric matrix, or
a length-2 numeric vector \code{c(x, y)}.}

\item{position_crs}{Coordinate system of \code{y}: \code{"pixel"} (0-based fractional
column and line from the raster's top-left corner, with pixel centers at
\code{(0.5, 0.5)}, \code{(1.5, 0.5)}, ...), \code{"dataset"} (coordinates in \code{x}'s CRS),
or a CRS string (\code{"EPSG:4326"}, WKT, PROJ, PROJJSON) with longitude/easting
first. When \code{NULL} (default), vector inputs use \code{y}'s CRS when it has one
(otherwise \code{"pixel"}), and coordinate inputs use \code{"pixel"}, matching
\code{gdal raster pixel-info} and Python's \code{terrio.pixel_info()}.}

\item{bands}{Optional 1-based integer band indices, logical vector, or band
names (all bands by default).}

\item{overview}{Optional 0-based overview level, as in \code{\link{tr_overviews}}
(\code{NULL} for full resolution; positions remain full-resolution coordinates).}

\item{resampling}{Interpolation method: \code{"nearest"} (default), \code{"bilinear"},
\code{"cubic"}, or \code{"cubicspline"}.}

\item{unscale}{Logical; apply band scale/offset metadata when \code{TRUE}
(default).}

\item{bind}{Logical; when \code{TRUE}, prepend the input columns of \code{y}
(attributes of sampled vector features -- with 64-bit integers outside
\code{[-2^53, 2^53]} returned as \code{bit64::integer64} when optional 'bit64' is
installed, or lossless \code{character} when 'bit64' is absent,
\code{options(terrio.use_bit64 = FALSE)} is set, or a column contains \code{-2^63} --
or columns of a coordinate \code{data.frame} / matrix / \code{c(x, y)}). Errors if a
band column name collides with a bound column name.}

\item{layer}{Optional name of the layer of \code{y} to use when \code{y} is a vector
dataset. Multi-layer inputs error unless \code{layer} is given or a layer was
already selected with \code{tr_vector(y, layer = ...)}.}
}
\value{
A \code{data.frame} with one numeric (\code{double}) column per queried band
(named by \code{names(x)}), with off-raster positions, nodata pixels, and
missing (\code{NA}/\code{NaN}) coordinates mapped to \code{NA} (preceded by bound
input columns when \code{bind = TRUE}). As in \code{\link{tr_read}}, band values
are converted to IEEE 754 \code{double}, so 64-bit integer rasters outside
\code{[-2^53, 2^53]} cannot be represented losslessly.
}
\description{
Queries pixel values of a \code{terrio_rast} at coordinate positions or vector
geometries (\code{terrio::ops::pixel_info}, matching \code{gdal raster pixel-info} and
\code{GDALRasterInterpolateAtPoint} in GDAL 3.13.3). For window-capable raster
formats, only the 64 x 64 pixel blocks around the queried positions are
read (formats without a windowed reader are read whole when opened).
}
\examples{
r <- tr_raster(matrix(seq_len(12), 3, 4, byrow = TRUE),
               ext = c(xmin = 0, ymin = 0, xmax = 4, ymax = 3), crs = "EPSG:4326")
tr_sample(r, cbind(c(0.5, 2.5), c(0.5, 1.5)))
tr_sample(r, tr_vector(data.frame(x = 1.5, y = 1.5, id = "site_a"), crs = "EPSG:4326"), bind = TRUE)
}
