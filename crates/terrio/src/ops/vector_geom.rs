// SPDX-FileCopyrightText: Copyright (c) 1999, Frank Warmerdam
// SPDX-FileCopyrightText: Copyright (c) 2008-2014, Even Rouault <even dot rouault at spatialys dot com>
// SPDX-FileCopyrightText: Copyright (c) 2018-2020, Björn Harrtell <bjorn at wololo dot org>
// SPDX-FileCopyrightText: Copyright (c) 2025-2026, ISciences LLC
// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT
//
// Derived from (translated to Rust and modified):
//   GDAL v3.13.3:
//     ogr/ogrgeometryfactory.cpp
//     alg/hilbert.cpp
//     apps/gdalalg_vector_combine.cpp
//     apps/gdalalg_vector_sort.cpp

//! Vector geometry operations, the equivalents of GDAL 3.13's `gdal vector simplify`,
//! `segmentize`, `convex-hull`, `concave-hull`, `swap-xy`, `set-geom-type`, `combine` and `sort`.
//!
//! The per-feature operations are [`GeometryOp`]s: [`apply`] runs one on a layer, and
//! [`crate::ops::vector_filter::VectorTranslateOptions::geometry_op`] runs one on layers read and
//! written as streams (see [`crate::stream`]). [`combine`] and [`sort`] need the whole layer.
//! Attributes, feature IDs and CRS are preserved unless stated otherwise. Distances are in the
//! layer's CRS units (degrees for geographic CRSs).
//!
//! ```no_run
//! use terrio::ops::vector_geom::{self, GeometryOp, SortMethod};
//!
//! let ds = terrio::open_vector("countries.gpkg", &Default::default())?;
//! let simple = vector_geom::apply(&ds.layers[0], &GeometryOp::Simplify { tolerance: 0.01 })?;
//! let sorted = vector_geom::sort(&simple, SortMethod::Hilbert);
//! terrio::write_vector(&[sorted], "simple.gpkg", &Default::default())?;
//! # Ok::<(), terrio::Error>(())
//! ```

#[cfg(feature = "vector-ops")]
use super::hull;
use super::simplify;
use super::simplify_dp::{self, RingCollapse};
use crate::vector::{Coord, Curve, CurveSegment, Ring, Surface};
use crate::{Error, Feature, FieldValue, Geometry, GeometryType, Layer, Result};

/// Options of the concave hull ([`GeometryOp::ConcaveHull`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConcaveHullOptions {
    /// The concavity, from 0 (most concave; the polygons themselves for polygonal input) to 1
    /// (the convex hull).
    pub ratio: f64,
    /// Whether hulls may have holes.
    pub allow_holes: bool,
    /// For polygonal input: whether the hull must follow the outer boundaries of the polygons.
    pub tight: bool,
}

impl Default for ConcaveHullOptions {
    fn default() -> Self {
        Self { ratio: 0.5, allow_holes: false, tight: false }
    }
}

/// A geometry type with its dimensions, as `--geometry-type` names it (`MULTIPOLYGON`,
/// `POINTZ`, `LINESTRING M`, `POINT25D`, `GEOMETRY`...).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GeometryTypeSpec {
    /// The type; `None` for `GEOMETRY` (any type).
    pub base: Option<GeometryType>,
    /// Whether the geometries have Z.
    pub z: bool,
    /// Whether the geometries have M.
    pub m: bool,
}

impl GeometryTypeSpec {
    /// Parses an OGC geometry type name, with an optional `Z`, `M`, `ZM` or `25D` suffix.
    /// Supports Simple Features and ISO SQL/MM curve types (`CIRCULARSTRING`, `COMPOUNDCURVE`,
    /// `CURVEPOLYGON`, `MULTICURVE`, `MULTISURFACE`). 3D mesh/surface types (`TIN`,
    /// `POLYHEDRALSURFACE`, `TRIANGLE`) are not supported.
    pub fn parse(s: &str) -> Result<Self> {
        let up = s.trim().to_ascii_uppercase().replace(' ', "");
        let (base, z, m) = if let Some(b) = up.strip_suffix("ZM") {
            (b, true, true)
        } else if let Some(b) = up.strip_suffix("25D") {
            (b, true, false)
        } else if let Some(b) = up.strip_suffix('Z') {
            (b, true, false)
        } else if let Some(b) = up.strip_suffix('M').filter(|b| !b.is_empty()) {
            (b, false, true)
        } else {
            (up.as_str(), false, false)
        };
        let base = match base {
            "GEOMETRY" | "UNKNOWN" => None,
            "POINT" => Some(GeometryType::Point),
            "LINESTRING" => Some(GeometryType::LineString),
            "POLYGON" => Some(GeometryType::Polygon),
            "MULTIPOINT" => Some(GeometryType::MultiPoint),
            "MULTILINESTRING" => Some(GeometryType::MultiLineString),
            "MULTIPOLYGON" => Some(GeometryType::MultiPolygon),
            "GEOMETRYCOLLECTION" => Some(GeometryType::GeometryCollection),
            "CIRCULARSTRING" => Some(GeometryType::CircularString),
            "COMPOUNDCURVE" | "CURVE" => Some(GeometryType::CompoundCurve),
            "CURVEPOLYGON" | "SURFACE" => Some(GeometryType::CurvePolygon),
            "MULTICURVE" => Some(GeometryType::MultiCurve),
            "MULTISURFACE" => Some(GeometryType::MultiSurface),
            "TRIANGLE" | "TIN" | "POLYHEDRALSURFACE" => {
                return Err(Error::Unsupported(format!("geometry type '{s}': terrio has no TIN or polyhedral surface geometries")));
            }
            _ => return Err(Error::InvalidArgument(format!("unknown geometry type '{s}'"))),
        };
        Ok(Self { base, z, m })
    }

    /// The type and dimensions of a geometry.
    pub fn of(g: &Geometry) -> Self {
        Self { base: Some(g.geom_type()), z: any_coord(g, &|c| c.z.is_some()), m: any_coord(g, &|c| c.m.is_some()) }
    }

    fn flat(base: GeometryType) -> Self {
        Self { base: Some(base), z: false, m: false }
    }
}

/// The coordinate dimensions of `--dim`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dimension {
    /// X and Y.
    Xy,
    /// X, Y and Z.
    Xyz,
    /// X, Y and M.
    Xym,
    /// X, Y, Z and M.
    Xyzm,
}

impl Dimension {
    /// Parses `XY`, `XYZ`, `XYM` or `XYZM` (any case).
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.trim().to_ascii_uppercase().as_str() {
            "XY" => Self::Xy,
            "XYZ" => Self::Xyz,
            "XYM" => Self::Xym,
            "XYZM" => Self::Xyzm,
            _ => return Err(Error::InvalidArgument(format!("unknown dimension '{s}': expected XY, XYZ, XYM or XYZM"))),
        })
    }
}

/// Options of [`GeometryOp::SetGeomType`], as `gdal vector set-geom-type`'s.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SetGeomTypeOptions {
    /// `--geometry-type`: force every geometry (and the layer) to this type. Cannot be combined
    /// with `multi`, `single`, `linear`, `curve` or `dim`.
    pub geometry_type: Option<GeometryTypeSpec>,
    /// `--multi`: single-part types become multi-part ones.
    pub multi: bool,
    /// `--single`: multi-part types become single-part ones.
    pub single: bool,
    /// `--linear`: curve types become linear (interpolating circular arcs as GDAL does).
    pub linear: bool,
    /// `--curve`: linear types become their curved counterparts (`CompoundCurve`, `CurvePolygon`,
    /// `MultiCurve`, `MultiSurface`), matching GDAL's `--curve`.
    pub curve: bool,
    /// `--dim`: force the coordinate dimensions (added Z and M values are 0).
    pub dim: Option<Dimension>,
    /// `--layer-only`: change only the layer's declared type.
    pub layer_only: bool,
    /// `--feature-only`: change only the features' geometries.
    pub feature_only: bool,
    /// `--skip`: drop the features whose geometry could not be converted to the target type.
    pub skip: bool,
}

impl SetGeomTypeOptions {
    fn validate(&self) -> Result<()> {
        if self.geometry_type.is_some() && (self.multi || self.single || self.linear || self.curve || self.dim.is_some()) {
            return Err(Error::InvalidArgument("--geometry-type cannot be used with any of --multi/single/linear/curve/dim".into()));
        }
        if self.multi && self.single {
            return Err(Error::InvalidArgument("--multi and --single are mutually exclusive".into()));
        }
        if self.linear && self.curve {
            return Err(Error::InvalidArgument("--linear and --curve are mutually exclusive".into()));
        }
        if self.layer_only && self.feature_only {
            return Err(Error::InvalidArgument("--layer-only and --feature-only are mutually exclusive".into()));
        }
        Ok(())
    }

    /// The type a geometry (or layer) of type `t` is converted to (GDAL's `ConvertType`).
    pub fn convert_type(&self, t: GeometryTypeSpec) -> GeometryTypeSpec {
        if let Some(spec) = self.geometry_type {
            return spec;
        }
        let mut out = t;
        if self.linear {
            out.base = out.base.map(GeometryType::to_linear);
        } else if self.curve {
            out.base = out.base.map(GeometryType::to_curve);
        }
        if self.multi {
            out.base = out.base.map(GeometryType::to_multi);
        } else if self.single {
            out.base = out.base.map(GeometryType::to_single);
        }
        match self.dim {
            Some(Dimension::Xy) => (out.z, out.m) = (false, false),
            Some(Dimension::Xyz) => (out.z, out.m) = (true, false),
            Some(Dimension::Xym) => (out.z, out.m) = (false, true),
            Some(Dimension::Xyzm) => (out.z, out.m) = (true, true),
            None => {}
        }
        out
    }
}

/// A feature-wise or one-to-many geometry operation applied per layer or chunk.
#[derive(Debug, Clone, PartialEq)]
pub enum GeometryOp {
    /// `gdal vector simplify`: topology-preserving simplification (JTS's
    /// `TopologyPreservingSimplifier`, see [`crate::ops::simplify`]). Z is kept, M dropped.
    Simplify {
        /// The distance tolerance, in CRS units (non-negative).
        tolerance: f64,
    },
    /// Douglas-Peucker simplification of each linear component (JTS's
    /// `DouglasPeuckerSimplifier` without its repair step, see [`crate::ops::simplify_dp`]):
    /// faster than [`GeometryOp::Simplify`], but rings may self-intersect at large tolerances.
    /// Z is kept, M dropped.
    SimplifyDouglasPeucker {
        /// The distance tolerance, in CRS units (non-negative).
        tolerance: f64,
        /// Rings left with fewer than four points.
        collapse: RingCollapse,
    },
    /// `gdal vector segmentize`: vertices added so that no segment is longer than `max_length`
    /// (OGR's `segmentize`, see [`crate::ops::simplify::segmentize`]).
    Segmentize {
        /// The maximum segment length, in CRS units (positive).
        max_length: f64,
    },
    /// `gdal vector convex-hull`: the convex hull of each geometry (a Polygon, or a LineString or
    /// Point for degenerate input). The layer's type becomes unknown.
    ConvexHull,
    /// `gdal vector concave-hull`: the concave hull of each geometry, of its polygons for
    /// polygonal input. Polygon and MultiPolygon layers keep their type (the hull is forced to
    /// it, as GDAL does); other layers' type becomes unknown.
    ConcaveHull(ConcaveHullOptions),
    /// `gdal vector swap-xy`: X and Y swapped in every coordinate.
    SwapXy,
    /// `gdal vector set-geom-type`: geometry type and dimension conversions.
    SetGeomType(SetGeomTypeOptions),
    /// Planar 2D centroid of each feature (see [`crate::ops::geometry::centroids`]).
    Centroid,
    /// Repairs invalid geometries while keeping already-valid ones (see
    /// [`crate::ops::topology::make_valid`]).
    MakeValid,
    /// Removes consecutive duplicate vertices and collapsed parts, optionally snaps to a grid, and
    /// repairs invalid polygons (see [`crate::ops::topology::clean`]). A feature of which nothing
    /// is left keeps its attributes and a null geometry.
    Clean {
        /// Grid spacing in CRS coordinate units (finite and non-negative; 0 disables snapping).
        snap_grid: f64,
    },
    /// Planar XY buffer around valid geometries (see [`crate::ops::topology::buffer`]).
    Buffer {
        /// Buffer offset in CRS coordinate units (finite; negative erodes polygons).
        distance: f64,
        /// Segments per quadrant of round caps and joins, from 1 to 4096.
        quadrant_segments: usize,
    },
    /// Appends collision-safe `is_valid` (Boolean) and `valid_reason` (Text) fields while
    /// preserving each feature's geometry, Z/M and attributes (see
    /// [`crate::ops::topology::validity`]).
    Validity,
    /// Recursively splits multipart geometries and collections into single-part features with
    /// sequential 1-based feature IDs (see [`crate::ops::geometry::singleparts`]).
    Singlepart,
    /// Extracts every vertex as a point feature with `source_fid`, `part_index`, `ring_index`,
    /// and `vertex_index` provenance fields and sequential 1-based feature IDs (see
    /// [`crate::ops::geometry::vertices`]).
    Vertices,
}

