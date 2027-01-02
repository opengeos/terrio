//! Vector layer helpers and terrio's vector data model: coordinates, rings, geometries,
//! features, schemas, bounding boxes and layer CRSs.

pub mod cf;
pub mod curve;
pub mod error;
pub mod feature;
pub mod geometry;
pub mod ragged;
pub mod schema;

pub use crate::drivers::vector::geojson::to_feature_collection_string as to_geojson_string;
pub use crate::drivers::vector::geojson::with_declared_geometry_types;
pub use crate::drivers::vector::shapefile::with_declared_encodings;
pub use error::{GeoError, VectorResult};
pub use feature::{Crs, Feature, FieldDef, FieldType, FieldValue, Layer, Schema};
pub use geometry::{BBox, Coord, Curve, CurveSegment, Geometry, GeometryType, Ring, Surface, WkbReadOptions};

#[cfg(any(feature = "flatgeobuf", feature = "sqlite"))]
pub mod cursor;

/// The layer's geometry type: the declared one, or the one its features share. Mixes of a type and
/// its multi-part form count as the multi-part form; other mixes are `Unknown`. Suffixes ` Z`,
/// ` M` and ` ZM` mark layers with heights and measures.
pub fn geometry_type_name(layer: &Layer) -> String {
    let geometries = || layer.features.iter().filter_map(|f| f.geometry.as_ref());
    let (mut has_z, mut has_m) = (false, false);
    for g in geometries().take(100) {
        let (z, m) = geometry_dims(g);
        has_z |= z;
        has_m |= m;
        if has_z && has_m {
            break;
        }
    }
    geometry_type_name_of(layer.geom_type, geometries().map(|g| g.geom_type()), has_z, has_m)
}

/// The geometry type name of a layer declaring the type `declared`, whose (non-null) geometries
/// have the types `types`, and whose first 100 geometries have Z or M coordinates (`has_z`,
/// `has_m`).
pub(crate) fn geometry_type_name_of(
    declared: Option<GeometryType>,
    types: impl Iterator<Item = GeometryType>,
    has_z: bool,
    has_m: bool,
) -> String {
    let mut types = types.peekable();
    let any = types.peek().is_some();
    let base = match declared {
        Some(t) => Some(t),
        None => {
            let mut found: Option<GeometryType> = None;
            let mut mixed = false;
            for t in types {
                found = match found {
                    None => Some(t),
                    Some(prev) if prev == t => Some(prev),
                    Some(prev) => match promote(prev, t) {
                        Some(m) => Some(m),
                        None => {
                            mixed = true;
                            break;
                        }
                    },
                };
            }
            if mixed { None } else { found }
        }
    };
    let Some(t) = base else {
        return if any { "Unknown".into() } else { "None".into() };
    };
    let suffix = match (has_z, has_m) {
        (false, false) => "",
        (true, false) => " Z",
        (false, true) => " M",
        (true, true) => " ZM",
    };
    format!("{}{suffix}", t.as_str())
}

/// The multi-part or curved type covering two types when they promote cleanly.
fn promote(a: GeometryType, b: GeometryType) -> Option<GeometryType> {
    use GeometryType as T;
    match (a, b) {
        (T::Point, T::MultiPoint) | (T::MultiPoint, T::Point) => Some(T::MultiPoint),
        (T::LineString, T::MultiLineString) | (T::MultiLineString, T::LineString) => Some(T::MultiLineString),
        (T::Polygon, T::MultiPolygon) | (T::MultiPolygon, T::Polygon) => Some(T::MultiPolygon),
        (T::LineString | T::CircularString | T::CompoundCurve, T::CircularString | T::CompoundCurve)
        | (T::CircularString | T::CompoundCurve, T::LineString) => Some(T::CompoundCurve),
        (T::LineString | T::CircularString | T::CompoundCurve | T::MultiLineString | T::MultiCurve, T::MultiCurve)
        | (T::MultiCurve, T::LineString | T::CircularString | T::CompoundCurve | T::MultiLineString) => Some(T::MultiCurve),
        (T::Polygon, T::CurvePolygon) | (T::CurvePolygon, T::Polygon) => Some(T::CurvePolygon),
        (T::Polygon | T::CurvePolygon | T::MultiPolygon | T::MultiSurface, T::MultiSurface)
        | (T::MultiSurface, T::Polygon | T::CurvePolygon | T::MultiPolygon) => Some(T::MultiSurface),
        _ => None,
    }
}

/// Whether a geometry has heights.
pub fn geometry_has_z(g: &Geometry) -> bool {
    geometry_dims(g).0
}

