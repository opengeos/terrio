// Written to match the behavior of:
//   GDAL v3.13.3:
//     ogr/ogrsf_frmts/gpkg/ogrgeopackagedatasource.cpp
//     ogr/ogrsf_frmts/gpkg/ogrgeopackagetablelayer.cpp
// No code is translated from these sources.

//! GeoPackage writing, on terrio's SQLite file writer.
//!
//! Tables are laid out as GDAL lays them out: an `fid INTEGER PRIMARY KEY AUTOINCREMENT` column, a
//! `geom` column declared with the type the features share (`GEOMETRY` when they differ), typed
//! columns (`MEDIUMINT`/`INTEGER`, `REAL`, `TEXT`, `BOOLEAN`, `DATE`, `DATETIME`, `BLOB`) and the
//! layer's CRS in `gpkg_spatial_ref_sys`: its EPSG code when it is known for sure, otherwise its
//! WKT under an organization of `NONE`, and GDAL's undefined SRS (99999) without a CRS. Layers
//! without geometries, geometry type or CRS are attribute tables. Each geometry column gets an
//! R-tree spatial index (the `rtree_<table>_<column>` virtual table, its shadow tables filled in
//! and the triggers that keep it up to date), and `gpkg_ogr_contents` holds the feature counts,
//! as GDAL writes them.
//!
//! [`Builder`] gathers vector layers and raster tile tables (written by the raster driver) into
//! one file.

pub(crate) mod spilled;

use super::sqlite::{self, BuiltTable, SchemaObject, Table, Value};
use crate::crs::SpatialRef;
use crate::vector::{Feature, FieldDef, FieldType, FieldValue, Geometry, GeometryType, Layer};
use crate::{Error, Result, VectorWriteOptions, signed_fid};

pub(super) const SRS_SQL: &str = "CREATE TABLE gpkg_spatial_ref_sys (srs_name TEXT NOT NULL, srs_id INTEGER PRIMARY KEY, organization TEXT NOT NULL, organization_coordsys_id INTEGER NOT NULL, definition  TEXT NOT NULL, description TEXT)";
pub(super) const CONTENTS_SQL: &str = "CREATE TABLE gpkg_contents (table_name TEXT NOT NULL PRIMARY KEY, data_type TEXT NOT NULL, identifier TEXT UNIQUE, description TEXT DEFAULT '', last_change DATETIME NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')), min_x DOUBLE, min_y DOUBLE, max_x DOUBLE, max_y DOUBLE, srs_id INTEGER, CONSTRAINT fk_gc_r_srs_id FOREIGN KEY (srs_id) REFERENCES gpkg_spatial_ref_sys(srs_id))";
pub(super) const GEOMETRY_COLUMNS_SQL: &str = "CREATE TABLE gpkg_geometry_columns (table_name TEXT NOT NULL, column_name TEXT NOT NULL, geometry_type_name TEXT NOT NULL, srs_id INTEGER NOT NULL, z TINYINT NOT NULL, m TINYINT NOT NULL, CONSTRAINT pk_geom_cols PRIMARY KEY (table_name, column_name), CONSTRAINT uk_gc_table_name UNIQUE (table_name), CONSTRAINT fk_gc_tn FOREIGN KEY (table_name) REFERENCES gpkg_contents(table_name), CONSTRAINT fk_gc_srs FOREIGN KEY (srs_id) REFERENCES gpkg_spatial_ref_sys (srs_id))";
const WGS84_WKT: &str = r#"GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563,AUTHORITY["EPSG","7030"]],AUTHORITY["EPSG","6326"]],PRIMEM["Greenwich",0,AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AXIS["Latitude",NORTH],AXIS["Longitude",EAST],AUTHORITY["EPSG","4326"]]"#;

/// Writes layers as a GeoPackage.
pub fn write(layers: &[Layer], path: &str) -> Result<()> {
    #[cfg(not(target_family = "wasm"))]
    if write_streamed(layers, path)? {
        return Ok(());
    }
    std::fs::write(path, to_bytes(layers)?)?;
    Ok(())
}

/// A chunk written at once holds at most this many features, and stops growing once its
/// geometries' coordinates (counted at 48 bytes each; attributes are not counted) pass `CHUNK_BYTES`.
#[cfg(not(target_family = "wasm"))]
const CHUNK_FEATURES: usize = 65_536;
#[cfg(not(target_family = "wasm"))]
const CHUNK_BYTES: usize = 8 << 20;