impl GeometryOp {
    /// The simplification `method` names: `preserve-topology` ([`GeometryOp::Simplify`], JTS's
    /// `TopologyPreservingSimplifier`, as `gdal vector simplify`) or `douglas-peucker`
    /// ([`GeometryOp::SimplifyDouglasPeucker`], with `collapse` `keep` or `drop`, see
    /// [`RingCollapse`]). Case is ignored and `_` is read as `-`.
    ///
    /// ```
    /// use terrio::ops::vector_geom::GeometryOp;
    ///
    /// assert!(matches!(GeometryOp::simplify(1.0, "douglas-peucker", "keep")?, GeometryOp::SimplifyDouglasPeucker { .. }));
    /// assert!(GeometryOp::simplify(1.0, "visvalingam", "keep").is_err());
    /// # Ok::<(), terrio::Error>(())
    /// ```
    pub fn simplify(tolerance: f64, method: &str, collapse: &str) -> Result<Self> {
        let collapse = collapse.parse::<RingCollapse>()?;
        match method.to_ascii_lowercase().replace('_', "-").as_str() {
            "preserve-topology" => Ok(Self::Simplify { tolerance }),
            "douglas-peucker" => Ok(Self::SimplifyDouglasPeucker { tolerance, collapse }),
            _ => Err(Error::InvalidArgument(format!("unknown simplification method '{method}' (preserve-topology, douglas-peucker)"))),
        }
    }

    /// ogr2ogr option precedence: positive simplify first, then positive segmentize.
    pub fn from_ogr2ogr(simplify: Option<f64>, segmentize: Option<f64>) -> Option<Self> {
        match (simplify, segmentize) {
            (Some(tolerance), _) if tolerance > 0. => Some(Self::Simplify { tolerance }),
            (_, Some(max_length)) if max_length > 0. => Some(Self::Segmentize { max_length }),
            _ => None,
        }
    }

    /// Checks the operation's parameters.
    pub fn validate(&self) -> Result<()> {
        #[cfg(not(feature = "vector-ops"))]
        if matches!(
            self,
            Self::Simplify { .. }
                | Self::ConvexHull
                | Self::ConcaveHull(_)
                | Self::MakeValid
                | Self::Clean { .. }
                | Self::Buffer { .. }
                | Self::Validity
        ) {
            return Err(Error::disabled("vector-ops"));
        }
        match self {
            Self::Simplify { tolerance } | Self::SimplifyDouglasPeucker { tolerance, .. }
                if !(*tolerance >= 0.0 && tolerance.is_finite()) =>
            {
                Err(Error::InvalidArgument("the simplification tolerance must be a non-negative number".into()))
            }
            Self::Segmentize { max_length } if !(*max_length > 0.0 && max_length.is_finite()) => {
                Err(Error::InvalidArgument("the maximum segment length must be a positive number".into()))
            }
            Self::ConcaveHull(o) if !(0.0..=1.0).contains(&o.ratio) => {
                Err(Error::InvalidArgument("the concave hull ratio must be between 0 and 1".into()))
            }
            #[cfg(feature = "vector-ops")]
            Self::Buffer { distance, quadrant_segments } => super::topology::validate_buffer_options(*distance, *quadrant_segments),
            #[cfg(feature = "vector-ops")]
            Self::Clean { snap_grid } => super::topology::validate_snap_grid(*snap_grid),
            Self::SetGeomType(o) => o.validate(),
            _ => Ok(()),
        }
    }

    /// Appends any fields added by the operation to `out.schema`.
    pub(crate) fn extend_schema(&self, out: &mut Layer) -> Result<()> {
        match self {
            Self::Validity => {
                #[cfg(feature = "vector-ops")]
                {
                    super::topology::extend_validity_schema(out);
                    return Ok(());
                }
                #[cfg(not(feature = "vector-ops"))]
                {
                    let _ = out;
                    return Err(Error::disabled("vector-ops"));
                }
            }
            Self::Vertices => super::geometry::extend_vertices_schema(out),
            _ => {}
        }
        Ok(())
    }

    /// The declared geometry type of a layer of type `t` after the operation.
    /// Operations that linearize curved inputs (`Simplify`, `SimplifyDouglasPeucker`, `Segmentize`)
    /// demote declared curve types to their linear counterparts (`LineString`, `Polygon`,
    /// `MultiLineString`, `MultiPolygon`).
    pub fn layer_type(&self, t: Option<GeometryType>) -> Option<GeometryType> {
        match self {
            Self::ConvexHull | Self::MakeValid | Self::Clean { .. } => None,
            Self::Centroid | Self::Vertices => Some(GeometryType::Point),
            Self::Singlepart => super::geometry::singlepart_layer_type(t),
            Self::Buffer { .. } => Some(GeometryType::MultiPolygon),
            Self::ConcaveHull(_) => t.filter(|t| matches!(t, GeometryType::Polygon | GeometryType::MultiPolygon)),
            Self::Simplify { .. } | Self::SimplifyDouglasPeucker { .. } | Self::Segmentize { .. } => t.map(GeometryType::to_linear),
            Self::SetGeomType(o) if !o.feature_only => o.convert_type(GeometryTypeSpec { base: t, z: false, m: false }).base,
            _ => t,
        }
    }

    /// Applies the operation to a geometry, for a layer declared as `layer_type` (the input's).
    /// `None` means no output geometry (an empty input to [`GeometryOp::Centroid`], a geometry
    /// [`GeometryOp::Clean`] leaves nothing of, or a skipped feature in
    /// [`GeometryOp::SetGeomType`]).
    pub fn apply_geometry(&self, g: Geometry, layer_type: Option<GeometryType>) -> Result<Option<Geometry>> {
        Ok(Some(match self {
            #[cfg(feature = "vector-ops")]
            Self::Simplify { tolerance } => simplify::simplify_preserve_topology(g.as_linear().as_ref(), *tolerance)?,
            #[cfg(not(feature = "vector-ops"))]
            Self::Simplify { .. } => return Err(Error::disabled("vector-ops")),
            Self::SimplifyDouglasPeucker { tolerance, collapse } => {
                simplify_dp::simplify_douglas_peucker(g.as_linear().as_ref(), *tolerance, *collapse)?
            }
            Self::Segmentize { max_length } => simplify::segmentize(g.as_linear().as_ref(), *max_length)?,
            #[cfg(feature = "vector-ops")]
            Self::ConvexHull => hull::convex_hull(g.as_linear().as_ref())?,
            #[cfg(not(feature = "vector-ops"))]
            Self::ConvexHull => return Err(Error::disabled("vector-ops")),
            #[cfg(feature = "vector-ops")]
            Self::ConcaveHull(o) => {
                let lin = g.as_linear();
                let h = match lin.as_ref() {
                    Geometry::Polygon { .. } | Geometry::MultiPolygon(_) => {
                        hull::concave_hull_of_polygons(lin.as_ref(), o.ratio, o.tight, o.allow_holes)?
                    }
                    _ => hull::concave_hull(lin.as_ref(), o.ratio, o.allow_holes)?,
                };
                match self.layer_type(layer_type) {
                    Some(t) => force_to(h, GeometryTypeSpec::flat(t)),
                    None => h,
                }
            }
            #[cfg(not(feature = "vector-ops"))]
            Self::ConcaveHull(_) => {
                let _ = layer_type;
                return Err(Error::disabled("vector-ops"));
            }
            Self::SwapXy => swap_xy(g),
            Self::SetGeomType(o) => {
                if o.layer_only {
                    return Ok(Some(g));
                }
                let g = if o.linear {
                    g.to_linear()
                } else if o.curve {
                    g.to_curve()
                } else {
                    g
                };
                let target = o.convert_type(GeometryTypeSpec::of(&g));
                let out = force_to(g, target);
                if o.skip && target.base.is_some() {
                    let got = GeometryTypeSpec::of(&out);
                    let same = if is_empty(&out) { got.base == target.base } else { got == target };
                    if !same {
                        return Ok(None);
                    }
                }
                out
            }
            Self::Centroid => return super::geometry::centroid_of(&g),
            #[cfg(feature = "vector-ops")]
            Self::MakeValid => super::topology::repair(&g)?,
            #[cfg(feature = "vector-ops")]
            Self::Clean { snap_grid } => return super::topology::clean_and_repair(&g, *snap_grid),
            #[cfg(feature = "vector-ops")]
            Self::Buffer { distance, quadrant_segments } => {
                super::topology::buffer_single_geometry(&g, None, *distance, *quadrant_segments)?
            }
            #[cfg(feature = "vector-ops")]
            Self::Validity => return Err(Error::Unsupported("the validity operation adds fields: use apply or apply_feature".into())),
            #[cfg(not(feature = "vector-ops"))]
            Self::MakeValid | Self::Clean { .. } | Self::Buffer { .. } | Self::Validity => {
                let _ = layer_type;
                return Err(Error::disabled("vector-ops"));
            }
            Self::Singlepart | Self::Vertices => {
                return Err(Error::Unsupported(
                    "this operation produces multiple features per input: use apply, Translator, or stream::convert".into(),
                ));
            }
        }))
    }

    /// Applies the operation to a feature of a layer declared as `layer_type`. Null geometries
    /// stay null. Errors name the feature. For [`GeometryOp::Validity`], `is_valid` and
    /// `valid_reason` values are appended directly to `f.attributes`; callers should ensure
    /// `f.attributes` already matches the layer's base field width (or use [`apply`], which pads
    /// missing attributes with [`FieldValue::Null`] first).
    pub fn apply_feature(&self, mut f: Feature, layer_type: Option<GeometryType>) -> Result<Option<Feature>> {
        if matches!(self, Self::Singlepart | Self::Vertices) {
            return Err(Error::Unsupported(
                "this operation produces multiple features per input: use apply, Translator, or stream::convert".into(),
            ));
        }
        if matches!(self, Self::Validity) {
            #[cfg(feature = "vector-ops")]
            {
                let pair = super::topology::validity_fields(f.geometry.as_ref());
                f.attributes.extend(pair);
                return Ok(Some(f));
            }
            #[cfg(not(feature = "vector-ops"))]
            {
                let _ = layer_type;
                return Err(Error::disabled("vector-ops"));
            }
        }
        let Some(g) = f.geometry.take() else { return Ok(Some(f)) };
        match self {
            Self::Centroid => match super::geometry::centroid_of(&g) {
                Ok(geom) => {
                    f.geometry = geom;
                    Ok(Some(f))
                }
                Err(Error::InvalidArgument(m)) => Err(Error::InvalidArgument(format!("feature {} {m}", f.fid))),
                Err(e) => Err(e),
            },
            Self::Buffer { distance, quadrant_segments } => {
                #[cfg(feature = "vector-ops")]
                match super::topology::buffer_single_geometry(&g, Some(f.fid), *distance, *quadrant_segments) {
                    Ok(geom) => {
                        f.geometry = Some(geom);
                        Ok(Some(f))
                    }
                    Err(Error::InvalidArgument(m)) if !m.starts_with("feature ") => {
                        Err(Error::InvalidArgument(format!("feature {}: {m}", f.fid)))
                    }
                    Err(Error::InvalidData(m)) if !m.starts_with("feature ") => Err(Error::InvalidData(format!("feature {}: {m}", f.fid))),
                    Err(e) => Err(e),
                }
                #[cfg(not(feature = "vector-ops"))]
                {
                    let _ = (g, distance, quadrant_segments);
                    Err(Error::disabled("vector-ops"))
                }
            }
            _ => match self.apply_geometry(g, layer_type) {
                Ok(Some(g)) => {
                    f.geometry = Some(g);
                    Ok(Some(f))
                }
                // The feature is kept, without a geometry.
                Ok(None) if matches!(self, Self::Clean { .. }) => Ok(Some(f)),
                Ok(None) => Ok(None),
                Err(Error::InvalidArgument(m)) => Err(Error::InvalidArgument(format!("feature {}: {m}", f.fid))),
                Err(Error::InvalidData(m)) => Err(Error::InvalidData(format!("feature {}: {m}", f.fid))),
                Err(e) => Err(e),
            },
        }
    }

