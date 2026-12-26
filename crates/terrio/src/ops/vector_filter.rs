// Written to match the behavior of:
//   GDAL v3.13.3:
//     apps/ogr2ogr_lib.cpp
// No code is translated from these sources.

//! Vector conversion options, the equivalent of `ogr2ogr`'s: attribute and spatial filters, field
//! selection, a feature limit, geometry type conversion, exploding collections, CRS assignment and
//! reprojection, simple SQL, and appending to or overwriting existing outputs.

use crate::crs::{SpatialRef, Transformer};
use crate::formats::VectorDriver;
use crate::ops::sql::{Expression, Select, field_index};
use crate::vector::{Coord, Feature, FieldValue, Geometry, GeometryType, Layer, Ring};
use crate::{Error, Result, VectorWriteOptions};
use std::borrow::Cow;

/// Select named layers without silently dropping requests for missing names.
/// Retains source order and moves the layers instead of cloning their features.
pub fn select_layers(layers: Vec<Layer>, names: &[String]) -> Result<Vec<Layer>> {
    let available: Vec<&str> = layers.iter().map(|l| l.name.as_str()).collect();
    let selected = crate::dataset::layer_selection(names, &available, None, false)?;
    Ok(layers.into_iter().zip(selected).filter_map(|(layer, keep)| keep.then_some(layer)).collect())
}

/// Whether a geometry's bounding box intersects a rectangle `(min_x, min_y, max_x, max_y)`, boundary
/// included. The corners may be in any order.
pub(crate) fn bbox_intersects(g: &Geometry, rect: (f64, f64, f64, f64)) -> bool {
    let (x0, y0, x1, y1) = crate::drivers::vector::corners_extent(rect);
    g.bbox().is_some_and(|b| b.min_x <= x1 && b.max_x >= x0 && b.min_y <= y1 && b.max_y >= y0)
}

/// Opens selected operation inputs and resolves their styles. Readers validate against the
/// complete source inventory, including the file-stem alias for a single layer.
pub fn open_layers(path: &str, options: &crate::VectorOpenOptions) -> Result<Vec<Layer>> {
    let mut ds = crate::open_vector(path, options)?;
    ds.resolve_styles();
    Ok(ds.layers)
}

/// What to do with a layer's geometries, as `ogr2ogr -nlt` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeometryConversion {
    /// Turn single-part geometries into their multi-part form (`PROMOTE_TO_MULTI`).
    PromoteToMulti,
    /// Leave the geometries as they are (`CONVERT_TO_LINEAR`, `CONVERT_TO_CURVE`: terrio has no
    /// curves, so there is nothing to convert).
    Keep,
    /// Leave the geometries, and declare the layer as holding any type (`GEOMETRY`).
    Any,
    /// Force every geometry to this type where it can be (`POINT`, `MULTIPOLYGON`...).
    To(GeometryType),
    /// Drop the geometries (`NONE`): the layer has no geometry, and no CRS, which in OGR belongs
    /// to a geometry field. A GeoParquet reader then leaves the geometry column unread (see
    /// [`VectorTranslateOptions::reads_geometry`]).
    NoGeometry,
}

impl GeometryConversion {
    /// Parses an `-nlt` value such as `PROMOTE_TO_MULTI`, `MULTIPOLYGON`, `POINT25D` (heights
    /// and measures suffixes are accepted and ignored) or `NONE`.
    pub fn parse(s: &str) -> Result<Self> {
        let up = s.trim().to_ascii_uppercase();
        let base =
            up.strip_suffix("25D").or_else(|| up.strip_suffix("ZM")).or_else(|| up.strip_suffix('Z')).or_else(|| up.strip_suffix('M'));
        let base = base.map(str::trim_end).unwrap_or(&up);
        Ok(match base {
            "PROMOTE_TO_MULTI" => Self::PromoteToMulti,
            "CONVERT_TO_LINEAR" | "CONVERT_TO_CURVE" => Self::Keep,
            "GEOMETRY" => Self::Any,
            "NONE" => Self::NoGeometry,
            "POINT" => Self::To(GeometryType::Point),
            "LINESTRING" => Self::To(GeometryType::LineString),
            "POLYGON" => Self::To(GeometryType::Polygon),
            "MULTIPOINT" => Self::To(GeometryType::MultiPoint),
            "MULTILINESTRING" => Self::To(GeometryType::MultiLineString),
            "MULTIPOLYGON" => Self::To(GeometryType::MultiPolygon),
            "GEOMETRYCOLLECTION" => Self::To(GeometryType::GeometryCollection),
            _ => return Err(Error::InvalidArgument(format!("unknown geometry type '{s}'"))),
        })
    }
}

/// Options for [`translate`], named after `ogr2ogr`'s.
#[derive(Debug, Clone, Default)]
pub struct VectorTranslateOptions {
    /// `-where`: keep the features matching this OGR SQL expression.
    pub where_clause: Option<String>,
    /// `-sql`: a `SELECT ... FROM layer [WHERE ...] [ORDER BY ...] [LIMIT n]` statement. Its
    /// result replaces the input layers.
    pub sql: Option<String>,
    /// `-spat`: keep the features intersecting this rectangle `(min_x, min_y, max_x, max_y)`.
    pub spatial_filter: Option<(f64, f64, f64, f64)>,
    /// `-spat_srs`: the CRS of the spatial filter. By default, that of the layer.
    pub spatial_filter_srs: Option<SpatialRef>,
    /// `-select`: keep only these fields, in this order (names match case-insensitively).
    pub select: Option<Vec<String>>,
    /// `-limit`: keep at most this many features per layer.
    pub limit: Option<usize>,
    /// `-nln`: the output layer name.
    pub layer_name: Option<String>,
    /// `-nlt`: geometry type conversion.
    pub geometry_type: Option<GeometryConversion>,
    /// `-explodecollections`: write each part of multi-part geometries as its own feature.
    pub explode_collections: bool,
    /// Clip the features to this region, after exploding collections and before the geometry
    /// operation: those outside are left out, and the parts of one keep its `fid` and attributes
    /// (see [`crate::ops::vector_clip::clip`]).
    #[cfg(feature = "vector-ops")]
    pub clip: Option<Box<crate::ops::vector_clip::ClipRegion>>,
    /// Join the features to those of another layer by location, after exploding collections and
    /// clipping, and before the geometry operation: a feature is written for each match, with the
    /// fields of both (see [`crate::ops::spatial_join::spatial_join`]).
    #[cfg(feature = "vector-ops")]
    pub join: Option<crate::ops::spatial_join::SpatialJoin>,
    /// A per-feature geometry operation, applied after exploding collections and before the
    /// geometry type conversion and reprojection: `-simplify` and `-segmentize`, or any
    /// [`crate::ops::vector_geom::GeometryOp`]. A simplification that fails leaves the geometry
    /// unchanged, as `ogr2ogr -simplify` does; other operations' errors fail the translation.
    pub geometry_op: Option<crate::ops::vector_geom::GeometryOp>,
    /// Propagate simplification failures instead of preserving the original geometry.
    /// Standalone geometry commands set this; ogr2ogr-compatible conversion leaves it false.
    pub strict_geometry_op: bool,
    /// `-s_srs`: the CRS of the input, overriding what the layer declares.
    pub src_srs: Option<SpatialRef>,
    /// `-t_srs`: reproject into this CRS.
    pub dst_srs: Option<SpatialRef>,
    /// `-a_srs`: assign this CRS to the output, without reprojecting.
    pub assign_srs: Option<SpatialRef>,
    /// Coordinate operation selection, including ALLOW_BALLPARK and ONLY_BEST.
    pub transform_options: crate::crs::TransformOptions,
}

impl VectorTranslateOptions {
    /// Refuses an input of several `layers` for what takes one.
    pub(crate) fn check_layers(&self, layers: usize) -> Result<()> {
        #[cfg(feature = "vector-ops")]
        if self.join.is_some() && layers > 1 {
            return Err(Error::InvalidArgument(format!("a spatial join takes one input layer, not {layers} layers: choose one")));
        }
        if self.layer_name.is_some() && layers > 1 {
            return Err(Error::InvalidArgument("a new layer name needs a single input layer: choose one".into()));
        }
        Ok(())
    }

    /// Whether translating needs the geometries the reader decodes: `false` when `-nlt NONE`
    /// drops them and no option uses them first (a spatial filter, exploding collections, a clip,
    /// a geometry operation, a `-sql` statement). A GeoParquet reader then fetches no geometry
    /// column chunk. A standalone `-where` clause cannot test the geometry (it refuses
    /// `geometry` unless a field has that name), so one that names `geometry` or does not parse
    /// keeps the geometry read only as a conservative guard.
    pub fn reads_geometry(&self) -> bool {
        #[cfg(feature = "vector-ops")]
        if self.clip.is_some() || self.join.is_some() {
            return true;
        }
        self.geometry_type != Some(GeometryConversion::NoGeometry)
            || self.spatial_filter.is_some()
            || self.explode_collections
            || self.geometry_op.is_some()
            || self.sql.is_some()
            || self.where_clause.as_deref().is_some_and(|w| match crate::ops::sql::Expression::parse(w) {
                Ok(e) => e.fields().iter().any(|f| f.eq_ignore_ascii_case("geometry")),
                Err(_) => true,
            })
    }