/// [`write`], through the multi-layer sink: the rows are encoded a chunk at a time into temporary
/// files and copied into the database, so that the file is not held whole beside the rows (the
/// tables and values are those of [`to_bytes`]). The file is written in place, as
/// [`std::fs::write`] writes it, so that only an I/O error leaves a partial file (the layers the
/// whole-layer writer refuses are left to it). `false`, with the file untouched, where the sink
/// cannot write the layers (see [`crate::stream::GpkgLayersWriter`]) or `path` is not a regular file (a device or
/// pipe, which the sink would have to seek): they are then written whole.
#[cfg(not(target_family = "wasm"))]
fn write_streamed(layers: &[Layer], path: &str) -> Result<bool> {
    use crate::stream::{GpkgLayersSink, schema_of};
    if std::fs::metadata(path).is_ok_and(|m| !m.is_file()) {
        return Ok(false);
    }
    // A JSON field adds the `gpkg_data_columns` tables, and a layer named as one is refused only
    // when the tables are written, after the file is opened: the whole-layer writer refuses it
    // before the file is touched, and so is left to.
    let json = layers.iter().any(|l| l.schema.fields().iter().any(|f| f.field_type == crate::vector::FieldType::Json));
    let taken = |l: &Layer| ["gpkg_data_columns", "gpkg_data_column_constraints"].iter().any(|n| l.name.eq_ignore_ascii_case(n));
    if json && layers.iter().any(taken) {
        return Ok(false);
    }
    let schemas: Vec<Layer> = layers.iter().map(schema_of).collect();
    // The sink only writes and seeks the file.
    let open = || std::fs::File::create(path);
    let Some(mut sink) = GpkgLayersSink::create_with(open, &schemas, false, "fid", &[])? else {
        return Ok(false);
    };
    for (i, layer) in layers.iter().enumerate() {
        let mut start = 0;
        while start < layer.features.len() {
            let (mut end, mut bytes) = (start, 0usize);
            while end < layer.features.len() && end - start < CHUNK_FEATURES && (end == start || bytes < CHUNK_BYTES) {
                let coords = layer.features[end].geometry.as_ref().map_or(0, crate::vector::coord_count);
                bytes = bytes.saturating_add(coords.saturating_mul(std::mem::size_of::<crate::vector::Coord>()));
                end += 1;
            }
            let mut chunk = schemas[i].clone();
            chunk.features = layer.features[start..end].to_vec();
            sink.write(i, &chunk)?;
            start = end;
        }
    }
    sink.finish()?;
    Ok(true)
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The current time in ISO 8601, or the Unix epoch where there is no clock.
pub(super) fn now() -> String {
    #[cfg(not(target_family = "wasm"))]
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    #[cfg(target_family = "wasm")]
    let ms = 0;
    let s = super::datetime::format_datetime(ms - ms % 1000, true);
    s.replace('Z', ".000Z")
}

/// The GeoPackage geometry encoding: the `GP` header with the envelope, then ISO WKB.
pub(super) fn gpkg_geometry(g: &Geometry, srs_id: i32) -> Vec<u8> {
    let bbox = g.bbox();
    let point = matches!(g, Geometry::Point(_));
    let envelope = if point { 0 } else { bbox.as_ref().map_or(0, |_| 1) };
    let empty = bbox.is_none();
    let mut out = vec![b'G', b'P', 0, 1 | (envelope << 1) | (u8::from(empty) << 4)];
    out.extend_from_slice(&srs_id.to_le_bytes());
    if let (1, Some(b)) = (envelope, &bbox) {
        for v in [b.min_x, b.max_x, b.min_y, b.max_y] {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    super::wkb::write_iso_wkb(&mut out, g);
    out
}

const UNDEFINED_WKT: &str =
    r#"LOCAL_CS["Undefined SRS",LOCAL_DATUM["unknown",32767],UNIT["unknown",0],AXIS["Easting",EAST],AXIS["Northing",NORTH]]"#;
pub(super) const OGR_CONTENTS_SQL: &str =
    "CREATE TABLE gpkg_ogr_contents(table_name TEXT NOT NULL PRIMARY KEY,feature_count INTEGER DEFAULT NULL)";
pub(super) const EXTENSIONS_SQL: &str = "CREATE TABLE gpkg_extensions (table_name TEXT,column_name TEXT,extension_name TEXT NOT NULL,definition TEXT NOT NULL,scope TEXT NOT NULL,CONSTRAINT ge_tce UNIQUE (table_name, column_name, extension_name))";
/// OGC 18-000 (Related Tables), annex D.
const RELATIONS_SQL: &str = "CREATE TABLE gpkgext_relations (id INTEGER PRIMARY KEY AUTOINCREMENT,base_table_name TEXT NOT NULL,base_primary_column TEXT NOT NULL DEFAULT 'id',related_table_name TEXT NOT NULL,related_primary_column TEXT NOT NULL DEFAULT 'id',relation_name TEXT NOT NULL,mapping_table_name TEXT NOT NULL UNIQUE)";
const TILE_MATRIX_SET_SQL: &str = "CREATE TABLE gpkg_tile_matrix_set (table_name TEXT NOT NULL PRIMARY KEY,srs_id INTEGER NOT NULL,min_x DOUBLE NOT NULL,min_y DOUBLE NOT NULL,max_x DOUBLE NOT NULL,max_y DOUBLE NOT NULL,CONSTRAINT fk_gtms_table_name FOREIGN KEY (table_name) REFERENCES gpkg_contents(table_name),CONSTRAINT fk_gtms_srs FOREIGN KEY (srs_id) REFERENCES gpkg_spatial_ref_sys (srs_id))";
const TILE_MATRIX_SQL: &str = "CREATE TABLE gpkg_tile_matrix (table_name TEXT NOT NULL,zoom_level INTEGER NOT NULL,matrix_width INTEGER NOT NULL,matrix_height INTEGER NOT NULL,tile_width INTEGER NOT NULL,tile_height INTEGER NOT NULL,pixel_x_size DOUBLE NOT NULL,pixel_y_size DOUBLE NOT NULL,CONSTRAINT pk_ttm PRIMARY KEY (table_name, zoom_level),CONSTRAINT fk_tmm_table_name FOREIGN KEY (table_name) REFERENCES gpkg_contents(table_name))";
pub(super) const METADATA_SQL: &str = "CREATE TABLE gpkg_metadata (id INTEGER CONSTRAINT m_pk PRIMARY KEY ASC NOT NULL,md_scope TEXT NOT NULL DEFAULT 'dataset',md_standard_uri TEXT NOT NULL,mime_type TEXT NOT NULL DEFAULT 'text/xml',metadata TEXT NOT NULL DEFAULT '')";
pub(super) const METADATA_REFERENCE_SQL: &str = "CREATE TABLE gpkg_metadata_reference (reference_scope TEXT NOT NULL,table_name TEXT,column_name TEXT,row_id_value INTEGER,timestamp DATETIME NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),md_file_id INTEGER NOT NULL,md_parent_id INTEGER,CONSTRAINT crmr_mfi_fk FOREIGN KEY (md_file_id) REFERENCES gpkg_metadata(id),CONSTRAINT crmr_mpi_fk FOREIGN KEY (md_parent_id) REFERENCES gpkg_metadata(id))";
const COVERAGE_SQL: &str = "CREATE TABLE gpkg_2d_gridded_coverage_ancillary (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,tile_matrix_set_name TEXT NOT NULL UNIQUE,datatype TEXT NOT NULL DEFAULT 'integer',scale REAL NOT NULL DEFAULT 1.0,offset REAL NOT NULL DEFAULT 0.0,precision REAL DEFAULT 1.0,data_null REAL,grid_cell_encoding TEXT DEFAULT 'grid-value-is-center',uom TEXT,field_name TEXT DEFAULT 'Height',quantity_definition TEXT DEFAULT 'Height',CONSTRAINT fk_g2dgtct_name FOREIGN KEY(tile_matrix_set_name) REFERENCES gpkg_tile_matrix_set ( table_name ) CHECK (datatype in ('integer','float')))";
const TILE_ANCILLARY_SQL: &str = "CREATE TABLE gpkg_2d_gridded_tile_ancillary (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,tpudt_name TEXT NOT NULL,tpudt_id INTEGER NOT NULL,scale REAL NOT NULL DEFAULT 1.0,offset REAL NOT NULL DEFAULT 0.0,min REAL DEFAULT NULL,max REAL DEFAULT NULL,mean REAL DEFAULT NULL,std_dev REAL DEFAULT NULL,CONSTRAINT fk_g2dgtat_name FOREIGN KEY (tpudt_name) REFERENCES gpkg_contents(table_name),UNIQUE (tpudt_name, tpudt_id))";
const COVERAGE_EXTENSION: &str = "http://docs.opengeospatial.org/is/17-066r1/17-066r1.html";
pub(super) const METADATA_EXTENSION: &str = "http://www.geopackage.org/spec120/#extension_metadata";
pub(super) const GEOM_TYPES_EXTENSION: &str = "http://www.geopackage.org/spec120/#extension_geometry_types";
pub(super) const DATA_COLUMNS_SQL: &str = "CREATE TABLE gpkg_data_columns (table_name TEXT NOT NULL,column_name TEXT NOT NULL,name TEXT,title TEXT,description TEXT,mime_type TEXT,constraint_name TEXT,PRIMARY KEY (table_name,column_name),UNIQUE (table_name,name))";
pub(super) const DATA_COLUMN_CONSTRAINTS_SQL: &str = "CREATE TABLE gpkg_data_column_constraints (constraint_name TEXT NOT NULL,constraint_type TEXT NOT NULL,value TEXT,min NUMERIC,min_is_inclusive BOOLEAN,max NUMERIC,max_is_inclusive BOOLEAN,description TEXT,UNIQUE (constraint_name,constraint_type,value))";
pub(super) const JSON_MIME_TYPE: &str = "application/json";
const SCHEMA_EXTENSION: &str = "http://www.geopackage.org/spec121/#extension_schema";

/// The triggers that keep `gpkg_tile_matrix` valid, as GDAL creates them.
fn tile_matrix_triggers() -> Vec<SchemaObject> {
    let mut out = Vec::new();
    for (column, rule, cond) in [
        ("zoom_level", "zoom_level cannot be less than 0", "(NEW.zoom_level < 0)"),
        ("matrix_width", "matrix_width cannot be less than 1", "(NEW.matrix_width < 1)"),
        ("matrix_height", "matrix_height cannot be less than 1", "(NEW.matrix_height < 1)"),
        ("pixel_x_size", "pixel_x_size must be greater than 0", "NOT (NEW.pixel_x_size > 0)"),
        ("pixel_y_size", "pixel_y_size must be greater than 0", "NOT (NEW.pixel_y_size > 0)"),
    ] {
        for (op, of) in [("insert", "INSERT"), ("update", &*format!("UPDATE OF {column}"))] {
            let name = format!("gpkg_tile_matrix_{column}_{op}");
            out.push(SchemaObject {
                kind: "trigger",
                sql: format!(
                    "CREATE TRIGGER '{name}' BEFORE {of} ON 'gpkg_tile_matrix' FOR EACH ROW BEGIN SELECT RAISE(ABORT, '{op} on table ''gpkg_tile_matrix'' violates constraint: {rule}') WHERE {cond}; END"
                ),
                name,
                table: "gpkg_tile_matrix".into(),
            });
        }
    }
    out
}

/// The triggers that keep a tile table consistent with `gpkg_tile_matrix`, as GDAL creates them.
pub(crate) fn tile_table_triggers(table: &str) -> Vec<SchemaObject> {
    let t = table.replace('\'', "''");
    let q = quote(table);
    let mut out = Vec::new();
    for op in ["insert", "update"] {
        let of = if op == "insert" { "INSERT" } else { "UPDATE OF" };
        let col = |c: &str| if op == "insert" { String::new() } else { format!(" {c}") };
        let zoom = format!("{}_zoom_{op}", table);
        out.push(SchemaObject {
            kind: "trigger",
            sql: format!(
                "CREATE TRIGGER {} BEFORE {of}{} ON {q} FOR EACH ROW BEGIN SELECT RAISE(ABORT, '{op} on table ''{t}'' violates constraint: zoom_level not specified for table in gpkg_tile_matrix') WHERE NOT (NEW.zoom_level IN (SELECT zoom_level FROM gpkg_tile_matrix WHERE lower(table_name) = lower('{t}'))) ; END",
                quote(&zoom),
                col("zoom_level")
            ),
            name: zoom,
            table: table.into(),
        });
        for (c, m) in [("tile_column", "matrix_width"), ("tile_row", "matrix_height")] {
            let name = format!("{table}_{c}_{op}");
            out.push(SchemaObject {
                kind: "trigger",
                sql: format!(
                    "CREATE TRIGGER {} BEFORE {of}{} ON {q} FOR EACH ROW BEGIN SELECT RAISE(ABORT, '{op} on table ''{t}'' violates constraint: {c} cannot be < 0') WHERE (NEW.{c} < 0) ; SELECT RAISE(ABORT, '{op} on table ''{t}'' violates constraint: {c} must by < {m} specified for table and zoom level in gpkg_tile_matrix') WHERE NOT (NEW.{c} < (SELECT {m} FROM gpkg_tile_matrix WHERE lower(table_name) = lower('{t}') AND zoom_level = NEW.zoom_level)); END",
                    quote(&name),
                    col(c)
                ),
                name,
                table: table.into(),
            });
        }
    }
    out
}

/// Rounds down to a float, as SQLite's R-tree stores lower bounds.
pub(super) fn f32_down(d: f64) -> f32 {
    let f = d as f32;
    if f64::from(f) > d { (d * if d < 0.0 { 1.0 + 1.0 / 8_388_608.0 } else { 1.0 - 1.0 / 8_388_608.0 }) as f32 } else { f }
}

/// Rounds up to a float, as SQLite's R-tree stores upper bounds.
pub(super) fn f32_up(d: f64) -> f32 {
    let f = d as f32;
    if f64::from(f) < d { (d * if d < 0.0 { 1.0 - 1.0 / 8_388_608.0 } else { 1.0 + 1.0 / 8_388_608.0 }) as f32 } else { f }
}

/// The most entries in a node of SQLite's R-tree (`RTREE_MAXCELLS`).
const RTREE_MAX_CELLS: usize = 51;
/// The bytes of an R-tree node of two dimensions: the header and 51 cells of 24 bytes.
const RTREE_NODE_SIZE: usize = 4 + 24 * RTREE_MAX_CELLS;

/// An R-tree entry: an id (a feature id, or a child node) and its box `[minx, maxx, miny, maxy]`.
pub(super) type RtreeEntry = (i64, [f32; 4]);

fn union(entries: &[RtreeEntry]) -> [f32; 4] {
    entries.iter().fold([f32::INFINITY, f32::NEG_INFINITY, f32::INFINITY, f32::NEG_INFINITY], |a, (_, b)| {
        [a[0].min(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].max(b[3])]
    })
}

/// Groups entries into nodes of at most 51 by sort-tile-recursive packing, in place: returns
/// where each node starts in `entries`, then their end.
fn str_pack(entries: &mut [RtreeEntry]) -> Vec<usize> {
    let n = entries.len();
    let nodes = n.div_ceil(RTREE_MAX_CELLS).max(1);
    let slices = (nodes as f64).sqrt().ceil() as usize;
    let per_slice = slices * RTREE_MAX_CELLS;
    let cx = |e: &RtreeEntry| f64::from(e.1[0]) + f64::from(e.1[1]);
    let cy = |e: &RtreeEntry| f64::from(e.1[2]) + f64::from(e.1[3]);
    entries.sort_by(|a, b| cx(a).total_cmp(&cx(b)));
    let mut starts = Vec::with_capacity(nodes + 1);
    for (k, slice) in entries.chunks_mut(per_slice).enumerate() {
        slice.sort_by(|a, b| cy(a).total_cmp(&cy(b)));
        starts.extend((0..slice.len()).step_by(RTREE_MAX_CELLS).map(|i| k * per_slice + i));
    }
    starts.push(n);
    starts
}

/// The shadow tables of a two-dimensional SQLite R-tree holding the boxes, built in one go:
/// `(node rows, rowid rows, parent rows)`.
pub(super) type RtreeRows = (Vec<(i64, Vec<Value>)>, Vec<(i64, Vec<Value>)>, Vec<(i64, Vec<Value>)>);

pub(super) fn build_rtree(entries: Vec<RtreeEntry>) -> RtreeRows {
    let tree = Rtree::new(entries);
    (tree.node_rows().collect(), tree.rowid_rows().collect(), tree.parent_rows().collect())
}

/// A two-dimensional SQLite R-tree of boxes, packed: its levels from the leaves up, each the
/// entries of its nodes in order (features in the leaves, and above them the indexes of the
/// children in the level below) and where each node starts. Its shadow tables' rows are made as
/// they are read, so that only the entries are held.
pub(super) struct Rtree {
    levels: Vec<(Vec<RtreeEntry>, Vec<usize>)>,
}

/// An R-tree node's blob: its depth (set on the root only), number of cells and cells, the ids of
/// `cells` offset by `offset`.
fn rtree_node(depth: u16, cells: &[RtreeEntry], offset: i64) -> Vec<u8> {
    let mut b = Vec::with_capacity(RTREE_NODE_SIZE);
    b.extend_from_slice(&depth.to_be_bytes());
    b.extend_from_slice(&(cells.len() as u16).to_be_bytes());
    for (id, bx) in cells {
        b.extend_from_slice(&(id + offset).to_be_bytes());
        for v in bx {
            b.extend_from_slice(&v.to_be_bytes());
        }
    }
    b.resize(RTREE_NODE_SIZE, 0);
    b
}

impl Rtree {
    pub(super) fn new(mut entries: Vec<RtreeEntry>) -> Self {
        let mut levels = Vec::new();
        if entries.is_empty() {
            return Self { levels };
        }
        let starts = str_pack(&mut entries);
        levels.push((entries, starts));
        while let Some((entries, starts)) = levels.last()
            && starts.len() > 2
        {
            // Placeholder ids: the index of the child in its level.
            let mut up: Vec<RtreeEntry> = starts.windows(2).enumerate().map(|(i, w)| (i as i64, union(&entries[w[0]..w[1]]))).collect();
            let starts = str_pack(&mut up);
            levels.push((up, starts));
        }
        Self { levels }
    }

    /// The number of each level's first node: the root is node 1, and each level's nodes follow
    /// those of the level above.
    fn bases(&self) -> Vec<i64> {
        let mut bases = vec![0; self.levels.len()];
        let mut next = 1;
        for (base, (_, starts)) in bases.iter_mut().zip(&self.levels).rev() {
            *base = next;
            next += starts.len() as i64 - 1;
        }
        bases
    }

    /// The rows of the `_node` table, by node number.
    pub(super) fn node_rows(&self) -> Box<sqlite::Rows<'_>> {
        if self.levels.is_empty() {
            return Box::new(std::iter::once((1, vec![Value::Null, Value::Blob(vec![0; RTREE_NODE_SIZE])])));
        }
        let bases = self.bases();
        let depth = self.levels.len() - 1;
        Box::new((0..=depth).rev().flat_map(move |level| {
            let (entries, starts) = &self.levels[level];
            let (base, children) = (bases[level], if level == 0 { 0 } else { bases[level - 1] });
            let d = if level == depth { depth as u16 } else { 0 };
            starts
                .windows(2)
                .enumerate()
                .map(move |(i, w)| (base + i as i64, vec![Value::Null, Value::Blob(rtree_node(d, &entries[w[0]..w[1]], children))]))
        }))
    }

    /// The rows of the `_rowid` table: each feature's leaf, by feature id.
    pub(super) fn rowid_rows(&self) -> impl Iterator<Item = (i64, Vec<Value>)> + use<> {
        let mut leaves: Vec<(i64, i64)> = Vec::new();
        if let Some((entries, starts)) = self.levels.first() {
            let base = self.bases()[0];
            leaves.reserve_exact(entries.len());
            for (i, w) in starts.windows(2).enumerate() {
                leaves.extend(entries[w[0]..w[1]].iter().map(|(id, _)| (*id, base + i as i64)));
            }
        }
        leaves.sort_unstable();
        leaves.into_iter().map(|(id, node)| (id, vec![Value::Null, Value::Int(node)]))
    }

    /// The rows of the `_parent` table: each node's parent, by node number (the root has none).
    pub(super) fn parent_rows(&self) -> Box<sqlite::Rows<'_>> {
        let bases = self.bases();
        Box::new((1..self.levels.len()).rev().flat_map(move |above| {
            let (entries, starts) = &self.levels[above];
            let mut parents = vec![0; self.levels[above - 1].1.len() - 1];
            for (i, w) in starts.windows(2).enumerate() {
                for (child, _) in &entries[w[0]..w[1]] {
                    parents[*child as usize] = bases[above] + i as i64;
                }
            }
            let base = bases[above - 1];
            parents.into_iter().enumerate().map(move |(c, p)| (base + c as i64, vec![Value::Null, Value::Int(p)]))
        }))
    }
}

/// The triggers that keep a layer's `gpkg_ogr_contents` feature count, as GDAL creates them.
pub(super) fn feature_count_triggers(name: &str) -> Vec<SchemaObject> {
    let mut objects = Vec::new();
    let lower = name.replace('\'', "''");
    for (op, sign) in [("insert", "+"), ("delete", "-")] {
        let trigger = format!("trigger_{op}_feature_count_{name}");
        let when = if op == "insert" { "INSERT" } else { "DELETE" };
        objects.push(SchemaObject {
                kind: "trigger",
                sql: format!(
                    "CREATE TRIGGER {} AFTER {when} ON {} BEGIN UPDATE gpkg_ogr_contents SET feature_count = feature_count {sign} 1 WHERE lower(table_name) = lower('{lower}'); END",
                    quote(&trigger),
                    quote(name)
                ),
                name: trigger,
                table: name.into(),
            });
    }
    objects
}

/// The R-tree index of a feature table's geometry column, as GDAL creates it: the packed tree,
/// the names and statements of its shadow tables (`_rowid`, `_node` and `_parent`, whose rows
/// the tree gives), and the virtual table and the triggers that keep it up to date.
pub(super) fn rtree_index(
    table: &str,
    column: &str,
    fid: &str,
    entries: Vec<RtreeEntry>,
) -> (Rtree, [(String, String); 3], Vec<SchemaObject>) {
    let rt = format!("rtree_{table}_{column}");
    let (t, c, r, f) = (quote(table), quote(column), quote(&rt), quote(fid));
    let shadow = |suffix: &str, columns: &str| {
        let name = format!("{rt}_{suffix}");
        let sql = format!("CREATE TABLE {}({columns})", quote(&name));
        (name, sql)
    };
    let tables = [
        shadow("rowid", "rowid INTEGER PRIMARY KEY,nodeno"),
        shadow("node", "nodeno INTEGER PRIMARY KEY,data"),
        shadow("parent", "nodeno INTEGER PRIMARY KEY,parentnode"),
    ];
    let bounds = |g: &str| format!("ST_MinX({g}), ST_MaxX({g}),ST_MinY({g}), ST_MaxY({g})");
    let new = format!("NEW.{c}");
    let triggers = [
        (
            "insert",
            format!(
                "AFTER INSERT ON {t} WHEN (new.{c} NOT NULL AND NOT ST_IsEmpty(NEW.{c})) BEGIN INSERT OR REPLACE INTO {r} VALUES (NEW.{f},{}); END",
                bounds(&new)
            ),
        ),
        (
            "update6",
            format!(
                "AFTER UPDATE OF {c} ON {t} WHEN OLD.{f} = NEW.{f} AND (NEW.{c} NOTNULL AND NOT ST_IsEmpty(NEW.{c})) AND (OLD.{c} NOTNULL AND NOT ST_IsEmpty(OLD.{c})) BEGIN UPDATE {r} SET minx = ST_MinX({new}), maxx = ST_MaxX({new}),miny = ST_MinY({new}), maxy = ST_MaxY({new}) WHERE id = NEW.{f};END"
            ),
        ),
        (
            "update7",
            format!(
                "AFTER UPDATE OF {c} ON {t} WHEN OLD.{f} = NEW.{f} AND (NEW.{c} NOTNULL AND NOT ST_IsEmpty(NEW.{c})) AND (OLD.{c} ISNULL OR ST_IsEmpty(OLD.{c})) BEGIN INSERT INTO {r} VALUES (NEW.{f},{}); END",
                bounds(&new)
            ),
        ),
        (
            "update2",
            format!(
                "AFTER UPDATE OF {c} ON {t} WHEN OLD.{f} = NEW.{f} AND (NEW.{c} ISNULL OR ST_IsEmpty(NEW.{c})) BEGIN DELETE FROM {r} WHERE id = OLD.{f}; END"
            ),
        ),
        (
            "update5",
            format!(
                "AFTER UPDATE ON {t} WHEN OLD.{f} != NEW.{f} AND (NEW.{c} NOTNULL AND NOT ST_IsEmpty(NEW.{c})) BEGIN DELETE FROM {r} WHERE id = OLD.{f}; INSERT OR REPLACE INTO {r} VALUES (NEW.{f},{}); END",
                bounds(&new)
            ),
        ),
        (
            "update4",
            format!(
                "AFTER UPDATE ON {t} WHEN OLD.{f} != NEW.{f} AND (NEW.{c} ISNULL OR ST_IsEmpty(NEW.{c})) BEGIN DELETE FROM {r} WHERE id IN (OLD.{f}, NEW.{f}); END"
            ),
        ),
        ("delete", format!("AFTER DELETE ON {t} WHEN old.{c} NOT NULL BEGIN DELETE FROM {r} WHERE id = OLD.{f}; END")),
    ];
    let mut objects = vec![SchemaObject {
        kind: "table",
        name: rt.clone(),
        table: rt.clone(),
        sql: format!("CREATE VIRTUAL TABLE {r} USING rtree(id, minx, maxx, miny, maxy)"),
    }];
    for (suffix, body) in triggers {
        let name = format!("{rt}_{suffix}");
        objects.push(SchemaObject { kind: "trigger", sql: format!("CREATE TRIGGER {} {body}", quote(&name)), name, table: table.into() });
    }
    (Rtree::new(entries), tables, objects)
}

/// The columns of a layer's table (see [`Builder::layer_columns`]).
pub(crate) struct LayerColumns {
    pub sql: String,
    pub spatial: bool,
    pub srs_id: i64,
    pub type_name: String,
    pub z_hint: i64,
    pub m_hint: i64,
    pub extended_types: u8,
    fid_field: Option<usize>,
    kept: Vec<usize>,
    json_columns: Vec<String>,
}

impl LayerColumns {
    /// A feature's row: its rowid (the `fid` field's value, or `default_rowid`), values, and the
    /// geometry's bounds. In preservation mode the caller validates the field and supplies
    /// the source ID as `default_rowid`.
    pub(crate) fn row(&self, f: &Feature, default_rowid: i64, fields: &[FieldDef]) -> (i64, Vec<Value>, Option<crate::vector::BBox>) {
        let rowid = self.fid_field.and_then(|i| f.attributes.get(i)?.as_i64()).unwrap_or(default_rowid);
        let mut bbox = None;
        let geom = match &f.geometry {
            Some(g) => {
                bbox = g.bbox().filter(|b| b.min_x.is_finite() && b.min_y.is_finite());
                Value::Blob(gpkg_geometry(g, self.srs_id as i32))
            }
            None => Value::Null,
        };
        let mut values = if self.spatial { vec![Value::Null, geom] } else { vec![Value::Null] };
        for &i in &self.kept {
            let t = fields[i].field_type;
            values.push(match f.attributes.get(i).unwrap_or(&FieldValue::Null) {
                FieldValue::Null => Value::Null,
                FieldValue::Integer(x) => Value::Int(*x),
                FieldValue::Float(x) => Value::Real(*x),
                FieldValue::Boolean(b) => Value::Int(i64::from(*b)),
                FieldValue::Blob(b) => Value::Blob(b.clone()),
                FieldValue::DateTime(s) if t == FieldType::DateTime => Value::Text(s.replacen(' ', "T", 1)),
                FieldValue::Text(s) | FieldValue::Date(s) | FieldValue::DateTime(s) => Value::Text(s.clone()),
            });
        }
        (rowid, values, bbox)
    }
}

/// A layer's extent and the R-tree entries of its geometries, accumulated in rowid order.
#[derive(Default)]
pub(crate) struct LayerExtent {
    bounds: Option<[f64; 4]>,
    entries: Vec<RtreeEntry>,
    spilled: Option<spilled::Tree>,
}

impl LayerExtent {
    pub(crate) fn add(&mut self, rowid: i64, bbox: Option<crate::vector::BBox>) {
        if let Some(b) = bbox {
            self.bounds = Some(match self.bounds {
                None => [b.min_x, b.min_y, b.max_x, b.max_y],
                Some(a) => [a[0].min(b.min_x), a[1].min(b.min_y), a[2].max(b.max_x), a[3].max(b.max_y)],
            });
            self.entries.push((rowid, [f32_down(b.min_x), f32_up(b.max_x), f32_down(b.min_y), f32_up(b.max_y)]));
        }
    }
}

/// Validates source IDs and returns the attribute represented by the primary key, if present.
pub(super) fn validate_fids(layer: &Layer, column: &str) -> Result<Option<usize>> {
    let mut fields = layer.schema.fields().iter().enumerate().filter(|(_, f)| f.name.eq_ignore_ascii_case(column));
    let field = fields.next();
    let invalid = |reason| Error::InvalidArgument(format!("GeoPackage layer '{}': {reason}", layer.name));
    if fields.next().is_some() {
        return Err(invalid(format!("multiple attributes match primary key '{column}'")));
    }
    if let Some((_, f)) = field
        && f.field_type != FieldType::Integer
    {
        return Err(invalid(format!("attribute '{}' matching the primary key must be an integer field", f.name)));
    }
    let mut ids = std::collections::HashSet::with_capacity(layer.len());
    for f in &layer.features {
        let id = signed_fid(f);
        if !ids.insert(id) {
            return Err(invalid(format!("duplicate feature ID {id}")));
        }
        if let Some((i, field)) = field {
            match f.attributes.get(i) {
                None | Some(FieldValue::Null) => {}
                Some(FieldValue::Integer(value)) if *value == id => {}
                Some(FieldValue::Integer(value)) => {
                    return Err(invalid(format!("attribute '{}' value {value} conflicts with feature ID {id}", field.name)));
                }
                Some(_) => return Err(invalid(format!("attribute '{}' for feature ID {id} must be an integer or null", field.name))),
            }
        }
    }
    Ok(field.map(|(i, _)| i))
}

/// Writes a table (its rows, then those given) after the tables already written.
pub(crate) type WriteTable<'a> = dyn FnMut(Table, &mut sqlite::Rows) -> Result<BuiltTable> + 'a;

/// A layer's table: its rows, or already written by a [`sqlite::StreamTable`].
pub(crate) enum LayerTable {
    Rows(Table),
    Built(BuiltTable),
}

/// A GeoPackage being built: vector layers and raster tile tables, written in one go.
pub(crate) struct Builder {
    srs: Vec<Vec<Value>>,
    contents: Vec<Vec<Value>>,
    geometry_columns: Vec<Vec<Value>>,
    ogr_contents: Vec<Vec<Value>>,
    extensions: Vec<Vec<Value>>,
    tile_matrix_set: Vec<Vec<Value>>,
    tile_matrix: Vec<Vec<Value>>,
    metadata: Vec<Vec<Value>>,
    metadata_reference: Vec<Vec<Value>>,
    data_columns: Vec<Vec<Value>>,
    coverage: Vec<Vec<Value>>,
    tile_ancillary: Vec<Vec<Value>>,
    relations: Vec<Vec<Value>>,
    tables: Vec<Table>,
    /// Tables already written, each listed before the table of `tables` at its index.
    built: Vec<(usize, BuiltTable)>,
    objects: Vec<SchemaObject>,
    /// Indexes of `CREATE INDEX` statements.
    indexes: Vec<sqlite::Index>,
    /// `sqlite_sequence`: the largest id of each AUTOINCREMENT table.
    sequence: Vec<(String, i64)>,
    names: Vec<String>,
    custom_srs: i64,
    /// The name of the feature id column of the layers added.
    fid_column: String,
}

impl Default for Builder {
    fn default() -> Self {
        Self::new()
    }
}

impl Builder {
    /// A GeoPackage with the undefined and WGS 84 SRSs.
    pub(crate) fn new() -> Self {
        let srs = vec![
            vec![
                Value::Text("Undefined Cartesian SRS".into()),
                Value::Null,
                Value::Text("NONE".into()),
                Value::Int(-1),
                Value::Text("undefined".into()),
                Value::Text("undefined Cartesian coordinate reference system".into()),
            ],
            vec![
                Value::Text("Undefined geographic SRS".into()),
                Value::Null,
                Value::Text("NONE".into()),
                Value::Int(0),
                Value::Text("undefined".into()),
                Value::Text("undefined geographic coordinate reference system".into()),
            ],
            vec![
                Value::Text("WGS 84 geodetic".into()),
                Value::Null,
                Value::Text("EPSG".into()),
                Value::Int(4326),
                Value::Text(WGS84_WKT.into()),
                Value::Text("longitude/latitude coordinates in decimal degrees on the WGS 84 spheroid".into()),
            ],
        ];
        Self {
            srs,
            contents: Vec::new(),
            geometry_columns: Vec::new(),
            ogr_contents: Vec::new(),
            extensions: Vec::new(),
            tile_matrix_set: Vec::new(),
            tile_matrix: Vec::new(),
            metadata: Vec::new(),
            metadata_reference: Vec::new(),
            data_columns: Vec::new(),
            coverage: Vec::new(),
            tile_ancillary: Vec::new(),
            relations: Vec::new(),
            tables: Vec::new(),
            built: Vec::new(),
            objects: tile_matrix_triggers(),
            indexes: Vec::new(),
            sequence: Vec::new(),
            names: Vec::new(),
            custom_srs: 100000,
            fid_column: "fid".into(),
        }
    }

    /// Names the feature id column of the layers added from now on (`fid` by default).
    pub(crate) fn set_fid_column(&mut self, name: &str) {
        self.fid_column = name.to_string();
    }

    /// Reserves a table name (case-insensitively unique).
    pub(crate) fn claim(&mut self, name: &str) -> Result<()> {
        if self.names.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            return Err(Error::InvalidArgument(format!("two tables are named '{name}'")));
        }
        self.names.push(name.to_string());
        Ok(())
    }

    /// The `srs_id` of a CRS, adding it to `gpkg_spatial_ref_sys` when needed. `epsg` is the
    /// code it is known by for sure, and `wkt` the definition to store (by default, the CRS's).
    pub(crate) fn srs_id(&mut self, s: &SpatialRef, epsg: Option<u32>, wkt: Option<String>) -> i64 {
        if s.is_unknown() {
            // GDAL's undefined SRS.
            if !self.srs.iter().any(|r| r[3] == Value::Int(99999)) {
                self.srs.push(vec![
                    Value::Text("Undefined SRS".into()),
                    Value::Null,
                    Value::Text("GDAL".into()),
                    Value::Int(99999),
                    Value::Text(UNDEFINED_WKT.into()),
                    Value::Text("Custom undefined coordinate reference system".into()),
                ]);
            }
            return 99999;
        }
        match epsg {
            Some(4326) => 4326,
            Some(code) => {
                if !self.srs.iter().any(|r| r[2] == Value::Text("EPSG".into()) && r[3] == Value::Int(code as i64)) {
                    self.srs.push(vec![
                        Value::Text(s.name().unwrap_or_else(|| format!("EPSG:{code}"))),
                        Value::Null,
                        Value::Text("EPSG".into()),
                        Value::Int(code as i64),
                        Value::Text(wkt.unwrap_or_default()),
                        Value::Null,
                    ]);
                }
                code as i64
            }
            None => {
                let def = wkt.or_else(|| s.to_file_wkt()).unwrap_or_default();
                if let Some(r) = self.srs.iter().find(|r| r[2] == Value::Text("NONE".into()) && r[4] == Value::Text(def.clone()))
                    && let Value::Int(id) = r[3]
                {
                    return id;
                }
                self.custom_srs += 1;
                self.srs.push(vec![
                    Value::Text(s.name().unwrap_or_else(|| "Unknown".into())),
                    Value::Null,
                    Value::Text("NONE".into()),
                    Value::Int(self.custom_srs),
                    Value::Text(def),
                    Value::Null,
                ]);
                self.custom_srs
            }
        }
    }

    fn extension(&mut self, table: Option<&str>, column: Option<&str>, name: &str, definition: &str, scope: &str) {
        let text = |s: Option<&str>| s.map_or(Value::Null, |s| Value::Text(s.into()));
        let row = vec![text(table), text(column), Value::Text(name.into()), Value::Text(definition.into()), Value::Text(scope.into())];
        if !self.extensions.contains(&row) {
            self.extensions.push(row);
        }
    }

    /// Adds a many-to-many relation of Related Tables between the `fid`s of two tables, whose
    /// pairs go to the mapping table `name`. `kind` is `features` or `attributes`, after the
    /// related table.
    pub(crate) fn add_relation(&mut self, name: &str, base: &str, related: &str, kind: &str, pairs: &[(u32, u32)]) -> Result<()> {
        const EXTENSION: &str = "gpkg_related_tables";
        self.claim(name)?;
        if self.relations.is_empty() {
            self.claim("gpkgext_relations")?;
            // The abstract test A.1.3 asks for `TBD` as the definition.
            self.extension(Some("gpkgext_relations"), None, EXTENSION, "TBD", "read-write");
        }
        self.extension(Some(name), None, EXTENSION, "TBD", "read-write");
        let text = |s: &str| Value::Text(s.into());
        self.relations.push(vec![
            Value::Null,
            text(base),
            text(&self.fid_column),
            text(related),
            text(&self.fid_column),
            text(kind),
            text(name),
        ]);
        let mut contents = vec![text(name), text("attributes"), text(name), text(""), Value::Text(now())];
        contents.extend([Value::Null, Value::Null, Value::Null, Value::Null, Value::Int(0)]);
        self.contents.push(contents);
        self.ogr_contents.push(vec![text(name), Value::Int(pairs.len() as i64)]);
        self.objects.extend(feature_count_triggers(name));
        self.sequence.push((name.into(), pairs.len() as i64));
        let rows = pairs
            .iter()
            .enumerate()
            .map(|(i, (a, b))| (i as i64 + 1, vec![Value::Null, Value::Int(i64::from(*a)), Value::Int(i64::from(*b))]))
            .collect();
        let sql = format!(
            "CREATE TABLE {} ( id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, base_id INTEGER NOT NULL, related_id INTEGER NOT NULL)",
            quote(name)
        );
        self.tables.push(Table { name: name.into(), sql, rows, autoindexes: vec![] });
        Ok(())
    }

    /// Adds an empty attribute table declared by its own statement, with one index.
    pub(super) fn add_declared_table(&mut self, sql: String, index: sqlite::Index) -> Result<()> {
        let name = index.table.clone();
        // SQLite places tables and indexes in the same schema namespace.
        if self.names.iter().any(|n| n.eq_ignore_ascii_case(&name))
            || self.names.iter().any(|n| n.eq_ignore_ascii_case(&index.name))
            || name.eq_ignore_ascii_case(&index.name)
        {
            return Err(Error::InvalidArgument(format!(
                "table '{}' or index '{}' collides with an existing schema name",
                name, index.name
            )));
        }
        self.names.push(name.clone());
        self.names.push(index.name.clone());
        self.contents.push(vec![
            Value::Text(name.clone()),
            Value::Text("attributes".into()),
            Value::Text(name.clone()),
            Value::Null,
            Value::Text(now()),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
        ]);
        self.tables.push(Table { name, sql, rows: Vec::new(), autoindexes: vec![] });
        self.indexes.push(index);
        Ok(())
    }

    /// Adds a vector layer, with its R-tree index.
    pub(crate) fn add_layer(&mut self, layer: &Layer) -> Result<()> {
        self.add_layer_with_options(layer, &Default::default())
    }

    pub(super) fn add_layer_with_options(&mut self, layer: &Layer, options: &VectorWriteOptions) -> Result<()> {
        if let Some(column) = &options.fid_column {
            self.set_fid_column(column);
        }
        let preserve_declared_geometry_type = options.preserve_declared_geometry_type;
        if preserve_declared_geometry_type {
            super::profile::validate_geometry_type(layer.geom_type, &layer.features)?;
        }
        self.claim(&layer.name)?;
        // A layer without geometries, a geometry type or a CRS is an attribute table, as GDAL
        // writes one.
        let all_none = layer.features.iter().all(|f| f.geometry.is_none());
        // The geometry type the features share, as GDAL declares it (GEOMETRY when they differ).
        let declared = if preserve_declared_geometry_type || all_none { layer.geom_type } else { super::uniform_type(layer) };
        let (has_z, missing_z, has_m, missing_m) = layer
            .features
            .iter()
            .filter_map(|f| f.geometry.as_ref())
            .map(crate::vector::geometry_dims)
            .fold((false, false, false, false), |a, b| (a.0 || b.0, a.1 || !b.0, a.2 || b.1, a.3 || !b.1));
        // Columns: a field named fid holding unique integers gives the feature ids, as in GDAL.
        let fields = layer.schema.fields();
        let fid_field = if options.preserve_fid {
            validate_fids(layer, &self.fid_column)?
        } else {
            fields.iter().position(|f| f.name.eq_ignore_ascii_case(&self.fid_column) && f.field_type == FieldType::Integer).filter(|&i| {
                let mut ids: Vec<i64> = layer.features.iter().filter_map(|f| f.attributes.get(i)?.as_i64()).collect();
                let n = ids.len();
                ids.sort_unstable();
                ids.dedup();
                n == layer.len() && ids.len() == n
            })
        };
        let small = |i: usize| layer.features.iter().filter_map(|ft| ft.attributes.get(i)?.as_i64()).all(|v| i32::try_from(v).is_ok());
        let mut cols = self.layer_columns(layer, all_none, declared, has_z, fid_field, small)?;
        cols.z_hint = super::profile::dimension_hint(has_z, missing_z);
        if preserve_declared_geometry_type && declared.is_none() && cols.spatial && has_z {
            cols.z_hint = 2;
        }
        cols.m_hint = super::profile::dimension_hint(has_m, missing_m);
        cols.extended_types =
            layer.features.iter().filter_map(|f| f.geometry.as_ref()).fold(0u8, |mask, g| mask | super::profile::extended_geom_mask(g));

        // Rows (with each geometry's bounds) are encoded in parallel, then combined in order.
        let encoded = crate::par::map_range(layer.len(), |n| {
            let feature = &layer.features[n];
            let rowid = if options.preserve_fid { signed_fid(feature) } else { n as i64 + 1 };
            cols.row(feature, rowid, fields)
        });
        let mut rows = Vec::with_capacity(layer.len());
        let mut extent = LayerExtent::default();
        for (rowid, values, bbox) in encoded {
            extent.add(rowid, bbox);
            rows.push((rowid, values));
        }
        rows.sort_by_key(|(id, _)| *id);
        let mut max_fid = rows.last().map_or(0, |(id, _)| *id);
        if options.preserve_fid {
            // Keep sqlite_sequence non-negative when every preserved ID is negative.
            max_fid = max_fid.max(0);
        }
        let count = layer.len();
        let table = Table { name: layer.name.clone(), sql: cols.sql.clone(), rows, autoindexes: vec![] };
        self.finish_layer(&layer.name, &cols, count, max_fid, extent, LayerTable::Rows(table), None)?;
        Ok(())
    }

    /// The columns of a layer's table, as GDAL creates them: `fid`, the geometry column of a
    /// spatial layer (declared with `declared`, GEOMETRY when `None`), and the fields but
    /// `fid_field`, integers as MEDIUMINT when `small` says they fit 32 bits.
    ///
    /// A field other than `fid_field` named as the key column (ignoring case) is refused, as
    /// GDAL 3.12 refuses to create it: it cannot hold the feature IDs, and renaming it would
    /// give it a name the caller did not choose. A field named as the geometry column or as an
    /// earlier field is renamed with a numeric suffix, with a warning.
    pub(crate) fn layer_columns(
        &mut self,
        layer: &Layer,
        all_none: bool,
        declared: Option<GeometryType>,
        has_z: bool,
        fid_field: Option<usize>,
        small: impl Fn(usize) -> bool,
    ) -> Result<LayerColumns> {
        let s = SpatialRef::from_layer(layer);
        let spatial = !(all_none && layer.geom_type.is_none() && s.is_unknown());
        let srs_id = if spatial { self.srs_id(&s, super::trusted_epsg(layer), super::output_wkt(layer)) } else { 0 };
        let type_name = declared.map_or("GEOMETRY".to_string(), |t| t.as_str().to_ascii_uppercase());
        let fields = layer.schema.fields();
        // Column order: primary key is column 0, and for spatial tables `geom` is column 1.
        // `stream::drop_geometry` relies on this layout when stripping a NULL geometry column.
        let mut col_names: Vec<String> = vec![self.fid_column.clone()];
        let mut kept = Vec::new();
        let mut json_columns = Vec::new();
        let mut sql =
            format!("CREATE TABLE {} ( {} INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL", quote(&layer.name), quote(&self.fid_column));
        if spatial {
            if self.fid_column.eq_ignore_ascii_case("geom") {
                return Err(Error::InvalidArgument(format!(
                    "GeoPackage layer '{}': primary key column '{}' conflicts with the geometry column; \
                     choose another key with the FID layer creation option (FID=NAME)",
                    layer.name, self.fid_column
                )));
            }
            col_names.push("geom".into());
            sql.push_str(&format!(", \"geom\" {type_name}"));
        }
        for (i, f) in fields.iter().enumerate() {
            if Some(i) == fid_field {
                continue;
            }
            if f.name.eq_ignore_ascii_case(&self.fid_column) {
                let reason = if f.field_type == FieldType::Integer {
                    "its values are not unique and non-null"
                } else {
                    "it is not an integer field"
                };
                return Err(Error::InvalidArgument(format!(
                    "GeoPackage layer '{}': field '{}' has the name of the primary key column '{}' but cannot hold the \
                     feature IDs ({reason}); name the key column otherwise with the FID layer creation option \
                     (FID=NAME), or rename the field",
                    layer.name, f.name, self.fid_column
                )));
            }
            let mut name = f.name.clone();
            let mut n = 1;
            while col_names.iter().any(|c| c.eq_ignore_ascii_case(&name)) {
                name = format!("{}_{n}", f.name);
                n += 1;
            }
            if name != f.name {
                crate::warnings::warn(format!(
                    "GeoPackage layer '{}': field '{}' is written as '{name}', as its name is already taken",
                    layer.name, f.name
                ));
            }
            let t = match f.field_type {
                FieldType::Integer => {
                    // DBF widths >= 10 declare Integer64, irrespective of current values.
                    if f.width < 10 && small(i) { "MEDIUMINT".to_string() } else { "INTEGER".to_string() }
                }
                FieldType::Float => "REAL".into(),
                FieldType::Boolean => "BOOLEAN".into(),
                FieldType::Date => "DATE".into(),
                FieldType::DateTime => "DATETIME".into(),
                FieldType::Blob => "BLOB".into(),
                FieldType::Text | FieldType::Json if f.width > 0 => format!("TEXT({})", f.width),
                _ => "TEXT".into(),
            };
            sql.push_str(&format!(", {} {t}", quote(&name)));
            if f.field_type == FieldType::Json {
                json_columns.push(name.clone());
            }
            col_names.push(name);
            kept.push(i);
        }
        sql.push(')');
        Ok(LayerColumns {
            sql,
            spatial,
            srs_id,
            type_name,
            z_hint: i64::from(has_z),
            m_hint: 0,
            extended_types: 0,
            fid_field,
            kept,
            json_columns,
        })
    }

    /// Records a layer's table and its metadata: `gpkg_contents` with the extent,
    /// `gpkg_geometry_columns`, `gpkg_ogr_contents` and its triggers, the sequence, and the
    /// R-tree of the geometries' bounds. With `write`, the R-tree's tables are handed to it to be
    /// written as they are built (after the layer's table), rather than kept.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish_layer(
        &mut self,
        name: &str,
        cols: &LayerColumns,
        count: usize,
        max_fid: i64,
        extent: LayerExtent,
        table: LayerTable,
        mut write: Option<&mut WriteTable>,
    ) -> Result<()> {
        if !cols.json_columns.is_empty() {
            if self.data_columns.is_empty() {
                for table in ["gpkg_data_columns", "gpkg_data_column_constraints"] {
                    self.claim(table)?;
                    self.extension(Some(table), None, "gpkg_schema", SCHEMA_EXTENSION, "read-write");
                }
            }
            self.data_columns.extend(cols.json_columns.iter().map(|column| {
                vec![
                    Value::Text(name.into()),
                    Value::Text(column.clone()),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Text(JSON_MIME_TYPE.into()),
                    Value::Null,
                ]
            }));
        }
        let b = extent.bounds.map(|b| b.map(Value::Real)).unwrap_or([Value::Null, Value::Null, Value::Null, Value::Null]);
        let [min_x, min_y, max_x, max_y] = b;
        let (spatial, srs_id) = (cols.spatial, cols.srs_id);
        self.contents.push(vec![
            Value::Text(name.into()),
            Value::Text(if spatial { "features" } else { "attributes" }.into()),
            Value::Text(name.into()),
            Value::Text(String::new()),
            Value::Text(now()),
            min_x,
            min_y,
            max_x,
            max_y,
            Value::Int(srs_id),
        ]);
        if spatial {
            self.geometry_columns.push(vec![
                Value::Text(name.into()),
                Value::Text("geom".into()),
                Value::Text(cols.type_name.clone()),
                Value::Int(srs_id),
                Value::Int(cols.z_hint),
                Value::Int(cols.m_hint),
            ]);
            const EXTENDED_DECLS: &[&str] =
                &["CIRCULARSTRING", "COMPOUNDCURVE", "CURVEPOLYGON", "MULTICURVE", "MULTISURFACE", "CURVE", "SURFACE"];
            if EXTENDED_DECLS.contains(&cols.type_name.as_str()) {
                let ext = format!("gpkg_geom_{}", cols.type_name);
                self.extension(Some(name), Some("geom"), &ext, GEOM_TYPES_EXTENSION, "read-write");
            }
            for ext_name in super::profile::extended_geom_names(cols.extended_types) {
                let ext = format!("gpkg_geom_{ext_name}");
                self.extension(Some(name), Some("geom"), &ext, GEOM_TYPES_EXTENSION, "read-write");
            }
        }
        self.ogr_contents.push(vec![Value::Text(name.into()), Value::Int(count as i64)]);
        self.objects.extend(feature_count_triggers(name));
        self.sequence.push((name.into(), max_fid));
        match table {
            LayerTable::Rows(t) => self.tables.push(t),
            LayerTable::Built(b) => self.built.push((self.tables.len(), b)),
        }
        if spatial {
            let (tree, rtree_tables, rtree_objects) = rtree_index(name, "geom", &self.fid_column, extent.entries);
            self.extension(
                Some(name),
                Some("geom"),
                "gpkg_rtree_index",
                "http://www.geopackage.org/spec120/#extension_rtree",
                "write-only",
            );
            let [rowid, node, parent] = rtree_tables;
            if let Some(mut tree) = extent.spilled {
                let write = write
                    .as_deref_mut()
                    .ok_or_else(|| crate::Error::InvalidArgument("spilled R-tree requires streamed table output".into()))?;
                for built in tree.write([rowid, node, parent], write)? {
                    self.built.push((self.tables.len(), built));
                }
            } else {
                let shadow: [(_, Box<sqlite::Rows>); 3] =
                    [(rowid, Box::new(tree.rowid_rows())), (node, tree.node_rows()), (parent, tree.parent_rows())];
                for ((name, sql), mut rows) in shadow {
                    let t = Table { name, sql, rows: Vec::new(), autoindexes: vec![] };
                    match &mut write {
                        None => self.tables.push(Table { rows: rows.collect(), ..t }),
                        Some(write) => {
                            let built = write(t, &mut rows)?;
                            self.built.push((self.tables.len(), built));
                        }
                    }
                }
            }
            self.objects.extend(rtree_objects);
        }
        Ok(())
    }

    /// Adds a tile table: its `gpkg_contents` row (`data_type` is `tiles` or
    /// `2d-gridded-coverage`), tile matrix set and matrices, and tiles
    /// `(zoom_level, tile_column, tile_row, tile_data)`. Returns the tiles' ids, in order.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn add_tiles(
        &mut self,
        name: &str,
        data_type: &str,
        srs_id: i64,
        extent: [f64; 4],
        matrix_set: [f64; 4],
        matrices: &[(i64, i64, i64, i64, i64, f64, f64)],
        tiles: Vec<(i64, i64, i64, Vec<u8>)>,
    ) -> Result<Vec<i64>> {
        self.claim(name)?;
        self.contents.push(vec![
            Value::Text(name.into()),
            Value::Text(data_type.into()),
            Value::Text(name.into()),
            Value::Text(String::new()),
            Value::Text(now()),
            Value::Real(extent[0]),
            Value::Real(extent[1]),
            Value::Real(extent[2]),
            Value::Real(extent[3]),
            Value::Int(srs_id),
        ]);
        self.tile_matrix_set.push(vec![
            Value::Text(name.into()),
            Value::Int(srs_id),
            Value::Real(matrix_set[0]),
            Value::Real(matrix_set[1]),
            Value::Real(matrix_set[2]),
            Value::Real(matrix_set[3]),
        ]);
        for &(zoom, mw, mh, tw, th, px, py) in matrices {
            self.tile_matrix.push(vec![
                Value::Text(name.into()),
                Value::Int(zoom),
                Value::Int(mw),
                Value::Int(mh),
                Value::Int(tw),
                Value::Int(th),
                Value::Real(px),
                Value::Real(py),
            ]);
        }
        let mut ids = Vec::with_capacity(tiles.len());
        let rows: Vec<(i64, Vec<Value>)> = tiles
            .into_iter()
            .enumerate()
            .map(|(i, (z, c, r, data))| {
                ids.push(i as i64 + 1);
                (i as i64 + 1, vec![Value::Null, Value::Int(z), Value::Int(c), Value::Int(r), Value::Blob(data)])
            })
            .collect();
        self.sequence.push((name.into(), rows.len() as i64));
        self.tables.push(Table {
            name: name.into(),
            sql: format!(
                "CREATE TABLE {} (id INTEGER PRIMARY KEY AUTOINCREMENT,zoom_level INTEGER NOT NULL,tile_column INTEGER NOT NULL,tile_row INTEGER NOT NULL,tile_data BLOB NOT NULL,UNIQUE (zoom_level, tile_column, tile_row))",
                quote(name)
            ),
            rows,
            autoindexes: vec![vec![1, 2, 3]],
        });
        self.objects.extend(tile_table_triggers(name));
        Ok(ids)
    }

    /// Declares a tile table a 2D gridded coverage, with its ancillary rows: the coverage's
    /// `(datatype, scale, offset, data_null)` and each tile's `(id, scale, offset, min, max,
    /// mean, std_dev)`.
    pub(crate) fn add_coverage(
        &mut self,
        name: &str,
        coverage: (&str, f64, f64, Option<f64>),
        tiles: Vec<(i64, f64, f64, [Option<f64>; 4])>,
    ) {
        let (datatype, scale, offset, null) = coverage;
        // The extension asks for the WGS 84 3D SRS, which GDAL defines without a WKT 1 form.
        if !self.srs.iter().any(|r| r[3] == Value::Int(4979)) {
            self.srs.push(vec![
                Value::Text("WGS 84 3D".into()),
                Value::Null,
                Value::Text("EPSG".into()),
                Value::Int(4979),
                Value::Text("undefined".into()),
                Value::Null,
            ]);
        }
        self.coverage.push(vec![
            Value::Null,
            Value::Text(name.into()),
            Value::Text(datatype.into()),
            Value::Real(scale),
            Value::Real(offset),
            Value::Real(1.0),
            null.map_or(Value::Null, Value::Real),
            Value::Text("grid-value-is-area".into()),
            Value::Null,
            Value::Text("Height".into()),
            Value::Text("Height".into()),
        ]);
        for (id, scale, offset, stats) in tiles {
            let mut row = vec![Value::Null, Value::Text(name.into()), Value::Int(id), Value::Real(scale), Value::Real(offset)];
            row.extend(stats.map(|v| v.map_or(Value::Null, Value::Real)));
            self.tile_ancillary.push(row);
        }
        self.extension(Some("gpkg_2d_gridded_coverage_ancillary"), None, "gpkg_2d_gridded_coverage", COVERAGE_EXTENSION, "read-write");
        self.extension(Some("gpkg_2d_gridded_tile_ancillary"), None, "gpkg_2d_gridded_coverage", COVERAGE_EXTENSION, "read-write");
        self.extension(Some(name), Some("tile_data"), "gpkg_2d_gridded_coverage", COVERAGE_EXTENSION, "read-write");
    }

    /// Attaches GDAL's metadata XML (`<GDALMultiDomainMetadata>`) to a table.
    pub(crate) fn add_metadata(&mut self, table: &str, xml: String) {
        let id = self.metadata.len() as i64 + 1;
        self.metadata.push(vec![
            Value::Null,
            Value::Text("dataset".into()),
            Value::Text("http://gdal.org".into()),
            Value::Text("text/xml".into()),
            Value::Text(xml),
        ]);
        self.metadata_reference.push(vec![
            Value::Text("table".into()),
            Value::Text(table.into()),
            Value::Null,
            Value::Null,
            Value::Text(now()),
            Value::Int(id),
            Value::Null,
        ]);
        self.extension(Some("gpkg_metadata"), None, "gpkg_metadata", METADATA_EXTENSION, "read-write");
        self.extension(Some("gpkg_metadata_reference"), None, "gpkg_metadata", METADATA_EXTENSION, "read-write");
    }

    /// What the layers added so far contribute, for adding them to an existing file: the rows
    /// of `gpkg_spatial_ref_sys` (the SRS id being `organization_coordsys_id`), `gpkg_contents`,
    /// `gpkg_geometry_columns`, `gpkg_ogr_contents` and `gpkg_extensions` (in the columns of the
    /// tables this module creates), the tables (features and R-tree shadow tables), the schema
    /// objects (triggers and R-tree virtual tables) and the `sqlite_sequence` entries.
    pub(crate) fn into_layer_parts(self) -> LayerParts {
        LayerParts {
            srs: self.srs,
            contents: self.contents,
            geometry_columns: self.geometry_columns,
            ogr_contents: self.ogr_contents,
            extensions: self.extensions,
            data_columns: self.data_columns,
            tables: self.tables,
            objects: self.objects.into_iter().filter(|o| o.table != "gpkg_tile_matrix").collect(),
            sequence: self.sequence,
        }
    }

    /// Writes the file.
    pub(crate) fn finish(self) -> Result<Vec<u8>> {
        let (page1, rest) = self.finish_parts(2)?;
        Ok([page1, rest].concat())
    }

    /// The parts of the file when pages 2 to `base - 1` hold the tables already written: page 1,
    /// and the pages from `base` on (see [`sqlite::write_database_parts`]).
    pub(crate) fn finish_parts(self, base: u32) -> Result<(Vec<u8>, Vec<u8>)> {
        let numbered =
            |rows: Vec<Vec<Value>>| -> Vec<(i64, Vec<Value>)> { rows.into_iter().enumerate().map(|(i, r)| (i as i64 + 1, r)).collect() };
        // srs_id is the rowid of gpkg_spatial_ref_sys.
        let mut srs_rows: Vec<(i64, Vec<Value>)> = self
            .srs
            .into_iter()
            .map(|r| {
                let id = match &r[3] {
                    Value::Int(code) => *code,
                    _ => 0,
                };
                (id, r)
            })
            .collect();
        srs_rows.sort_by_key(|(id, _)| *id);
        let table = |name: &str, sql: &str, rows: Vec<(i64, Vec<Value>)>, autoindexes: Vec<Vec<usize>>| Table {
            name: name.into(),
            sql: sql.into(),
            rows,
            autoindexes,
        };
        let mut sequence = self.sequence;
        let mut tables = vec![
            table("gpkg_spatial_ref_sys", SRS_SQL, srs_rows, vec![]),
            table("gpkg_contents", CONTENTS_SQL, numbered(self.contents), vec![vec![0], vec![2]]),
            table("gpkg_ogr_contents", OGR_CONTENTS_SQL, numbered(self.ogr_contents), vec![vec![0]]),
            table("gpkg_geometry_columns", GEOMETRY_COLUMNS_SQL, numbered(self.geometry_columns), vec![vec![0, 1], vec![0]]),
            table("gpkg_tile_matrix_set", TILE_MATRIX_SET_SQL, numbered(self.tile_matrix_set), vec![vec![0]]),
            table("gpkg_tile_matrix", TILE_MATRIX_SQL, numbered(self.tile_matrix), vec![vec![0, 1]]),
            table("gpkg_extensions", EXTENSIONS_SQL, numbered(self.extensions), vec![vec![0, 1, 2]]),
        ];
        if !self.metadata.is_empty() {
            tables.push(table("gpkg_metadata", METADATA_SQL, numbered(self.metadata), vec![]));
            tables.push(table("gpkg_metadata_reference", METADATA_REFERENCE_SQL, numbered(self.metadata_reference), vec![]));
        }
        if !self.data_columns.is_empty() {
            tables.push(table("gpkg_data_columns", DATA_COLUMNS_SQL, numbered(self.data_columns), vec![vec![0, 1], vec![0, 2]]));
            tables.push(table("gpkg_data_column_constraints", DATA_COLUMN_CONSTRAINTS_SQL, vec![], vec![vec![0, 1, 2]]));
        }
        if !self.coverage.is_empty() {
            sequence.push(("gpkg_2d_gridded_coverage_ancillary".into(), self.coverage.len() as i64));
            sequence.push(("gpkg_2d_gridded_tile_ancillary".into(), self.tile_ancillary.len() as i64));
            tables.push(table("gpkg_2d_gridded_coverage_ancillary", COVERAGE_SQL, numbered(self.coverage), vec![vec![1]]));
            tables.push(table("gpkg_2d_gridded_tile_ancillary", TILE_ANCILLARY_SQL, numbered(self.tile_ancillary), vec![vec![1, 2]]));
        }
        if !self.relations.is_empty() {
            sequence.push(("gpkgext_relations".into(), self.relations.len() as i64));
            tables.push(table("gpkgext_relations", RELATIONS_SQL, numbered(self.relations), vec![vec![6]]));
        }
        let offset = tables.len();
        tables.extend(self.tables);
        let built: Vec<(usize, BuiltTable)> = self.built.into_iter().map(|(at, b)| (at + offset, b)).collect();
        let seq = numbered(sequence.into_iter().map(|(n, max)| vec![Value::Text(n), Value::Int(max)]).collect());
        tables.push(table("sqlite_sequence", "CREATE TABLE sqlite_sequence(name,seq)", seq, vec![]));
        // GeoPackage 1.4: application id "GPKG", user version 10400.
        sqlite::write_database_parts(&tables, &built, &self.indexes, &self.objects, 10400, 0x4750_4B47, base)
    }
}