    /// Runs the geometry transform in parallel across `features` for operations that benefit from
    /// chunk-level parallelism, borrowing input geometries without cloning attributes or inputs.
    fn apply_geometries_parallel(&self, features: &[Feature]) -> Option<Result<Vec<Option<Geometry>>>> {
        #[cfg(not(feature = "vector-ops"))]
        if matches!(self, Self::MakeValid | Self::Clean { .. } | Self::Buffer { .. }) {
            return Some(Err(Error::disabled("vector-ops")));
        }
        #[cfg(feature = "vector-ops")]
        if let Self::Buffer { distance, quadrant_segments } = self {
            return Some(super::topology::buffer_geometries_chunk(features, *distance, *quadrant_segments));
        }
        if matches!(self, Self::Centroid | Self::MakeValid | Self::Clean { .. }) && features.len() > 1 {
            return Some(
                crate::par::map_range(features.len(), |i| {
                    let f = &features[i];
                    let Some(g) = &f.geometry else { return Ok(None) };
                    #[cfg(feature = "vector-ops")]
                    let named = |e| match e {
                        Error::InvalidArgument(m) => Error::InvalidArgument(format!("feature {}: {m}", f.fid)),
                        Error::InvalidData(m) => Error::InvalidData(format!("feature {}: {m}", f.fid)),
                        other => other,
                    };
                    match self {
                        Self::Centroid => super::geometry::centroid_of(g).map_err(|e| match e {
                            Error::InvalidArgument(m) => Error::InvalidArgument(format!("feature {} {m}", f.fid)),
                            other => other,
                        }),
                        #[cfg(feature = "vector-ops")]
                        Self::MakeValid => super::topology::repair(g).map(Some).map_err(named),
                        #[cfg(feature = "vector-ops")]
                        Self::Clean { snap_grid } => super::topology::clean_and_repair(g, *snap_grid).map_err(named),
                        #[cfg(not(feature = "vector-ops"))]
                        Self::MakeValid | Self::Clean { .. } => Err(Error::disabled("vector-ops")),
                        _ => unreachable!(),
                    }
                })
                .into_iter()
                .collect(),
            );
        }
        None
    }

    /// Applies the operation to a chunk of features without cloning attributes unnecessarily.
    pub(crate) fn apply_chunk(
        &self,
        features: Vec<Feature>,
        base_fields: usize,
        next_fid: &mut u64,
        layer_type: Option<GeometryType>,
        strict: bool,
    ) -> Result<Vec<Feature>> {
        if matches!(self, Self::Singlepart) {
            return Ok(super::geometry::expand_singleparts_chunk(features.into_iter().map(std::borrow::Cow::Owned), next_fid));
        }
        if matches!(self, Self::Vertices) {
            return Ok(super::geometry::expand_vertices_chunk(features.into_iter().map(std::borrow::Cow::Owned), base_fields, next_fid));
        }
        if matches!(self, Self::Validity) {
            #[cfg(feature = "vector-ops")]
            {
                if features.is_empty() {
                    return Ok(features);
                }
                let mut features = features;
                let pairs = super::topology::validity_fields_chunk(&features);
                for (f, pair) in features.iter_mut().zip(pairs) {
                    f.attributes.resize(base_fields, FieldValue::Null);
                    f.attributes.extend(pair);
                }
                return Ok(features);
            }
            #[cfg(not(feature = "vector-ops"))]
            {
                let _ = base_fields;
                return Err(Error::disabled("vector-ops"));
            }
        }
        if features.is_empty() {
            return Ok(features);
        }
        if let Self::Simplify { tolerance } = self
            && !strict
        {
            #[cfg(feature = "vector-ops")]
            {
                let mut out = Vec::with_capacity(features.len());
                for mut f in features {
                    if let Some(g) = &f.geometry
                        && let Ok(simple) = crate::ops::simplify::simplify_preserve_topology(g, *tolerance)
                    {
                        f.geometry = Some(simple);
                    }
                    out.push(f);
                }
                return Ok(out);
            }
            #[cfg(not(feature = "vector-ops"))]
            {
                let _ = tolerance;
                return Err(Error::disabled("vector-ops"));
            }
        }
        if let Some(res) = self.apply_geometries_parallel(&features) {
            let geoms = res?;
            return Ok(features
                .into_iter()
                .zip(geoms)
                .map(|(mut f, geom)| {
                    f.geometry = geom;
                    f
                })
                .collect());
        }
        let mut out = Vec::with_capacity(features.len());
        for f in features {
            if let Some(f) = self.apply_feature(f, layer_type)? {
                out.push(f);
            }
        }
        Ok(out)
    }
}

/// Applies a geometry operation to every feature of a layer.
pub fn apply(layer: &Layer, op: &GeometryOp) -> Result<Layer> {
    op.validate()?;
    if matches!(op, GeometryOp::Singlepart) {
        return Ok(super::geometry::singleparts(layer));
    }
    if matches!(op, GeometryOp::Vertices) {
        return Ok(super::geometry::vertices(layer));
    }
    let base_fields = layer.schema.len();
    let mut out = super::geometry::header(layer, op.layer_type(layer.geom_type));
    op.extend_schema(&mut out)?;
    if matches!(op, GeometryOp::Validity) {
        #[cfg(feature = "vector-ops")]
        {
            let pairs = super::topology::validity_fields_chunk(&layer.features);
            out.features = layer
                .features
                .iter()
                .zip(pairs)
                .map(|(f, pair)| {
                    let mut attributes = f.attributes.clone();
                    attributes.resize(base_fields, FieldValue::Null);
                    attributes.extend(pair);
                    Feature { fid: f.fid, geometry: f.geometry.clone(), attributes }
                })
                .collect();
            return Ok(out);
        }
        #[cfg(not(feature = "vector-ops"))]
        return Err(Error::disabled("vector-ops"));
    }
    if let Some(res) = op.apply_geometries_parallel(&layer.features) {
        let geoms = res?;
        out.features = layer
            .features
            .iter()
            .zip(geoms)
            .map(|(f, geometry)| {
                let mut attributes = f.attributes.clone();
                attributes.resize(base_fields, FieldValue::Null);
                Feature { fid: f.fid, geometry, attributes }
            })
            .collect();
        return Ok(out);
    }
    out.features.reserve(layer.features.len());
    for f in &layer.features {
        let mut f = f.clone();
        f.attributes.resize(base_fields, FieldValue::Null);
        if let Some(f) = op.apply_feature(f, layer.geom_type)? {
            out.features.push(f);
        }
    }
    Ok(out)
}

fn any_coord(g: &Geometry, predicate: &impl Fn(&Coord) -> bool) -> bool {
    let ring = |r: &Ring| r.0.iter().any(predicate);
    let curve = |c: &Curve| match c {
        Curve::LineString(cs) | Curve::CircularString(cs) => cs.iter().any(predicate),
        Curve::CompoundCurve(segs) => segs.iter().any(|s| s.coords().iter().any(predicate)),
    };
    match g {
        Geometry::Point(c) => predicate(c),
        Geometry::LineString(cs) | Geometry::MultiPoint(cs) | Geometry::CircularString(cs) => cs.iter().any(predicate),
        Geometry::MultiLineString(ls) => ls.iter().any(|cs| cs.iter().any(predicate)),
        Geometry::Polygon { exterior, interiors } => ring(exterior) || interiors.iter().any(ring),
        Geometry::MultiPolygon(ps) => ps.iter().any(|(e, holes)| ring(e) || holes.iter().any(ring)),
        Geometry::GeometryCollection(gs) => gs.iter().any(|g| any_coord(g, predicate)),
        Geometry::CompoundCurve(segs) => segs.iter().any(|s| s.coords().iter().any(predicate)),
        Geometry::CurvePolygon { exterior, interiors } => curve(exterior) || interiors.iter().any(curve),
        Geometry::MultiCurve(cs) => cs.iter().any(curve),
        Geometry::MultiSurface(ss) => ss.iter().any(|s| match s {
            Surface::Polygon { exterior, interiors } => ring(exterior) || interiors.iter().any(ring),
            Surface::CurvePolygon { exterior, interiors } => curve(exterior) || interiors.iter().any(curve),
        }),
    }
}

fn is_empty(g: &Geometry) -> bool {
    !any_coord(g, &|_| true)
}

fn map_coords(g: Geometry, f: &impl Fn(Coord) -> Coord) -> Geometry {
    let line = |cs: Vec<Coord>| cs.into_iter().map(f).collect::<Vec<_>>();
    let ring = |r: Ring| Ring(line(r.0));
    let seg = |s: CurveSegment| match s {
        CurveSegment::LineString(cs) => CurveSegment::LineString(line(cs)),
        CurveSegment::CircularString(cs) => CurveSegment::CircularString(line(cs)),
    };
    let curve = |c: Curve| match c {
        Curve::LineString(cs) => Curve::LineString(line(cs)),
        Curve::CircularString(cs) => Curve::CircularString(line(cs)),
        Curve::CompoundCurve(segs) => Curve::CompoundCurve(segs.into_iter().map(seg).collect()),
    };
    match g {
        Geometry::Point(c) => Geometry::Point(f(c)),
        Geometry::LineString(cs) => Geometry::LineString(line(cs)),
        Geometry::CircularString(cs) => Geometry::CircularString(line(cs)),
        Geometry::MultiPoint(cs) => Geometry::MultiPoint(line(cs)),
        Geometry::MultiLineString(ls) => Geometry::MultiLineString(ls.into_iter().map(line).collect()),
        Geometry::Polygon { exterior, interiors } => {
            Geometry::Polygon { exterior: ring(exterior), interiors: interiors.into_iter().map(ring).collect() }
        }
        Geometry::MultiPolygon(ps) => {
            Geometry::MultiPolygon(ps.into_iter().map(|(e, h)| (ring(e), h.into_iter().map(ring).collect())).collect())
        }
        Geometry::GeometryCollection(gs) => Geometry::GeometryCollection(gs.into_iter().map(|g| map_coords(g, f)).collect()),
        Geometry::CompoundCurve(segs) => Geometry::CompoundCurve(segs.into_iter().map(seg).collect()),
        Geometry::CurvePolygon { exterior, interiors } => {
            Geometry::CurvePolygon { exterior: curve(exterior), interiors: interiors.into_iter().map(curve).collect() }
        }
        Geometry::MultiCurve(cs) => Geometry::MultiCurve(cs.into_iter().map(curve).collect()),
        Geometry::MultiSurface(ss) => Geometry::MultiSurface(
            ss.into_iter()
                .map(|s| match s {
                    Surface::Polygon { exterior, interiors } => {
                        Surface::Polygon { exterior: ring(exterior), interiors: interiors.into_iter().map(ring).collect() }
                    }
                    Surface::CurvePolygon { exterior, interiors } => {
                        Surface::CurvePolygon { exterior: curve(exterior), interiors: interiors.into_iter().map(curve).collect() }
                    }
                })
                .collect(),
        ),
    }
}

/// Swaps the X and Y of every coordinate (OGR's `swapXY`).
pub fn swap_xy(g: Geometry) -> Geometry {
    map_coords(g, &|c| Coord { x: c.y, y: c.x, ..c })
}

/// Sets the Z and M dimensions of a geometry (OGR's `set3D` and `setMeasured`): added values
/// are 0, removed ones are dropped.
pub fn set_dimensions(g: Geometry, z: bool, m: bool) -> Geometry {
    map_coords(g, &|c| Coord {
        z: if z { Some(c.z.unwrap_or(0.0)) } else { None },
        m: if m { Some(c.m.unwrap_or(0.0)) } else { None },
        ..c
    })
}

fn with_dims(g: Geometry, t: GeometryTypeSpec) -> Geometry {
    set_dimensions(g, t.z, t.m)
}

fn is_collection(t: GeometryType) -> bool {
    matches!(
        t,
        GeometryType::MultiPoint
            | GeometryType::MultiLineString
            | GeometryType::MultiPolygon
            | GeometryType::MultiCurve
            | GeometryType::MultiSurface
            | GeometryType::GeometryCollection
    )
}

/// Whether type `t` is `sup` or one of its subtypes (OGR's `OGR_GT_IsSubClassOf`).
fn is_subclass(t: GeometryType, sup: GeometryType) -> bool {
    use GeometryType as T;
    t == sup
        || (sup == T::GeometryCollection && is_collection(t))
        || (sup == T::MultiCurve && t == T::MultiLineString)
        || (sup == T::MultiSurface && t == T::MultiPolygon)
        || (sup == T::CurvePolygon && t == T::Polygon)
}

/// The parts of a collection, one level down.
fn members(g: Geometry) -> Vec<Geometry> {
    match g {
        Geometry::MultiPoint(cs) => cs.into_iter().map(Geometry::Point).collect(),
        Geometry::MultiLineString(ls) => ls.into_iter().map(Geometry::LineString).collect(),
        Geometry::MultiPolygon(ps) => ps.into_iter().map(|(exterior, interiors)| Geometry::Polygon { exterior, interiors }).collect(),
        Geometry::MultiCurve(cs) => cs.into_iter().map(Curve::into_geometry).collect(),
        Geometry::MultiSurface(ss) => ss.into_iter().map(Surface::into_geometry).collect(),
        Geometry::GeometryCollection(gs) => gs,
        g => vec![g],
    }
}

