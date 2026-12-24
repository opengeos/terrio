% SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
% SPDX-License-Identifier: MIT
\name{tr_rasterize}
\alias{tr_rasterize}
\title{Burn Vector Geometries into a Raster}
\usage{
tr_rasterize(
  x,
  burn = NULL,
  attribute = NULL,
  where = NULL,
  res = NULL,
  size = NULL,
  ext = NULL,
  target_aligned_pixels = FALSE,
  like = NULL,
  background = NULL,
  datatype = NULL,
  init = NULL,
  nodata = NULL,
  all_touched = FALSE,
  add = FALSE,
  crs = NULL,
  layer = NULL
)
}
\arguments{
\item{x}{A \code{terrio_vect}, or an object accepted by \code{\link{tr_vector}}.}

\item{burn}{Numeric value(s) to burn (a single number or one per output band).}

\item{attribute}{Name of a numeric attribute field whose values are burned.}

\item{where}{Optional OGR SQL \code{WHERE} filter selecting features to burn.}

\item{res}{Output pixel size: one positive number or named \code{c(x = , y = )}.}

\item{size}{Output grid size in pixels, named \code{c(width = , height = )} (one
entry may be \code{0L} to derive it from the input layer's aspect ratio, as
\code{gdal_rasterize -ts} does in GDAL 3.13.3, even when \code{ext} is supplied).}

\item{ext}{Output extent: named \code{c(xmin = , ymin = , xmax = , ymax = )},
\code{terra::ext()}, \code{sf::st_bbox()}, \code{terrio_bounds}, \code{terrio_rast}, or
\code{terrio_vect}. An \code{sf::st_bbox()} in another CRS than the output grid is
an error.}

\item{target_aligned_pixels}{Logical; align \code{ext} to multiples of \code{res}.}

\item{like}{Optional template \code{terrio_rast} or path supplying grid and CRS.
Cannot be combined with \code{res}, \code{size}, \code{ext}, \code{target_aligned_pixels}, or
\code{background}.}

\item{background}{Optional \code{terrio_rast} or path copied into memory as the
base raster before burning. Cannot be combined with \code{like}, \code{res}, \code{size},
\code{ext}, \code{target_aligned_pixels}, \code{datatype}, \code{init}, \code{nodata}, or \code{crs}.}

\item{datatype}{Optional output pixel type (e.g. \code{"Byte"}, \code{"Int32"},
\code{"Float32"}, \code{"Float64"}).}

\item{init}{Optional initial pixel value(s) before burning.}

\item{nodata}{Optional output nodata value.}

\item{all_touched}{Logical; burn every pixel touched by lines or polygons.}

\item{add}{Logical; add burned values to existing pixels instead of replacing.}

\item{crs}{Optional CRS string assigned to the output raster without
reprojecting geometries (as \code{gdal_rasterize -a_srs} does); when omitted,
geometries in another CRS than the target grid's are reprojected.}

\item{layer}{Optional character vector of layer names to burn when \code{x} is a
multi-layer container. Multi-layer inputs error unless \code{layer} is given or a
layer was already selected with \code{tr_vector(x, layer = ...)}.}
}
\value{
An in-memory \code{terrio_rast} (save the path returned by \code{\link{tr_write}}
or reopen it with \code{\link{tr_raster}} before calling \code{saveRDS()}).
}
\description{
Rasterizes the active layer of \code{x} into a \code{terrio_rast} (\code{terrio::ops::rasterize},
matching \code{gdal_rasterize} in GDAL 3.13.3).
}
\examples{
poly <- tr_vector("POLYGON ((2 2, 8 2, 8 8, 2 8, 2 2))", crs = "EPSG:4326")
r <- tr_rasterize(poly, burn = 1, res = 1, ext = c(xmin = 0, ymin = 0, xmax = 10, ymax = 10))
dim(r)
}