    /// Whether a translated feature keeps the `fid` and the attributes of the one it comes from: not
    /// with an operation that renumbers the features or adds fields to them, or `-sql`.
    #[cfg(feature = "parquet")]
    pub(crate) fn keeps_rows(&self) -> bool {
        use crate::ops::vector_geom::GeometryOp as O;
        self.sql.is_none()
            && match self.geometry_op {
                Some(O::Singlepart | O::Vertices | O::Validity) => false,
                None
                | Some(
                    O::Simplify { .. }
                    | O::SimplifyDouglasPeucker { .. }
                    | O::Segmentize { .. }
                    | O::ConvexHull
                    | O::ConcaveHull(_)
                    | O::SwapXy
                    | O::SetGeomType(_)
                    | O::Centroid
                    | O::MakeValid
                    | O::Clean { .. }
                    | O::Buffer { .. },
                ) => true,
            }
    }

    /// The `-spat` rectangle for readers of `input` that use it to skip features (GeoPackage's
    /// R-tree, GeoParquet's bounding boxes, a remote shapefile's `.qix`, the BBOX of OAPIF and
    /// WFS requests): when it is in
    /// the layer's CRS (no `-spat_srs` or `-s_srs`) and applies to the layers as read (no
    /// `-sql`). [`translate`] still filters the features by their geometries. For a join that leaves
    /// out the features without a match, the box of the features joined (not with a limit, which counts
    /// the features without a match).
    pub fn read_filter(&self, input: &str) -> Option<(f64, f64, f64, f64)> {
        use crate::formats::VectorDriver;
        // A shapefile at a URL is read by range requests, with its `.qix` (see
        // [`crate::drivers::vector::shapefile_remote`]); a local one is read whole, as before.
        #[cfg(remote)]
        let remote_shapefile = crate::drivers::vector::shapefile_remote::is_remote_shapefile(input);
        #[cfg(not(remote))]
        let remote_shapefile = false;
        let boxes = matches!(VectorDriver::for_extension(input), Some(VectorDriver::Parquet | VectorDriver::GPKG));
        let indexed = boxes
            || remote_shapefile
            || crate::drivers::vector::oapif::service_target(input).is_some()
            || crate::drivers::vector::wfs::is_service(input);
        let plain = self.spatial_filter_srs.is_none() && self.src_srs.is_none() && self.sql.is_none();
        #[cfg(feature = "vector-ops")]
        let near = self.join.as_ref().filter(|j| boxes && self.limit.is_none() && j.is_inner()).and_then(|j| j.bounds());
        #[cfg(not(feature = "vector-ops"))]
        let near = None;
        self.spatial_filter.or(near).filter(|_| indexed && plain)
    }
}

/// Applies the options to the layers, in `ogr2ogr`'s order: filters, limit, field selection,
/// collection explosion, geometry type conversion, reprojection, CRS assignment and renaming.
pub fn translate(layers: &[Layer], options: &VectorTranslateOptions) -> Result<Vec<Layer>> {
    let selected: Vec<Layer>;
    let (inputs, sql_limit): (&[Layer], Option<usize>) = match &options.sql {
        Some(sql) => {
            let (layer, limit) = run_select(layers, &Select::parse(sql)?, None)?;
            selected = vec![layer];
            (&selected, limit)
        }
        None => (layers, None),
    };
    options.check_layers(inputs.len())?;
    inputs.iter().map(|l| translate_layer(l, l.features.iter().map(Cow::Borrowed), options, sql_limit)).collect()
}

/// [`translate`], consuming the layers: features are moved to the output rather than copied.
pub fn translate_owned(layers: Vec<Layer>, options: &VectorTranslateOptions) -> Result<Vec<Layer>> {
    if options.sql.is_some() {
        return translate(&layers, options);
    }
    options.check_layers(layers.len())?;
    layers
        .into_iter()
        .map(|mut l| {
            let features = std::mem::take(&mut l.features);
            translate_layer(&l, features.into_iter().map(Cow::Owned), options, None)
        })
        .collect()
}

/// Translates a layer whose features are `features` (the layer's own, borrowed or taken out of
/// it).
fn translate_layer<'a>(
    layer: &Layer,
    features: impl Iterator<Item = Cow<'a, Feature>>,
    o: &VectorTranslateOptions,
    sql_limit: Option<usize>,
) -> Result<Layer> {
    let mut t = Translator::with_limit(layer, o, sql_limit)?;
    let mut out = t.apply_iter(features)?;
    // Matches `ops::geometry::singleparts`; `stream::convert` falls back here for `MultiCurve`.
    if o.geometry_op == Some(crate::ops::vector_geom::GeometryOp::Singlepart)
        && o.geometry_type.is_none()
        && layer.geom_type == Some(GeometryType::MultiCurve)
    {
        out.geom_type = super::geometry::infer_multicurve_singlepart_type(&out.features);
    }
    Ok(out)
}

/// [`translate`] applied to a layer chunk by chunk, for layers read and written as streams: the
/// filters, the field selection, geometry conversions and reprojection apply to each chunk, and
/// the limit counts the features of all the chunks. `--sql` needs the whole layer.
pub struct Translator {
    src: Layer,
    options: VectorTranslateOptions,
    filter: Option<crate::ops::sql::BoundExpression>,
    spatial: Option<SpatialFilter>,
    limit: Option<usize>,
    taken: usize,
    next_fid: u64,
    /// The number of the next feature joined, which the geometry operation may number again. `None` when
    /// they have that of the row they come from (see [`Self::keep_rows`]).
    #[cfg(feature = "vector-ops")]
    next_joined: Option<u64>,
    /// Whether the features joined have the row of their values (see [`Self::take_joined_columns`]).
    #[cfg(feature = "vector-ops")]
    joined_by_row: bool,
    mapping: Option<Vec<usize>>,
    #[cfg(feature = "vector-ops")]
    clip: Option<crate::ops::vector_clip::Mask>,
    schema: Layer,
}

impl Translator {
    /// A translator for the features of `layer` (its fields and CRS; its features are not read).
    pub fn new(layer: &Layer, options: &VectorTranslateOptions) -> Result<Self> {
        if options.sql.is_some() {
            return Err(Error::Unsupported("an SQL statement needs the whole layer: it cannot be applied to a stream".into()));
        }
        Self::with_limit(layer, options, None)
    }

    fn with_limit(layer: &Layer, o: &VectorTranslateOptions, sql_limit: Option<usize>) -> Result<Self> {
        #[cfg(not(feature = "vector-ops"))]
        if let Some(op) = &o.geometry_op
            && matches!(
                op,
                crate::ops::vector_geom::GeometryOp::Simplify { .. }
                    | crate::ops::vector_geom::GeometryOp::ConvexHull
                    | crate::ops::vector_geom::GeometryOp::ConcaveHull(_)
                    | crate::ops::vector_geom::GeometryOp::MakeValid
                    | crate::ops::vector_geom::GeometryOp::Clean { .. }
                    | crate::ops::vector_geom::GeometryOp::Buffer { .. }
                    | crate::ops::vector_geom::GeometryOp::Validity
            )
        {
            return Err(Error::disabled("vector-ops"));
        }
        let mut src_srs = SpatialRef::from_layer(layer);
        if let Some(s) = &o.src_srs {
            src_srs = s.clone();
        }
        let filter = o.where_clause.as_deref().map(|w| Expression::parse(w)?.bind(&layer.schema)).transpose()?;
        let spatial = match o.spatial_filter {
            Some(rect) => Some(SpatialFilter::new(rect, o.spatial_filter_srs.as_ref(), &src_srs)?),
            None => None,
        };
        let limit = match (o.limit, sql_limit) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let mapping: Option<Vec<usize>> = match &o.select {
            Some(names) => {
                let mut idx = Vec::new();
                for n in names.iter().map(|n| n.trim()).filter(|n| !n.is_empty()) {
                    let i = field_index(&layer.schema, n)
                        .ok_or_else(|| Error::InvalidArgument(format!("field '{n}' not found in layer '{}'", layer.name)))?;
                    if !idx.contains(&i) {
                        idx.push(i);
                    }
                }
                Some(idx)
            }
            None => None,
        };
        let mut src = Layer::new(layer.name.clone());
        src.geom_type = layer.geom_type;
        src.crs = layer.crs.clone();
        match &mapping {
            Some(idx) => idx.iter().for_each(|&i| src.schema.add_field(layer.schema.fields()[i].clone())),
            None => src.schema = layer.schema.clone(),
        }
        if let Some(op) = &o.geometry_op {
            op.validate()?;
        }
        #[cfg(feature = "vector-ops")]
        let clip = match &o.clip {
            Some(region) => {
                let mut layer = crate::ops::geometry::header(&src, src.geom_type);
                src_srs.apply_to_layer(&mut layer);
                Some(crate::ops::vector_clip::region_mask(&layer, region)?)
            }
            None => None,
        };
        #[cfg(feature = "vector-ops")]
        if let Some(join) = &o.join {
            join.check_crs(&src_srs)?;
        }
        let mut t = Self {
            src,
            options: o.clone(),
            filter,
            spatial,
            limit,
            taken: 0,
            next_fid: 1,
            #[cfg(feature = "vector-ops")]
            next_joined: Some(1),
            #[cfg(feature = "vector-ops")]
            joined_by_row: false,
            mapping,
            #[cfg(feature = "vector-ops")]
            clip,
            schema: Layer::new(String::new()),
        };
        t.schema = t.finish(t.empty())?;
        Ok(t)
    }