fn empty_of(t: GeometryType) -> Geometry {
    match t {
        GeometryType::Point | GeometryType::MultiPoint => Geometry::MultiPoint(Vec::new()),
        GeometryType::LineString => Geometry::LineString(Vec::new()),
        GeometryType::Polygon => Geometry::Polygon { exterior: Ring(Vec::new()), interiors: Vec::new() },
        GeometryType::MultiLineString => Geometry::MultiLineString(Vec::new()),
        GeometryType::MultiPolygon => Geometry::MultiPolygon(Vec::new()),
        GeometryType::GeometryCollection => Geometry::GeometryCollection(Vec::new()),
        GeometryType::CircularString => Geometry::CircularString(Vec::new()),
        GeometryType::CompoundCurve => Geometry::CompoundCurve(Vec::new()),
        GeometryType::CurvePolygon => Geometry::CurvePolygon { exterior: Curve::LineString(Vec::new()), interiors: Vec::new() },
        GeometryType::MultiCurve => Geometry::MultiCurve(Vec::new()),
        GeometryType::MultiSurface => Geometry::MultiSurface(Vec::new()),
    }
}

/// Converts a geometry to a type, as OGR's `OGRGeometryFactory::forceTo` does
/// (`gdal vector set-geom-type`): conversions that cannot be made leave the type
/// unchanged, though the target's dimensions may still be applied, as OGR does. Empty
/// geometries become empty geometries of the target type (an empty point is an empty
/// multipoint: terrio cannot represent empty points).
pub fn force_to(g: Geometry, target: GeometryTypeSpec) -> Geometry {
    use GeometryType as T;
    // OGR ForceTo leaves generic GEOMETRY targets unchanged, including Z/M suffixes.
    // The explicit --dim option is the operation that changes their coordinates.
    let Some(tt) = target.base else { return g };
    if is_empty(&g) {
        return empty_of(tt);
    }
    let src = GeometryTypeSpec::of(&g);
    let st = src.base.expect("a geometry's type");
    if (target.z || target.m) && !src.z && !src.m {
        return with_dims(force_to(g, GeometryTypeSpec::flat(tt)), target);
    }
    if st == tt {
        return with_dims(g, target);
    }
    if is_collection(st) && tt == T::GeometryCollection {
        return with_dims(Geometry::GeometryCollection(members(g)), target);
    }
    // Promote a single geometry to a collection.
    if !is_collection(st) && is_subclass(st.to_multi(), tt) {
        let multi = match (tt, g) {
            (T::MultiPoint, Geometry::Point(c)) => Geometry::MultiPoint(vec![c]),
            (T::MultiLineString, Geometry::LineString(l)) => Geometry::MultiLineString(vec![l]),
            (T::MultiPolygon, Geometry::Polygon { exterior, interiors }) => Geometry::MultiPolygon(vec![(exterior, interiors)]),
            (T::MultiCurve, Geometry::LineString(cs)) => Geometry::MultiCurve(vec![Curve::LineString(cs)]),
            (T::MultiCurve, Geometry::CircularString(cs)) => Geometry::MultiCurve(vec![Curve::CircularString(cs)]),
            (T::MultiCurve, Geometry::CompoundCurve(segs)) => Geometry::MultiCurve(vec![Curve::CompoundCurve(segs)]),
            (T::MultiSurface, Geometry::Polygon { exterior, interiors }) => {
                Geometry::MultiSurface(vec![Surface::Polygon { exterior, interiors }])
            }
            (T::MultiSurface, Geometry::CurvePolygon { exterior, interiors }) => {
                Geometry::MultiSurface(vec![Surface::CurvePolygon { exterior, interiors }])
            }
            (_, g) => Geometry::GeometryCollection(vec![g]),
        };
        return with_dims(multi, target);
    }
    let mut g = g;
    if st == T::LineString && tt == T::MultiPolygon {
        let tmp = force_to(g, GeometryTypeSpec::flat(T::Polygon));
        if tmp.geom_type() != T::LineString {
            return force_to(tmp, target);
        }
        g = tmp;
    } else if is_collection(st)
        && let Some(only) = single_member(&g)
    {
        let sub = force_to(only, target);
        if is_subclass(sub.geom_type(), tt) {
            return sub;
        }
    }
    let converted = match tt {
        T::LineString => force_keeping_curves(g, tt, force_to_line_string),
        T::Polygon => force_keeping_curves(g, tt, force_to_polygon),
        T::MultiPolygon => force_keeping_curves(g, tt, force_to_multi_polygon),
        T::MultiLineString => force_keeping_curves(g, tt, force_to_multi_line_string),
        T::MultiPoint => force_to_multi_point(g),
        T::CompoundCurve => match g {
            Geometry::LineString(cs) => Geometry::CompoundCurve(vec![CurveSegment::LineString(cs)]),
            Geometry::CircularString(cs) => Geometry::CompoundCurve(vec![CurveSegment::CircularString(cs)]),
            Geometry::CompoundCurve(_) => g,
            other => other,
        },
        T::CurvePolygon => match g {
            Geometry::Polygon { exterior, interiors } => Geometry::CurvePolygon {
                exterior: crate::vector::curve::ring_to_closed_curve(&exterior),
                interiors: interiors.iter().map(crate::vector::curve::ring_to_closed_curve).collect(),
            },
            Geometry::CurvePolygon { .. } => g,
            Geometry::CircularString(cs) => Geometry::CurvePolygon { exterior: Curve::CircularString(cs), interiors: Vec::new() },
            Geometry::CompoundCurve(segs) => Geometry::CurvePolygon { exterior: Curve::CompoundCurve(segs), interiors: Vec::new() },
            other => other,
        },
        T::MultiCurve => match g {
            Geometry::MultiLineString(ls) => Geometry::MultiCurve(ls.into_iter().map(Curve::LineString).collect()),
            Geometry::LineString(cs) => Geometry::MultiCurve(vec![Curve::LineString(cs)]),
            Geometry::CircularString(cs) => Geometry::MultiCurve(vec![Curve::CircularString(cs)]),
            Geometry::CompoundCurve(segs) => Geometry::MultiCurve(vec![Curve::CompoundCurve(segs)]),
            Geometry::MultiCurve(_) => g,
            other => other,
        },
        T::MultiSurface => match g {
            Geometry::MultiPolygon(ps) => {
                Geometry::MultiSurface(ps.into_iter().map(|(exterior, interiors)| Surface::Polygon { exterior, interiors }).collect())
            }
            Geometry::Polygon { exterior, interiors } => Geometry::MultiSurface(vec![Surface::Polygon { exterior, interiors }]),
            Geometry::CurvePolygon { exterior, interiors } => Geometry::MultiSurface(vec![Surface::CurvePolygon { exterior, interiors }]),
            Geometry::MultiSurface(_) => g,
            other => other,
        },
        _ => return g,
    };
    with_dims(converted, target)
}

/// Returns `true` if `g` is or contains a `CurvePolygon` with a non-closed boundary curve.
fn has_unclosed_curve_ring(g: &Geometry) -> bool {
    match g {
        Geometry::CurvePolygon { exterior, interiors } => !exterior.is_closed() || interiors.iter().any(|r| !r.is_closed()),
        Geometry::MultiSurface(surfaces) => surfaces.iter().any(|s| match s {
            Surface::CurvePolygon { exterior, interiors } => !exterior.is_closed() || interiors.iter().any(|r| !r.is_closed()),
            Surface::Polygon { .. } => false,
        }),
        Geometry::GeometryCollection(gs) => gs.iter().any(has_unclosed_curve_ring),
        _ => false,
    }
}

/// Converts `g` with `convert`, linearizing curves first; keeps `g` unchanged when the result is
/// not a subclass of `tt` or when converting a `CurvePolygon` with an unclosed ring to a linear
/// polygon type (matching GDAL 3.13.3's `OGRGeometryFactory::forceTo` refusal).
fn force_keeping_curves(g: Geometry, tt: GeometryType, convert: fn(Geometry) -> Geometry) -> Geometry {
    if !g.is_curved() {
        return convert(g);
    }
    if matches!(tt, GeometryType::Polygon | GeometryType::MultiPolygon) && has_unclosed_curve_ring(&g) {
        return g;
    }
    let candidate = convert(g.to_linear());
    if is_subclass(candidate.geom_type(), tt) { candidate } else { g }
}

fn single_member(g: &Geometry) -> Option<Geometry> {
    let count = match g {
        Geometry::MultiPoint(cs) => cs.len(),
        Geometry::MultiLineString(ls) => ls.len(),
        Geometry::MultiPolygon(ps) => ps.len(),
        Geometry::MultiCurve(cs) => cs.len(),
        Geometry::MultiSurface(ss) => ss.len(),
        Geometry::GeometryCollection(gs) => gs.len(),
        _ => 1,
    };
    (count == 1).then(|| members(g.clone()).remove(0))
}

fn closed(r: Ring) -> Vec<Coord> {
    simplify::closed_ring(&r.0)
}

fn same_point(a: &Coord, b: &Coord) -> bool {
    a.x == b.x && a.y == b.y && a.z == b.z
}

/// OGR's `forceToLineString` (joining lines in order only, reference GDAL 3.13.4).
fn force_to_line_string(g: Geometry) -> Geometry {
    match g {
        Geometry::LineString(_) => g,
        Geometry::Polygon { exterior, interiors } if interiors.is_empty() => Geometry::LineString(closed(exterior)),
        Geometry::Polygon { .. } => g,
        Geometry::MultiLineString(_) | Geometry::GeometryCollection(_) => {
            let is_multi_line = matches!(g, Geometry::MultiLineString(_));
            let mut parts = members(g);
            if parts.is_empty() {
                return Geometry::LineString(Vec::new());
            }
            let mut i0 = 0;
            while i0 < parts.len() {
                let Geometry::LineString(l0) = &parts[i0] else {
                    i0 += 1;
                    continue;
                };
                if l0.len() < 2 {
                    i0 += 1;
                    continue;
                }
                let (start0, end0) = (l0[0].clone(), l0[l0.len() - 1].clone());
                let mut joined = false;
                for i1 in i0 + 1..parts.len() {
                    let Geometry::LineString(l1) = &parts[i1] else { continue };
                    if l1.len() < 2 {
                        continue;
                    }
                    let (start1, end1) = (&l1[0], &l1[l1.len() - 1]);
                    if same_point(&end0, start1) {
                        let tail: Vec<Coord> = l1[1..].to_vec();
                        parts.remove(i1);
                        if let Geometry::LineString(l0) = &mut parts[i0] {
                            l0.extend(tail);
                        }
                        joined = true;
                        break;
                    }
                    if same_point(end1, &start0) {
                        let tail: Vec<Coord> = match &parts[i0] {
                            Geometry::LineString(l0) => l0[1..].to_vec(),
                            _ => Vec::new(),
                        };
                        if let Geometry::LineString(l1) = &mut parts[i1] {
                            l1.extend(tail);
                        }
                        parts.remove(i0);
                        joined = true;
                        break;
                    }
                }
                if !joined {
                    i0 += 1;
                }
            }
            if parts.len() == 1 {
                parts.remove(0)
            } else if is_multi_line {
                Geometry::MultiLineString(
                    parts
                        .into_iter()
                        .filter_map(|p| match p {
                            Geometry::LineString(l) => Some(l),
                            _ => None,
                        })
                        .collect(),
                )
            } else {
                Geometry::GeometryCollection(parts)
            }
        }
        g => g,
    }
}

/// OGR's `forceToPolygon`.
fn force_to_polygon(g: Geometry) -> Geometry {
    match g {
        Geometry::Polygon { .. } => g,
        Geometry::LineString(cs) => {
            let closed = cs.len() >= 3 && cs.first().zip(cs.last()).is_some_and(|(a, b)| crate::vector::coord_spatial_eq(a, b));
            if closed {
                Geometry::Polygon { exterior: crate::vector::open_ring(cs), interiors: Vec::new() }
            } else {
                Geometry::LineString(cs)
            }
        }
        Geometry::MultiPolygon(_) | Geometry::GeometryCollection(_) => {
            let mut rings = Vec::new();
            for m in members(g) {
                if let Geometry::Polygon { exterior, interiors } = m
                    && !exterior.0.is_empty()
                {
                    rings.push(exterior);
                    rings.extend(interiors);
                }
            }
            let mut rings = rings.into_iter();
            match rings.next() {
                Some(exterior) => Geometry::Polygon { exterior, interiors: rings.collect() },
                None => Geometry::Polygon { exterior: Ring(Vec::new()), interiors: Vec::new() },
            }
        }
        g => g,
    }
}

