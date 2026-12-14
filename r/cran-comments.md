## R CMD check results

0 errors | 0 warnings | 1 note

* This is a new release.
* Source tarball (`16.17 MiB` across 148 vendored Rust crates in `src/rust/vendor.tar.xz`) and installed library size note: `terrio` embeds a self-contained pure-Rust geospatial I/O and coordinate reference system engine (including compressed EPSG CRS definitions and pure-Rust format codecs) so the package builds offline (`--offline --jobs 2`) across Linux, macOS, Windows, and WebAssembly with zero external C/C++ system libraries (`libgdal`, `libproj`, `libgeos`, `libhdf5`, `libsqlite3`) and zero mandatory R package `Imports:`. Bidirectional Apache Arrow / GeoParquet v1.1 interoperability is implemented directly over the Arrow C Data Stream ABI (`ArrowArrayStream`) without Rust Arrow/Parquet crates, delegating optional Parquet I/O to `arrow` (`Suggests:`). It also exports a shared `R_RegisterCCallable` C-ABI (`inst/include/terrio_abi.h`) so downstream packages link via `LinkingTo: terrio` without duplicating vendored Rust sources.