/// The parts of a GeoPackage that vector layers make: see [`Builder::into_layer_parts`].
pub(crate) struct LayerParts {
    pub srs: Vec<Vec<Value>>,
    pub contents: Vec<Vec<Value>>,
    pub geometry_columns: Vec<Vec<Value>>,
    pub ogr_contents: Vec<Vec<Value>>,
    pub extensions: Vec<Vec<Value>>,
    pub data_columns: Vec<Vec<Value>>,
    pub tables: Vec<Table>,
    pub objects: Vec<SchemaObject>,
    pub sequence: Vec<(String, i64)>,
}

/// Writes layers as a GeoPackage whose feature id columns are named `fid_column`.
pub(crate) fn write_with_fid(layers: &[Layer], path: &str, fid_column: &str) -> Result<()> {
    let mut b = Builder::new();
    b.set_fid_column(fid_column);
    for layer in layers {
        b.add_layer(layer)?;
    }
    std::fs::write(path, b.finish()?)?;
    Ok(())
}

/// Encodes layers as a GeoPackage file.
pub fn to_bytes(layers: &[Layer]) -> Result<Vec<u8>> {
    to_bytes_with_geometry_types(layers, false)
}

/// Encodes layers while optionally retaining declared geometry types, including GEOMETRY.
pub fn to_bytes_with_geometry_types(layers: &[Layer], preserve_declared_geometry_type: bool) -> Result<Vec<u8>> {
    to_bytes_with_options(layers, &VectorWriteOptions { preserve_declared_geometry_type, ..Default::default() })
}