    fn empty(&self) -> Layer {
        let mut out = Layer::new(self.src.name.clone());
        out.geom_type = self.src.geom_type;
        out.crs = self.src.crs.clone();
        out.schema = self.src.schema.clone();
        out
    }

    /// The output layer, without features: its name, fields, geometry type and CRS.
    pub fn schema(&self) -> &Layer {
        &self.schema
    }

    /// The fields joined, the last of the output.
    #[cfg(feature = "parquet")]
    pub(crate) fn joined_fields(&self) -> &[crate::vector::FieldDef] {
        let fields = self.schema.schema.fields();
        #[cfg(feature = "vector-ops")]
        if let Some(join) = &self.options.join {
            return &fields[fields.len() - join.width()..];
        }
        &fields[fields.len()..]
    }

    /// Leaves the features joined the number of the row they come from, by which the writer finds the
    /// columns kept.
    #[cfg(feature = "parquet")]
    pub(crate) fn keep_rows(&mut self) {
        #[cfg(feature = "vector-ops")]
        {
            self.next_joined = None;
        }
    }

    /// The columns of the fields joined, for a writer to take them instead of the features' values, when
    /// the join has them: the features then have only the number of their row there.
    #[cfg(feature = "parquet")]
    pub(crate) fn take_joined_columns(&mut self) -> Option<crate::drivers::vector::geoparquet_stored::StoredColumns> {
        #[cfg(feature = "vector-ops")]
        if let Some(columns) = self.options.join.as_ref().and_then(|j| j.columns()) {
            self.joined_by_row = true;
            return Some(columns.clone());
        }
        None
    }

    /// The input's field that gives each of the output's but those joined, in order, and the output's
    /// name. Not for the operations that add fields (see [`VectorTranslateOptions::keeps_rows`]).
    #[cfg(feature = "parquet")]
    pub(crate) fn source_fields(&self) -> Vec<(usize, String)> {
        let fields = self.schema.schema.fields();
        let fields = fields[..fields.len() - self.joined_fields().len()].iter().enumerate();
        fields.map(|(i, f)| (self.mapping.as_ref().map_or(i, |m| m[i]), f.name.clone())).collect()
    }

    /// Whether the limit has been reached: no further feature will be kept.
    pub fn is_done(&self) -> bool {
        self.limit.is_some_and(|n| self.taken >= n)
    }

    /// Translates a chunk of features (a layer with the input's fields).
    pub fn apply(&mut self, chunk: Layer) -> Result<Layer> {
        self.apply_iter(chunk.features.into_iter().map(Cow::Owned))
    }

    fn apply_iter<'a>(&mut self, features: impl Iterator<Item = Cow<'a, Feature>>) -> Result<Layer> {
        let mut out = self.empty();
        // The limit counts source features, as ogr2ogr does, even when exploding collections.
        for f in features {
            if self.is_done() {
                break;
            }
            if let Some(sf) = &self.spatial
                && !f.geometry.as_ref().is_some_and(|g| sf.intersects(g))
            {
                continue;
            }
            if let Some(e) = &self.filter
                && !e.matches(&f)
            {
                continue;
            }
            self.taken += 1;
            let f = f.into_owned();
            let attributes: Vec<FieldValue> = match &self.mapping {
                Some(idx) => idx.iter().map(|&i| f.attributes.get(i).cloned().unwrap_or(FieldValue::Null)).collect(),
                None => f.attributes,
            };
            match (f.geometry, self.options.explode_collections) {
                (Some(g), true) => {
                    for g in explode(&g) {
                        out.features.push(Feature { fid: f.fid, geometry: Some(g), attributes: attributes.clone() });
                    }
                }
                (g, _) => out.features.push(Feature { fid: f.fid, geometry: g, attributes }),
            }
        }
        self.finish(out)
    }

    /// The geometry conversion, reprojection, CRS assignment and renaming of a chunk.
    fn finish(&mut self, mut out: Layer) -> Result<Layer> {
        let o = &self.options;
        #[cfg(feature = "vector-ops")]
        if let Some(mask) = &self.clip {
            if o.explode_collections {
                out.geom_type = out.geom_type.map(GeometryType::to_single);
            }
            out.features = crate::ops::vector_clip::clip_features(&out.features, out.geom_type, mask)?;
            // The mask strokes curves, so the parts are straight.
            out.geom_type = out.geom_type.map(GeometryType::to_linear);
        }
        #[cfg(feature = "vector-ops")]
        if let Some(join) = &o.join {
            let width = out.schema.len();
            join.extend_schema(&mut out);
            out.features = join.apply(&out.features, width, self.next_joined.as_mut(), self.joined_by_row)?;
        }
        if let Some(op) = &o.geometry_op {
            let base_fields = out.schema.len();
            op.extend_schema(&mut out)?;
            let layer_type = out.geom_type;
            let features = std::mem::take(&mut out.features);
            out.features = op.apply_chunk(features, base_fields, &mut self.next_fid, layer_type, o.strict_geometry_op)?;
            out.geom_type = op.layer_type(layer_type);
        }
        if let Some(conv) = o.geometry_type {
            for f in &mut out.features {
                // `NONE` drops the geometries; the other conversions convert them.
                f.geometry =
                    if conv == GeometryConversion::NoGeometry { None } else { f.geometry.take().map(|g| convert_geometry(g, conv)) };
            }
            out.geom_type = match conv {
                GeometryConversion::To(t) => Some(t),
                GeometryConversion::Any => None,
                GeometryConversion::Keep => out.geom_type,
                GeometryConversion::PromoteToMulti => out.geom_type.map(GeometryType::to_multi),
                GeometryConversion::NoGeometry => None,
            };
        } else if o.explode_collections {
            out.geom_type = out.geom_type.map(GeometryType::to_single);
        }
        if let Some(s) = &o.src_srs {
            s.apply_to_layer(&mut out);
        }
        // Without geometries there is nothing to reproject, and a layer without a CRS succeeds
        // (as `ogr2ogr -t_srs ... -nlt NONE` does, checked with GDAL 3.13.3).
        if let Some(dst) = o.dst_srs.as_ref().filter(|_| o.geometry_type != Some(GeometryConversion::NoGeometry)) {
            out = crate::vector::reproject_layer_with_options(out, dst, &o.transform_options)?;
        }
        if let Some(a) = &o.assign_srs {
            a.apply_to_layer(&mut out);
        }
        if o.geometry_type == Some(GeometryConversion::NoGeometry) {
            out.crs = None;
        }
        if let Some(name) = &o.layer_name {
            out.name = name.clone();
        }
        out.extent = None;
        Ok(out)
    }
}

/// Runs a `SELECT` on the layer it names. Returns the result and its `LIMIT`.
/// `copy_limit` caps ordered feature references before cloning; translate leaves this unset
/// so its filters run before the returned SQL limit is applied.
pub(crate) fn run_select(layers: &[Layer], s: &Select, copy_limit: Option<usize>) -> Result<(Layer, Option<usize>)> {
    crate::ops::sql::select_query(layers, s, copy_limit)
}

/// A spatial filter: a polygon (a rectangle, or a rectangle transformed into the layer's CRS).
/// Features match when their geometry intersects it, boundary included, like GDAL's filter.
pub struct SpatialFilter {
    ring: Vec<(f64, f64)>,
    bbox: (f64, f64, f64, f64),
}

