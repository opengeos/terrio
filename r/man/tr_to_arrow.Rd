% SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
% SPDX-License-Identifier: MIT
\name{tr_to_arrow}
\alias{tr_to_arrow}
\alias{tr_from_arrow}
\title{Columnar GeoArrow C Data Stream and IPC Interoperability}
\usage{
tr_to_arrow(
  x,
  geometry_encoding = c("wkb", "geoarrow"),
  coordinates = c("separated", "interleaved"),
  geometry_column = "geometry",
  fid_column = NULL,
  format = c("stream", "ipc")
)

tr_from_arrow(x, layer = NULL, crs = NULL)
}
\arguments{
\item{x}{A \code{terrio_vect} for \code{tr_to_arrow()}; a \code{"nanoarrow_array_stream"},
\code{raw} Arrow IPC/Feather2 buffer, or any object convertible with
\code{nanoarrow::as_nanoarrow_array_stream()} for \code{tr_from_arrow()}. Importing a
\code{"nanoarrow_array_stream"} consumes (releases) the stream in place.}

\item{geometry_encoding}{Geometry encoding: \code{"wkb"} (default, \code{geoarrow.wkb})
or \code{"geoarrow"} (native GeoArrow coordinates).}

\item{coordinates}{Coordinate layout for native \code{"geoarrow"} encoding:
\code{"separated"} (default) or \code{"interleaved"}.}

\item{geometry_column}{Name of the geometry column (default \code{"geometry"}).}

\item{fid_column}{Optional name of a feature ID column to include on export.}

\item{format}{Output format for \code{tr_to_arrow()}: \code{"stream"} (default,
returns a \code{"nanoarrow_array_stream"}) or \code{"ipc"} (returns \code{raw} Arrow IPC
stream bytes without requiring \code{nanoarrow}).}

\item{layer}{Optional output layer name for \code{tr_from_arrow()}.}

\item{crs}{Optional CRS string (\code{"EPSG:4326"}, WKT, PROJ, PROJJSON, or a
\code{.prj} path) overriding any CRS in the GeoArrow metadata.}
}
\value{
\itemize{
  \item \code{tr_to_arrow()}: A \code{"nanoarrow_array_stream"} or \code{raw} Arrow IPC vector.
  \item \code{tr_from_arrow()}: An in-memory \code{terrio_vect} (reporting the \code{"GeoJSON"} in-memory fallback driver; save the path returned by \code{\link{tr_write}} or reopen it with \code{\link{tr_vector}} before calling \code{saveRDS()}).
}
}
\description{
Exports the active layer of a \code{terrio_vect} as an Apache Arrow C Data Stream
(\code{"nanoarrow_array_stream"} when optional \code{nanoarrow} is installed) or a
serialized Arrow IPC stream (\code{raw}), and imports Arrow streams or IPC
buffers back into \code{terrio_vect} via \code{terrio::arrow}. GeoArrow extension
metadata (\code{geoarrow.wkb} or native \code{geoarrow.*}) and PROJJSON CRS metadata
are preserved.
}
\examples{
v <- tr_vector(c("POINT (1 2)", "POINT (3 4)"),
               attrs = data.frame(id = 1:2), crs = "EPSG:4326")
ipc <- tr_to_arrow(v, format = "ipc")
v2 <- tr_from_arrow(ipc)
dim(v2)
}