pub(crate) fn to_bytes_with_options(layers: &[Layer], options: &VectorWriteOptions) -> Result<Vec<u8>> {
    let mut b = Builder::new();
    for layer in layers {
        b.add_layer_with_options(layer, options)?;
    }
    b.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector::{Coord, Feature, FieldDef};

    /// The R-tree as it was built whole, before its rows were made as they are read.
    fn old_str_pack(mut entries: Vec<RtreeEntry>) -> Vec<Vec<RtreeEntry>> {
        let n = entries.len();
        let nodes = n.div_ceil(RTREE_MAX_CELLS).max(1);
        let slices = (nodes as f64).sqrt().ceil() as usize;
        let per_slice = slices * RTREE_MAX_CELLS;
        let cx = |e: &RtreeEntry| f64::from(e.1[0]) + f64::from(e.1[1]);
        let cy = |e: &RtreeEntry| f64::from(e.1[2]) + f64::from(e.1[3]);
        entries.sort_by(|a, b| cx(a).total_cmp(&cx(b)));
        let mut out = Vec::with_capacity(nodes);
        for slice in entries.chunks_mut(per_slice) {
            slice.sort_by(|a, b| cy(a).total_cmp(&cy(b)));
            out.extend(slice.chunks(RTREE_MAX_CELLS).map(<[RtreeEntry]>::to_vec));
        }
        out
    }

    fn old_rtree(entries: Vec<RtreeEntry>) -> RtreeRows {
        let encode = |depth: u16, cells: &[RtreeEntry]| {
            let mut b = Vec::with_capacity(RTREE_NODE_SIZE);
            b.extend_from_slice(&depth.to_be_bytes());
            b.extend_from_slice(&(cells.len() as u16).to_be_bytes());
            for (id, bx) in cells {
                b.extend_from_slice(&id.to_be_bytes());
                for v in bx {
                    b.extend_from_slice(&v.to_be_bytes());
                }
            }
            b.resize(RTREE_NODE_SIZE, 0);
            b
        };
        let (mut nodes, mut rowids, mut parents) = (Vec::new(), Vec::new(), Vec::new());
        if entries.is_empty() {
            nodes.push((1, vec![Value::Null, Value::Blob(vec![0; RTREE_NODE_SIZE])]));
            return (nodes, rowids, parents);
        }
        // Levels from the leaves up; node numbers are given once the root (node 1) is known.
        let mut levels: Vec<Vec<Vec<RtreeEntry>>> = vec![old_str_pack(entries)];
        while levels.last().is_some_and(|l| l.len() > 1) {
            let last = levels.last().map(Vec::as_slice).unwrap_or_default();
            // Placeholder ids: the index of the child in its level.
            let up: Vec<RtreeEntry> = last.iter().enumerate().map(|(i, cells)| (i as i64, union(cells))).collect();
            levels.push(old_str_pack(up));
        }
        // Number the nodes from the root down.
        let depth = levels.len() - 1;
        let mut numbers: Vec<Vec<i64>> = levels.iter().map(|l| vec![0; l.len()]).collect();
        let mut next = 1;
        for level in (0..levels.len()).rev() {
            for n in numbers[level].iter_mut() {
                *n = next;
                next += 1;
            }
        }
        for (level, nodes_at) in levels.iter().enumerate() {
            for (i, cells) in nodes_at.iter().enumerate() {
                let me = numbers[level][i];
                let cells: Vec<RtreeEntry> = if level == 0 {
                    for (id, _) in cells {
                        rowids.push((*id, vec![Value::Null, Value::Int(me)]));
                    }
                    cells.clone()
                } else {
                    cells
                        .iter()
                        .map(|(child, bx)| {
                            let child = numbers[level - 1][*child as usize];
                            parents.push((child, vec![Value::Null, Value::Int(me)]));
                            (child, *bx)
                        })
                        .collect()
                };
                let d = if level == depth { depth as u16 } else { 0 };
                nodes.push((me, vec![Value::Null, Value::Blob(encode(d, &cells))]));
            }
        }
        nodes.sort_by_key(|(n, _)| *n);
        rowids.sort_by_key(|(n, _)| *n);
        parents.sort_by_key(|(n, _)| *n);
        (nodes, rowids, parents)
    }

    #[test]
    fn xyz_closed_rings_keep_the_last_m_without_an_extra_vertex() {
        let coords = [(0., 0., 1., 10.), (2., 0., 2., 20.), (0., 2., 3., 30.), (0., 0., 1., 90.)]
            .into_iter()
            .map(|(x, y, z, m)| Coord { x, y, z: Some(z), m: Some(m) })
            .collect();
        let geometry = Geometry::Polygon { exterior: crate::vector::Ring(coords), interiors: vec![] };
        let mut bytes = Vec::new();
        super::super::wkb::write_iso_wkb(&mut bytes, &geometry);
        assert_eq!(u32::from_le_bytes(bytes[9..13].try_into().unwrap()), 4);
        let last: Vec<_> = bytes[bytes.len() - 32..].as_chunks::<8>().0.iter().map(|v| f64::from_le_bytes(*v)).collect();
        assert_eq!(last, vec![0., 0., 1., 90.]);
    }

    #[test]
    fn vertical_closing_edge_appends_closing_vertex_in_wkb() {
        let coords = [(0., 0., 1.), (1., 1., 1.), (0., 0., 0.)].into_iter().map(|(x, y, z)| Coord::xyz(x, y, z)).collect();
        let geometry = Geometry::Polygon { exterior: crate::vector::Ring(coords), interiors: vec![] };
        let mut bytes = Vec::new();
        super::super::wkb::write_iso_wkb(&mut bytes, &geometry);
        assert_eq!(u32::from_le_bytes(bytes[9..13].try_into().unwrap()), 4);
        let last: Vec<_> = bytes[bytes.len() - 24..].as_chunks::<8>().0.iter().map(|v| f64::from_le_bytes(*v)).collect();
        assert_eq!(last, vec![0., 0., 1.]);

        let zm_coords = [(0., 0., 1., 10.), (2., 0., 2., 20.), (0., 2., 3., 30.), (0., 0., 9., 90.)]
            .into_iter()
            .map(|(x, y, z, m)| Coord { x, y, z: Some(z), m: Some(m) })
            .collect();
        let geometry = Geometry::Polygon { exterior: crate::vector::Ring(zm_coords), interiors: vec![] };
        bytes.clear();
        super::super::wkb::write_iso_wkb(&mut bytes, &geometry);
        assert_eq!(u32::from_le_bytes(bytes[9..13].try_into().unwrap()), 5);
        let last: Vec<_> = bytes[bytes.len() - 32..].as_chunks::<8>().0.iter().map(|v| f64::from_le_bytes(*v)).collect();
        assert_eq!(last, vec![0., 0., 1., 10.]);
    }

    #[test]
    fn rtree_rows_are_those_built_whole() {
        // Up to four levels, with boxes in no order and repeated.
        for n in [0, 1, 51, 52, 2601, 2602, 140_000] {
            let entries: Vec<RtreeEntry> = (0..n)
                .map(|i: i64| {
                    let (x, y) = (((i * 7919) % 1000) as f32, ((i * 104_729) % 997) as f32 / 3.0);
                    (i + 1, [x, x + (i % 5) as f32, y, y + 1.0])
                })
                .collect();
            let (nodes, rowids, parents) = build_rtree(entries.clone());
            let want = old_rtree(entries);
            assert!(nodes == want.0 && rowids == want.1 && parents == want.2, "{n} entries");
        }
    }

    #[test]
    fn retains_declared_wide_integer_fields() {
        let mut layer = Layer::new("places");
        layer.add_field(FieldDef::new("population", FieldType::Integer).width(10));
        layer.push(Feature { fid: 1, geometry: None, attributes: vec![FieldValue::Integer(42)] });
        let mut builder = Builder::new();
        let columns = builder.layer_columns(&layer, true, None, false, None, |_| true).unwrap();
        assert!(columns.sql.contains("\"population\" INTEGER"), "{}", columns.sql);
    }

    #[test]
    fn reads_back_with_wbvector() {
        let mut l = Layer::new("my layer").with_epsg(32633);
        l.add_field(FieldDef::new("name", FieldType::Text));
        l.add_field(FieldDef::new("n", FieldType::Integer));
        for i in 0..3000 {
            let g = Geometry::polygon(vec![Coord::xy(i as f64, 0.0), Coord::xy(i as f64 + 1.0, 0.0), Coord::xy(i as f64, 1.0)], vec![]);
            l.push(Feature {
                fid: i,
                geometry: Some(g),
                attributes: vec![FieldValue::Text(format!("feature {i}")), FieldValue::Integer(i as i64)],
            });
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.gpkg");
        let path = path.to_str().unwrap();
        write(&[l.clone()], path).unwrap();
        assert_eq!(crate::list_layers(path).unwrap(), ["my layer"]);
        let back = crate::open_vector(path, &crate::VectorOpenOptions { layers: vec!["my layer".into()], ..Default::default() })
            .unwrap()
            .layers
            .remove(0);
        assert_eq!(back.len(), 3000);
        assert_eq!(back.crs_epsg(), Some(32633));
        assert_eq!(back.features[2999].geometry, l.features[2999].geometry);
    }

    /// Every object of a file (its schema entry and, for a table, its rows) but for the time of
    /// writing (`gpkg_contents.last_change`) and the page the object is on.
    fn contents(path: &str) -> Vec<(String, String, String, String)> {
        let db = crate::drivers::sqlite::Db::new(std::fs::read(path).unwrap()).unwrap();
        let mut out: Vec<_> = db
            .schema()
            .unwrap()
            .into_iter()
            .map(|(kind, name, table, root, sql)| {
                let mut rows = String::new();
                if kind == "table" && root != 0 {
                    let mut t = db.table(&name).unwrap();
                    if let Some(c) = t.column("last_change") {
                        t.rows.iter_mut().for_each(|r| r[c] = crate::drivers::sqlite::Value::Null);
                    }
                    rows = format!("{:?}", t.rows);
                }
                (kind, name, format!("{table} {sql}"), rows)
            })
            .collect();
        out.sort();
        out
    }

    /// [`write`] makes the tables and rows [`to_bytes`] makes: layers of every kind (several chunks of
    /// points, wide integers and Z, mixed geometry types, an attribute table, an empty layer, a
    /// `fid` field that the sink cannot stream), but for the time of writing and the order of the pages.
    #[test]
    fn write_makes_the_whole_layer_writers_file() {
        let mut points = Layer::new("points").with_epsg(4326);
        points.add_field(FieldDef::new("name", FieldType::Text));
        points.add_field(FieldDef::new("n", FieldType::Integer));
        points.add_field(FieldDef::new("x", FieldType::Float));
        for i in 0..70_000i64 {
            let g = match i {
                69_999 => Some(Geometry::point_z(1.0, 2.0, 3.0)), // the only Z, in the last chunk
                _ if i % 5 == 0 => None,
                _ => Some(Geometry::point(i as f64 * 0.001, -(i as f64) * 0.0005)),
            };
            let n = if i == 3 { 1 << 40 } else { i };
            let attributes = vec![
                if i % 7 == 0 { FieldValue::Null } else { FieldValue::Text(format!("p{i}")) },
                FieldValue::Integer(n),
                FieldValue::Float(i as f64 / 3.0),
            ];
            points.push(Feature { fid: i as u64, geometry: g, attributes });
        }
        let mut mixed = Layer::new("mixed").with_epsg(32633);
        mixed.add_field(FieldDef::new("k", FieldType::Integer));
        let line = Geometry::line_string(vec![Coord::xyz(0.0, 0.0, 1.0), Coord::xyz(5.0, 5.0, 2.0)]);
        let ring = vec![Coord::xy(0.0, 0.0), Coord::xy(4.0, 0.0), Coord::xy(0.0, 4.0)];
        for (i, g) in [Geometry::point(1.0, 2.0), line, Geometry::polygon(ring, vec![])].into_iter().enumerate() {
            mixed.push(Feature { fid: i as u64, geometry: Some(g), attributes: vec![FieldValue::Integer(i as i64)] });
        }
        let mut table = Layer::new("table");
        table.add_field(FieldDef::new("label", FieldType::Text));
        table.push(Feature { fid: 0, geometry: None, attributes: vec![FieldValue::Text("a".into())] });
        let empty = Layer::new("empty").with_epsg(4326);
        let mut keyed = Layer::new("keyed").with_epsg(4326);
        keyed.add_field(FieldDef::new("fid", FieldType::Integer));
        keyed.push(Feature { fid: 0, geometry: Some(Geometry::point(1.0, 1.0)), attributes: vec![FieldValue::Integer(7)] });

        let dir = tempfile::tempdir().unwrap();
        for layers in [vec![points], vec![mixed.clone(), table.clone(), empty.clone()], vec![keyed], vec![mixed, table, empty]] {
            let path = dir.path().join("t.gpkg");
            let path = path.to_str().unwrap();
            write(&layers, path).unwrap();
            let whole = dir.path().join("whole.gpkg");
            let whole = whole.to_str().unwrap();
            std::fs::write(whole, to_bytes(&layers).unwrap()).unwrap();
            assert_eq!(contents(path), contents(whole));
        }
        let leftovers = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(leftovers, 2, "only the two outputs are left in their directory");
    }

    /// A file is written as it is, not replaced: a writable file in a directory that is not, and
    /// a device that cannot be seeked or renamed over.
    #[cfg(unix)]
    #[test]
    fn write_goes_into_the_target_file_itself() {
        use std::os::unix::fs::PermissionsExt;
        let mut layer = Layer::new("points").with_epsg(4326);
        layer.add_field(FieldDef::new("n", FieldType::Integer));
        layer.push(Feature { fid: 0, geometry: Some(Geometry::point(1.0, 2.0)), attributes: vec![FieldValue::Integer(1)] });
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        let target = locked.join("out.gpkg");
        std::fs::write(&target, b"old").unwrap();
        let link = dir.path().join("link.gpkg");
        std::fs::hard_link(&target, &link).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let written = write(std::slice::from_ref(&layer), target.to_str().unwrap());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        written.unwrap();
        // The hard link sees it: the file was not replaced by another.
        assert_eq!(std::fs::read(&link).unwrap(), std::fs::read(&target).unwrap());
        assert_eq!(
            crate::open_vector(link.to_str().unwrap(), &crate::VectorOpenOptions { layers: vec!["points".into()], ..Default::default() })
                .unwrap()
                .layers[0]
                .len(),
            1
        );
        write(std::slice::from_ref(&layer), "/dev/null").unwrap();
    }

    /// An existing file that can be written but not read is overwritten, as `fs::write` does.
    #[cfg(unix)]
    #[test]
    fn write_overwrites_a_write_only_file() {
        use std::os::unix::fs::PermissionsExt;
        let mut layer = Layer::new("points").with_epsg(4326);
        layer.push(Feature { fid: 0, geometry: Some(Geometry::point(1.0, 2.0)), attributes: vec![] });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.gpkg");
        std::fs::write(&path, b"old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o200)).unwrap();
        write(std::slice::from_ref(&layer), path.to_str().unwrap()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            crate::open_vector(path.to_str().unwrap(), &crate::VectorOpenOptions { layers: vec!["points".into()], ..Default::default() })
                .unwrap()
                .layers[0]
                .len(),
            1
        );
    }

    /// A write that fails leaves an existing file as it was, as when the whole file is built
    /// before it is written: here a layer named as the table that a JSON field adds, which only
    /// shows once the layers' tables are written.
    #[test]
    fn a_failed_write_leaves_the_existing_file() {
        let mut json = Layer::new("data").with_epsg(4326);
        json.add_field(FieldDef::new("doc", FieldType::Json));
        json.push(Feature { fid: 0, geometry: Some(Geometry::point(1.0, 2.0)), attributes: vec![FieldValue::Text("{}".into())] });
        let mut taken = Layer::new("gpkg_data_columns").with_epsg(4326);
        taken.push(Feature { fid: 0, geometry: Some(Geometry::point(1.0, 2.0)), attributes: vec![] });
        let layers = [taken, json];
        assert!(to_bytes(&layers).is_err(), "the whole-layer writer refuses the layers");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.gpkg");
        std::fs::write(&path, b"existing").unwrap();
        assert!(write(&layers, path.to_str().unwrap()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"existing");
    }

    #[test]
    fn curved_geometries_roundtrip_and_pass_gpkg_validation() {
        use crate::drivers::vector::wkt;
        let cases = [
            ("circ", GeometryType::CircularString, "CIRCULARSTRING (1 0, 0 1, 0 -1)"),
            ("circ_z", GeometryType::CircularString, "CIRCULARSTRING Z (0 0 10, 1 1 20, 2 0 30)"),
            ("comp", GeometryType::CompoundCurve, "COMPOUNDCURVE ((0 0, 1 0), CIRCULARSTRING (1 0, 2 1, 3 0))"),
            (
                "cpoly",
                GeometryType::CurvePolygon,
                "CURVEPOLYGON (COMPOUNDCURVE ((0 0, 4 0), CIRCULARSTRING (4 0, 5 1, 4 2), (4 2, 0 2, 0 0)), (1 0.5, 2 0.5, 2 1.5, 1 1.5, 1 0.5))",
            ),
            ("mcurve", GeometryType::MultiCurve, "MULTICURVE ((0 0, 1 1), CIRCULARSTRING (1 1, 2 2, 3 1))"),
            (
                "msurf",
                GeometryType::MultiSurface,
                "MULTISURFACE (((0 0, 1 0, 1 1, 0 0)), CURVEPOLYGON (CIRCULARSTRING (10 0, 12 0, 10 0)))",
            ),
        ];
        let mut layers = Vec::new();
        for (name, gt, text) in cases {
            let mut l = Layer::new(name).with_geom_type(gt).with_epsg(32632);
            l.add_field(FieldDef::new("label", FieldType::Text));
            let g = wkt::parse(text).unwrap();
            l.add_feature(Some(g), &[("label", FieldValue::Text(name.into()))]).unwrap();
            layers.push(l);
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("curves.gpkg");
        let path_str = path.to_str().unwrap();
        write(&layers, path_str).unwrap();

        // Streamed and whole-layer writers must produce identical schema, extensions, and rows.
        let whole_path = dir.path().join("curves_whole.gpkg");
        std::fs::write(&whole_path, to_bytes(&layers).unwrap()).unwrap();
        assert_eq!(contents(path_str), contents(whole_path.to_str().unwrap()));

        // OGC GeoPackage validation must pass with zero violations.
        let report = crate::validate_gpkg(path_str, &Default::default()).unwrap();
        assert!(report.is_valid, "GPKG violations: {:?}", report.errors);

        // Read back and verify exact geometry types, control points, and spatial filter on arc bulge.
        let ds = crate::open_vector(path_str, &Default::default()).unwrap();
        assert_eq!(ds.layers.len(), cases.len());
        for (got, expected) in ds.layers.iter().zip(&layers) {
            assert_eq!(got.geom_type, expected.geom_type, "layer {}", expected.name);
            assert_eq!(got.features[0].geometry, expected.features[0].geometry, "layer {}", expected.name);
        }
        // Spatial filter hitting only the (-1, 0) bulge of the 3/4 circle (control points are (1,0), (0,1), (0,-1)).
        let filtered = crate::open_vector(
            path_str,
            &crate::VectorOpenOptions { layers: vec!["circ".into()], spatial_filter: Some((-1.05, -0.1, -0.9, 0.1)), ..Default::default() },
        )
        .unwrap();
        assert_eq!(filtered.layers[0].len(), 1, "R-tree must include exact circular arc envelope at (-1, 0)");
    }
}