/// OGR's `forceToMultiPolygon`.
fn force_to_multi_polygon(g: Geometry) -> Geometry {
    match g {
        Geometry::MultiPolygon(_) => g,
        Geometry::Polygon { exterior, interiors } => Geometry::MultiPolygon(vec![(exterior, interiors)]),
        Geometry::GeometryCollection(gs) => {
            if !gs.iter().all(|m| matches!(m, Geometry::Polygon { .. } | Geometry::MultiPolygon(_))) {
                return Geometry::GeometryCollection(gs);
            }
            let mut out = Vec::new();
            for m in gs {
                match m {
                    Geometry::Polygon { exterior, interiors } => out.push((exterior, interiors)),
                    Geometry::MultiPolygon(ps) => out.extend(ps),
                    _ => {}
                }
            }
            Geometry::MultiPolygon(out)
        }
        g => g,
    }
}

/// OGR's `forceToMultiLineString`.
fn force_to_multi_line_string(g: Geometry) -> Geometry {
    match g {
        Geometry::MultiLineString(_) => g,
        Geometry::LineString(l) => Geometry::MultiLineString(vec![l]),
        Geometry::GeometryCollection(gs) => {
            if !gs.iter().all(|m| matches!(m, Geometry::LineString(_))) {
                return Geometry::GeometryCollection(gs);
            }
            Geometry::MultiLineString(
                gs.into_iter()
                    .filter_map(|m| match m {
                        Geometry::LineString(l) => Some(l),
                        _ => None,
                    })
                    .collect(),
            )
        }
        Geometry::Polygon { exterior, interiors } => {
            Geometry::MultiLineString(std::iter::once(exterior).chain(interiors).filter(|r| !r.0.is_empty()).map(closed).collect())
        }
        Geometry::MultiPolygon(ps) => Geometry::MultiLineString(
            ps.into_iter().flat_map(|(e, h)| std::iter::once(e).chain(h)).filter(|r| !r.0.is_empty()).map(closed).collect(),
        ),
        g => g,
    }
}

/// OGR's `forceToMultiPoint`.
fn force_to_multi_point(g: Geometry) -> Geometry {
    match g {
        Geometry::MultiPoint(_) => g,
        Geometry::Point(c) => Geometry::MultiPoint(vec![c]),
        Geometry::GeometryCollection(gs) => {
            if !gs.iter().all(|m| matches!(m, Geometry::Point(_))) {
                return Geometry::GeometryCollection(gs);
            }
            Geometry::MultiPoint(
                gs.into_iter()
                    .filter_map(|m| match m {
                        Geometry::Point(c) => Some(c),
                        _ => None,
                    })
                    .collect(),
            )
        }
        g => g,
    }
}

/// Which non-grouping fields `combine` copies, as `--add-extra-fields` says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExtraFields {
    /// Only the `group_by` fields (`no`).
    #[default]
    No,
    /// Fields whose values are identical within at least one group; groups whose values differ
    /// get null (`sometimes-identical`).
    SometimesIdentical,
    /// Fields whose values are identical within every group (`always-identical`).
    AlwaysIdentical,
}

impl ExtraFields {
    /// Parses `no`, `sometimes-identical` or `always-identical`.
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "no" => Self::No,
            "sometimes-identical" => Self::SometimesIdentical,
            "always-identical" => Self::AlwaysIdentical,
            _ => return Err(Error::InvalidArgument(format!("unknown --add-extra-fields value '{s}'"))),
        })
    }
}

/// Options of [`combine`], as `gdal vector combine`'s.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CombineOptions {
    /// Combine the features with the same values of these fields (one output feature per
    /// group). By default, the whole layer becomes one feature.
    pub group_by: Vec<String>,
    /// Keep multi-part inputs as members of a geometry collection, rather than combining their
    /// parts.
    pub keep_nested: bool,
    /// Which other fields to copy.
    pub add_extra_fields: ExtraFields,
}

/// A field value as OGR's `GetFieldAsString` formats it, which `combine` groups by.
fn field_string(v: &FieldValue) -> String {
    match v {
        FieldValue::Integer(i) => i.to_string(),
        FieldValue::Float(f) => format_g15(*f),
        FieldValue::Text(s) | FieldValue::Date(s) | FieldValue::DateTime(s) => s.clone(),
        FieldValue::Boolean(b) => (*b as i32).to_string(),
        FieldValue::Blob(b) => b.iter().map(|x| format!("{x:02X}")).collect(),
        FieldValue::Null => String::new(),
    }
}

/// C's `%.15g`.
fn format_g15(v: f64) -> String {
    if !v.is_finite() {
        return if v.is_nan() {
            "nan".into()
        } else if v > 0.0 {
            "inf".into()
        } else {
            "-inf".into()
        };
    }
    if v == 0.0 {
        return if v.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    let e = format!("{v:.14e}");
    let (mantissa, exp) = e.split_once('e').expect("exponent");
    let exp: i32 = exp.parse().expect("integer exponent");
    let trim = |s: &str| if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s.to_string() };
    if !(-4..15).contains(&exp) {
        format!("{}e{}{:02}", trim(mantissa), if exp < 0 { '-' } else { '+' }, exp.abs())
    } else {
        trim(&format!("{v:.*}", (14 - exp).max(0) as usize))
    }
}

/// Combines the geometries of a layer into collections, one feature per group of `group_by`
/// values, as `gdal vector combine` does. Groups are ordered by their values as text (OGR's
/// formatting; nulls as empty text), as GDAL orders them. The output has the `group_by` fields
/// (and the extra fields `add_extra_fields` selects) and a MultiPoint, MultiLineString or
/// MultiPolygon geometry for layers of single-part types, a GeometryCollection otherwise. By
/// default the parts of multi-part inputs are added one by one; with `keep_nested`, multi-part
/// inputs are added whole and the output becomes a GeometryCollection. Null and empty geometries
/// add nothing (a group of them gets an empty collection). When any geometry has Z (or M), every
/// output does, with 0 where missing. Feature IDs are sequential from 1.
pub fn combine(layer: &Layer, options: &CombineOptions) -> Result<Layer> {
    use std::collections::BTreeMap;
    let mut group_idx = Vec::new();
    for name in &options.group_by {
        let i = crate::ops::sql::field_index(&layer.schema, name)
            .ok_or_else(|| Error::InvalidArgument(format!("field '{name}' does not exist in layer '{}'", layer.name)))?;
        if group_idx.contains(&i) {
            return Err(Error::InvalidArgument(format!("field '{name}' is given twice")));
        }
        group_idx.push(i);
    }
    let candidates: Vec<usize> = (0..layer.schema.len()).filter(|i| !group_idx.contains(i)).collect();
    let value = |f: &Feature, i: usize| f.attributes.get(i).cloned().unwrap_or(FieldValue::Null);
    struct Group {
        first: usize,
        parts: Vec<Geometry>,
        identical: Vec<bool>,
        values: Vec<String>,
    }
    let typed = layer.geom_type.filter(|t| !is_collection(*t)).map(GeometryType::to_multi);
    let mut out_type = typed.unwrap_or(GeometryType::GeometryCollection);
    let mut groups: BTreeMap<Vec<String>, Group> = BTreeMap::new();
    let (mut has_z, mut has_m) = (false, false);
    for (k, f) in layer.features.iter().enumerate() {
        let key: Vec<String> = group_idx.iter().map(|&i| field_string(&value(f, i))).collect();
        let group = groups.entry(key).or_insert_with(|| Group {
            first: k,
            parts: Vec::new(),
            identical: vec![true; candidates.len()],
            values: candidates.iter().map(|&i| field_string(&value(f, i))).collect(),
        });
        for (c, &i) in candidates.iter().enumerate() {
            if group.identical[c] && field_string(&value(f, i)) != group.values[c] {
                group.identical[c] = false;
            }
        }
        let Some(g) = &f.geometry else { continue };
        if is_empty(g) {
            continue;
        }
        let spec = GeometryTypeSpec::of(g);
        has_z |= spec.z;
        has_m |= spec.m;
        let src_collection = is_collection(g.geom_type());
        if options.keep_nested && src_collection {
            out_type = GeometryType::GeometryCollection;
        }
        let parts = if options.keep_nested || !src_collection { vec![g.clone()] } else { members(g.clone()) };
        if out_type != GeometryType::GeometryCollection {
            let member_ok = |p: &Geometry| match out_type {
                GeometryType::MultiCurve => {
                    matches!(p.geom_type(), GeometryType::LineString | GeometryType::CircularString | GeometryType::CompoundCurve)
                }
                GeometryType::MultiSurface => matches!(p.geom_type(), GeometryType::Polygon | GeometryType::CurvePolygon),
                _ => p.geom_type() == out_type.to_single(),
            };
            if let Some(bad) = parts.iter().find(|p| !member_ok(p)) {
                return Err(Error::InvalidArgument(format!(
                    "feature {}: cannot add a {} to a {} (the layer declares {}); combine to a geometry collection by converting the layer first with set-geom-type --geometry-type GEOMETRY",
                    f.fid,
                    bad.geom_type().as_str(),
                    out_type.as_str(),
                    layer.geom_type.map_or("no type", |t| t.as_str()),
                )));
            }
        }
        group.parts.extend(parts);
    }
    // Which extra fields to add (GDAL decides it with SQL over all the groups).
    let extra: Vec<usize> = match options.add_extra_fields {
        ExtraFields::No => Vec::new(),
        ExtraFields::SometimesIdentical => (0..candidates.len()).filter(|&c| groups.values().any(|g| g.identical[c])).collect(),
        ExtraFields::AlwaysIdentical => {
            (0..candidates.len()).filter(|&c| !groups.is_empty() && groups.values().all(|g| g.identical[c])).collect()
        }
    };
    let mut out = Layer::new(layer.name.clone());
    out.crs = layer.crs.clone();
    out.geom_type = Some(out_type);
    for &i in group_idx.iter().chain(extra.iter().map(|&c| &candidates[c])) {
        out.schema.add_field(layer.schema.fields()[i].clone());
    }
    for (n, group) in groups.into_values().enumerate() {
        let first = &layer.features[group.first];
        let mut attributes: Vec<FieldValue> = group_idx.iter().map(|&i| value(first, i)).collect();
        for &c in &extra {
            attributes.push(if group.identical[c] { value(first, candidates[c]) } else { FieldValue::Null });
        }
        let geometry = match out_type {
            GeometryType::GeometryCollection => Geometry::GeometryCollection(group.parts),
            t => force_to_typed(group.parts, t),
        };
        let geometry = if has_z || has_m { set_dimensions(geometry, has_z, has_m) } else { geometry };
        out.features.push(Feature { fid: n as u64 + 1, geometry: Some(geometry), attributes });
    }
    Ok(out)
}

/// The multi-part geometry of type `t` made of `parts` (all of `t`'s part type).
fn force_to_typed(parts: Vec<Geometry>, t: GeometryType) -> Geometry {
    match t {
        GeometryType::MultiPoint => Geometry::MultiPoint(
            parts
                .into_iter()
                .filter_map(|p| match p {
                    Geometry::Point(c) => Some(c),
                    _ => None,
                })
                .collect(),
        ),
        GeometryType::MultiLineString => Geometry::MultiLineString(
            parts
                .into_iter()
                .filter_map(|p| match p {
                    Geometry::LineString(l) => Some(l),
                    _ => None,
                })
                .collect(),
        ),
        GeometryType::MultiPolygon => Geometry::MultiPolygon(
            parts
                .into_iter()
                .filter_map(|p| match p {
                    Geometry::Polygon { exterior, interiors } => Some((exterior, interiors)),
                    _ => None,
                })
                .collect(),
        ),
        GeometryType::MultiCurve => Geometry::MultiCurve(
            parts
                .into_iter()
                .filter_map(|p| match p {
                    Geometry::LineString(cs) => Some(Curve::LineString(cs)),
                    Geometry::CircularString(cs) => Some(Curve::CircularString(cs)),
                    Geometry::CompoundCurve(segs) => Some(Curve::CompoundCurve(segs)),
                    _ => None,
                })
                .collect(),
        ),
        GeometryType::MultiSurface => Geometry::MultiSurface(
            parts
                .into_iter()
                .filter_map(|p| match p {
                    Geometry::Polygon { exterior, interiors } => Some(Surface::Polygon { exterior, interiors }),
                    Geometry::CurvePolygon { exterior, interiors } => Some(Surface::CurvePolygon { exterior, interiors }),
                    _ => None,
                })
                .collect(),
        ),
        _ => Geometry::GeometryCollection(parts),
    }
}

