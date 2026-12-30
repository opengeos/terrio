% SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
% SPDX-License-Identifier: MIT
\name{tr_polygonize}
\alias{tr_polygonize}
\title{Polygonize Connected Raster Regions}
\usage{
tr_polygonize(
  x,
  dst = NULL,
  band = 1L,
  field_name = "DN",
  layer_name = NULL,
  connectedness = 4L,
  ignore_nodata = FALSE,
  mask = NULL,
  format = NULL,
  options = NULL,
  append = FALSE,
  overwrite = FALSE
)
}
\arguments{
\item{x}{A \code{terrio_rast} or raster file path / URL.}

\item{dst}{Optional output vector path. When given, the polygon layer is
written there and \code{tr_polygonize()} returns the resulting \code{terrio_vect}.}

\item{band}{1-based index of the band to polygonize (default \code{1L}).}

\item{field_name}{Name of the attribute field receiving the pixel values
(default \code{"DN"}).}

\item{layer_name}{Output layer name. Defaults to the stem of \code{dst} when
\code{dst} is given, or \code{"polygonized"} otherwise.}

\item{connectedness}{Pixel connectivity: \code{4L} (default, edge-adjacent
pixels) or \code{8L} (also connect diagonally across corners).}

\item{ignore_nodata}{Logical; when \code{TRUE}, polygonize declared nodata pixels
as data (\code{NaN} is still omitted).}

\item{mask}{Optional \code{terrio_rast} of the size of \code{x}, or a path, matrix, or
other input of \code{\link[=tr_raster]{tr_raster()}}, whose band 1 is zero (\code{FALSE} in a matrix) or
\code{NA}/\code{NaN} at pixels to omit and nonzero at pixels to include.}

\item{format}{Output vector format short name for \code{dst} (e.g. \code{"GPKG"},
\code{"FlatGeobuf"}, \code{"GeoJSON"}); default from the file extension.}

\item{options}{Named list, named vector, or \code{"KEY=VALUE"} character strings
of vector creation options for \code{dst}; names are case-insensitive and must
be unique.}

\item{append}{Logical; append features to an existing layer of the same name
in \code{dst}. Cannot be combined with \code{overwrite = TRUE}.}

\item{overwrite}{Logical; replace an existing file or GeoPackage layer of
the same name at \code{dst}. Cannot be combined with \code{append = TRUE}.}
}
\value{
An in-memory \code{terrio_vect} with one polygon feature per connected
region and pixel values in \code{field_name} (save \code{dst} or the path returned
by \code{\link{tr_write}}, or reopen it with \code{\link{tr_vector}}, before calling
\code{saveRDS()}).
}
\description{
Converts connected regions of equal-valued pixels in one raster band into a
\code{terrio_vect} layer of polygons (\verb{terrio::ops::polygonize}, matching
\code{gdal_polygonize} and Python's \code{terrio.polygonize()}).
}
\details{
\code{tr_polygonize()} reads the entire input raster (and any \code{mask} raster) into
memory today (including when \code{dst} is given). Polygon vertices lie on pixel
corners, exterior rings run counter-clockwise, and interior holes run
clockwise. Pixels that are \code{NaN}, nodata (unless \code{ignore_nodata = TRUE}), or
\code{0} or \code{NA}/\code{NaN} in \code{mask} are omitted. Complex bands are not supported.
}
\examples{
m <- matrix(c(1, 1, 2, 1, 1, 2, 3, 3, 3), 3, 3, byrow = TRUE)
r <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 3, ymax = 3), crs = "EPSG:32610")
polys <- tr_polygonize(r, field_name = "val")
dim(polys)
}