impl SpatialFilter {
    /// A filter on the rectangle `(min_x, min_y, max_x, max_y)` given in `rect_srs` (or, when
    /// `None`, the layer's CRS), for a layer in `layer_srs`. As `ogr2ogr` does, a rectangle in
    /// another CRS is densified every 10 km before being transformed.
    pub fn new(rect: (f64, f64, f64, f64), rect_srs: Option<&SpatialRef>, layer_srs: &SpatialRef) -> Result<Self> {
        let mut ring = Self::rect(rect).ring;
        if let Some(srs) = rect_srs
            && !layer_srs.is_unknown()
            && !srs.same_as(layer_srs)
        {
            // GDAL densifies to 10 km segments, in degrees on geographic CRSs (6378137 m axis).
            let step = if srs.is_angular() { 10_000.0 / (6_378_137.0 * std::f64::consts::PI / 180.0) } else { 10_000.0 };
            let t = Transformer::new(srs, layer_srs)?;
            let mut dense = Vec::new();
            for w in ring.windows(2) {
                let (a, b) = (w[0], w[1]);
                let n = ((b.0 - a.0).hypot(b.1 - a.1) / step).ceil().max(1.0) as usize;
                for k in 0..n {
                    let f = k as f64 / n as f64;
                    dense.push((a.0 + (b.0 - a.0) * f, a.1 + (b.1 - a.1) * f));
                }
            }
            dense.push(ring[0]);
            ring = dense.into_iter().map(|(x, y)| t.transform(x, y)).collect::<Result<_>>()?;
        }
        let bbox = ring.iter().fold((f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY), |b, &(x, y)| {
            (b.0.min(x), b.1.min(y), b.2.max(x), b.3.max(y))
        });
        Ok(Self { ring, bbox })
    }

    /// A filter on the rectangle `(min_x, min_y, max_x, max_y)`, in the layer's CRS, as
    /// [`Self::new`] makes it without a rectangle CRS, and without the CRS engine. An inverted
    /// rectangle is taken by its corners' extent.
    pub fn rect(rect: (f64, f64, f64, f64)) -> Self {
        let (x0, y0, x1, y1) = rect;
        let ring = vec![(x0, y0), (x0, y1), (x1, y1), (x1, y0), (x0, y0)];
        Self { ring, bbox: (x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)) }
    }

    /// Whether the geometry intersects the filter.
    pub fn intersects(&self, g: &Geometry) -> bool {
        let Some(b) = g.bbox() else { return false };
        if b.max_x < self.bbox.0 || b.min_x > self.bbox.2 || b.max_y < self.bbox.1 || b.min_y > self.bbox.3 {
            return false;
        }
        if g.is_curved() {
            return self.intersects(&g.to_linear());
        }
        match g {
            Geometry::Point(c) => self.contains(c.x, c.y),
            Geometry::MultiPoint(cs) => cs.iter().any(|c| self.contains(c.x, c.y)),
            Geometry::LineString(cs) => self.path_intersects(cs),
            Geometry::MultiLineString(ls) => ls.iter().any(|l| self.path_intersects(l)),
            Geometry::Polygon { exterior, interiors } => self.polygon_intersects(exterior, interiors),
            Geometry::MultiPolygon(ps) => ps.iter().any(|(e, h)| self.polygon_intersects(e, h)),
            Geometry::GeometryCollection(gs) => gs.iter().any(|g| self.intersects(g)),
            Geometry::CircularString(_)
            | Geometry::CompoundCurve(_)
            | Geometry::CurvePolygon { .. }
            | Geometry::MultiCurve(_)
            | Geometry::MultiSurface(_) => unreachable!("linearized above"),
        }
    }

    fn contains(&self, x: f64, y: f64) -> bool {
        point_in_ring(x, y, &self.ring) != Inside::Out
    }

    fn path_intersects(&self, cs: &[Coord]) -> bool {
        if cs.iter().any(|c| self.contains(c.x, c.y)) {
            return true;
        }
        cs.windows(2).any(|s| self.ring.windows(2).any(|e| segments_intersect((s[0].x, s[0].y), (s[1].x, s[1].y), e[0], e[1])))
    }

    fn ring_intersects(&self, r: &Ring) -> bool {
        // Drivers may drop the closing point of rings.
        match (r.0.first(), r.0.last()) {
            (Some(a), Some(b)) if a.x != b.x || a.y != b.y => self.path_intersects(&[b.clone(), a.clone()]) || self.path_intersects(&r.0),
            _ => self.path_intersects(&r.0),
        }
    }

    fn polygon_intersects(&self, exterior: &Ring, interiors: &[Ring]) -> bool {
        if self.ring_intersects(exterior) || interiors.iter().any(|r| self.ring_intersects(r)) {
            return true;
        }
        // No boundary crossing: the filter is inside the polygon, or outside it (or in a hole).
        let (x, y) = self.ring[0];
        let in_ring = |r: &Ring| point_in_ring(x, y, &r.0.iter().map(|c| (c.x, c.y)).collect::<Vec<_>>()) != Inside::Out;
        in_ring(exterior) && !interiors.iter().any(in_ring)
    }
}

#[derive(PartialEq)]
enum Inside {
    In,
    Boundary,
    Out,
}

/// Point in a closed ring, by crossing count, with points on the boundary reported as such.
fn point_in_ring(x: f64, y: f64, ring: &[(f64, f64)]) -> Inside {
    let n = ring.len();
    if n < 3 {
        return Inside::Out;
    }
    let mut inside = false;
    for i in 0..n {
        let (a, b) = (ring[i], ring[(i + 1) % n]);
        let o = orientation(a, b, (x, y));
        if o == 0.0 && x >= a.0.min(b.0) && x <= a.0.max(b.0) && y >= a.1.min(b.1) && y <= a.1.max(b.1) {
            return Inside::Boundary;
        }
        // Horizontal ray to +infinity crosses edge (a, b) iff (x, y) lies strictly to its left,
        // i.e. orientation(a, b, (x, y)) > 0 for an upward edge (b.y > a.y) and < 0 for downward.
        if (a.1 > y) != (b.1 > y) && ((b.1 > a.1 && o > 0.0) || (a.1 > b.1 && o < 0.0)) {
            inside = !inside;
        }
    }
    if inside { Inside::In } else { Inside::Out }
}

/// Splits a finite nonzero `f64` into `(mantissa, exponent)` with `1.0 <= mantissa.abs() < 2.0`
/// and `v == mantissa * 2^exponent`.
fn split_f64(v: f64) -> (f64, i32) {
    let bits = v.to_bits();
    let sign = bits & (1u64 << 63);
    let exp = ((bits >> 52) & 0x7ff) as i32;
    if exp == 0 {
        let (m, e) = split_f64(v * f64::from_bits((1023 + 54) << 52));
        return (m, e - 54);
    }
    let m = f64::from_bits(sign | (1023u64 << 52) | (bits & ((1u64 << 52) - 1)));
    (m, exp - 1023)
}

/// Exact sign (`-1.0`, `0.0`, or `1.0`) of `a * b - c * d` for finite `f64`s, avoiding both
/// overflow and underflow across the full IEEE 754 binary64 range.
fn diff_of_products_sign(a: f64, b: f64, c: f64, d: f64) -> f64 {
    let z1 = a == 0.0 || b == 0.0;
    let z2 = c == 0.0 || d == 0.0;
    if z1 && z2 {
        return 0.0;
    }
    if z1 {
        return if (c < 0.0) == (d < 0.0) { -1.0 } else { 1.0 };
    }
    if z2 {
        return if (a < 0.0) == (b < 0.0) { 1.0 } else { -1.0 };
    }
    let neg1 = (a < 0.0) != (b < 0.0);
    let neg2 = (c < 0.0) != (d < 0.0);
    if neg1 != neg2 {
        return if neg1 { -1.0 } else { 1.0 };
    }
    let norm_prod = |u: f64, v: f64| {
        let (mu, eu) = split_f64(u.abs());
        let (mv, ev) = split_f64(v.abs());
        let hi = mu * mv;
        let lo = mu.mul_add(mv, -hi);
        if hi >= 2.0 { (eu + ev + 1, hi * 0.5, lo * 0.5) } else { (eu + ev, hi, lo) }
    };
    let (e1, hi1, lo1) = norm_prod(a, b);
    let (e2, hi2, lo2) = norm_prod(c, d);
    let ord = e1.cmp(&e2).then_with(|| hi1.total_cmp(&hi2)).then_with(|| lo1.total_cmp(&lo2));
    match (ord, neg1) {
        (std::cmp::Ordering::Equal, _) => 0.0,
        (std::cmp::Ordering::Greater, false) | (std::cmp::Ordering::Less, true) => 1.0,
        (std::cmp::Ordering::Less, false) | (std::cmp::Ordering::Greater, true) => -1.0,
    }
}

fn orientation(a: (f64, f64), b: (f64, f64), c: (f64, f64)) -> f64 {
    if ![a.0, a.1, b.0, b.1, c.0, c.1].into_iter().all(f64::is_finite) {
        return (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0);
    }
    let diff_pair = |u1: f64, u2: f64, o: f64| {
        let (d1, d2) = (u1 - o, u2 - o);
        if d1.is_finite() && d2.is_finite() { (d1, d2) } else { (u1 * 0.5 - o * 0.5, u2 * 0.5 - o * 0.5) }
    };
    let (dx1, dx2) = diff_pair(b.0, c.0, a.0);
    let (dy1, dy2) = diff_pair(b.1, c.1, a.1);
    diff_of_products_sign(dx1, dy2, dy1, dx2)
}