/// How [`sort`] orders features.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortMethod {
    /// By the Hilbert code of the centre of each geometry's bounding box, on a 65535 × 65535
    /// grid over the layer's extent (GDAL's `GDALHilbertCode`).
    #[default]
    Hilbert,
    /// In the order of the leaves of a sort-tile-recursive tree of the bounding boxes, with nodes
    /// of 10 (JTS's `STRtree`): vertical slices by the boxes' X centres, each sorted by
    /// the Y centres.
    StrTree,
}

impl SortMethod {
    /// Parses `hilbert` or `strtree`.
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "hilbert" => Ok(Self::Hilbert),
            "strtree" => Ok(Self::StrTree),
            _ => Err(Error::InvalidArgument(format!("unknown sort method '{s}': expected hilbert or strtree"))),
        }
    }
}

/// GDAL's `GDALHilbertCode` of a point on a 16-bit grid (public domain code by
/// rawrunprotected, as GDAL uses it).
fn hilbert(x: u32, y: u32) -> u32 {
    let mut a = x ^ y;
    let mut b = 0xFFFF ^ a;
    let mut c = 0xFFFF ^ (x | y);
    let mut d = x & (y ^ 0xFFFF);
    let mut aa = a | (b >> 1);
    let mut bb = (a >> 1) ^ a;
    let mut cc = ((c >> 1) ^ (b & (d >> 1))) ^ c;
    let mut dd = ((a & (c >> 1)) ^ (d >> 1)) ^ d;
    for shift in [2, 4] {
        (a, b, c, d) = (aa, bb, cc, dd);
        aa = (a & (a >> shift)) ^ (b & (b >> shift));
        bb = (a & (b >> shift)) ^ (b & ((a ^ b) >> shift));
        cc ^= (a & (c >> shift)) ^ (b & (d >> shift));
        dd ^= (b & (c >> shift)) ^ ((a ^ b) & (d >> shift));
    }
    (a, b, c, d) = (aa, bb, cc, dd);
    cc ^= (a & (c >> 8)) ^ (b & (d >> 8));
    dd ^= (b & (c >> 8)) ^ ((a ^ b) & (d >> 8));
    let a = cc ^ (cc >> 1);
    let b = dd ^ (dd >> 1);
    let mut i0 = x ^ y;
    let mut i1 = b | (0xFFFF ^ (i0 | a));
    for (shift, mask) in [(8, 0x00FF00FF), (4, 0x0F0F0F0F), (2, 0x33333333), (1, 0x55555555)] {
        i0 = (i0 | (i0 << shift)) & mask;
        i1 = (i1 | (i1 << shift)) & mask;
    }
    (i1 << 1) | i0
}

/// The Hilbert code of `(x, y)` in the extent `(min_x, min_y, max_x, max_y)`.
fn hilbert_code(extent: (f64, f64, f64, f64), x: f64, y: f64) -> u32 {
    const MAX: f64 = ((1u32 << 16) - 2) as f64;
    let axis = |min: f64, max: f64, value: f64| {
        let width = max - min;
        let fraction = if width == 0.0 {
            0.0
        } else if width.is_finite() {
            (value - min) / width
        } else {
            (value / 2.0 - min / 2.0) / (max / 2.0 - min / 2.0)
        };
        (MAX * fraction.clamp(0.0, 1.0)).round() as u32
    };
    let hx = axis(extent.0, extent.2, x);
    let hy = axis(extent.1, extent.3, y);
    hilbert(hx, hy)
}

/// Sorts the features of a layer by the position of their geometries, as `gdal vector sort`
/// does. Features with null, empty or non-finite bounding boxes go last. Ties keep the input order (GDAL's
/// sort is not stable, so its order of ties may differ). Feature IDs are kept.
pub fn sort(layer: &Layer, method: SortMethod) -> Layer {
    let order = sort_order(&layer.features, method);
    let mut out = super::geometry::header(layer, layer.geom_type);
    out.features = order.into_iter().map(|i| layer.features[i].clone()).collect();
    out
}

/// `features` in the order [`sort`] gives them, moved rather than copied.
pub(crate) fn sorted(features: Vec<Feature>, method: SortMethod) -> impl Iterator<Item = Feature> + Send {
    let order = sort_order(&features, method);
    let mut features: Vec<Option<Feature>> = features.into_iter().map(Some).collect();
    order.into_iter().filter_map(move |i| features[i].take())
}

