% SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
% SPDX-License-Identifier: MIT
\name{tr_contour}
\alias{tr_contour}
\title{Generate Contour Lines or Polygons from a Raster}
\usage{
tr_contour(
  x,
  band = 1L,
  interval = NULL,
  offset = 0,
  exp_base = NULL,
  levels = NULL,
  nodata = NULL,
  ignore_nodata = FALSE,
  with_z = FALSE,
  field_name = "ELEV",
  polygons = FALSE,
  min_field_name = "ELEV_MIN",
  max_field_name = "ELEV_MAX",
  layer_name = "contour"
)
}
\arguments{
\item{x}{A \code{terrio_rast} or raster file path.}

\item{band}{1-based band index (default \code{1L}).}

\item{interval}{Positive elevation interval between contour levels.}

\item{offset}{Offset applied to interval levels (default \code{0}).}

\item{exp_base}{Exponential base \code{exp_base^k} for levels (cannot be combined
with \code{interval}).}

\item{levels}{Fixed numeric contour levels, or character vector including
\code{"min"} / \code{"max"} for the raster's range.}

\item{nodata}{Override the dataset's nodata value.}

\item{ignore_nodata}{Logical; treat declared nodata values as valid data.}

\item{with_z}{Logical; store the contour elevation as vertex Z coordinates.}

\item{field_name}{Name of the elevation field for line contours (default \code{"ELEV"}).}

\item{polygons}{Logical; emit polygons between consecutive levels instead of lines.}

\item{min_field_name, max_field_name}{Field names for lower/upper bounds when
\code{polygons = TRUE} (defaults \code{"ELEV_MIN"} and \code{"ELEV_MAX"}).}

\item{layer_name}{Output layer name (default \code{"contour"}).}
}
\value{
An in-memory \code{terrio_vect} (save the path returned by \code{\link{tr_write}}
or reopen it with \code{\link{tr_vector}} before calling \code{saveRDS()}).
}
\description{
Extracts contour lines, or with \code{polygons = TRUE} filled contour polygons
between consecutive levels, from a \code{terrio_rast} band using marching squares
(\code{terrio::ops::contour}, matching \code{gdal_contour} in GDAL 3.13.3).
}
\examples{
m <- outer(seq(-2, 2, length.out = 16), seq(-2, 2, length.out = 16),
           function(x, y) 100 * exp(-(x^2 + y^2)))
dem <- tr_raster(m, ext = c(xmin = 0, ymin = 0, xmax = 160, ymax = 160), crs = "EPSG:3857")
contours <- tr_contour(dem, interval = 25)
dim(contours)
}