/// Whether two closed segments share a point.
fn segments_intersect(p1: (f64, f64), p2: (f64, f64), q1: (f64, f64), q2: (f64, f64)) -> bool {
    let on = |a: (f64, f64), b: (f64, f64), c: (f64, f64)| {
        c.0 >= a.0.min(b.0) && c.0 <= a.0.max(b.0) && c.1 >= a.1.min(b.1) && c.1 <= a.1.max(b.1)
    };
    let (d1, d2) = (orientation(q1, q2, p1), orientation(q1, q2, p2));
    let (d3, d4) = (orientation(p1, p2, q1), orientation(p1, p2, q2));
    if ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0)) && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0)) {
        return true;
    }
    (d1 == 0.0 && on(q1, q2, p1)) || (d2 == 0.0 && on(q1, q2, p2)) || (d3 == 0.0 && on(p1, p2, q1)) || (d4 == 0.0 && on(p1, p2, q2))
}

/// The parts of a multi-part geometry or collection; other geometries are returned as they are.
pub fn explode(g: &Geometry) -> Vec<Geometry> {
    match g {
        Geometry::MultiPoint(cs) => cs.iter().map(|c| Geometry::Point(c.clone())).collect(),
        Geometry::MultiLineString(ls) => ls.iter().map(|l| Geometry::LineString(l.clone())).collect(),
        Geometry::MultiPolygon(ps) => ps.iter().map(|(e, h)| Geometry::Polygon { exterior: e.clone(), interiors: h.clone() }).collect(),
        Geometry::MultiCurve(cs) => cs.iter().cloned().map(crate::vector::Curve::into_geometry).collect(),
        Geometry::MultiSurface(ss) => ss.iter().cloned().map(crate::vector::Surface::into_geometry).collect(),
        Geometry::GeometryCollection(gs) => gs.iter().flat_map(explode).collect(),
        g => vec![g.clone()],
    }
}

/// Converts a geometry as `ogr2ogr -nlt` does (OGR's `forceTo`): conversions that cannot be made
/// leave the geometry unchanged. [`GeometryConversion::NoGeometry`] is not a conversion of one
/// geometry: the caller drops the geometries (as [`translate`] does), and this returns `g`
/// unchanged for it.
pub fn convert_geometry(g: Geometry, conv: GeometryConversion) -> Geometry {
    use GeometryType as T;
    let target = match conv {
        GeometryConversion::Keep | GeometryConversion::Any => return g,
        // `translate` removes the geometries before converting: one geometry is left as it is.
        GeometryConversion::NoGeometry => return g,
        GeometryConversion::PromoteToMulti => match g.geom_type() {
            T::Point | T::LineString | T::Polygon | T::CircularString | T::CompoundCurve | T::CurvePolygon => g.geom_type().to_multi(),
            _ => return g,
        },
        GeometryConversion::To(t) => t,
    };
    if g.geom_type() == target {
        return g;
    }
    if target.is_curved() || g.is_curved() {
        let spec = crate::ops::vector_geom::GeometryTypeSpec {
            base: Some(target),
            z: crate::vector::geometry_dims(&g).0,
            m: crate::vector::geometry_dims(&g).1,
        };
        return crate::ops::vector_geom::force_to(g, spec);
    }
    match (target, g) {
        (T::MultiPoint, Geometry::Point(c)) => Geometry::MultiPoint(vec![c]),
        (T::Point, Geometry::MultiPoint(mut cs)) if cs.len() == 1 => Geometry::Point(cs.remove(0)),
        (T::MultiLineString, Geometry::LineString(cs)) => Geometry::MultiLineString(vec![cs]),
        (T::MultiLineString, Geometry::Polygon { exterior, interiors }) => {
            Geometry::MultiLineString(std::iter::once(exterior).chain(interiors).map(closed).collect())
        }
        (T::MultiLineString, Geometry::MultiPolygon(ps)) => {
            Geometry::MultiLineString(ps.into_iter().flat_map(|(e, h)| std::iter::once(e).chain(h)).map(closed).collect())
        }
        (T::LineString, Geometry::MultiLineString(ls)) => match join_lines(&ls) {
            Some(l) => Geometry::LineString(l),
            None => Geometry::MultiLineString(ls),
        },
        (T::LineString, Geometry::Polygon { exterior, interiors }) if interiors.is_empty() => Geometry::LineString(closed(exterior)),
        (T::MultiPolygon, Geometry::Polygon { exterior, interiors }) => Geometry::MultiPolygon(vec![(exterior, interiors)]),
        (T::Polygon, Geometry::MultiPolygon(ps)) if !ps.is_empty() => {
            // OGR keeps every ring: the first one as the exterior, the others as holes.
            let mut rings = ps.into_iter().flat_map(|(e, h)| std::iter::once(e).chain(h));
            let exterior = rings.next().unwrap_or_default();
            Geometry::Polygon { exterior, interiors: rings.collect() }
        }
        (T::GeometryCollection, g) => Geometry::GeometryCollection(explode(&g)),
        (T::MultiPolygon | T::MultiLineString | T::MultiPoint, Geometry::GeometryCollection(gs)) => {
            let parts: Vec<Geometry> = gs.iter().flat_map(explode).collect();
            match target {
                T::MultiPolygon if parts.iter().all(|p| matches!(p, Geometry::Polygon { .. })) => Geometry::MultiPolygon(
                    parts
                        .into_iter()
                        .filter_map(|p| match p {
                            Geometry::Polygon { exterior, interiors } => Some((exterior, interiors)),
                            _ => None,
                        })
                        .collect(),
                ),
                T::MultiLineString if parts.iter().all(|p| matches!(p, Geometry::LineString(_))) => Geometry::MultiLineString(
                    parts
                        .into_iter()
                        .filter_map(|p| match p {
                            Geometry::LineString(l) => Some(l),
                            _ => None,
                        })
                        .collect(),
                ),
                T::MultiPoint if parts.iter().all(|p| matches!(p, Geometry::Point(_))) => Geometry::MultiPoint(
                    parts
                        .into_iter()
                        .filter_map(|p| match p {
                            Geometry::Point(c) => Some(c),
                            _ => None,
                        })
                        .collect(),
                ),
                _ => Geometry::GeometryCollection(gs),
            }
        }
        (_, g) => g,
    }
}

/// A ring's coordinates, ending with the first one (drivers may drop the closing point).
fn closed(r: Ring) -> Vec<Coord> {
    let mut cs = r.0;
    if let (Some(a), Some(b)) = (cs.first(), cs.last())
        && (a.x != b.x || a.y != b.y)
    {
        cs.push(a.clone());
    }
    cs
}

/// Joins lines whose ends meet into one line, when they all chain in order.
fn join_lines(ls: &[Vec<Coord>]) -> Option<Vec<Coord>> {
    let mut out: Vec<Coord> = ls.first()?.clone();
    for l in &ls[1..] {
        let (last, first) = (out.last()?, l.first()?);
        if last.x != first.x || last.y != first.y {
            return None;
        }
        out.extend(l.iter().skip(1).cloned());
    }
    Some(out)
}

/// How to treat an existing output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WriteMode {
    /// Replace the output file.
    #[default]
    Create,
    /// `-overwrite`: replace the layers of the same name, keeping a GeoPackage's other layers
    /// and tables.
    Overwrite,
    /// `-append`: add the features to the layers of the same name (fields are matched by name;
    /// fields the existing layer lacks are dropped), creating the layers that do not exist. In a
    /// GeoPackage, the features get new ids and the layer's R-tree, extent and feature count
    /// are updated, as GDAL does. In a PMTiles or MBTiles archive of vector tiles, the features
    /// are added to the tiles (see [`crate::tiles::update_vector`]).
    Append,
}

/// Refuses an append or overwrite of an object: it is replaced whole, and the other outputs are refused as
/// `write_vector` does. A pipeline asks before it writes anything.
pub(crate) fn check_write_mode(path: &str, options: &VectorWriteOptions, mode: WriteMode) -> Result<()> {
    if mode == WriteMode::Create {
        return Ok(());
    }
    crate::dataset::ensure_vector_output(path, options.driver.or_else(|| crate::formats::VectorDriver::for_extension(path)))?;
    if crate::vsi::Node::writable_prefix(path).is_some() {
        return Err(crate::Error::Unsupported(format!(
            "cannot write to '{}': an object is replaced whole, not appended to or updated",
            crate::vfs::shown_local_path(path)
        )));
    }
    Ok(())
}