/// The indices of `features` in the order [`sort`] gives them.
pub(crate) fn sort_order(features: &[Feature], method: SortMethod) -> Vec<usize> {
    let boxes: Vec<Option<(f64, f64, f64, f64)>> = features
        .iter()
        .map(|f| {
            f.geometry
                .as_ref()
                .and_then(|g| g.bbox())
                .map(|b| (b.min_x, b.min_y, b.max_x, b.max_y))
                .filter(|b| [b.0, b.1, b.2, b.3].iter().all(|v| v.is_finite()))
        })
        .collect();
    match method {
        SortMethod::Hilbert => {
            let extent = boxes.iter().flatten().fold((f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY), |e, b| {
                (e.0.min(b.0), e.1.min(b.1), e.2.max(b.2), e.3.max(b.3))
            });
            let codes: Vec<Option<u32>> =
                boxes.iter().map(|b| b.map(|b| hilbert_code(extent, b.0 / 2.0 + b.2 / 2.0, b.1 / 2.0 + b.3 / 2.0))).collect();
            let mut order: Vec<usize> = (0..boxes.len()).collect();
            order.sort_by_key(|&i| (codes[i].is_none(), codes[i]));
            order
        }
        SortMethod::StrTree => {
            let finite: Vec<_> = boxes.iter().enumerate().filter_map(|(id, b)| b.map(|b| (id, b))).collect();
            let envelopes: Vec<_> = finite.iter().map(|(_, b)| *b).collect();
            let mut items: Vec<_> = super::strtree::leaf_order(&envelopes).into_iter().map(|i| finite[i].0).collect();
            items.extend(boxes.iter().enumerate().filter_map(|(i, b)| b.is_none().then_some(i)));
            items
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wkt(g: &Geometry) -> String {
        g.to_wkt()
    }

    #[test]
    fn parses_geometry_types() {
        let p = GeometryTypeSpec::parse;
        assert_eq!(p("POINTZM").unwrap(), GeometryTypeSpec { base: Some(GeometryType::Point), z: true, m: true });
        assert_eq!(p("multipolygon z").unwrap(), GeometryTypeSpec { base: Some(GeometryType::MultiPolygon), z: true, m: false });
        assert!(p("LINESTRING25D").unwrap().z);
        assert_eq!(p("POINTM").unwrap(), GeometryTypeSpec { base: Some(GeometryType::Point), z: false, m: true });
        assert_eq!(p("GEOMETRY").unwrap().base, None);
        assert_eq!(p("GEOMETRYZ").unwrap(), GeometryTypeSpec { base: None, z: true, m: false });
        assert_eq!(p("CIRCULARSTRING").unwrap().base, Some(GeometryType::CircularString));
        assert_eq!(p("COMPOUNDCURVE Z").unwrap(), GeometryTypeSpec { base: Some(GeometryType::CompoundCurve), z: true, m: false });
        assert_eq!(p("CURVEPOLYGON").unwrap().base, Some(GeometryType::CurvePolygon));
        assert_eq!(p("MULTICURVE").unwrap().base, Some(GeometryType::MultiCurve));
        assert_eq!(p("MULTISURFACE").unwrap().base, Some(GeometryType::MultiSurface));
        assert!(matches!(p("TIN"), Err(Error::Unsupported(_))));
        assert!(p("BLOB").is_err());
    }

    #[test]
    fn forces_types_like_ogr() {
        // The results of `gdal vector set-geom-type` (GDAL 3.12.2) on the same geometries.
        let line_m =
            Geometry::LineString(vec![Coord { x: 0.0, y: 0.0, z: None, m: Some(1.0) }, Coord { x: 1.0, y: 1.0, z: None, m: Some(2.0) }]);
        let mpz = GeometryTypeSpec::parse("MULTIPOLYGONZ").unwrap();
        let out = force_to(line_m.clone(), mpz);
        assert_eq!(GeometryTypeSpec::of(&out), GeometryTypeSpec { base: Some(GeometryType::LineString), z: true, m: false });
        // GDAL 3.13.3 flattens through POLYGON before applying MULTIPOLYGON Z,
        // so original Z ordinates become zero for both open and closed lines.
        for closed in [false, true] {
            let mut points = vec![Coord::xyz(0., 0., 5.), Coord::xyz(4., 0., 6.), Coord::xyz(4., 4., 7.)];
            if closed {
                points.push(Coord::xyz(0., 0., 5.));
            }
            let result = force_to(Geometry::LineString(points), mpz);
            assert!(result.all_coords().iter().all(|c| c.z == Some(0.)));
            assert_eq!(result.geom_type(), if closed { GeometryType::MultiPolygon } else { GeometryType::LineString });
        }
        // To POINT, an incompatible geometry keeps its dimensions.
        assert_eq!(force_to(line_m.clone(), GeometryTypeSpec::parse("POINT").unwrap()), line_m);
        for kind in ["GEOMETRY", "GEOMETRYZ", "GEOMETRYM", "GEOMETRYZM"] {
            let xy = Geometry::point(1., 2.);
            let xyz = Geometry::point_z(1., 2., 3.);
            let spec = GeometryTypeSpec::parse(kind).unwrap();
            assert_eq!(force_to(xy.clone(), spec), xy);
            assert_eq!(force_to(xyz.clone(), spec), xyz);
        }
        let point_z = Geometry::point_z(1.0, 2.0, 3.0);
        assert_eq!(force_to(point_z.clone(), GeometryTypeSpec::parse("POINT").unwrap()), Geometry::point(1.0, 2.0));
        assert_eq!(force_to(point_z, GeometryTypeSpec::parse("GEOMETRYCOLLECTION").unwrap()).geom_type(), GeometryType::GeometryCollection);
        let two =
            Geometry::MultiLineString(vec![vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 1.0)], vec![Coord::xy(1.0, 1.0), Coord::xy(2.0, 2.0)]]);
        assert_eq!(
            wkt(&force_to(two, GeometryTypeSpec::parse("LINESTRING").unwrap())),
            wkt(&Geometry::LineString(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 1.0), Coord::xy(2.0, 2.0)]))
        );
        // Partially connected MultiLineString keeps MultiLineString type rather than downgrading
        // to GeometryCollection (issue #1927, matching GDAL 3.13.4's forceToLineString).
        let partial_mls = Geometry::MultiLineString(vec![
            vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 0.0)],
            vec![Coord::xy(1.0, 0.0), Coord::xy(2.0, 0.0)],
            vec![Coord::xy(5.0, 0.0), Coord::xy(6.0, 0.0)],
        ]);
        assert_eq!(
            force_to(partial_mls, GeometryTypeSpec::parse("LINESTRING").unwrap()),
            Geometry::MultiLineString(vec![
                vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 0.0), Coord::xy(2.0, 0.0)],
                vec![Coord::xy(5.0, 0.0), Coord::xy(6.0, 0.0)],
            ])
        );
        // Reverse-ordered connected segments in a MultiLineString also join and keep MultiLineString.
        let reversed_mls = Geometry::MultiLineString(vec![
            vec![Coord::xy(1.0, 0.0), Coord::xy(2.0, 0.0)],
            vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 0.0)],
            vec![Coord::xy(5.0, 0.0), Coord::xy(6.0, 0.0)],
        ]);
        assert_eq!(
            force_to(reversed_mls, GeometryTypeSpec::parse("LINESTRING").unwrap()),
            Geometry::MultiLineString(vec![
                vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 0.0), Coord::xy(2.0, 0.0)],
                vec![Coord::xy(5.0, 0.0), Coord::xy(6.0, 0.0)],
            ])
        );
        // A GeometryCollection whose lines don't all connect remains a GeometryCollection.
        let partial_gc = Geometry::GeometryCollection(vec![
            Geometry::LineString(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 0.0)]),
            Geometry::LineString(vec![Coord::xy(1.0, 0.0), Coord::xy(2.0, 0.0)]),
            Geometry::LineString(vec![Coord::xy(5.0, 0.0), Coord::xy(6.0, 0.0)]),
        ]);
        assert_eq!(
            force_to(partial_gc, GeometryTypeSpec::parse("LINESTRING").unwrap()),
            Geometry::GeometryCollection(vec![
                Geometry::LineString(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 0.0), Coord::xy(2.0, 0.0)]),
                Geometry::LineString(vec![Coord::xy(5.0, 0.0), Coord::xy(6.0, 0.0)]),
            ])
        );
        let gc = Geometry::GeometryCollection(vec![
            Geometry::point(1.0, 1.0),
            Geometry::LineString(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 1.0)]),
        ]);
        let polygon = force_to(gc, GeometryTypeSpec::parse("POLYGON").unwrap());
        assert!(matches!(&polygon, Geometry::Polygon { exterior, .. } if exterior.0.is_empty()));
        // Two polygons forced to one keep every ring.
        let sq = |x: f64| (Ring(vec![Coord::xy(x, 0.0), Coord::xy(x + 1.0, 0.0), Coord::xy(x + 1.0, 1.0), Coord::xy(x, 0.0)]), vec![]);
        let Geometry::Polygon { interiors, .. } =
            force_to(Geometry::MultiPolygon(vec![sq(0.0), sq(5.0)]), GeometryTypeSpec::parse("POLYGON").unwrap())
        else {
            panic!()
        };
        assert_eq!(interiors.len(), 1);
    }

    #[test]
    fn set_geom_type_options() {
        let o = SetGeomTypeOptions { dim: Some(Dimension::Xym), ..Default::default() };
        let out = GeometryOp::SetGeomType(o).apply_geometry(Geometry::point_z(1.0, 2.0, 3.0), None).unwrap().unwrap();
        assert_eq!(out, Geometry::Point(Coord { x: 1.0, y: 2.0, z: None, m: Some(0.0) }));
        let skip = GeometryOp::SetGeomType(SetGeomTypeOptions {
            geometry_type: Some(GeometryTypeSpec::parse("POINT").unwrap()),
            skip: true,
            ..Default::default()
        });
        assert_eq!(skip.apply_geometry(Geometry::LineString(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 1.0)]), None).unwrap(), None);
        let multi = GeometryOp::SetGeomType(SetGeomTypeOptions { multi: true, ..Default::default() });
        assert_eq!(multi.layer_type(Some(GeometryType::Polygon)), Some(GeometryType::MultiPolygon));
        assert_eq!(multi.layer_type(None), None);
        let bad = GeometryOp::SetGeomType(SetGeomTypeOptions {
            geometry_type: Some(GeometryTypeSpec::parse("POINT").unwrap()),
            multi: true,
            ..Default::default()
        });
        assert!(bad.validate().is_err());
        assert!(GeometryOp::SetGeomType(SetGeomTypeOptions { curve: true, ..Default::default() }).validate().is_ok());
    }

    #[test]
    fn swaps_xy() {
        let g = Geometry::LineString(vec![Coord { x: 1.0, y: 2.0, z: Some(3.0), m: Some(4.0) }]);
        assert_eq!(swap_xy(g), Geometry::LineString(vec![Coord { x: 2.0, y: 1.0, z: Some(3.0), m: Some(4.0) }]));
    }

    #[test]
    fn formats_like_printf() {
        assert_eq!(format_g15(1.5), "1.5");
        assert_eq!(format_g15(2.0), "2");
        assert_eq!(format_g15(0.1), "0.1");
        assert_eq!(format_g15(1e20), "1e+20");
        assert_eq!(format_g15(123456789.125), "123456789.125");
        assert_eq!(format_g15(0.00001234), "1.234e-05");
    }

    fn layer(rows: &[(&str, Option<Geometry>)]) -> Layer {
        let mut l = Layer::new("t");
        l.geom_type = Some(GeometryType::Polygon);
        l.schema.add_field(crate::FieldDef::new("k", crate::FieldType::Text));
        l.schema.add_field(crate::FieldDef::new("v", crate::FieldType::Integer));
        for (i, (k, g)) in rows.iter().enumerate() {
            l.features.push(Feature {
                fid: i as u64 + 1,
                geometry: g.clone(),
                attributes: vec![FieldValue::Text(k.to_string()), FieldValue::Integer(if *k == "a" { 1 } else { i as i64 })],
            });
        }
        l
    }

    fn square(x: f64) -> Geometry {
        Geometry::polygon(vec![Coord::xy(x, 0.0), Coord::xy(x + 1.0, 0.0), Coord::xy(x + 1.0, 1.0), Coord::xy(x, 0.0)], vec![])
    }

    #[test]
    fn combines_groups() {
        assert!(combine(&Layer::new("empty"), &Default::default()).unwrap().is_empty());

        let l = layer(&[("b", Some(square(0.0))), ("a", Some(square(2.0))), ("a", Some(square(4.0))), ("c", None)]);
        let all = combine(&l, &Default::default()).unwrap();
        assert_eq!(all.features.len(), 1);
        assert!(matches!(&all.features[0].geometry, Some(Geometry::MultiPolygon(ps)) if ps.len() == 3));
        assert_eq!(all.schema.len(), 0);
        let by = combine(
            &l,
            &CombineOptions { group_by: vec!["k".into()], add_extra_fields: ExtraFields::SometimesIdentical, ..Default::default() },
        )
        .unwrap();
        let keys: Vec<_> = by.features.iter().map(|f| f.attributes[0].clone()).collect();
        assert_eq!(keys, [FieldValue::Text("a".into()), FieldValue::Text("b".into()), FieldValue::Text("c".into())]);
        assert_eq!(by.schema.len(), 2, "v is identical within group a");
        assert_eq!(by.features[0].attributes[1], FieldValue::Integer(1));
        assert!(matches!(&by.features[2].geometry, Some(Geometry::MultiPolygon(ps)) if ps.is_empty()));
        let always = combine(
            &l,
            &CombineOptions { group_by: vec!["k".into()], add_extra_fields: ExtraFields::AlwaysIdentical, ..Default::default() },
        )
        .unwrap();
        assert_eq!(always.schema.len(), 2);
        let nested = combine(&l, &CombineOptions { keep_nested: true, ..Default::default() }).unwrap();
        assert_eq!(nested.geom_type, Some(GeometryType::MultiPolygon), "single-part inputs stay typed");
        assert!(combine(&l, &CombineOptions { group_by: vec!["nope".into()], ..Default::default() }).is_err());
        // A line in a polygon layer cannot join a MultiPolygon, as in GDAL.
        let mut bad = l.clone();
        bad.features[0].geometry = Some(Geometry::LineString(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 1.0)]));
        assert!(combine(&bad, &Default::default()).is_err());
    }

    #[test]
    fn sorts_spatially() {
        let l = layer(&[("a", Some(square(9.0))), ("b", None), ("c", Some(square(0.0))), ("d", Some(square(5.0)))]);
        let ids = |l: &Layer| l.features.iter().map(|f| f.fid).collect::<Vec<_>>();
        // Codes 1057951502, 3237015806 and 3573875973 (GDAL's C code) for x = 0.5, 9.5 and 5.5.
        assert_eq!(ids(&sort(&l, SortMethod::Hilbert)), [3, 1, 4, 2]);
        assert_eq!(ids(&sort(&l, SortMethod::StrTree)), [3, 4, 1, 2]);
        // GDAL's Hilbert code of the grid corners.
        assert_eq!(hilbert(0, 0), 0);
        for (x, y, code) in [
            (65534, 0, 4294967294),
            (0, 65534, 1431655764),
            (65534, 65534, 2863311528),
            (12345, 54321, 1555040834),
            (32767, 32767, 715827882),
        ] {
            assert_eq!(hilbert(x, y), code, "({x}, {y})");
        }
    }
    #[test]
    fn sorting_handles_non_finite_boxes_and_extreme_finite_extents() {
        assert_eq!(hilbert_code((-f64::MAX, 0., f64::MAX, 1.), 0., 0.5), hilbert(32767, 32767));
        let l = layer(&[("bad", Some(Geometry::point(f64::INFINITY, 1.))), ("valid", Some(Geometry::point(0., 0.))), ("null", None)]);
        for method in [SortMethod::Hilbert, SortMethod::StrTree] {
            let result = sort(&l, method);
            assert_eq!(result.features[0].fid, 2);
        }
    }

    #[test]
    fn force_to_polygon_requires_matching_z_for_closed_linestrings() {
        let closed_3d = Geometry::LineString(vec![
            Coord::xyz(0.0, 0.0, 1.0),
            Coord::xyz(1.0, 0.0, 1.0),
            Coord::xyz(1.0, 1.0, 1.0),
            Coord::xyz(0.0, 0.0, 1.0),
        ]);
        assert!(matches!(force_to_polygon(closed_3d), Geometry::Polygon { exterior, .. } if exterior.0.len() == 3));

        // Matches GDAL 3.13.3 ogr.ForceToPolygon: differing Z on start and end stays a LineString.
        let unclosed_3d = Geometry::LineString(vec![
            Coord::xyz(0.0, 0.0, 1.0),
            Coord::xyz(1.0, 0.0, 1.0),
            Coord::xyz(1.0, 1.0, 1.0),
            Coord::xyz(0.0, 0.0, 0.0),
        ]);
        assert_eq!(force_to_polygon(unclosed_3d.clone()), unclosed_3d);
    }

    #[test]
    fn simplify_and_segmentize_linearize_curved_layers_and_declared_types() {
        let mut l = layer(&[("arc", Some(Geometry::CircularString(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 1.0), Coord::xy(2.0, 0.0)])))]);
        l.geom_type = Some(GeometryType::CircularString);
        #[cfg(feature = "vector-ops")]
        {
            let simp = apply(&l, &GeometryOp::Simplify { tolerance: 0.01 }).unwrap();
            assert_eq!(simp.geom_type, Some(GeometryType::LineString));
            assert!(matches!(simp.features[0].geometry, Some(Geometry::LineString(_))));
        }

        let seg = apply(&l, &GeometryOp::Segmentize { max_length: 0.5 }).unwrap();
        assert_eq!(seg.geom_type, Some(GeometryType::LineString));
        assert!(matches!(seg.features[0].geometry, Some(Geometry::LineString(_))));

        #[cfg(feature = "vector-ops")]
        {
            let mut poly_l = layer(&[(
                "circle",
                Some(Geometry::CurvePolygon {
                    exterior: Curve::CircularString(vec![Coord::xy(0.0, 0.0), Coord::xy(2.0, 0.0), Coord::xy(0.0, 0.0)]),
                    interiors: Vec::new(),
                }),
            )]);
            poly_l.geom_type = Some(GeometryType::CurvePolygon);
            let simp_poly = apply(&poly_l, &GeometryOp::Simplify { tolerance: 0.01 }).unwrap();
            assert_eq!(simp_poly.geom_type, Some(GeometryType::Polygon));
            assert!(matches!(simp_poly.features[0].geometry, Some(Geometry::Polygon { .. })));
        }

        // combine accepts curve-family members: CircularString -> MultiCurve and Polygon in CurvePolygon -> MultiSurface.
        let combined_arcs = combine(&l, &CombineOptions::default()).unwrap();
        assert_eq!(combined_arcs.geom_type, Some(GeometryType::MultiCurve));
        assert!(matches!(&combined_arcs.features[0].geometry, Some(Geometry::MultiCurve(cs)) if cs.len() == 1));

        let mut mixed_surfaces = layer(&[
            ("a", Some(Geometry::polygon(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 0.0), Coord::xy(1.0, 1.0)], Vec::new()))),
            (
                "b",
                Some(Geometry::CurvePolygon {
                    exterior: Curve::CircularString(vec![Coord::xy(2.0, 0.0), Coord::xy(4.0, 0.0), Coord::xy(2.0, 0.0)]),
                    interiors: Vec::new(),
                }),
            ),
        ]);
        mixed_surfaces.geom_type = Some(GeometryType::CurvePolygon);
        let combined_surfaces = combine(&mixed_surfaces, &CombineOptions::default()).unwrap();
        assert_eq!(combined_surfaces.geom_type, Some(GeometryType::MultiSurface));
        assert!(matches!(&combined_surfaces.features[0].geometry, Some(Geometry::MultiSurface(ss)) if ss.len() == 2));
    }

    #[cfg(feature = "vector-ops")]
    #[test]
    fn buffer_apply_geometry_omits_fake_fid_and_apply_feature_names_fid() {
        let bowtie = Geometry::polygon(
            vec![Coord::xy(0.0, 0.0), Coord::xy(2.0, 2.0), Coord::xy(0.0, 2.0), Coord::xy(2.0, 0.0), Coord::xy(0.0, 0.0)],
            vec![],
        );
        let op = GeometryOp::Buffer { distance: 0.5, quadrant_segments: 8 };
        let geom_err = op.apply_geometry(bowtie.clone(), Some(GeometryType::Polygon)).unwrap_err().to_string();
        assert!(geom_err.starts_with("geometry is invalid:"), "{geom_err}");
        assert!(!geom_err.contains("feature 0"), "{geom_err}");

        let feat = Feature { fid: 7, geometry: Some(bowtie), attributes: vec![] };
        let feat_err = op.apply_feature(feat, Some(GeometryType::Polygon)).unwrap_err().to_string();
        assert!(feat_err.starts_with("feature 7 is invalid:"), "{feat_err}");
    }

    #[test]
    fn centroid_apply_feature_preserves_empty_and_names_non_finite_fid() {
        let empty = Feature { fid: 3, geometry: Some(Geometry::LineString(vec![])), attributes: vec![] };
        let out = GeometryOp::Centroid.apply_feature(empty, Some(GeometryType::LineString)).unwrap().unwrap();
        assert_eq!(out.fid, 3);
        assert!(out.geometry.is_none());

        let bad = Feature { fid: 9, geometry: Some(Geometry::point(f64::NAN, 1.0)), attributes: vec![] };
        let err = GeometryOp::Centroid.apply_feature(bad, Some(GeometryType::Point)).unwrap_err().to_string();
        assert_eq!(err, "feature 9 has non-finite XY coordinates");
    }

    #[cfg(feature = "vector-ops")]
    #[test]
    fn validity_matches_topology_with_null_empty_short_attrs_and_field_collisions() {
        let mut src = layer(&[
            (
                "ok",
                Some(Geometry::Polygon {
                    exterior: Ring(vec![
                        Coord::xyz(0., 0., 5.),
                        Coord::xyz(2., 0., 5.),
                        Coord::xyz(2., 2., 5.),
                        Coord::xyz(0., 2., 5.),
                        Coord::xyz(0., 0., 5.),
                    ]),
                    interiors: vec![],
                }),
            ),
            (
                "bowtie",
                Some(Geometry::Polygon {
                    exterior: Ring(vec![Coord::xy(0., 0.), Coord::xy(2., 2.), Coord::xy(0., 2.), Coord::xy(2., 0.), Coord::xy(0., 0.)]),
                    interiors: vec![],
                }),
            ),
            ("empty", Some(Geometry::LineString(vec![]))),
            ("null", None),
        ]);
        src.schema.add_field(crate::FieldDef::new("is_valid", crate::FieldType::Text));
        src.schema.add_field(crate::FieldDef::new("valid_reason", crate::FieldType::Integer));
        src.features[0].attributes.extend([FieldValue::Text("keep".into()), FieldValue::Integer(42)]);
        // Leave features[1] short (len 1 < schema.len() 3) to verify Null padding before appending.

        let expected = crate::ops::topology::validity(&src);
        let actual = apply(&src, &GeometryOp::Validity).unwrap();
        assert_eq!(actual.geom_type, expected.geom_type);
        assert_eq!(
            actual.schema.fields().iter().map(|f| (&f.name, f.field_type)).collect::<Vec<_>>(),
            expected.schema.fields().iter().map(|f| (&f.name, f.field_type)).collect::<Vec<_>>()
        );
        assert_eq!(actual.features.len(), expected.features.len());
        for (a, b) in actual.features.iter().zip(&expected.features) {
            assert_eq!((a.fid, &a.geometry, &a.attributes), (b.fid, &b.geometry, &b.attributes));
        }

        // Null geometry in apply_feature still appends [Null, Null].
        let null_feat = Feature { fid: 11, geometry: None, attributes: vec![FieldValue::Text("a".into())] };
        let out_null = GeometryOp::Validity.apply_feature(null_feat, Some(GeometryType::Polygon)).unwrap().unwrap();
        assert_eq!(out_null.attributes, vec![FieldValue::Text("a".into()), FieldValue::Null, FieldValue::Null]);

        // apply_geometry rejects Validity rather than silently returning the geometry unchanged.
        assert!(matches!(GeometryOp::Validity.apply_geometry(Geometry::point(0., 0.), None), Err(Error::Unsupported(_))));
    }

    #[test]
    fn singlepart_and_vertices_stream_sequential_fids_across_chunks() {
        let mut src = layer(&[
            (
                "poly",
                Some(Geometry::MultiPolygon(vec![
                    (Ring(vec![Coord::xy(0., 0.), Coord::xy(1., 0.), Coord::xy(1., 1.), Coord::xy(0., 1.), Coord::xy(0., 0.)]), vec![]),
                    (Ring(vec![Coord::xy(2., 0.), Coord::xy(3., 0.), Coord::xy(3., 1.), Coord::xy(2., 1.)]), vec![]),
                ])),
            ),
            ("null", None),
            ("empty_mp", Some(Geometry::MultiPoint(vec![]))),
            ("pt", Some(Geometry::Point(Coord::xyz(4., 5., 6.)))),
        ]);
        src.geom_type = Some(GeometryType::MultiPolygon);
        src.schema.add_field(crate::FieldDef::new("source_fid", crate::FieldType::Integer));
        src.features[0].attributes.push(FieldValue::Integer(10));
        src.features[1].attributes.push(FieldValue::Integer(20));
        src.features[2].attributes.push(FieldValue::Integer(30));
        src.features[3].attributes.push(FieldValue::Integer(40));

        for op in [GeometryOp::Singlepart, GeometryOp::Vertices] {
            let expected = apply(&src, &op).unwrap();
            let mut tr = crate::ops::vector_filter::Translator::new(
                &src,
                &crate::ops::vector_filter::VectorTranslateOptions { geometry_op: Some(op.clone()), ..Default::default() },
            )
            .unwrap();
            let mut c1 = crate::ops::geometry::header(&src, src.geom_type);
            c1.features = src.features[..2].to_vec();
            let mut c2 = crate::ops::geometry::header(&src, src.geom_type);
            c2.features = src.features[2..].to_vec();
            let out1 = tr.apply(c1).unwrap();
            let out2 = tr.apply(c2).unwrap();
            let combined: Vec<_> = out1.features.into_iter().chain(out2.features).collect();
            assert_eq!(
                tr.schema().schema.fields().iter().map(|f| (&f.name, f.field_type)).collect::<Vec<_>>(),
                expected.schema.fields().iter().map(|f| (&f.name, f.field_type)).collect::<Vec<_>>()
            );
            assert_eq!(combined.len(), expected.features.len());
            for (a, b) in combined.iter().zip(&expected.features) {
                assert_eq!((a.fid, &a.geometry, &a.attributes), (b.fid, &b.geometry, &b.attributes));
            }
            assert!(matches!(op.apply_geometry(Geometry::point(0., 0.), None), Err(Error::Unsupported(_))));
            assert!(matches!(
                op.apply_feature(Feature { fid: 1, geometry: Some(Geometry::point(0., 0.)), attributes: vec![] }, None),
                Err(Error::Unsupported(_))
            ));
        }

        // Direct `Translator` with `Singlepart` on `MultiCurve` declares an unspecified
        // geometry type (`None`) rather than `MultiCurve`, while expanding curve parts.
        let mut mc = Layer::new("curves");
        mc.geom_type = Some(GeometryType::MultiCurve);
        mc.push(Feature {
            fid: 1,
            geometry: Some(Geometry::MultiCurve(vec![crate::vector::Curve::CircularString(vec![
                Coord::xy(0., 0.),
                Coord::xy(1., 1.),
                Coord::xy(2., 0.),
            ])])),
            attributes: vec![],
        });
        let mut tr = crate::ops::vector_filter::Translator::new(
            &mc,
            &crate::ops::vector_filter::VectorTranslateOptions { geometry_op: Some(GeometryOp::Singlepart), ..Default::default() },
        )
        .unwrap();
        assert_eq!(tr.schema().geom_type, None);
        let out = tr.apply(mc).unwrap();
        assert_eq!(out.geom_type, None);
        assert_eq!(out.features.len(), 1);
        assert_eq!(out.features[0].geometry.as_ref().map(Geometry::geom_type), Some(GeometryType::CircularString));
    }

    /// One feature at a time, in chunks of any size and as a whole layer, the result is that of
    /// `topology::clean`, with the features of which nothing is left.
    #[cfg(feature = "vector-ops")]
    #[test]
    fn clean_matches_topology_in_chunks_of_any_size() {
        let line = |cs: &[(f64, f64)]| Geometry::LineString(cs.iter().map(|&(x, y)| Coord::xy(x, y)).collect());
        let ring = |cs: &[(f64, f64)]| Ring(cs.iter().map(|&(x, y)| Coord::xy(x, y)).collect());
        let polygon = |cs: &[(f64, f64)]| Geometry::Polygon { exterior: ring(cs), interiors: vec![] };
        let src = layer(&[
            ("duplicates", Some(line(&[(0., 0.), (0., 0.), (1.04, 1.), (1., 1.), (2., 0.)]))),
            ("collapsed", Some(line(&[(5., 5.), (5.01, 5.01)]))),
            ("null", None),
            ("bowtie", Some(polygon(&[(0., 0.), (2., 2.), (0., 2.), (2., 0.), (0., 0.)]))),
            ("open ring", Some(polygon(&[(0., 0.), (2., 0.), (2., 2.)]))),
            ("empty", Some(line(&[]))),
            (
                "collection",
                Some(Geometry::GeometryCollection(vec![line(&[(1., 1.), (1., 1.)]), Geometry::Point(Coord::xyz(1.23, 4.56, 7.))])),
            ),
        ]);
        let content = |l: &Layer| l.features.iter().map(|f| (f.fid, f.geometry.clone(), f.attributes.clone())).collect::<Vec<_>>();
        for snap_grid in [0.0, 0.1] {
            let expected = crate::ops::topology::clean(&src, &crate::ops::topology::CleanOptions { snap_grid }).unwrap();
            assert_eq!(expected.features.len(), src.features.len());
            assert_eq!(expected.features[1].geometry.is_none(), snap_grid > 0.0);
            let op = GeometryOp::Clean { snap_grid };
            let whole = apply(&src, &op).unwrap();
            assert_eq!((whole.geom_type, content(&whole)), (expected.geom_type, content(&expected)));
            for size in 1..=src.features.len() {
                let options = crate::ops::vector_filter::VectorTranslateOptions { geometry_op: Some(op.clone()), ..Default::default() };
                let mut translator = crate::ops::vector_filter::Translator::new(&src, &options).unwrap();
                let mut out = src.clone();
                out.features.clear();
                for features in src.features.chunks(size) {
                    let mut chunk = src.clone();
                    chunk.features = features.to_vec();
                    out.features.extend(translator.apply(chunk).unwrap().features);
                }
                assert_eq!(content(&out), content(&expected), "chunks of {size}, grid {snap_grid}");
            }
        }
        let bad = layer(&[("nan", Some(Geometry::point(f64::NAN, 0.)))]);
        let whole = crate::ops::topology::clean(&bad, &Default::default()).unwrap_err().to_string();
        assert_eq!(apply(&bad, &GeometryOp::Clean { snap_grid: 0.0 }).unwrap_err().to_string(), whole);
        for snap_grid in [-1.0, f64::NAN, f64::INFINITY] {
            let op = GeometryOp::Clean { snap_grid };
            assert!(matches!(apply(&src, &op), Err(Error::InvalidArgument(_))));
            assert!(matches!(op.apply_geometry(Geometry::point(1., 2.), None), Err(Error::InvalidArgument(_))));
            assert!(matches!(op.apply_feature(src.features[0].clone(), None), Err(Error::InvalidArgument(_))));
        }
    }

    #[cfg(not(feature = "vector-ops"))]
    #[test]
    fn disabled_vector_ops_geometry_ops_report_the_feature() {
        let l = layer(&[("p", Some(Geometry::LineString(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 0.0)])))]);
        for op in [
            GeometryOp::Simplify { tolerance: 0.1 },
            GeometryOp::ConvexHull,
            GeometryOp::ConcaveHull(ConcaveHullOptions { ratio: 0.5, allow_holes: false, tight: false }),
            GeometryOp::MakeValid,
            GeometryOp::Clean { snap_grid: 0.0 },
            GeometryOp::Buffer { distance: 1.0, quadrant_segments: 8 },
            GeometryOp::Validity,
        ] {
            let err = apply(&l, &op).unwrap_err();
            assert!(err.to_string().contains("built without the `vector-ops` feature"), "{op:?}: {err}");
            let filter_err = crate::ops::vector_filter::translate(
                std::slice::from_ref(&l),
                &crate::ops::vector_filter::VectorTranslateOptions { geometry_op: Some(op.clone()), ..Default::default() },
            )
            .unwrap_err();
            assert!(filter_err.to_string().contains("built without the `vector-ops` feature"), "{op:?}: {filter_err}");
        }
        // Douglas-Peucker, segmentize, centroid, singlepart and vertices still work without `vector-ops`.
        assert!(apply(&l, &GeometryOp::SimplifyDouglasPeucker { tolerance: 0.1, collapse: Default::default() }).is_ok());
        assert!(apply(&l, &GeometryOp::Segmentize { max_length: 0.5 }).is_ok());
        assert!(apply(&l, &GeometryOp::Centroid).is_ok());
        assert!(apply(&l, &GeometryOp::Singlepart).is_ok());
        assert!(apply(&l, &GeometryOp::Vertices).is_ok());
    }
}
