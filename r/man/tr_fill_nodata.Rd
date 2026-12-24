% SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
% SPDX-License-Identifier: MIT
\name{tr_fill_nodata}
\alias{tr_fill_nodata}
\title{Fill Raster Nodata Holes}
\usage{
tr_fill_nodata(
  x,
  dst = NULL,
  band = 1L,
  mask = NULL,
  max_distance = 100,
  interpolation = c("inv_dist", "nearest"),
  smoothing_iterations = 0L,
  format = NULL,
  compress = NULL,
  tile_size = NULL,
  bigtiff = FALSE,
  options = NULL,
  overwrite = FALSE
)
}
\arguments{
\item{x}{A \code{terrio_rast} or raster file path / URL.}

\item{dst}{Optional output path. The result is written there and
\code{tr_fill_nodata()} returns it opened lazily.}

\item{band}{1-based index of the band to fill (default \code{1L}).}

\item{mask}{Optional \code{terrio_rast} of the size of \code{x}, or a path, matrix, or
other input of \code{\link[=tr_raster]{tr_raster()}}, whose band 1 is zero (\code{FALSE} in a matrix)
at holes and nonzero at valid donor pixels. Its values are rounded and
clamped to \code{0..255}, as GDAL reads a mask, so \code{-1}, \code{0.1}, and \code{NA} are
zero. Replaces \code{x}'s own validity mask and nodata value.}

\item{max_distance}{Maximum search distance in pixels (default \code{100}); \code{0}
searches the whole raster.}

\item{interpolation}{Method used to combine donors from the four quadrants:
\code{"inv_dist"} (default, inverse-distance weighting) or \code{"nearest"} (nearest
quadrant donor with GDAL's tie-breaking order).}

\item{smoothing_iterations}{Non-negative integer number of 3x3 mean-filter
smoothing passes applied to filled pixels in \code{Float32} (default \code{0L}).
Original valid pixels and first/last rows are never smoothed.}

\item{format}{Output format name for \code{dst} (e.g. \code{"GTiff"}, \code{"COG"});
default from the file extension. VRT output is not supported.}

\item{compress}{Output compression for \code{dst} (e.g. \code{"DEFLATE"}).}

\item{tile_size}{Output tile size in pixels for \code{dst}.}

\item{bigtiff}{Logical; write a BigTIFF to \code{dst}.}

\item{options}{Named list, named vector, or \code{"KEY=VALUE"} character strings
of creation options for \code{dst}; names are case-insensitive and must be
unique.}

\item{overwrite}{Logical; when \code{FALSE} (default), refuse to replace an
existing file at \code{dst}.}
}
\value{
A single-band \code{terrio_rast} keeping the source's data type,
georeferencing, nodata value, band name, unit, scale, offset, and color
table (without stale statistics): in memory when \code{dst} is \code{NULL} (save
with \code{\link{tr_write}} or pass \code{dst} before calling \code{saveRDS()}), or opened
lazily from \code{dst}.
}
\description{
Fills holes in one band of a \code{terrio_rast} using GDAL's four-quadrant
search and optional 3x3 smoothing (\verb{terrio::ops::fill_nodata}, matching
\verb{gdal raster fill-nodata} / \code{GDALFillNodata} and Python's
\code{terrio.fill_nodata()}).
}
\details{
From a lazy \code{x} (or lazy \code{mask}), only the band being filled (and band 1
of \code{mask}, or \code{x}'s own validity mask) is read, but the whole band being
filled is held in memory (including when writing to \code{dst}). Pixels without
valid donors within \code{max_distance} are left unchanged (except under
\code{"nearest"}, where GDAL writes \code{0} at fringe pixels just beyond the search
distance). Complex bands are not supported.
}
\examples{
m <- matrix(c(0, 1, 2, 3, NA, 5, 6, 7, 8), 3, 3, byrow = TRUE)
r <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 3), crs = "EPSG:32610")
as.matrix(tr_fill_nodata(r, max_distance = 1))
}