/// Whether an overwrite of `path` writes a new file: these formats hold one layer, so nothing of the
/// file there is kept, nor read. Only for a file (the one a symbolic link points to) named as its
/// format, and not `.json`: one that turns out to be a city model is not replaced, so it is read first.
pub(crate) fn overwrite_replaces_file(path: &str, driver: Option<VectorDriver>) -> bool {
    let target = std::fs::canonicalize(path).map_or_else(|_| path.into(), |p| p.to_string_lossy().into_owned());
    let driver = driver.or_else(|| VectorDriver::for_extension(path));
    let one_layer = match driver {
        Some(VectorDriver::GeoJSON | VectorDriver::GeoJSONSeq | VectorDriver::CSV | VectorDriver::Parquet) => true,
        // Its writer renames a new file over the old one also where that changes what the file is: one
        // with other hard links, say.
        #[cfg(fs)]
        Some(VectorDriver::FlatGeobuf) => crate::drivers::gtiff_update::existing_file_survives_a_failed_write(path),
        _ => false,
    };
    one_layer
        && VectorDriver::for_extension(&target) == driver
        && crate::formats::extension(&target).as_deref() != Some("json")
        && crate::vsi::Node::writable_prefix(path).is_none()
}

/// Writes layers, appending to or overwriting the layers of an existing output as `mode` says.
///
/// One append or overwrite of a file runs at a time: another started meanwhile fails, as it would
/// drop the changes of the first (unless the folder is one where no lock file can be created).
pub fn write_vector_with_mode(layers: &[Layer], path: &str, options: &VectorWriteOptions, mode: WriteMode) -> Result<()> {
    if mode == WriteMode::Create {
        return crate::write_vector(layers, path, options);
    }
    check_write_mode(path, options, mode)?;
    // Before looking for the file, which another append may be creating.
    #[cfg(fs)]
    let _lock = crate::update_lock::UpdateLock::beside(path)?;
    if !std::path::Path::new(path).exists() {
        return crate::write_vector(layers, path, options);
    }

    let driver = options.driver.or_else(|| crate::formats::VectorDriver::for_extension(path));
    let check_layer_updates = |driver| {
        if let Some(driver @ (crate::formats::VectorDriver::CityJSON | crate::formats::VectorDriver::CityGML)) = driver {
            return Err(crate::Error::Unsupported(format!(
                "{} has no persistent layer names; append/overwrite layer modes cannot update an existing model. Use create mode to replace the complete model",
                driver.name()
            )));
        }
        // Rewriting would lose the workbook's other sheets' layout, and sheets whose header is not detected.
        if driver == Some(crate::formats::VectorDriver::XLSX) {
            return Err(crate::Error::Unsupported(
                "XLSX: append/overwrite layer modes cannot update an existing workbook without losing its styles and merged cells. Use create mode to replace the workbook".into(),
            ));
        }
        Ok(())
    };
    check_layer_updates(driver)?;
    // GeoPackages are updated in place, keeping their other tables.
    if let Some(d) = driver {
        d.ensure_built()?;
    }
    crate::dataset::ensure_vector_options_apply(options, driver)?;
    if mode == WriteMode::Overwrite && overwrite_replaces_file(path, options.driver) {
        return crate::write_vector(layers, path, options);
    }
    #[cfg(feature = "sqlite")]
    if driver == Some(crate::formats::VectorDriver::GPKG) {
        use crate::drivers::vector::gpkg_update::{UpdateMode, update_with_options};
        let mode = if mode == WriteMode::Append { UpdateMode::Append } else { UpdateMode::Overwrite };
        return update_with_options(path, layers, mode, options);
    }
    // Tile archives get the layers' features added to their tiles.
    #[cfg(all(feature = "tiles", fs))]
    if matches!(driver, Some(crate::formats::VectorDriver::MBTiles | crate::formats::VectorDriver::PMTiles)) {
        return crate::tiles::update_vector_locked(path, layers, &options.tiles, mode == WriteMode::Overwrite);
    }
    let mut existing = crate::open_vector(path, &Default::default())?;
    existing.resolve_styles();
    // Use the detected content driver too: `.json` can contain a CityJSON model,
    // even when its root type occurs after the bounded identification prefix.
    // Reuse this normal update read, without opening or reading the file again.
    check_layer_updates(Some(existing.driver))?;
    let mut options = options.clone();
    if mode == WriteMode::Append {
        // The file's list fields, but those that get values of another type. Nulls and empty lists
        // alone have no list type.
        let new = std::mem::take(&mut options.parquet.list_types);
        let kept = |name: &str, want: crate::ops::vector_schema::OgrType| {
            layers.iter().all(|l| {
                let Some(i) = field_index(&l.schema, name) else { return true };
                let incoming = new.get(&l.schema.fields()[i].name).copied().and_then(normalize_parquet_list_type);
                incoming == Some(want) || l.features.iter().all(|f| f.attributes.get(i).is_none_or(is_null_or_empty_list))
            })
        };
        options.parquet.list_types = std::mem::take(&mut existing.list_types)
            .into_values()
            .flatten()
            .filter_map(|(name, t)| {
                let want = normalize_parquet_list_type(t)?;
                kept(&name, want).then_some((name, want))
            })
            .collect();
    }
    let mut existing = existing.layers;
    for layer in layers {
        match existing.iter_mut().find(|l| l.name == layer.name) {
            Some(target) if mode == WriteMode::Append => append_features(target, layer),
            Some(target) => *target = layer.clone(),
            None => existing.push(layer.clone()),
        }
    }
    let is_gpkg = options.driver.or_else(|| crate::formats::VectorDriver::for_extension(path)) == Some(crate::formats::VectorDriver::GPKG);
    if !is_gpkg && existing.len() > 1 {
        // Single-layer formats: the layer written replaces or extends the one in the file.
        let first = existing.remove(0);
        let merged = match mode {
            WriteMode::Append => {
                let mut t = first;
                existing.iter().for_each(|l| append_features(&mut t, l));
                t
            }
            _ => existing.pop().unwrap_or(first),
        };
        existing = vec![merged];
    }
    crate::write_vector(&existing, path, &options)
}

fn append_features(target: &mut Layer, src: &Layer) {
    let map: Vec<Option<usize>> = target.schema.fields().iter().map(|f| field_index(&src.schema, &f.name)).collect();
    let first_fid = target.features.iter().map(|f| f.fid).max().map_or(0, |m| m + 1);
    for (fid, f) in (first_fid..).zip(&src.features) {
        let attributes = map.iter().map(|i| i.and_then(|i| f.attributes.get(i).cloned()).unwrap_or(FieldValue::Null)).collect();
        target.features.push(Feature { fid, geometry: f.geometry.clone(), attributes });
    }
    target.extent = None;
}

/// The OGR list type a GeoParquet column reads back as, used to compare append compatibility
/// (`IntegerList(Int16)` writes `list<int16>` and reads back as `IntegerList`).
pub(crate) fn normalize_parquet_list_type(t: crate::ops::vector_schema::OgrType) -> Option<crate::ops::vector_schema::OgrType> {
    use crate::ops::vector_schema::{OgrFieldSubType as S, OgrFieldType as T, OgrType};
    Some(match (t.field_type, t.subtype) {
        (T::IntegerList, S::Boolean) => OgrType { field_type: T::IntegerList, subtype: S::Boolean },
        (T::IntegerList, _) => OgrType::new(T::IntegerList),
        (T::Integer64List, _) => OgrType::new(T::Integer64List),
        (T::RealList, S::Float32) => OgrType { field_type: T::RealList, subtype: S::Float32 },
        (T::RealList, _) => OgrType::new(T::RealList),
        (T::StringList, _) => OgrType::new(T::StringList),
        _ => return None,
    })
}

/// Whether `v` is null or a JSON empty array (`[]`, allowing RFC 8259 whitespace around or inside
/// the brackets).
pub(crate) fn is_null_or_empty_list(v: &FieldValue) -> bool {
    v.is_null() || v.as_str().is_some_and(is_empty_json_array)
}

