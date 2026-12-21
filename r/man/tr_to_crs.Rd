% SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
% SPDX-License-Identifier: MIT
\name{tr_to_crs}
\alias{tr_to_crs}
\title{Reproject a Vector Layer to Another Coordinate Reference System}
\usage{
tr_to_crs(x, crs)
}
\arguments{
\item{x}{A \code{terrio_vect}, or an object accepted by \code{\link{tr_vector}} (\code{sf},
\code{SpatVector}, \code{wk} geometry vector, file path, WKT/GeoJSON string).}

\item{crs}{Target CRS string (\code{"EPSG:3857"}, WKT, PROJ, PROJJSON).}
}
\value{
A reprojected \code{terrio_vect}.
}
\description{
Reprojects the active layer of \code{x} into \code{crs} using pure-Rust \code{terrio-crs}
(\code{terrio::vector::reproject_layer}, matching Python's \code{Layer.to_crs()} and
\code{ogr2ogr -t_srs} without \code{libproj} or \code{libgdal}). Attributes, field types,
feature IDs, layer name, and missing (\code{NA}) geometries are preserved. Z/M
coordinates are preserved for 2D reprojections; when the source or target
CRS is geocentric, coordinates are transformed in 3D (treating absent input
Z as 0) and output geometries retain a Z coordinate, so 2D features gain Z.
Returns a single-layer in-memory \code{terrio_vect}; because \code{\link{tr_write}} returns
the written file path without attaching it to the object, save that path or
reopen it with \code{\link{tr_vector}} before calling \code{saveRDS()}.
}
\examples{
v <- tr_vector(c("POINT (-99.1332 19.4326)", "POINT (-98.2 19.0)"),
               attrs = data.frame(id = 1:2), crs = "EPSG:4326")
v_utm <- tr_to_crs(v, "EPSG:3857")
tr_crs(v_utm)$epsg
}
