# The terrio command, from the static binaries of the release. Built on COPR
# (https://copr.fedorainfracloud.org/coprs/giswqs/terrio/), which stops a build after 5 hours by
# default: less than compiling terrio took there from 0.6.1 on.

# The binaries are packaged as they were released: no debug information to split out, no stripping.
%global debug_package %{nil}
%global __strip /usr/bin/true

Name:           terrio
Version:        0.4.1
Release:        1%{?dist}
Summary:        Pure-Rust geospatial raster and vector data I/O

License:        MIT AND MPL-2.0
URL:            https://terrio.dev
Source0:        https://github.com/opengeos/terrio/releases/download/v%{version}/terrio-cli-v%{version}-x86_64-unknown-linux-musl.tar.gz
Source1:        https://github.com/opengeos/terrio/releases/download/v%{version}/terrio-cli-v%{version}-aarch64-unknown-linux-musl.tar.gz

ExclusiveArch:  x86_64 aarch64

%description
terrio reads, writes, converts and reprojects the geospatial formats most workflows use
(rasters, vector data and point clouds) in pure Rust: GeoTIFF and COG, GeoPackage, Shapefile,
GeoParquet, FlatGeobuf, Zarr, netCDF, LAS/LAZ/COPC and more, with warping, mosaics, terrain
analysis and raster algebra matching GDAL. This package installs the terrio command.

%prep
%ifarch x86_64
%autosetup -T -b 0 -n terrio-cli-v%{version}-x86_64-unknown-linux-musl
%endif
%ifarch aarch64
%autosetup -T -b 1 -n terrio-cli-v%{version}-aarch64-unknown-linux-musl
%endif

%build
# Nothing to build: see the top of this file.

%install
install -Dm755 terrio %{buildroot}%{_bindir}/terrio

%check
%{buildroot}%{_bindir}/terrio --version | grep -F '%{version}'

%files
%license LICENSE LICENSE-THIRD-PARTY.md NOTICE
%doc README.md
%{_bindir}/terrio

%changelog
* Thu Oct 22 2026 Qiusheng Wu <giswqs@gmail.com> - 0.4.1-1
- Release 0.4.1.