/// Encodes a geometry as little-endian ISO WKB (OGC 06-103r4), preserving Z and M dimensions.
///
/// Writes 2D (`1..=12`), Z (`1001..=1012`), M (`2001..=2012`), and ZM (`3001..=3012`) types,
/// closes polygon rings on spatial mismatch (X, Y, Z), and encodes empty polygons with zero rings.
/// Absent Z or M ordinates within a mixed-dimension geometry (including GeometryCollection members)
/// are written as `0.0`, matching GeoPackage and FlatGeobuf encoding.
pub fn to_wkb(g: &Geometry) -> Vec<u8> {
    let mut out = Vec::new();
    crate::drivers::vector::wkb::write_iso_wkb(&mut out, g);
    out
}

/// Appends a geometry as little-endian ISO WKB with curves linearized, Z preserved, and M stripped.
pub fn write_wkb_2d_or_z(g: &Geometry, out: &mut Vec<u8>) {
    crate::drivers::vector::wkb::write_iso_wkb_2d_or_z(out, g);
}

pub(crate) fn ordinate_eq(a: f64, b: f64) -> bool {
    a == b || (a.is_nan() && b.is_nan())
}

fn opt_ordinate_eq(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => ordinate_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

/// Whether two coordinates match in every ordinate (X, Y, Z and M), treating `NaN` as equal to
/// `NaN` so rings with missing-Z/M `NaN` sentinels do not grow on round-trip.
pub fn coord_eq(a: &Coord, b: &Coord) -> bool {
    ordinate_eq(a.x, b.x) && ordinate_eq(a.y, b.y) && opt_ordinate_eq(a.z, b.z) && opt_ordinate_eq(a.m, b.m)
}

/// Whether two coordinates share the same spatial position (X, Y and Z when present).
///
/// Matches GDAL 3.13.3 (`OGRLinearRing::closeRings`): a ring is closed when its start and end
/// agree in X, Y and Z, so a 3D ring whose last edge is vertical (`first.xy == last.xy`,
/// `first.z != last.z`) is not treated as already closed. Measure (`m`) is not a spatial ordinate
/// and may differ between the start and closing vertices (for example, cumulative perimeter
/// distance along a ring).
pub fn coord_spatial_eq(a: &Coord, b: &Coord) -> bool {
    ordinate_eq(a.x, b.x) && ordinate_eq(a.y, b.y) && opt_ordinate_eq(a.z, b.z)
}

/// Whether a ring's coordinate sequence needs a closing copy of its first vertex when encoded.
///
/// Returns `true` when the ring has at least two vertices and its first and last coordinates
/// differ in spatial position (X, Y or Z).
pub fn ring_needs_closing(coords: &[Coord]) -> bool {
    coords.len() > 1 && !coord_spatial_eq(&coords[0], &coords[coords.len() - 1])
}

/// [`ring_needs_closing`] for a format that stores X and Y only: a ring whose ends differ in Z or M
/// alone is closed there already, and closing it again would repeat its last vertex.
pub(crate) fn ring_needs_closing_xy(coords: &[Coord]) -> bool {
    match coords {
        [first, .., last] => !(ordinate_eq(first.x, last.x) && ordinate_eq(first.y, last.y)),
        _ => false,
    }
}

/// Converts a ring coordinate sequence to Terrio's open-ring representation by dropping a redundant
/// closing vertex only when the first and last coordinates match in every ordinate (X, Y, Z and
/// M), and the remaining sequence would need that vertex re-appended on write. Consecutive
/// closing copies are retained, as are unclosed vertical 3D rings and distinct closing measures.
pub fn open_ring(mut coords: Vec<Coord>) -> Ring {
    if coords.len() > 1 && coord_eq(&coords[0], &coords[coords.len() - 1]) && ring_needs_closing(&coords[..coords.len() - 1]) {
        coords.pop();
    }
    Ring::new(coords)
}

/// Whether some coordinate of a geometry has a Z value, and whether some has an M value.
pub(crate) fn geometry_dims(g: &Geometry) -> (bool, bool) {
    fn scan(g: &Geometry, z: &mut bool, m: &mut bool) {
        let mut check = |c: &Coord| -> bool {
            *z |= c.z.is_some();
            *m |= c.m.is_some();
            *z && *m
        };
        match g {
            Geometry::Point(c) => {
                check(c);
            }
            Geometry::LineString(cs) | Geometry::MultiPoint(cs) | Geometry::CircularString(cs) => {
                let _ = cs.iter().any(&mut check);
            }
            Geometry::Polygon { exterior, interiors } => {
                let _ = exterior.0.iter().chain(interiors.iter().flat_map(|r| r.0.iter())).any(&mut check);
            }
            Geometry::MultiLineString(ls) => {
                let _ = ls.iter().flatten().any(&mut check);
            }
            Geometry::MultiPolygon(ps) => {
                let _ = ps.iter().flat_map(|(e, h)| e.0.iter().chain(h.iter().flat_map(|r| r.0.iter()))).any(&mut check);
            }
            Geometry::CompoundCurve(segs) => {
                let _ = segs.iter().flat_map(|s| s.coords().iter()).any(&mut check);
            }
            Geometry::CurvePolygon { exterior, interiors } => {
                let _ = exterior.all_coords().into_iter().chain(interiors.iter().flat_map(Curve::all_coords)).any(&mut check);
            }
            Geometry::MultiCurve(cs) => {
                let _ = cs.iter().flat_map(Curve::all_coords).any(&mut check);
            }
            Geometry::MultiSurface(ss) => {
                let _ = ss.iter().flat_map(Surface::all_coords).any(&mut check);
            }
            Geometry::GeometryCollection(gs) => {
                for child in gs {
                    scan(child, z, m);
                    if *z && *m {
                        break;
                    }
                }
            }
        }
    }
    let (mut z, mut m) = (false, false);
    scan(g, &mut z, &mut m);
    (z, m)
}

/// The number of coordinates of a geometry.
pub(crate) fn coord_count(g: &Geometry) -> usize {
    fn curve_count(c: &Curve) -> usize {
        match c {
            Curve::LineString(cs) | Curve::CircularString(cs) => cs.len(),
            Curve::CompoundCurve(segs) => segs.iter().map(|s| s.coords().len()).sum(),
        }
    }
    match g {
        Geometry::Point(_) => 1,
        Geometry::LineString(cs) | Geometry::MultiPoint(cs) | Geometry::CircularString(cs) => cs.len(),
        Geometry::Polygon { exterior, interiors } => exterior.0.len() + interiors.iter().map(|r| r.0.len()).sum::<usize>(),
        Geometry::MultiLineString(ls) => ls.iter().map(Vec::len).sum(),
        Geometry::MultiPolygon(ps) => ps.iter().map(|(e, h)| e.0.len() + h.iter().map(|r| r.0.len()).sum::<usize>()).sum(),
        Geometry::GeometryCollection(gs) => gs.iter().map(coord_count).sum(),
        Geometry::CompoundCurve(segs) => segs.iter().map(|s| s.coords().len()).sum(),
        Geometry::CurvePolygon { exterior, interiors } => curve_count(exterior) + interiors.iter().map(curve_count).sum::<usize>(),
        Geometry::MultiCurve(cs) => cs.iter().map(curve_count).sum(),
        Geometry::MultiSurface(ss) => ss
            .iter()
            .map(|s| match s {
                Surface::Polygon { exterior, interiors } => exterior.0.len() + interiors.iter().map(|r| r.0.len()).sum::<usize>(),
                Surface::CurvePolygon { exterior, interiors } => curve_count(exterior) + interiors.iter().map(curve_count).sum::<usize>(),
            })
            .sum(),
    }
}

/// The bounds `(min_x, min_y, max_x, max_y)` of a layer's geometries.
pub fn layer_extent(layer: &Layer) -> Option<(f64, f64, f64, f64)> {
    extent_of(layer.features.iter().filter_map(|f| f.geometry.as_ref()?.bbox()).map(|b| (b.min_x, b.min_y, b.max_x, b.max_y)))
}

/// The bounds covering bounding boxes `(min_x, min_y, max_x, max_y)`, combined in order.
pub(crate) fn extent_of(boxes: impl Iterator<Item = (f64, f64, f64, f64)>) -> Option<(f64, f64, f64, f64)> {
    let mut b: Option<(f64, f64, f64, f64)> = None;
    for gb in boxes {
        b = Some(match b {
            None => gb,
            Some(a) => (a.0.min(gb.0), a.1.min(gb.1), a.2.max(gb.2), a.3.max(gb.3)),
        });
    }
    b
}

/// Reprojects a layer into `dst`, with terrio's transformations (units, axis order and datum
/// transformations as GDAL applies them). Heights and measures are kept for ordinary 2D
/// reprojection. Geocentric endpoints transform all three ordinates and retain output Z
/// (an absent input Z is zero); measures remain unchanged. The layer's CRS must
/// be known.
pub fn reproject_layer(layer: &Layer, dst: &crate::crs::SpatialRef) -> crate::Result<Layer> {
    reproject_layer_owned(layer.clone(), dst)
}

/// [`reproject_layer`], consuming the layer. Features are reprojected in parallel.
pub(crate) fn reproject_layer_owned(layer: Layer, dst: &crate::crs::SpatialRef) -> crate::Result<Layer> {
    reproject_layer_with_options(layer, dst, &Default::default())
}

/// Reproject a layer with explicit coordinate operation selection controls.
pub fn reproject_layer_with_options(
    mut layer: Layer,
    dst: &crate::crs::SpatialRef,
    options: &crate::crs::TransformOptions,
) -> crate::Result<Layer> {
    let src = crate::crs::SpatialRef::from_layer(&layer);
    if src.is_unknown() {
        return Err(crate::Error::Crs(format!("layer '{}' has no CRS to reproject from", layer.name)));
    }
    if src.same_as(dst) {
        return Ok(layer);
    }
    let cartesian = src.is_geocentric() || dst.is_geocentric();
    let t = crate::crs::Transformer::with_options(&src, dst, options)?;
    let len = crate::par::chunk_len(layer.features.len(), 16);
    let errors = std::sync::Mutex::new(Vec::new());
    crate::par::chunks_mut(&mut layer.features, len, |k, features| {
        for (j, f) in features.iter_mut().enumerate() {
            if let Some(g) = f.geometry.as_mut()
                && let Err(e) = map_coords(g, &mut |c| {
                    if cartesian || options.promote_to_3d {
                        let keep_z = cartesian || c.z.is_some();
                        let (x, y, z) = t.transform_3d(c.x, c.y, c.z.unwrap_or(0.0))?;
                        c.x = x;
                        c.y = y;
                        // Promotion changes CRS height semantics. OGR still keeps
                        // 2D geometries 2D; geocentric coordinates require a Z.
                        if keep_z {
                            c.z = Some(z);
                        }
                    } else {
                        let (x, y) = t.transform(c.x, c.y)?;
                        c.x = x;
                        c.y = y;
                    }
                    Ok(())
                })
            {
                if let Ok(mut errors) = errors.lock() {
                    errors.push((k * len + j, e));
                }
                // Features after a failure are not reprojected, as in a sequential pass.
                break;
            }
        }
    });
    t.flush_warnings();
    // The first feature that fails, as a sequential pass would report it.
    if let Some((i, e)) = errors.into_inner().unwrap_or_default().into_iter().min_by_key(|(i, _)| *i) {
        return Err(crate::Error::Crs(format!("failed to reproject feature {i} of layer '{}': {e}", layer.name)));
    }
    layer.extent = None;
    dst.apply_to_layer(&mut layer);
    Ok(layer)
}

/// Applies `f` to every coordinate (including curve control points) of a geometry.
pub fn map_coords(g: &mut Geometry, f: &mut dyn FnMut(&mut Coord) -> crate::Result<()>) -> crate::Result<()> {
    fn map_seg(s: &mut CurveSegment, f: &mut dyn FnMut(&mut Coord) -> crate::Result<()>) -> crate::Result<()> {
        s.coords_mut().iter_mut().try_for_each(f)
    }
    fn map_curve(c: &mut Curve, f: &mut dyn FnMut(&mut Coord) -> crate::Result<()>) -> crate::Result<()> {
        match c {
            Curve::LineString(cs) | Curve::CircularString(cs) => cs.iter_mut().try_for_each(f),
            Curve::CompoundCurve(segs) => segs.iter_mut().try_for_each(|s| map_seg(s, f)),
        }
    }
    let mut all = |cs: &mut Vec<Coord>| cs.iter_mut().try_for_each(&mut *f);
    match g {
        Geometry::Point(c) => f(c),
        Geometry::LineString(cs) | Geometry::MultiPoint(cs) | Geometry::CircularString(cs) => all(cs),
        Geometry::Polygon { exterior, interiors } => {
            all(&mut exterior.0)?;
            interiors.iter_mut().try_for_each(|r| all(&mut r.0))
        }
        Geometry::MultiLineString(ls) => ls.iter_mut().try_for_each(all),
        Geometry::MultiPolygon(ps) => ps.iter_mut().try_for_each(|(e, holes)| {
            all(&mut e.0)?;
            holes.iter_mut().try_for_each(|r| all(&mut r.0))
        }),
        Geometry::GeometryCollection(gs) => gs.iter_mut().try_for_each(|g| map_coords(g, f)),
        Geometry::CompoundCurve(segs) => segs.iter_mut().try_for_each(|s| map_seg(s, f)),
        Geometry::CurvePolygon { exterior, interiors } => {
            map_curve(exterior, f)?;
            interiors.iter_mut().try_for_each(|r| map_curve(r, f))
        }
        Geometry::MultiCurve(cs) => cs.iter_mut().try_for_each(|c| map_curve(c, f)),
        Geometry::MultiSurface(ss) => ss.iter_mut().try_for_each(|s| match s {
            Surface::Polygon { exterior, interiors } => {
                exterior.0.iter_mut().try_for_each(&mut *f)?;
                interiors.iter_mut().try_for_each(|r| r.0.iter_mut().try_for_each(&mut *f))
            }
            Surface::CurvePolygon { exterior, interiors } => {
                map_curve(exterior, f)?;
                interiors.iter_mut().try_for_each(|r| map_curve(r, f))
            }
        }),
    }
}

#[cfg(feature = "flatgeobuf")]
#[cfg_attr(docsrs, doc(cfg(feature = "flatgeobuf")))]
pub use crate::drivers::vector::flatgeobuf::FlatGeobufInfo;
#[cfg(feature = "parquet")]
#[cfg_attr(docsrs, doc(cfg(feature = "parquet")))]
pub use crate::drivers::vector::geoparquet::RowGroupInfo;

#[cfg(feature = "flatgeobuf")]
#[cfg_attr(docsrs, doc(cfg(feature = "flatgeobuf")))]
/// Reads a remote FlatGeobuf file whose bytes the caller fetches (see [`crate::sparse`]): its
/// header, and the features whose bounding box intersects `bbox` (in the layer's CRS), found with
/// the file's spatial index so that only the index nodes on the way and those features are read
/// (without an index, every feature is read and those that do not intersect `bbox` are dropped).
/// Without `bbox`, every feature is read. `name` is the file name, whose stem names the layer when
/// the header does not. Callers filter the features by their geometries, as
/// `ogr2ogr -spat` does (see [`crate::ops::vector_filter`]).
///
/// Reads fail until the bytes they need are fetched, and are then run again.
pub fn read_flatgeobuf_sparse(
    file: &crate::sparse::SparseFile,
    name: &str,
    bbox: Option<(f64, f64, f64, f64)>,
) -> crate::Result<(FlatGeobufInfo, Layer)> {
    // Read as FlatGeobuf by its caller: only if the process-wide vector allow-list has the driver.
    crate::formats::check_driver_allowed("FlatGeobuf", name, crate::formats::Kind::Vector)?;
    let mut r = file.clone();
    let prefetch = |ranges: &[(u64, u64)]| -> crate::Result<()> { Ok(file.prefetch(ranges)?) };
    let (info, layer) = crate::drivers::vector::flatgeobuf::read_filtered(&mut r, file.len(), bbox, &prefetch)?;
    Ok((info, crate::dataset::fix_layer(layer, name, crate::formats::VectorDriver::FlatGeobuf)))
}

#[cfg(feature = "flatgeobuf")]
#[cfg_attr(docsrs, doc(cfg(feature = "flatgeobuf")))]
/// The header of a remote FlatGeobuf file whose bytes the caller fetches (see
/// [`crate::sparse`]), and its layer without features.
pub fn read_flatgeobuf_header_sparse(file: &crate::sparse::SparseFile, name: &str) -> crate::Result<(FlatGeobufInfo, Layer)> {
    crate::formats::check_driver_allowed("FlatGeobuf", name, crate::formats::Kind::Vector)?;
    let mut r = file.clone();
    let (info, layer) = crate::drivers::vector::flatgeobuf::read_header(&mut r, file.len())?;
    Ok((info, crate::dataset::fix_layer(layer, name, crate::formats::VectorDriver::FlatGeobuf)))
}

#[cfg(feature = "parquet")]
#[cfg_attr(docsrs, doc(cfg(feature = "parquet")))]
/// The row groups of a remote GeoParquet file whose bytes the caller fetches (see
/// [`crate::sparse`]): their row counts and bounding boxes (from the statistics of the
/// bounding-box covering column).
pub fn geoparquet_row_groups_sparse(file: &crate::sparse::SparseFile) -> crate::Result<Vec<RowGroupInfo>> {
    // Read as GeoParquet by its caller: only if the process-wide vector allow-list has the driver.
    crate::formats::check_driver_allowed("Parquet", "a remote GeoParquet file", crate::formats::Kind::Vector)?;
    crate::drivers::vector::geoparquet::row_groups(file.clone())
}

#[cfg(feature = "parquet")]
#[cfg_attr(docsrs, doc(cfg(feature = "parquet")))]
/// Reads a remote GeoParquet file whose bytes the caller fetches (see [`crate::sparse`]): the
/// rows of `row_groups` (all by default) whose bounding box intersects `bbox`, with the fields
/// `columns` names (all by default; matched as [`crate::stream::FeatureReader::select_fields`]
/// matches them), reading only the column chunks of those row groups, fields and the geometry.
/// Feature ids are the row numbers in the file, as in GDAL. `name` is the file name, whose stem
/// names the layer.
///
/// Reads fail until the bytes they need are fetched, and are then run again.
pub fn read_geoparquet_sparse(
    file: &crate::sparse::SparseFile,
    name: &str,
    row_groups: Option<&[usize]>,
    bbox: Option<(f64, f64, f64, f64)>,
    columns: Option<&[String]>,
) -> crate::Result<Layer> {
    crate::formats::check_driver_allowed("Parquet", name, crate::formats::Kind::Vector)?;
    let stem = std::path::Path::new(name).file_stem().and_then(|s| s.to_str()).unwrap_or("layer");
    let layer = crate::drivers::vector::geoparquet::read_sparse(file, stem, row_groups, bbox, columns)?;
    Ok(crate::dataset::fix_layer(layer, name, crate::formats::VectorDriver::Parquet))
}

#[cfg(feature = "parquet")]
#[cfg_attr(docsrs, doc(cfg(feature = "parquet")))]
/// [`read_geoparquet_sparse`] as a dataset of its layer, which records the OGR types of the list
/// columns read ([`crate::VectorDataset::list_types`]).
///
/// # Errors
///
/// As [`read_geoparquet_sparse`].
pub fn read_geoparquet_sparse_dataset(
    file: &crate::sparse::SparseFile,
    name: &str,
    row_groups: Option<&[usize]>,
    bbox: Option<(f64, f64, f64, f64)>,
    columns: Option<&[String]>,
) -> crate::Result<crate::VectorDataset> {
    crate::dataset::typed_lists(|| {
        let layer = read_geoparquet_sparse(file, name, row_groups, bbox, columns)?;
        Ok(crate::VectorDataset::new(vec![layer], crate::formats::VectorDriver::Parquet))
    })
}

#[cfg(feature = "parquet")]
#[cfg_attr(docsrs, doc(cfg(feature = "parquet")))]
/// As [`read_geoparquet_sparse`], without the CRS engine: the layer's CRS is only the EPSG code
/// the file's `crs` names, read from its text (a PROJJSON identifier, or a reference that
/// [`terrio_crs::epsg_reference_code`] reads), EPSG:4326 when it has none, and unknown for `null`
/// or a definition without a code. Codes are not checked against the EPSG registry, and stored
/// WKT is not re-identified as an EPSG code.
///
/// # Errors
///
/// As [`read_geoparquet_sparse`]: the Parquet driver is not allowed, a row group does not exist,
/// or the file is not GeoParquet that terrio reads; or bytes not yet fetched (see
/// [`crate::sparse`]).
pub fn read_geoparquet_sparse_epsg_only(
    file: &crate::sparse::SparseFile,
    name: &str,
    row_groups: Option<&[usize]>,
    bbox: Option<(f64, f64, f64, f64)>,
    columns: Option<&[String]>,
) -> crate::Result<Layer> {
    crate::formats::check_driver_allowed("Parquet", name, crate::formats::Kind::Vector)?;
    let stem = std::path::Path::new(name).file_stem().and_then(|s| s.to_str()).unwrap_or("layer");
    // Without `fix_layer`, which re-identifies stored WKT with the CRS engine: this read stores no
    // WKT, and the layer is named after `stem` already.
    crate::drivers::vector::geoparquet::read_sparse_epsg_only(file, stem, row_groups, bbox, columns)
}

#[cfg(feature = "parquet")]
#[cfg_attr(docsrs, doc(cfg(feature = "parquet")))]
/// A remote GeoParquet file read a record batch of features at a time, so that a caller that
/// converts them as they come holds one batch, not the layer: see
/// [`open_geoparquet_sparse_epsg_only`].
pub struct SparseGeoParquetBatches(crate::drivers::vector::geoparquet::ParquetStream);

#[cfg(feature = "parquet")]
impl SparseGeoParquetBatches {
    /// The layer without its features: their fields and the CRS.
    pub fn layer(&self) -> &Layer {
        &self.0.layer
    }

    /// The features of the next record batch (8,192 rows at most), the file's rows in order, or
    /// `None` at the end. A batch fails when a block it reads was not fetched, and so does every
    /// batch after it: open the file again, once the blocks are fetched.
    pub fn next_batch(&mut self) -> crate::Result<Option<Vec<Feature>>> {
        self.0.next_batch()
    }
}

#[cfg(feature = "parquet")]
#[cfg_attr(docsrs, doc(cfg(feature = "parquet")))]
/// Opens a remote GeoParquet file whose bytes the caller fetches (see [`crate::sparse`]) to read
/// what [`read_geoparquet_sparse_epsg_only`] reads, in batches. Opening announces the column
/// chunks of every batch, and fails until they are fetched: the batches then read without a
/// request.
///
/// # Errors
///
/// As [`read_geoparquet_sparse_epsg_only`].
pub fn open_geoparquet_sparse_epsg_only(
    file: &crate::sparse::SparseFile,
    name: &str,
    row_groups: Option<&[usize]>,
    bbox: Option<(f64, f64, f64, f64)>,
    columns: Option<&[String]>,
) -> crate::Result<SparseGeoParquetBatches> {
    crate::formats::check_driver_allowed("Parquet", name, crate::formats::Kind::Vector)?;
    let stem = std::path::Path::new(name).file_stem().and_then(|s| s.to_str()).unwrap_or("layer");
    // Batches of 8,192 rows: the features a caller holds at once are a fraction of a row group's.
    crate::drivers::vector::geoparquet::open_sparse_epsg_only(file, stem, row_groups, bbox, 8192, columns).map(SparseGeoParquetBatches)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reprojects_nad83_like_ogr2ogr() {
        // ogr2ogr -s_srs EPSG:4269 -t_srs EPSG:32613 of POINT (-106.001666667 40.001666667) gives
        // POINT (414499.347197613 4428422.65095327): NAD83 to WGS 84 is a null transformation.
        let mut layer = Layer::new("p");
        layer.set_crs_epsg(Some(4269));
        layer.add_feature(Some(Geometry::point(-106.001666667, 40.001666667)), &[]).unwrap();
        let out = reproject_layer(&layer, &crate::crs::SpatialRef::from_epsg(32613).unwrap()).unwrap();
        let Some(Geometry::Point(c)) = &out.features[0].geometry else { panic!("not a point") };
        assert!((c.x - 414499.347197613).abs() < 1e-3 && (c.y - 4428422.65095327).abs() < 1e-3, "{} {}", c.x, c.y);
    }

    #[test]
    fn reprojects_with_units_and_keeps_heights() {
        // ogr2ogr -s_srs EPSG:2263 -t_srs EPSG:4326: US survey feet in, degrees out.
        let mut layer = Layer::new("p");
        layer.set_crs_epsg(Some(2263));
        let c = Coord { x: 988000.0, y: 200000.0, z: Some(12.5), m: None };
        layer.add_feature(Some(Geometry::LineString(vec![c.clone(), c])), &[]).unwrap();
        let out = reproject_layer(&layer, &crate::crs::SpatialRef::from_epsg(4326).unwrap()).unwrap();
        let Some(Geometry::LineString(cs)) = &out.features[0].geometry else { panic!("not a line") };
        assert!((cs[0].x - -73.98647263351127).abs() < 1e-9 && (cs[0].y - 40.71562970330491).abs() < 1e-9, "{:?}", cs[0]);
        assert_eq!(cs[1].z, Some(12.5));
        assert_eq!(out.crs_epsg(), Some(4326));
    }

    /// Room left for vertices that never come would stay allocated as long as the layer.
    #[test]
    fn geojson_and_wkt_leave_no_spare_room_in_coordinate_lists() {
        use crate::drivers::vector::{geojson, wkt};
        // 17 vertices and the closing one: lists that double hold room for 32.
        let points: Vec<_> = (0..18).map(|i| [i % 17, (i % 17) * (i % 17)]).collect();
        let text = points.iter().map(|[x, y]| format!("{x} {y}")).collect::<Vec<_>>().join(",");
        let json = |kind: &str, coordinates| geojson::geometry(&serde_json::json!({"type": kind, "coordinates": coordinates}));
        for (format, line, polygon) in [
            ("GeoJSON", json("LineString", serde_json::json!(points)), json("Polygon", serde_json::json!([points]))),
            ("WKT", wkt::parse(&format!("LINESTRING ({text})")), wkt::parse(&format!("POLYGON (({text}))"))),
        ] {
            let (Some(Geometry::LineString(line)), Some(Geometry::Polygon { exterior, .. })) = (line, polygon) else {
                panic!("{format}: not a line and a polygon");
            };
            assert_eq!((line.len(), line.capacity()), (18, 18), "{format} line");
            // The closing vertex is dropped once the list is read.
            assert_eq!((exterior.len(), exterior.0.capacity()), (17, 18), "{format} ring");
        }
    }

    #[test]
    fn opening_rings_keeps_consecutive_closing_vertices() {
        let a = Coord::xyz(0., 0., 0.);
        let b = Coord::xyz(1., 0., 0.);
        let c = Coord::xyz(1., 1., 0.);
        for coords in [
            vec![a.clone(), b.clone(), c.clone(), a.clone(), a.clone()],
            vec![a.clone(), b.clone(), a.clone(), a.clone()],
            vec![a.clone(), a.clone(), a.clone()],
            vec![a.clone(), a.clone()],
        ] {
            assert_eq!(open_ring(coords.clone()).0, coords);
        }
        // A single closing copy can be omitted and restored losslessly on write.
        assert_eq!(open_ring(vec![a.clone(), b.clone(), c.clone(), c.clone(), a.clone()]).0, vec![a, b, c.clone(), c]);
    }

    #[test]
    fn ring_closure_compares_xyz_and_allows_distinct_closing_m() {
        let a = Coord::xyz(0.0, 0.0, 1.0);
        let b = Coord::xyz(1.0, 1.0, 1.0);
        let c = Coord::xyz(0.0, 0.0, 0.0);
        assert!(ring_needs_closing(&[a.clone(), b.clone(), c.clone()]));
        assert!(!ring_needs_closing(&[a.clone(), b.clone(), c.clone(), a.clone()]));
        assert_eq!(open_ring(vec![a.clone(), b.clone(), c.clone(), a.clone()]).0, vec![a.clone(), b.clone(), c.clone()]);
        // An unclosed ring with a vertical last edge must not drop C.
        assert_eq!(open_ring(vec![a.clone(), b.clone(), c.clone()]).0, vec![a.clone(), b.clone(), c.clone()]);

        // Same XYZ, different M: valid closed ring in GDAL/OGC; open_ring preserves the closing M.
        let m0 = Coord { x: 0.0, y: 0.0, z: Some(1.0), m: Some(0.0) };
        let m1 = Coord { x: 1.0, y: 0.0, z: Some(1.0), m: Some(1.0) };
        let m2 = Coord { x: 1.0, y: 1.0, z: Some(1.0), m: Some(2.0) };
        let m3 = Coord { x: 0.0, y: 0.0, z: Some(1.0), m: Some(3.5) };
        let measured = vec![m0.clone(), m1.clone(), m2.clone(), m3.clone()];
        assert!(!ring_needs_closing(&measured));
        assert_eq!(open_ring(measured.clone()).0, measured);

        // Different Z and different M: vertical closing edge still needs closure.
        let m3_vert = Coord { x: 0.0, y: 0.0, z: Some(0.0), m: Some(3.5) };
        assert!(ring_needs_closing(&[m0, m1, m2, m3_vert]));

        // Signed zero and NaN sentinels.
        let neg_zero = Coord::xyz(-0.0, 0.0, 1.0);
        assert!(!ring_needs_closing(&[neg_zero, b.clone(), c.clone(), a.clone()]));
        let nan_a = Coord::xyz(0.0, 0.0, f64::NAN);
        let nan_d = Coord::xyz(0.0, 0.0, f64::NAN);
        assert!(!ring_needs_closing(&[nan_a.clone(), b.clone(), c.clone(), nan_d.clone()]));
        assert!(ring_needs_closing(&[nan_a, b, c]));
        assert!(!ring_needs_closing(&[a]));
        assert!(!ring_needs_closing(&[]));
    }

    #[test]
    fn geometry_type_name_includes_z_and_m_suffixes() {
        for (z, m, suffix) in [(false, false, ""), (true, false, " Z"), (false, true, " M"), (true, true, " ZM")] {
            let mut layer = Layer::new("pts");
            layer.add_feature(Some(Geometry::Point(Coord { x: 1.0, y: 2.0, z: z.then_some(3.0), m: m.then_some(7.0) })), &[]).unwrap();
            assert_eq!(geometry_type_name(&layer), format!("Point{suffix}"));
            assert_eq!(geometry_dims(layer.features[0].geometry.as_ref().unwrap()), (z, m));
        }

        // Mixed-dimension vertices where the first coordinate lacks Z or M still report Z/M,
        // matching the ISO WKB and GeoPackage encoders.
        let mut mixed_z = Layer::new("poly_z");
        mixed_z
            .add_feature(
                Some(Geometry::Polygon {
                    exterior: open_ring(vec![Coord::xy(0.0, 0.0), Coord::xyz(1.0, 0.0, 5.0), Coord::xy(0.0, 1.0), Coord::xy(0.0, 0.0)]),
                    interiors: vec![],
                }),
                &[],
            )
            .unwrap();
        assert_eq!(geometry_type_name(&mixed_z), "Polygon Z");

        let mut mixed_m = Layer::new("line_m");
        mixed_m
            .add_feature(Some(Geometry::LineString(vec![Coord::xy(0.0, 0.0), Coord { x: 1.0, y: 1.0, z: None, m: Some(4.0) }])), &[])
            .unwrap();
        assert_eq!(geometry_type_name(&mixed_m), "LineString M");
    }
}