fn is_empty_json_array(s: &str) -> bool {
    let is_ws = |b: u8| matches!(b, b' ' | b'\t' | b'\n' | b'\r');
    let trimmed = s.trim_matches(|c: char| matches!(c, ' ' | '\t' | '\n' | '\r'));
    trimmed.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')).is_some_and(|inner| inner.bytes().all(is_ws))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector::{FieldDef, FieldType};

    /// A clip beside other options gives the clip of what they make of the layer, before the
    /// reprojection, each part with the id of its feature.
    #[cfg(feature = "vector-ops")]
    #[test]
    fn a_clip_applies_after_the_other_options() {
        use crate::ops::vector_clip::{ClipRegion, clip};
        let region = ClipRegion::bbox([0., 0., 2., 2.], None).unwrap();
        for ty in [None, Some(GeometryType::MultiPolygon)] {
            let mut layer = Layer::new("in").with_epsg(4326);
            layer.geom_type = ty;
            for name in ["a", "b", "c"] {
                layer.add_field(FieldDef::new(name, FieldType::Integer));
            }
            let wkts = [
                "MULTIPOLYGON (((0 0,1 0,1 1,0 0)),((1 1,3 1,3 3,1 1)))",
                "MULTIPOLYGON (((5 5,6 5,6 6,5 5)))",
                "MULTIPOLYGON (((0.2 -1,1.8 -1,1.8 1,1.2 1,1.2 -0.5,0.8 -0.5,0.8 1,0.2 1,0.2 -1)))",
            ];
            for (i, wkt) in wkts.iter().enumerate() {
                let attributes = (0..3).map(|k| FieldValue::Integer(10 * i as i64 + k)).collect();
                layer.features.push(Feature { fid: i as u64 + 7, geometry: Some(Geometry::from_wkt(wkt).unwrap()), attributes });
            }
            for explode_collections in [false, true] {
                for select in [None, Some(vec!["c".to_string()])] {
                    for where_clause in [None, Some("a >= 10".to_string())] {
                        for dst_srs in [None, Some(SpatialRef::from_epsg(3857).unwrap())] {
                            let o = VectorTranslateOptions {
                                explode_collections,
                                select: select.clone(),
                                where_clause: where_clause.clone(),
                                ..Default::default()
                            };
                            let others = translate(std::slice::from_ref(&layer), &o).unwrap();
                            let clipped = clip(&others[0], &region).unwrap();
                            let to = VectorTranslateOptions { dst_srs: dst_srs.clone(), ..Default::default() };
                            let expected = translate(&[clipped], &to).unwrap().remove(0);
                            let with_clip = VectorTranslateOptions { clip: Some(Box::new(region.clone())), dst_srs, ..o.clone() };
                            let got = translate(std::slice::from_ref(&layer), &with_clip).unwrap().remove(0);
                            let header = |l: &Layer| format!("{:?} {:?} {:?}", l.geom_type, l.crs, l.schema.fields());
                            assert_eq!(header(&got), header(&expected), "{o:?}");
                            let rows =
                                |l: &Layer| l.features.iter().map(|f| (f.geometry.clone(), f.attributes.clone())).collect::<Vec<_>>();
                            assert_eq!(rows(&got), rows(&expected), "{o:?}");
                            assert!(!got.features.is_empty() && got.features.iter().all(|f| [7, 9].contains(&f.fid)), "{o:?}");
                        }
                    }
                }
            }
        }
    }

    #[cfg(feature = "xlsx")]
    #[test]
    fn layer_modes_leave_an_existing_workbook_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("o.xlsx");
        let path = path.to_str().unwrap();
        let layers = [Layer::new("a"), Layer::new("b")];
        crate::write_vector(&layers, path, &Default::default()).unwrap();
        let before = std::fs::read(path).unwrap();
        for mode in [WriteMode::Append, WriteMode::Overwrite] {
            let result = write_vector_with_mode(&layers[..1], path, &Default::default(), mode);
            assert!(matches!(result, Err(crate::Error::Unsupported(m)) if m.contains("XLSX")));
            assert_eq!(std::fs::read(path).unwrap(), before);
        }
    }

    /// Appends started together each add their features or fail: none is reported done and lost,
    /// also when the file is not there yet.
    #[cfg(fs)]
    #[test]
    fn appends_at_the_same_time_lose_no_features() {
        let dir = tempfile::tempdir().unwrap();
        let mut layer = Layer::new("a");
        layer.add_field(FieldDef::new("id", FieldType::Integer));
        layer.push(Feature { fid: 0, geometry: Some(Geometry::point(1.0, 2.0)), attributes: vec![FieldValue::Integer(1)] });
        let options = VectorWriteOptions::default();
        for (round, name) in ["a.geojson", "a.csv", "a.shp"].iter().cycle().take(30).enumerate() {
            let path = dir.path().join(format!("{round}{name}"));
            let path = path.to_str().unwrap();
            let existing = round % 2;
            if existing == 1 {
                write_vector_with_mode(std::slice::from_ref(&layer), path, &options, WriteMode::Create).unwrap();
            }
            let start = std::sync::Barrier::new(4);
            let append = || {
                start.wait();
                write_vector_with_mode(std::slice::from_ref(&layer), path, &options, WriteMode::Append)
            };
            let results: Vec<_> = std::thread::scope(|s| {
                let runs: Vec<_> = (0..4).map(|_| s.spawn(append)).collect();
                runs.into_iter().map(|run| run.join().unwrap()).collect()
            });
            for error in results.iter().filter_map(|r| r.as_ref().err()) {
                assert!(error.to_string().contains("is being updated by another"), "{path}: {error}");
            }
            let done = results.iter().filter(|r| r.is_ok()).count();
            assert!(done > 0, "{path}");
            let written = crate::open_vector(path, &Default::default()).unwrap().layers[0].features.len();
            assert_eq!(written, existing + done, "{path}");
        }
        assert!(std::fs::read_dir(dir.path()).unwrap().all(|f| !f.unwrap().file_name().to_string_lossy().contains("terrio-lock")));
    }

    /// The lock is the file's, whatever the symbolic link it is updated through. A lock file left by a run
    /// that was killed does not stop an update, nor does a place where none can be made.
    #[cfg(unix)]
    #[test]
    fn an_update_is_refused_while_another_holds_the_file() {
        use crate::update_lock::UpdateLock;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.geojson").to_string_lossy().into_owned();
        let link = dir.path().join("link.geojson").to_string_lossy().into_owned();
        let layers = [Layer::new("a")];
        crate::write_vector(&layers, &path, &Default::default()).unwrap();
        std::os::unix::fs::symlink("a.geojson", &link).unwrap();
        let before = std::fs::read(&path).unwrap();
        let held = UpdateLock::beside(&path).unwrap().unwrap();
        for mode in [WriteMode::Append, WriteMode::Overwrite] {
            let error = write_vector_with_mode(&layers, &link, &Default::default(), mode).unwrap_err().to_string();
            assert!(error.contains("is being updated by another"), "{error}");
        }
        // Tile archives take the same lock, before they read the file.
        #[cfg(feature = "tiles")]
        {
            let error = crate::tiles::update_vector(&path, &layers, &Default::default(), false).unwrap_err().to_string();
            assert!(error.contains("is being updated by another"), "{error}");
        }
        assert_eq!(std::fs::read(&path).unwrap(), before);
        drop(held);
        std::fs::write(dir.path().join(".a.geojson.terrio-lock"), "").unwrap();
        write_vector_with_mode(&layers, &link, &Default::default(), WriteMode::Append).unwrap();
        // No lock file can be made: the update runs without one.
        assert!(UpdateLock::beside(dir.path().join("none/a.geojson").to_str().unwrap()).unwrap().is_none());
        assert!(UpdateLock::beside("/dev/null").unwrap().is_none());
    }

    #[test]
    fn named_selection_rejects_partial_matches() {
        let layers = vec![Layer::new("a"), Layer::new("b")];
        assert_eq!(select_layers(layers.clone(), &["b".into()]).unwrap()[0].name, "b");
        assert!(select_layers(layers, &["a".into(), "missing".into()]).unwrap_err().to_string().contains("missing"));
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn file_selection_rejects_partial_matches_and_keeps_stem_alias() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("source.gpkg");
        let layers = vec![Layer::new("a"), Layer::new("b")];
        crate::write_vector(&layers, path.to_str().unwrap(), &Default::default()).unwrap();
        let case_options = crate::VectorOpenOptions { layers: vec!["A".into()], ..Default::default() };
        assert_eq!(open_layers(path.to_str().unwrap(), &case_options).unwrap()[0].name, "a");
        let options = crate::VectorOpenOptions { layers: vec!["a".into(), "missing".into()], ..Default::default() };
        assert!(open_layers(path.to_str().unwrap(), &options).unwrap_err().to_string().contains("missing"));
        let path = tmp.path().join("single.geojson");
        crate::write_vector(&layers[..1], path.to_str().unwrap(), &Default::default()).unwrap();
        let options = crate::VectorOpenOptions { layers: vec!["single".into()], ..Default::default() };
        assert_eq!(open_layers(path.to_str().unwrap(), &options).unwrap().len(), 1);
        let options = crate::VectorOpenOptions { layers: vec!["single".into(), "missing".into()], ..Default::default() };
        assert!(open_layers(path.to_str().unwrap(), &options).unwrap_err().to_string().contains("missing"));
    }

    #[test]
    fn filtered_multilayer_file_does_not_gain_a_stem_alias() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("source.kml");
        std::fs::write(&path, r#"<kml xmlns="http://www.opengis.net/kml/2.2"><Document><Folder><name>a</name><Placemark><Point><coordinates>0,0</coordinates></Point></Placemark></Folder><Folder><name>b</name><Placemark><Point><coordinates>1,1</coordinates></Point></Placemark></Folder></Document></kml>"#).unwrap();
        let options = crate::VectorOpenOptions { layers: vec!["a".into(), "source".into()], ..Default::default() };
        assert!(open_layers(path.to_str().unwrap(), &options).unwrap_err().to_string().contains("source"));
        let options = crate::VectorOpenOptions { layers: vec!["a".into()], ..Default::default() };
        assert_eq!(open_layers(path.to_str().unwrap(), &options).unwrap()[0].name, "a");
    }

    fn square(x: f64, y: f64, s: f64) -> Geometry {
        Geometry::polygon(vec![Coord::xy(x, y), Coord::xy(x + s, y), Coord::xy(x + s, y + s), Coord::xy(x, y + s), Coord::xy(x, y)], vec![])
    }

    fn layer() -> Layer {
        let mut l = Layer::new("t");
        l.schema.add_field(FieldDef::new("name", FieldType::Text));
        l.schema.add_field(FieldDef::new("v", FieldType::Integer));
        let geoms = [
            Geometry::point(0.5, 0.5),
            square(2.0, 2.0, 1.0),
            Geometry::line_string(vec![Coord::xy(-1.0, 5.0), Coord::xy(5.0, -1.0)]),
            Geometry::multi_point(vec![Coord::xy(10.0, 10.0), Coord::xy(0.0, 0.0)]),
            square(-10.0, -10.0, 30.0),
        ];
        for (i, g) in geoms.into_iter().enumerate() {
            l.features.push(Feature {
                fid: i as u64,
                geometry: Some(g),
                attributes: vec![FieldValue::Text(format!("f{i}")), FieldValue::Integer(i as i64)],
            });
        }
        l
    }

    #[test]
    fn spatial_filter() {
        let sf = SpatialFilter::new((0.0, 0.0, 1.0, 1.0), None, &SpatialRef::default()).unwrap();
        let l = layer();
        let hits: Vec<bool> = l.features.iter().map(|f| sf.intersects(f.geometry.as_ref().unwrap())).collect();
        // The line passes through (2, 2)... no: it crosses x + y = 4, which misses the unit square.
        assert_eq!(hits, vec![true, false, false, true, true]);
        // Touching counts.
        let sf = SpatialFilter::new((3.0, 3.0, 4.0, 4.0), None, &SpatialRef::default()).unwrap();
        assert!(sf.intersects(&square(2.0, 2.0, 1.0)));
        // A filter inside a hole does not intersect.
        let holed = Geometry::polygon(
            vec![Coord::xy(0.0, 0.0), Coord::xy(10.0, 0.0), Coord::xy(10.0, 10.0), Coord::xy(0.0, 10.0), Coord::xy(0.0, 0.0)],
            vec![vec![Coord::xy(2.0, 2.0), Coord::xy(8.0, 2.0), Coord::xy(8.0, 8.0), Coord::xy(2.0, 8.0), Coord::xy(2.0, 2.0)]],
        );
        assert!(!SpatialFilter::new((4.0, 4.0, 5.0, 5.0), None, &SpatialRef::default()).unwrap().intersects(&holed));
    }

    #[test]
    fn translate_options() {
        let l = layer();
        let o = VectorTranslateOptions {
            where_clause: Some("v >= 1".into()),
            select: Some(vec!["V".into()]),
            limit: Some(2),
            layer_name: Some("out".into()),
            geometry_type: Some(GeometryConversion::PromoteToMulti),
            ..Default::default()
        };
        let out = translate(std::slice::from_ref(&l), &o).unwrap();
        assert_eq!(out[0].name, "out");
        assert_eq!(out[0].len(), 2);
        assert_eq!(out[0].schema.len(), 1);
        assert_eq!(out[0].features[0].attributes, vec![FieldValue::Integer(1)]);
        assert_eq!(out[0].features[0].geometry.as_ref().unwrap().geom_type(), GeometryType::MultiPolygon);
        assert_eq!(out[0].features[1].geometry.as_ref().unwrap().geom_type(), GeometryType::MultiLineString);

        let o = VectorTranslateOptions { explode_collections: true, limit: Some(4), ..Default::default() };
        let out = translate(std::slice::from_ref(&l), &o).unwrap();
        // Four source features, the fourth a two-point multipoint.
        assert_eq!(out[0].len(), 5);
        assert_eq!(out[0].features[4].fid, 3);

        let o = VectorTranslateOptions {
            sql: Some("SELECT name AS n FROM t WHERE v < 3 ORDER BY v DESC LIMIT 2".into()),
            ..Default::default()
        };
        let out = translate(std::slice::from_ref(&l), &o).unwrap();
        assert_eq!(out[0].schema.fields()[0].name, "n");
        let names: Vec<_> = out[0].features.iter().map(|f| f.attributes[0].as_str().unwrap().to_string()).collect();
        assert_eq!(names, vec!["f2", "f1"]);

        assert!(translate(&[l], &VectorTranslateOptions { select: Some(vec!["nope".into()]), ..Default::default() }).is_err());
    }

    /// `-nlt NONE`, as ogr2ogr: no geometry, no geometry type and no CRS, the fields kept; the
    /// geometry is read only when an option uses it first.
    #[test]
    fn no_geometry_drops_geometries_and_crs() {
        for name in ["NONE", "none", "NoneZ"] {
            assert_eq!(GeometryConversion::parse(name).unwrap(), GeometryConversion::NoGeometry);
        }
        let mut l = layer();
        l.set_crs_epsg(Some(4326));
        let o = VectorTranslateOptions { geometry_type: Some(GeometryConversion::NoGeometry), ..Default::default() };
        assert!(!o.reads_geometry());
        let out = translate(std::slice::from_ref(&l), &o).unwrap();
        assert_eq!(out[0].len(), l.len());
        assert!(out[0].features.iter().all(|f| f.geometry.is_none()));
        assert!(out[0].geom_type.is_none() && out[0].crs.is_none());
        assert_eq!(out[0].schema.len(), l.schema.len());
        let mut t = Translator::new(&l, &o).unwrap();
        assert!(t.schema().geom_type.is_none() && t.schema().crs.is_none());
        assert!(t.apply(l.clone()).unwrap().features.iter().all(|f| f.geometry.is_none()));

        // A reprojection target has nothing to reproject, also from a layer without a CRS.
        let unknown = layer();
        let to = VectorTranslateOptions { dst_srs: Some(crate::crs::SpatialRef::parse("EPSG:3857").unwrap()), ..o.clone() };
        assert!(crate::vector::reproject_layer_with_options(unknown.clone(), to.dst_srs.as_ref().unwrap(), &to.transform_options).is_err());
        let out = translate(std::slice::from_ref(&unknown), &to).unwrap();
        assert!(out[0].crs.is_none() && out[0].features.iter().all(|f| f.geometry.is_none()));
        assert!(Translator::new(&unknown, &to).unwrap().apply(unknown.clone()).is_ok());

        // Exploding collections counts the parts of each geometry before dropping it.
        let o = VectorTranslateOptions { explode_collections: true, ..o };
        assert!(o.reads_geometry());
        assert_eq!(translate(std::slice::from_ref(&l), &o).unwrap()[0].len(), l.len() + 1);
        let o = VectorTranslateOptions { explode_collections: false, spatial_filter: Some((0.0, 0.0, 1.0, 1.0)), ..o };
        assert!(o.reads_geometry());
        assert_eq!(translate(std::slice::from_ref(&l), &o).unwrap()[0].len(), 3);

        // A WHERE clause that tests the geometry needs it read.
        let o = VectorTranslateOptions { spatial_filter: None, where_clause: Some("geometry IS NOT NULL".into()), ..o };
        assert!(o.reads_geometry());
        assert!(!VectorTranslateOptions { where_clause: Some("v > 1".into()), ..o }.reads_geometry());
    }

    #[test]
    fn geometry_conversions() {
        assert!(matches!(GeometryConversion::parse("multipolygon25d").unwrap(), GeometryConversion::To(GeometryType::MultiPolygon)));
        let mp = convert_geometry(square(0.0, 0.0, 1.0), GeometryConversion::To(GeometryType::MultiLineString));
        assert_eq!(mp.geom_type(), GeometryType::MultiLineString);
        let p = convert_geometry(Geometry::multi_point(vec![Coord::xy(1.0, 2.0)]), GeometryConversion::To(GeometryType::Point));
        assert_eq!(p, Geometry::point(1.0, 2.0));
        let l = convert_geometry(
            Geometry::multi_line_string(vec![
                vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 0.0)],
                vec![Coord::xy(1.0, 0.0), Coord::xy(1.0, 1.0)],
            ]),
            GeometryConversion::To(GeometryType::LineString),
        );
        assert_eq!(l, Geometry::line_string(vec![Coord::xy(0.0, 0.0), Coord::xy(1.0, 0.0), Coord::xy(1.0, 1.0)]));
    }
}
