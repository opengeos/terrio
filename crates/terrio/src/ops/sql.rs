// Written to match the behavior of:
//   GDAL v3.13.3:
//     ogr/swq.cpp
//     ogr/ogrsf_frmts/generic/ogr_gensql.cpp
// No code is translated from these sources.

//! A subset of OGR SQL: attribute filter expressions (`-where`) and simple `SELECT` statements.
//!
//! Expressions support comparisons (`=`, `!=`, `<>`, `<`, `<=`, `>`, `>=`), `AND`, `OR`, `NOT`,
//! parentheses, `IN (...)`, `LIKE` and `ILIKE` with `%` and `_` (and `ESCAPE`), `IS [NOT] NULL`,
//! `BETWEEN`, arithmetic (`+ - * / %`), string concatenation (`||`), numeric and string literals.
//! Field names are matched case-insensitively and may be double-quoted; the special field `FID`
//! is the feature id. As in OGR SQL, comparisons with nulls are false, `LIKE` is case-sensitive
//! and `ILIKE` is not.
//!
//! ```
//! use terrio::ops::sql::Expression;
//! let e = Expression::parse("pop_est > 1e8 AND continent IN ('Asia', 'Africa')").unwrap();
//! assert_eq!(e.fields(), vec!["pop_est", "continent"]);
//! ```

use crate::ops::vector_filter::GeometryConversion;
use crate::vector::{Feature, FieldValue, Layer, Schema};
use crate::{Error, Result};
use std::cmp::Ordering;

mod grouped;
mod select;
mod spatial;
pub(crate) use select::execute as select_query;

/// Runs a read-only `SELECT` using terrio's OGR SQL subset, preserving source geometry, CRS
/// and feature IDs. Supports field selection/aliases, WHERE, one ORDER BY field, and LIMIT.
/// FROM must name an input layer (case-insensitively). Supports computed expressions, single-field
/// DISTINCT, COUNT/SUM/AVG/MIN/MAX summaries and same-dataset attribute LEFT JOINs.
/// GROUP BY accepts attribute fields and selected summaries, with ordering by selected output
/// fields/aliases. Spatial functions support planar area, length, intersects, buffer, centroid
/// and EPSG transforms; see the SQL guide for the defined subset and numerical tolerances.
/// DISTINCT, GROUP BY and summaries discard geometry. Output field names must be unique.
///
/// ```no_run
/// let ds = terrio::open_vector("countries.gpkg", &Default::default())?;
/// let result = terrio::ops::sql::query(&ds.layers,
///     "SELECT ADMIN, POP_EST AS population FROM countries WHERE POP_EST > 1e7 ORDER BY POP_EST DESC LIMIT 10")?;
/// terrio::write_vector(&[result], "largest.gpkg", &Default::default())?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn query(layers: &[Layer], statement: &str) -> Result<Layer> {
    let mut select = Select::parse(statement)?;
    select.strict_output_names = true;
    if !layers.iter().any(|l| l.name.eq_ignore_ascii_case(&select.from)) {
        return Err(Error::InvalidArgument(format!("SQL: no layer named '{}'", select.from)));
    }
    let (layer, _) = super::vector_filter::run_select(layers, &select, select.limit)?;
    Ok(layer)
}

/// [`query`] on the layers of the vector dataset at `path`. A single-layer query on a GeoParquet
/// file, local or remote (a URL or `s3://`), passes its WHERE clause to the reader, which skips
/// the row groups whose column statistics exclude it and decodes the other columns of matching
/// rows only; feature IDs stay the file's. Remotely (with the `remote` feature), the filter
/// columns of the row groups kept are fetched together, then the other columns of the groups with
/// matching rows. On a GeoPackage on disk, the reader streams the table a page at a time and
/// decodes the geometries of matching rows only. Other queries, archives, other formats and
/// GeoPackages at a URL read their layers whole, as [`crate::open_vector`] does.
///
/// ```no_run
/// let result = terrio::ops::sql::query_path(
///     "countries.parquet",
///     "SELECT ADMIN FROM countries WHERE POP_EST > 1e7",
///     &Default::default(),
/// )?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn query_path(path: &str, statement: &str, options: &crate::VectorOpenOptions) -> Result<Layer> {
    query_path_with(path, statement, options, None)
}

/// [`query`], with the geometries of the result converted as `ogr2ogr -sql ... -nlt` converts
/// them (see [`GeometryConversion`]). As in GDAL's OGR SQL dialect (checked with GDAL 3.13.3), a
/// query keeps the layer's geometry without naming it; [`GeometryConversion::NoGeometry`]
/// (`-nlt NONE`) drops it.
///
/// ```
/// use terrio::ops::vector_filter::GeometryConversion;
/// use terrio::{FieldDef, FieldType, FieldValue, Geometry, Layer};
/// let mut layer = Layer::new("t");
/// layer.add_field(FieldDef::new("a", FieldType::Integer));
/// layer.add_feature(Some(Geometry::point(1.0, 2.0)), &[("a", FieldValue::Integer(1))]).unwrap();
/// let kept = terrio::ops::sql::query_with(&[layer.clone()], "SELECT a FROM t", None)?;
/// assert!(kept.features[0].geometry.is_some());
/// let dropped = terrio::ops::sql::query_with(&[layer], "SELECT a FROM t", Some(GeometryConversion::NoGeometry))?;
/// assert!(dropped.features[0].geometry.is_none() && dropped.geom_type.is_none());
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn query_with(layers: &[Layer], statement: &str, geometry_type: Option<GeometryConversion>) -> Result<Layer> {
    convert_result(query(layers, statement)?, geometry_type)
}

/// [`query_path`], with the geometries of the result converted as [`query_with`] converts them.
/// A GeoParquet file, local or remote, is read with the columns the query names only, and the
/// geometry column when the result holds the geometry or the query refers to it: with
/// [`GeometryConversion::NoGeometry`], an attribute query fetches no geometry column chunk.
///
/// ```no_run
/// use terrio::ops::vector_filter::GeometryConversion;
/// let parcels = terrio::ops::sql::query_path_with(
///     "https://example.com/parcels.parquet",
///     "SELECT foglio, particella FROM parcels WHERE foglio = '0001'",
///     &Default::default(),
///     Some(GeometryConversion::NoGeometry),
/// )?;
/// # Ok::<(), terrio::Error>(())
/// ```
pub fn query_path_with(
    path: &str,
    statement: &str,
    options: &crate::VectorOpenOptions,
    geometry_type: Option<GeometryConversion>,
) -> Result<Layer> {
    #[cfg(any(feature = "parquet", feature = "sqlite"))]
    if let Some(layer) = filtered_layer(path, statement, options, geometry_type != Some(GeometryConversion::NoGeometry))? {
        return convert_result(query(&[layer], statement)?, geometry_type);
    }
    query_with(&crate::open_vector(path, options)?.into_resolved_layers(), statement, geometry_type)
}

/// A query's result with its geometries converted (see [`query_with`]).
fn convert_result(layer: Layer, geometry_type: Option<GeometryConversion>) -> Result<Layer> {
    if geometry_type.is_none() {
        return Ok(layer);
    }
    let options = super::vector_filter::VectorTranslateOptions { geometry_type, ..Default::default() };
    let mut out = super::vector_filter::translate_owned(vec![layer], &options)?;
    Ok(out.remove(0))
}

/// The layer a single-layer query with a WHERE clause reads from a GeoParquet file or a
/// GeoPackage, its rows already filtered; `None` when the query or the file is not one, or the
/// reader cannot evaluate the clause (spatial functions, unknown fields), which then applies to
/// the layer read whole. A GeoParquet file is read with the columns the query names only (see
/// [`Select::reads`]), with or without a WHERE clause, and without its geometry column when the
/// result does not hold the geometry (`keep_geometry` false, or a summary) and the query does
/// not refer to it.
#[cfg(any(feature = "parquet", feature = "sqlite"))]
fn filtered_layer(path: &str, statement: &str, options: &crate::VectorOpenOptions, keep_geometry: bool) -> Result<Option<Layer>> {
    let Ok(select) = Select::parse(statement) else { return Ok(None) };
    if !select.joins.is_empty() {
        return Ok(None);
    }
    // Names qualified by the layer's name or alias are bound as the query binds them.
    let filter = select.filter.as_ref().map(|f| Expression(select::normalize(f.0.clone(), &select)));
    let reads = select.reads();
    // GeoParquet files qualify on disk and remote (their predicate pass fetches the filter
    // columns of the row groups together); GeoPackages on disk only: a URL's table, read by
    // range requests a prefetch at a time, takes longer than the download it would replace.
    let location = crate::vfs::Location::parse(path);
    #[cfg(remote)]
    let remote = location.remote().is_some();
    #[cfg(not(remote))]
    let remote = false;
    let driver = crate::formats::VectorDriver::for_extension(&location.file_name());
    let gpkg = driver == Some(crate::formats::VectorDriver::GPKG);
    if !driver.is_some_and(|d| {
        matches!(d, crate::formats::VectorDriver::Parquet | crate::formats::VectorDriver::GPKG) && crate::stream::can_read_stream(d)
    }) || !((remote && !gpkg) || std::path::Path::new(path).is_file())
    {
        return Ok(None);
    }
    // Without a WHERE clause, only a GeoParquet file the query reads part of is read here: some of
    // its fields, or not its geometry.
    let partial = !reads.all_fields || !(reads.geometry && keep_geometry);
    if filter.is_none() && (gpkg || !partial) {
        return Ok(None);
    }
    // A GeoPackage with a hot journal is read whole, as before: the stream reads the file's pages
    // as they are. So is one the stream fails to open, whatever the error (a write-ahead log,
    // say): the whole read reports what is wrong with it. So is a GeoParquet file the stream
    // fails to open for a query without a WHERE clause, which the whole read used to take (with
    // GDAL as a fallback where it is built in).
    #[cfg(feature = "sqlite")]
    if gpkg && crate::drivers::sqlite_edit::has_hot_journal(std::path::Path::new(path))? {
        return Ok(None);
    }
    let readers = match crate::stream::open_layers(path, options, crate::stream::DEFAULT_CHUNK) {
        Err(_) if gpkg || filter.is_none() => return Ok(None),
        readers => readers?,
    };
    let Some(mut reader) = readers.into_iter().find(|r| r.layer().name.eq_ignore_ascii_case(&select.from)) else {
        return Ok(None);
    };
    // Only a clause the reader cannot bind falls back to the whole read; read errors surface.
    if let Some(filter) = &filter {
        if filter.bind(&reader.layer().schema).is_err() {
            return Ok(None);
        }
        reader.filter_attributes(filter)?;
    }
    narrow_to_reads(&mut reader, &reads, reads.geometry && keep_geometry)?;
    reader.read_all().map(Some)
}

/// Narrows `reader` to the fields a query reads (all with `*`), and leaves its geometry unread
/// unless `geometry` is set or the query refers to it, when its source can (a GeoParquet file).
/// Names resolve as the query binds them: `geometry` and `FID` are the geometry and the feature
/// id unless a field has that name (matched without case, as the binder matches it). A name
/// that is none of these leaves the reader as it is, for the query to report.
#[cfg(any(feature = "parquet", feature = "sqlite"))]
fn narrow_to_reads(reader: &mut crate::stream::FeatureReader, reads: &Reads, mut geometry: bool) -> Result<()> {
    let schema = &reader.layer().schema;
    let mut fields = Vec::new();
    for name in &reads.names {
        let pseudo = |special: &str| name.eq_ignore_ascii_case(special) && field_index(schema, name).is_none();
        if pseudo("geometry") {
            geometry = true;
        } else if !pseudo("FID") {
            if crate::stream::field_indices(schema, std::slice::from_ref(name)).is_err() {
                return Ok(());
            }
            fields.push(name.clone());
        }
    }
    // Sources that cannot skip columns (a GeoPackage) return `false` and are read whole: the
    // query selects its fields and geometry from the full rows.
    if !reads.all_fields {
        let keep = crate::stream::field_indices(schema, &fields)?;
        reader.narrow(&keep)?;
    }
    if !geometry {
        reader.skip_geometry()?;
    }
    Ok(())
}

/// A parsed expression, not yet bound to a layer's fields.
#[derive(Debug, Clone, PartialEq)]
pub struct Expression(Expr);

/// An expression bound to a layer's schema, ready to evaluate on its features.
#[derive(Debug, Clone)]
pub struct BoundExpression(Expr);

/// A parsed `SELECT` statement: `SELECT fields FROM layer [WHERE ...] [ORDER BY field [ASC|DESC]]
/// [LIMIT n]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    /// Legacy name/alias view of ordinary or computed columns; excludes wildcards and summaries.
    pub columns: Vec<(String, Option<String>)>,
    /// The layer to read.
    pub from: String,
    /// The `WHERE` clause.
    pub filter: Option<Expression>,
    /// `ORDER BY field`, with `true` for descending order.
    pub order_by: Option<(String, bool)>,
    /// `LIMIT n`.
    pub limit: Option<usize>,
    /// Whether to return unique values of one selected field, without geometry.
    pub distinct: bool,
    /// Attribute fields used as grouping keys (SQLite-style, case-sensitive strings).
    pub group_by: Vec<String>,
    items: Vec<select::Item>,
    joins: Vec<select::Join>,
    alias: Option<String>,
    source_epsg: Option<u32>,
    strict_output_names: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum Expr {
    /// A field by name (unbound).
    Field(String),
    /// A field by index in the schema (bound).
    Index(usize),
    /// The feature id.
    Fid,
    Geometry,
    Call(String, Vec<Expr>),
    Transform(Box<Expr>, spatial::Transform),
    Literal(Value),
    Not(Box<Expr>),
    Neg(Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        escape: Option<char>,
        negated: bool,
        insensitive: bool,
    },
    In {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum BinOp {
    And,
    Or,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Concat,
}

/// A value during evaluation.
#[derive(Debug, Clone, PartialEq)]
enum Value {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
    Blob(Vec<u8>),
    Geometry(Box<crate::vector::Geometry>),
}

impl Value {
    fn from_field(v: &FieldValue) -> Value {
        match v {
            FieldValue::Integer(i) => Value::Int(*i),
            FieldValue::Float(f) => Value::Float(*f),
            FieldValue::Boolean(b) => Value::Int(*b as i64),
            FieldValue::Text(s) | FieldValue::Date(s) | FieldValue::DateTime(s) => Value::Text(s.clone()),
            FieldValue::Blob(b) => Value::Blob(b.clone()),
            FieldValue::Null => Value::Null,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            Value::Text(s) => s.trim().parse().ok(),
            Value::Null | Value::Blob(_) | Value::Geometry(_) => None,
        }
    }

    fn to_text(&self) -> String {
        match self {
            Value::Int(i) => i.to_string(),
            Value::Float(f) => f.to_string(),
            Value::Text(s) => s.clone(),
            Value::Null | Value::Blob(_) | Value::Geometry(_) => String::new(),
        }
    }

    fn truthy(&self) -> bool {
        match self {
            Value::Int(i) => *i != 0,
            Value::Float(f) => *f != 0.0,
            Value::Text(s) => !s.is_empty(),
            Value::Blob(b) => !b.is_empty(),
            Value::Null | Value::Geometry(_) => false,
        }
    }
}

/// The result of evaluating a predicate, following OGR SQL: a truth value plus a null flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Truth {
    value: bool,
    null: bool,
}

const NULL_TRUTH: Truth = Truth { value: false, null: true };

impl Truth {
    fn of(value: bool) -> Self {
        Truth { value, null: false }
    }
}

impl Expression {
    /// Parses an expression. Standalone binding supports attributes only.
    pub fn parse(text: &str) -> Result<Self> {
        let tokens = tokenize(text)?;
        let mut p = Parser { tokens, pos: 0, depth: 0 };
        let e = p.expr()?;
        if p.pos < p.tokens.len() {
            return Err(syntax(format!("unexpected '{}'", p.tokens[p.pos])));
        }
        Ok(Expression(e))
    }

    /// The field names the expression refers to, in order of appearance (without `FID`).
    pub fn fields(&self) -> Vec<&str> {
        let mut out = Vec::new();
        collect_fields(&self.0, &mut out);
        out
    }

    /// Binds field names to a layer's schema, matching them case-insensitively. Fails when a field
    /// does not exist.
    pub fn bind(&self, schema: &Schema) -> Result<BoundExpression> {
        Ok(BoundExpression(scalar(bind_context(&self.0, schema, false)?)?))
    }
}

impl BoundExpression {
    /// Whether a feature satisfies the expression.
    pub fn matches(&self, feature: &Feature) -> bool {
        truth(&self.0, feature).value
    }

    /// Conservatively checks column ranges. Unknown expressions and coercions keep the group.
    #[cfg(feature = "parquet")]
    pub(crate) fn may_match_ranges(&self, range: impl Fn(usize) -> Option<(FieldValue, FieldValue)>) -> bool {
        fn comparison(op: BinOp, a: &Expr, b: &Expr, range: &impl Fn(usize) -> Option<(FieldValue, FieldValue)>) -> bool {
            let (Expr::Index(i), Expr::Literal(literal)) = (a, b) else { return true };
            let Some((min, max)) = range(*i) else { return true };
            let (min, max) = (Value::from_field(&min), Value::from_field(&max));
            let (lo, hi) = match (&min, &max, literal) {
                (Value::Text(min), Value::Text(max), Value::Text(v)) => {
                    // Parquet strings use byte ordering, OGR predicates ASCII case folding.
                    // Equality can bound all case variants. Ordered comparisons are safe for
                    // digit-only literals; other strings may reorder across ASCII punctuation.
                    if op == BinOp::Eq {
                        return min <= &v.to_ascii_lowercase() && max >= &v.to_ascii_uppercase();
                    }
                    if v.is_empty() || !v.bytes().all(|c| c.is_ascii_digit()) {
                        return true;
                    }
                    (min.cmp(v), max.cmp(v))
                }
                (Value::Int(_) | Value::Float(_), Value::Int(_) | Value::Float(_), Value::Int(_) | Value::Float(_)) => {
                    let (Some(lo), Some(hi)) = (compare_predicate(&min, literal), compare_predicate(&max, literal)) else { return true };
                    (lo, hi)
                }
                _ => return true,
            };
            match op {
                BinOp::Eq => lo != Ordering::Greater && hi != Ordering::Less,
                BinOp::Lt => lo == Ordering::Less,
                BinOp::Le => lo != Ordering::Greater,
                BinOp::Gt => hi == Ordering::Greater,
                BinOp::Ge => hi != Ordering::Less,
                _ => true,
            }
        }
        fn visit(e: &Expr, range: &impl Fn(usize) -> Option<(FieldValue, FieldValue)>) -> bool {
            match e {
                Expr::Binary(BinOp::And, a, b) => visit(a, range) && visit(b, range),
                Expr::Binary(BinOp::Or, a, b) => visit(a, range) || visit(b, range),
                Expr::Binary(op, a, b) => {
                    if matches!(a.as_ref(), Expr::Literal(_)) {
                        let reversed = match op {
                            BinOp::Lt => BinOp::Gt,
                            BinOp::Le => BinOp::Ge,
                            BinOp::Gt => BinOp::Lt,
                            BinOp::Ge => BinOp::Le,
                            x => *x,
                        };
                        comparison(reversed, b, a, range)
                    } else {
                        comparison(*op, a, b, range)
                    }
                }
                Expr::Between { expr, low, high, negated: false } => {
                    comparison(BinOp::Ge, expr, low, range) && comparison(BinOp::Le, expr, high, range)
                }
                Expr::In { expr, list, negated: false } => list.iter().any(|v| comparison(BinOp::Eq, expr, v, range)),
                _ => true,
            }
        }
        visit(&self.0, &range)
    }
}

impl Select {
    /// Parses a `SELECT` statement.
    pub fn parse(text: &str) -> Result<Self> {
        let tokens = tokenize(text)?;
        let mut p = Parser { tokens, pos: 0, depth: 0 };
        p.expect_keyword("SELECT")?;
        let distinct = p.eat_keyword("DISTINCT");
        let mut columns = Vec::new();
        let mut items = Vec::new();
        loop {
            let item = select::Item::parse(&mut p)?;
            if let select::Item::Column(expr, alias) = &item {
                columns.push((
                    match expr {
                        Expr::Field(n) => n.clone(),
                        _ => format!("FIELD_{}", items.len() + 1),
                    },
                    alias.clone(),
                ));
            }
            items.push(item);
            if !p.eat(&Token::Comma) {
                break;
            }
        }
        if items == [select::Item::Star(None)] {
            columns.clear();
        }
        p.expect_keyword("FROM")?;
        let from = p.identifier()?;
        let alias = select::table_alias(&mut p)?;
        let mut joins = Vec::new();
        while p.is_keyword(0, "LEFT") || p.is_keyword(0, "JOIN") {
            p.eat_keyword("LEFT");
            p.eat_keyword("OUTER");
            p.expect_keyword("JOIN")?;
            let layer = p.identifier()?;
            let alias = select::table_alias(&mut p)?;
            p.expect_keyword("ON")?;
            let left = p.identifier()?;
            if !p.eat(&Token::Op("=")) {
                return Err(syntax("JOIN requires an equality of attribute fields".into()));
            }
            let right = p.identifier()?;
            joins.push(select::Join { layer, alias, left, right });
        }
        let filter = if p.eat_keyword("WHERE") { Some(Expression(p.expr()?)) } else { None };
        let mut group_by = Vec::new();
        if p.eat_keyword("GROUP") {
            p.expect_keyword("BY")?;
            loop {
                group_by.push(p.identifier()?);
                if !p.eat(&Token::Comma) {
                    break;
                }
            }
        }
        let mut order_by = None;
        if p.eat_keyword("ORDER") {
            p.expect_keyword("BY")?;
            let field = p.identifier()?;
            let desc = if p.eat_keyword("DESC") {
                true
            } else {
                p.eat_keyword("ASC");
                false
            };
            order_by = Some((field, desc));
        }
        let mut limit = None;
        if p.eat_keyword("LIMIT") {
            match p.next() {
                Some(Token::Int(n)) if n >= 0 => limit = Some(n as usize),
                _ => return Err(syntax("LIMIT needs a non-negative integer".into())),
            }
        }
        if p.pos < p.tokens.len() {
            return Err(syntax(format!("unexpected '{}'", p.tokens[p.pos])));
        }
        Ok(Select {
            columns,
            from,
            filter,
            order_by,
            limit,
            distinct,
            group_by,
            items,
            joins,
            alias,
            source_epsg: None,
            strict_output_names: false,
        })
    }

    /// What a query of one layer reads from it (see [`Reads`]). Joined layers are not counted:
    /// the caller reads a query with joins whole.
    fn reads(&self) -> Reads {
        let field = |name: &str| Expr::Field(select::primary_name(name, self).to_owned());
        let mut expressions = Vec::new();
        let mut all_fields = false;
        for item in &self.items {
            match item {
                select::Item::Star(_) => all_fields = true,
                select::Item::Column(e, _) => expressions.push(select::normalize(e.clone(), self)),
                select::Item::Aggregate(_, name, _, _) => expressions.extend(name.as_deref().map(field)),
            }
        }
        expressions.extend(self.filter.as_ref().map(|f| select::normalize(f.0.clone(), self)));
        expressions.extend(self.order_by.as_ref().map(|(name, _)| field(name)));
        expressions.extend(self.group_by.iter().map(|name| field(name)));
        let mut names = Vec::new();
        for e in &expressions {
            collect_fields(e, &mut names);
        }
        let summary = self.items.iter().any(|i| matches!(i, select::Item::Aggregate(..)));
        let geometry = !summary && !self.distinct && self.group_by.is_empty();
        Reads { names: names.into_iter().map(str::to_owned).collect(), all_fields, geometry }
    }
}

/// What a query of one layer reads from it (see [`Select::reads`]).
struct Reads {
    /// The names the query refers to: fields, and `geometry` or `FID`, as written.
    names: Vec<String>,
    /// Whether it reads every field (`*`).
    all_fields: bool,
    /// Whether the result holds the layer's geometry, which OGR SQL selects without the query
    /// naming it, except in DISTINCT, GROUP BY and summary queries.
    geometry: bool,
}

fn syntax(msg: String) -> Error {
    Error::InvalidArgument(format!("SQL: {msg}"))
}

fn collect_fields<'a>(e: &'a Expr, out: &mut Vec<&'a str>) {
    match e {
        Expr::Field(name) => {
            if !out.contains(&name.as_str()) {
                out.push(name);
            }
        }
        Expr::Index(_) | Expr::Fid | Expr::Literal(_) => {}
        Expr::Geometry => {
            if !out.contains(&"geometry") {
                out.push("geometry");
            }
        }
        Expr::Call(_, args) => args.iter().for_each(|e| collect_fields(e, out)),
        Expr::Transform(e, _) => collect_fields(e, out),
        Expr::Not(a) | Expr::Neg(a) | Expr::IsNull { expr: a, .. } => collect_fields(a, out),
        Expr::Binary(_, a, b) | Expr::Like { expr: a, pattern: b, .. } => {
            collect_fields(a, out);
            collect_fields(b, out);
        }
        Expr::In { expr, list, .. } => {
            collect_fields(expr, out);
            list.iter().for_each(|x| collect_fields(x, out));
        }
        Expr::Between { expr, low, high, .. } => {
            collect_fields(expr, out);
            collect_fields(low, out);
            collect_fields(high, out);
        }
    }
}

/// The index of a field, matched case-insensitively.
pub(crate) fn field_index(schema: &Schema, name: &str) -> Option<usize> {
    schema.field_index(name).or_else(|| schema.fields().iter().position(|f| f.name.eq_ignore_ascii_case(name)))
}

// Geometry is a distinct SQL value, never an implicit scalar or truth value.
fn scalar(e: Expr) -> Result<Expr> {
    if spatial::is_geometry(&e) {
        return Err(syntax("geometry values require a spatial function, geometry projection or IS NULL test".into()));
    }
    Ok(e)
}

fn bind(e: &Expr, schema: &Schema) -> Result<Expr> {
    bind_context(e, schema, true)
}

fn bind_context(e: &Expr, schema: &Schema, select_context: bool) -> Result<Expr> {
    let bind_arg = |x: &Expr| bind_context(x, schema, select_context);
    let b = |x: &Expr| bind_arg(x).map(Box::new);
    let sb = |x: &Expr| scalar(bind_arg(x)?).map(Box::new);
    Ok(match e {
        Expr::Field(name) => match field_index(schema, name) {
            Some(i) => Expr::Index(i),
            None if name.eq_ignore_ascii_case("FID") => Expr::Fid,
            None if select_context && name.eq_ignore_ascii_case("geometry") => Expr::Geometry,
            None => return Err(Error::InvalidArgument(format!("SQL: no field named '{name}'"))),
        },
        Expr::Index(_) | Expr::Fid | Expr::Geometry | Expr::Literal(_) => e.clone(),
        Expr::Call(name, args) => {
            if !select_context {
                return Err(syntax("spatial functions require SELECT SQL, not standalone attribute filters".into()));
            }
            let args = args.iter().map(bind_arg).collect::<Result<Vec<_>>>()?;
            spatial::validate(name, &args)?;
            if name == "ST_TRANSFORM" {
                Expr::Transform(Box::new(args[0].clone()), spatial::Transform::new(&args)?)
            } else {
                Expr::Call(name.clone(), args)
            }
        }
        Expr::Transform(e, t) => Expr::Transform(b(e)?, t.clone()),
        Expr::Not(a) => Expr::Not(sb(a)?),
        Expr::Neg(a) => Expr::Neg(sb(a)?),
        Expr::Binary(op, x, y) => Expr::Binary(*op, sb(x)?, sb(y)?),
        Expr::Like { expr, pattern, escape, negated, insensitive } => {
            Expr::Like { expr: sb(expr)?, pattern: sb(pattern)?, escape: *escape, negated: *negated, insensitive: *insensitive }
        }
        Expr::In { expr, list, negated } => {
            Expr::In { expr: sb(expr)?, list: list.iter().map(|x| scalar(bind_arg(x)?)).collect::<Result<_>>()?, negated: *negated }
        }
        Expr::Between { expr, low, high, negated } => Expr::Between { expr: sb(expr)?, low: sb(low)?, high: sb(high)?, negated: *negated },
        Expr::IsNull { expr, negated } => Expr::IsNull { expr: b(expr)?, negated: *negated },
    })
}

fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Null, _) | (_, Value::Null) => None,
        (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
        (Value::Blob(x), Value::Blob(y)) => Some(x.cmp(y)),
        (Value::Blob(_), _) | (_, Value::Blob(_)) | (Value::Geometry(_), _) | (_, Value::Geometry(_)) => None,
        (Value::Text(x), Value::Text(y)) => Some(x.cmp(y)),
        (Value::Text(_), _) | (_, Value::Text(_)) => match (a.as_f64(), b.as_f64()) {
            (Some(x), Some(y)) => x.partial_cmp(&y),
            _ => Some(a.to_text().cmp(&b.to_text())),
        },
        _ => a.as_f64()?.partial_cmp(&b.as_f64()?),
    }
}

/// Strict total ordering for `ORDER BY` sorting.
///
/// Values are ordered as `NULL < NaN < finite/infinite numbers < Text < Blob < Geometry`.
/// Within numbers, `-0.0` compares equal to `0.0`, and `Int`/`Float` pairs are compared by
/// exact mathematical value so `ORDER BY` never violates `Ord` transitivity or panics on `NaN`.
fn compare_order(a: &Value, b: &Value) -> Ordering {
    fn rank(v: &Value) -> u8 {
        match v {
            Value::Null => 0,
            Value::Float(f) if f.is_nan() => 1,
            Value::Int(_) | Value::Float(_) => 2,
            Value::Text(_) => 3,
            Value::Blob(_) => 4,
            Value::Geometry(_) => 5,
        }
    }
    fn cmp_i64_f64(i: i64, f: f64) -> Ordering {
        if f.is_infinite() {
            return if f.is_sign_positive() { Ordering::Less } else { Ordering::Greater };
        }
        const MIN_I64: f64 = -9_223_372_036_854_775_808.0; // -2^63
        const MAX_I64_PLUS_1: f64 = 9_223_372_036_854_775_808.0; // 2^63
        if f < MIN_I64 {
            return Ordering::Greater;
        }
        if f >= MAX_I64_PLUS_1 {
            return Ordering::Less;
        }
        let trunc = f.trunc() as i64;
        match i.cmp(&trunc) {
            Ordering::Equal => {
                let frac = f - f.trunc();
                if frac > 0.0 {
                    Ordering::Less
                } else if frac < 0.0 {
                    Ordering::Greater
                } else {
                    Ordering::Equal
                }
            }
            ord => ord,
        }
    }
    match rank(a).cmp(&rank(b)) {
        Ordering::Equal => match (a, b) {
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Int(x), Value::Int(y)) => x.cmp(y),
            (Value::Float(x), Value::Float(y)) => {
                if x.is_nan() && y.is_nan() {
                    Ordering::Equal
                } else {
                    let x = if *x == 0.0 { 0.0 } else { *x };
                    let y = if *y == 0.0 { 0.0 } else { *y };
                    x.total_cmp(&y)
                }
            }
            (Value::Int(x), Value::Float(y)) => cmp_i64_f64(*x, *y),
            (Value::Float(x), Value::Int(y)) => cmp_i64_f64(*y, *x).reverse(),
            (Value::Text(x), Value::Text(y)) => x.cmp(y),
            (Value::Blob(x), Value::Blob(y)) => x.cmp(y),
            _ => Ordering::Equal,
        },
        ord => ord,
    }
}

// Current OGRSQL applies case-insensitive string comparisons to predicates, while
// ORDER BY and MIN/MAX use the case-sensitive ordering in `compare` above.
fn compare_predicate(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Text(a), Value::Text(b)) => Some(a.bytes().map(|c| c.to_ascii_lowercase()).cmp(b.bytes().map(|c| c.to_ascii_lowercase()))),
        _ => compare(a, b),
    }
}

/// Evaluates a predicate the way OGR SQL does.
fn truth(e: &Expr, f: &Feature) -> Truth {
    match e {
        Expr::Binary(BinOp::And, a, b) => {
            let (x, y) = (truth(a, f), truth(b, f));
            let value = x.value && y.value;
            let definite_false = (!x.value && !x.null) || (!y.value && !y.null);
            Truth { value, null: !value && !definite_false }
        }
        Expr::Binary(BinOp::Or, a, b) => {
            let (x, y) = (truth(a, f), truth(b, f));
            let value = x.value || y.value;
            Truth { value, null: !value && (x.null || y.null) }
        }
        Expr::Not(a) => {
            let x = truth(a, f);
            Truth { value: !x.value && !x.null, null: x.null }
        }
        Expr::Binary(op @ (BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge), a, b) => {
            let (a, b) = (eval(a, f), eval(b, f));
            let Some(ord) = compare_predicate(&a, &b) else { return NULL_TRUTH };
            Truth::of(match op {
                BinOp::Eq => ord == Ordering::Equal,
                BinOp::Ne => ord != Ordering::Equal,
                BinOp::Lt => ord == Ordering::Less,
                BinOp::Le => ord != Ordering::Greater,
                BinOp::Gt => ord == Ordering::Greater,
                _ => ord != Ordering::Less,
            })
        }
        Expr::Like { expr, pattern, escape, negated, insensitive } => {
            let (v, p) = (eval(expr, f), eval(pattern, f));
            if v == Value::Null || p == Value::Null {
                return NULL_TRUTH;
            }
            let (v, p) = if *insensitive { (v.to_text().to_lowercase(), p.to_text().to_lowercase()) } else { (v.to_text(), p.to_text()) };
            Truth::of(like(&v, &p, *escape) != *negated)
        }
        Expr::In { expr, list, negated } => {
            let v = eval(expr, f);
            if v == Value::Null {
                return NULL_TRUTH;
            }
            let mut saw_null = false;
            for x in list {
                let item = eval(x, f);
                if item == Value::Null {
                    saw_null = true;
                } else if compare_predicate(&v, &item) == Some(Ordering::Equal) {
                    return Truth::of(!*negated);
                }
            }
            if saw_null { NULL_TRUTH } else { Truth::of(*negated) }
        }
        Expr::Between { expr, low, high, negated } => {
            // Verified against GDAL v3.13.3 OGRSQL (`ogr/swq.cpp` `SWQ_BETWEEN`): if the value or
            // either bound is NULL, both `BETWEEN` and `NOT BETWEEN` evaluate to NULL (unlike
            // SQLite/ISO SQL where `1 BETWEEN 2 AND NULL` is FALSE).
            let v = eval(expr, f);
            match (compare_predicate(&v, &eval(low, f)), compare_predicate(&v, &eval(high, f))) {
                (Some(lo), Some(hi)) => Truth::of((lo != Ordering::Less && hi != Ordering::Greater) != *negated),
                _ => NULL_TRUTH,
            }
        }
        Expr::IsNull { expr, negated } => Truth::of((eval(expr, f) == Value::Null) != *negated),
        other => match eval(other, f) {
            Value::Null => NULL_TRUTH,
            v => Truth::of(v.truthy()),
        },
    }
}

fn eval(e: &Expr, f: &Feature) -> Value {
    match e {
        Expr::Literal(v) => v.clone(),
        Expr::Index(i) => f.attributes.get(*i).map(Value::from_field).unwrap_or(Value::Null),
        Expr::Fid => Value::Int(crate::signed_fid(f)),
        Expr::Geometry => f.geometry.clone().map(|g| Value::Geometry(Box::new(g))).unwrap_or(Value::Null),
        Expr::Call(name, args) => spatial::evaluate(name, args, f),
        Expr::Transform(e, t) => t.evaluate(eval(e, f)),
        Expr::Field(_) => Value::Null,
        Expr::Neg(a) => match eval(a, f) {
            Value::Int(i) => i.checked_neg().map(Value::Int).unwrap_or(Value::Null),
            v => v.as_f64().map(|x| Value::Float(-x)).unwrap_or(Value::Null),
        },
        Expr::Binary(op @ (BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod), a, b) => arith(*op, eval(a, f), eval(b, f)),
        Expr::Binary(BinOp::Concat, a, b) => match (eval(a, f), eval(b, f)) {
            (Value::Null, _) | (_, Value::Null) => Value::Null,
            (x, y) => Value::Text(format!("{}{}", x.to_text(), y.to_text())),
        },
        predicate => {
            let t = truth(predicate, f);
            if t.null { Value::Null } else { Value::Int(t.value as i64) }
        }
    }
}

fn arith(op: BinOp, a: Value, b: Value) -> Value {
    if let (Value::Int(x), Value::Int(y)) = (&a, &b) {
        let (x, y) = (*x, *y);
        return match op {
            BinOp::Add => Value::Int(x.wrapping_add(y)),
            BinOp::Sub => Value::Int(x.wrapping_sub(y)),
            BinOp::Mul => Value::Int(x.wrapping_mul(y)),
            BinOp::Div => x.checked_div(y).map(Value::Int).unwrap_or(Value::Null),
            BinOp::Mod => x.checked_rem(y).map(Value::Int).unwrap_or(Value::Null),
            _ => Value::Null,
        };
    }
    let (Some(x), Some(y)) = (a.as_f64(), b.as_f64()) else { return Value::Null };
    match op {
        BinOp::Add => Value::Float(x + y),
        BinOp::Sub => Value::Float(x - y),
        BinOp::Mul => Value::Float(x * y),
        BinOp::Div if y != 0.0 => Value::Float(x / y),
        BinOp::Mod if y != 0.0 => Value::Float(x % y),
        _ => Value::Null,
    }
}

/// SQL `LIKE` matching: `%` matches any run of characters, `_` any one character.
fn like(text: &str, pattern: &str, escape: Option<char>) -> bool {
    #[derive(Clone, Copy, PartialEq)]
    enum P {
        Any,
        One,
        Char(char),
    }
    let mut pat = Vec::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if Some(c) == escape {
            if let Some(n) = chars.next() {
                pat.push(P::Char(n));
            }
        } else {
            pat.push(match c {
                '%' => P::Any,
                '_' => P::One,
                c => P::Char(c),
            });
        }
    }
    let text: Vec<char> = text.chars().collect();
    // Iterative wildcard matching with backtracking to the last `%`.
    let (mut t, mut p) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pat.len() && (pat[p] == P::One || pat[p] == P::Char(text[t])) {
            t += 1;
            p += 1;
        } else if p < pat.len() && pat[p] == P::Any {
            star = Some((p, t));
            p += 1;
        } else if let Some((sp, st)) = star {
            p = sp + 1;
            t = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    pat[p..].iter().all(|x| *x == P::Any)
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Ident(String),
    Quoted(String),
    Str(String),
    Int(i64),
    Float(f64),
    Op(&'static str),
    LParen,
    RParen,
    Comma,
}

impl std::fmt::Display for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Token::Ident(s) => write!(f, "{s}"),
            Token::Quoted(s) => write!(f, "\"{s}\""),
            Token::Str(s) => write!(f, "'{s}'"),
            Token::Int(i) => write!(f, "{i}"),
            Token::Float(x) => write!(f, "{x}"),
            Token::Op(o) => write!(f, "{o}"),
            Token::LParen => write!(f, "("),
            Token::RParen => write!(f, ")"),
            Token::Comma => write!(f, ","),
        }
    }
}

fn tokenize(text: &str) -> Result<Vec<Token>> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        match c {
            '(' => out.push(Token::LParen),
            ')' => out.push(Token::RParen),
            ',' => out.push(Token::Comma),
            '\'' | '"' => {
                let mut s = String::new();
                i += 1;
                loop {
                    match chars.get(i) {
                        None => return Err(syntax("unterminated quote".into())),
                        Some(&q) if q == c => {
                            if chars.get(i + 1) == Some(&c) {
                                s.push(c);
                                i += 2;
                            } else {
                                break;
                            }
                        }
                        Some(&ch) => {
                            s.push(ch);
                            i += 1;
                        }
                    }
                }
                out.push(if c == '\'' { Token::Str(s) } else { Token::Quoted(s) });
            }
            c if c.is_ascii_digit() || (c == '.' && chars.get(i + 1).is_some_and(|n| n.is_ascii_digit())) => {
                let start = i;
                while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                    i += 1;
                }
                if i < chars.len() && (chars[i] == 'e' || chars[i] == 'E') {
                    let mut j = i + 1;
                    if j < chars.len() && (chars[j] == '+' || chars[j] == '-') {
                        j += 1;
                    }
                    if j < chars.len() && chars[j].is_ascii_digit() {
                        i = j;
                        while i < chars.len() && chars[i].is_ascii_digit() {
                            i += 1;
                        }
                    }
                }
                let s: String = chars[start..i].iter().collect();
                out.push(match s.parse::<i64>() {
                    Ok(n) => Token::Int(n),
                    Err(_) => Token::Float(s.parse().map_err(|_| syntax(format!("bad number '{s}'")))?),
                });
                continue;
            }
            c if c.is_alphabetic() || c == '_' => {
                let start = i;
                while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '.') {
                    i += 1;
                }
                out.push(Token::Ident(chars[start..i].iter().collect()));
                continue;
            }
            _ => {
                let two: String = chars[i..chars.len().min(i + 2)].iter().collect();
                let op = ["<=", ">=", "<>", "!=", "==", "||"].into_iter().find(|o| *o == two);
                if let Some(op) = op {
                    out.push(Token::Op(if op == "==" { "=" } else { op }));
                    i += 2;
                    continue;
                }
                let op = ["=", "<", ">", "+", "-", "*", "/", "%"].into_iter().find(|o| o.starts_with(c));
                match op {
                    Some(op) => out.push(Token::Op(op)),
                    None => return Err(syntax(format!("unexpected character '{c}'"))),
                }
            }
        }
        i += 1;
    }
    Ok(out)
}

/// Maximum expression nesting and operator-chain depth accepted by the SQL parser (bounded to
/// stay safely within default native and WebAssembly call stacks during recursive parsing,
/// evaluation, and drop).
const MAX_DEPTH: usize = 128;

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    depth: usize,
}

const RESERVED: &[&str] = &[
    "AND", "OR", "NOT", "IN", "LIKE", "ILIKE", "IS", "NULL", "BETWEEN", "ESCAPE", "FROM", "WHERE", "ORDER", "BY", "LIMIT", "AS", "LEFT",
    "OUTER", "JOIN", "ON", "GROUP", "OFFSET", "UNION",
];

impl Parser {
    fn with_depth<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.depth >= MAX_DEPTH {
            return Err(syntax(format!("expression nesting depth exceeds {MAX_DEPTH}")));
        }
        self.depth += 1;
        let out = f(self);
        self.depth -= 1;
        out
    }

    fn with_chain<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let saved = self.depth;
        let out = f(self);
        self.depth = saved;
        out
    }

    fn step_depth(&mut self) -> Result<()> {
        if self.depth >= MAX_DEPTH {
            return Err(syntax(format!("expression nesting depth exceeds {MAX_DEPTH}")));
        }
        self.depth += 1;
        Ok(())
    }
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<Token> {
        let t = self.tokens.get(self.pos).cloned();
        self.pos += 1;
        t
    }

    fn eat(&mut self, t: &Token) -> bool {
        if self.peek() == Some(t) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn is_keyword(&self, offset: usize, kw: &str) -> bool {
        matches!(self.tokens.get(self.pos + offset), Some(Token::Ident(s)) if s.eq_ignore_ascii_case(kw))
    }

    fn eat_keyword(&mut self, kw: &str) -> bool {
        if self.is_keyword(0, kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_keyword(&mut self, kw: &str) -> Result<()> {
        if self.eat_keyword(kw) { Ok(()) } else { Err(syntax(format!("expected {kw}"))) }
    }

    fn identifier(&mut self) -> Result<String> {
        match self.next() {
            Some(Token::Quoted(s)) => Ok(s),
            Some(Token::Ident(s)) if !RESERVED.iter().any(|k| s.eq_ignore_ascii_case(k)) => Ok(s),
            Some(t) => Err(syntax(format!("expected a name, found '{t}'"))),
            None => Err(syntax("expected a name".into())),
        }
    }

    fn expr(&mut self) -> Result<Expr> {
        let mut left = self.and()?;
        self.with_chain(|p| {
            while p.eat_keyword("OR") {
                p.step_depth()?;
                left = Expr::Binary(BinOp::Or, Box::new(left), Box::new(p.and()?));
            }
            Ok(left)
        })
    }

    fn and(&mut self) -> Result<Expr> {
        let mut left = self.not()?;
        self.with_chain(|p| {
            while p.eat_keyword("AND") {
                p.step_depth()?;
                left = Expr::Binary(BinOp::And, Box::new(left), Box::new(p.not()?));
            }
            Ok(left)
        })
    }

    fn not(&mut self) -> Result<Expr> {
        if self.eat_keyword("NOT") { self.with_depth(|p| Ok(Expr::Not(Box::new(p.not()?)))) } else { self.comparison() }
    }

    fn comparison(&mut self) -> Result<Expr> {
        let left = self.additive()?;
        let op = match self.peek() {
            Some(Token::Op("=")) => Some(BinOp::Eq),
            Some(Token::Op("!=" | "<>")) => Some(BinOp::Ne),
            Some(Token::Op("<")) => Some(BinOp::Lt),
            Some(Token::Op("<=")) => Some(BinOp::Le),
            Some(Token::Op(">")) => Some(BinOp::Gt),
            Some(Token::Op(">=")) => Some(BinOp::Ge),
            _ => None,
        };
        if let Some(op) = op {
            self.pos += 1;
            return Ok(Expr::Binary(op, Box::new(left), Box::new(self.additive()?)));
        }
        if self.eat_keyword("IS") {
            let negated = self.eat_keyword("NOT");
            self.expect_keyword("NULL")?;
            return Ok(Expr::IsNull { expr: Box::new(left), negated });
        }
        let negated = self.is_keyword(0, "NOT") && ["IN", "LIKE", "ILIKE", "BETWEEN"].iter().any(|k| self.is_keyword(1, k));
        if negated {
            self.pos += 1;
        }
        if self.eat_keyword("IN") {
            if !self.eat(&Token::LParen) {
                return Err(syntax("expected '(' after IN".into()));
            }
            let mut list = vec![self.additive()?];
            while self.eat(&Token::Comma) {
                list.push(self.additive()?);
            }
            if !self.eat(&Token::RParen) {
                return Err(syntax("expected ')' to close IN".into()));
            }
            return Ok(Expr::In { expr: Box::new(left), list, negated });
        }
        let insensitive = self.is_keyword(0, "ILIKE");
        if self.eat_keyword("LIKE") || self.eat_keyword("ILIKE") {
            let pattern = self.additive()?;
            let escape = if self.eat_keyword("ESCAPE") {
                match self.next() {
                    Some(Token::Str(s)) if s.chars().count() == 1 => s.chars().next(),
                    _ => return Err(syntax("ESCAPE needs a one-character string".into())),
                }
            } else {
                None
            };
            return Ok(Expr::Like { expr: Box::new(left), pattern: Box::new(pattern), escape, negated, insensitive });
        }
        if self.eat_keyword("BETWEEN") {
            let low = self.additive()?;
            self.expect_keyword("AND")?;
            let high = self.additive()?;
            return Ok(Expr::Between { expr: Box::new(left), low: Box::new(low), high: Box::new(high), negated });
        }
        if negated {
            return Err(syntax("expected IN, LIKE or BETWEEN after NOT".into()));
        }
        Ok(left)
    }

    fn additive(&mut self) -> Result<Expr> {
        let mut left = self.multiplicative()?;
        self.with_chain(|p| {
            loop {
                let op = match p.peek() {
                    Some(Token::Op("+")) => BinOp::Add,
                    Some(Token::Op("-")) => BinOp::Sub,
                    Some(Token::Op("||")) => BinOp::Concat,
                    _ => return Ok(left),
                };
                p.step_depth()?;
                p.pos += 1;
                left = Expr::Binary(op, Box::new(left), Box::new(p.multiplicative()?));
            }
        })
    }

    fn multiplicative(&mut self) -> Result<Expr> {
        let mut left = self.unary()?;
        self.with_chain(|p| {
            loop {
                let op = match p.peek() {
                    Some(Token::Op("*")) => BinOp::Mul,
                    Some(Token::Op("/")) => BinOp::Div,
                    Some(Token::Op("%")) => BinOp::Mod,
                    _ => return Ok(left),
                };
                p.step_depth()?;
                p.pos += 1;
                left = Expr::Binary(op, Box::new(left), Box::new(p.unary()?));
            }
        })
    }

    fn unary(&mut self) -> Result<Expr> {
        if self.eat(&Token::Op("-")) {
            return self.with_depth(|p| {
                Ok(match p.unary()? {
                    Expr::Literal(Value::Int(i)) => Expr::Literal(Value::Int(-i)),
                    Expr::Literal(Value::Float(x)) => Expr::Literal(Value::Float(-x)),
                    e => Expr::Neg(Box::new(e)),
                })
            });
        }
        if self.eat(&Token::Op("+")) {
            return self.with_depth(Self::unary);
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Expr> {
        match self.next() {
            Some(Token::Int(i)) => Ok(Expr::Literal(Value::Int(i))),
            Some(Token::Float(x)) => Ok(Expr::Literal(Value::Float(x))),
            Some(Token::Str(s)) => Ok(Expr::Literal(Value::Text(s))),
            Some(Token::Quoted(s)) => Ok(Expr::Field(s)),
            Some(Token::LParen) => {
                let e = self.with_depth(Self::expr)?;
                if !self.eat(&Token::RParen) {
                    return Err(syntax("expected ')'".into()));
                }
                Ok(e)
            }
            Some(Token::Ident(s)) if self.eat(&Token::LParen) => {
                let args = self.with_depth(|p| {
                    let mut args = Vec::new();
                    if !p.eat(&Token::RParen) {
                        loop {
                            args.push(p.expr()?);
                            if p.eat(&Token::RParen) {
                                break;
                            }
                            if !p.eat(&Token::Comma) {
                                return Err(syntax("expected ',' or ')' in function".into()));
                            }
                        }
                    }
                    Ok(args)
                })?;
                let name = s.to_ascii_uppercase();
                spatial::validate_arity(&name, args.len())?;
                Ok(Expr::Call(name, args))
            }
            Some(Token::Ident(s)) if s.eq_ignore_ascii_case("NULL") => Ok(Expr::Literal(Value::Null)),
            Some(Token::Ident(s)) if s.eq_ignore_ascii_case("TRUE") => Ok(Expr::Literal(Value::Int(1))),
            Some(Token::Ident(s)) if s.eq_ignore_ascii_case("FALSE") => Ok(Expr::Literal(Value::Int(0))),
            Some(Token::Ident(s)) if !RESERVED.iter().any(|k| s.eq_ignore_ascii_case(k)) => Ok(Expr::Field(s)),
            Some(t) => Err(syntax(format!("unexpected '{t}'"))),
            None => Err(syntax("unexpected end of expression".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector::{FieldDef, FieldType};

    fn schema() -> Schema {
        let mut s = Schema::new();
        s.add_field(FieldDef::new("name", FieldType::Text));
        s.add_field(FieldDef::new("pop", FieldType::Integer));
        s.add_field(FieldDef::new("area", FieldType::Float));
        s
    }

    fn feature(name: Option<&str>, pop: Option<i64>, area: f64) -> Feature {
        let mut f = Feature::new();
        f.attributes = vec![
            name.map(|n| FieldValue::Text(n.into())).unwrap_or(FieldValue::Null),
            pop.map(FieldValue::Integer).unwrap_or(FieldValue::Null),
            FieldValue::Float(area),
        ];
        f
    }

    fn check(expr: &str, f: &Feature) -> bool {
        Expression::parse(expr).unwrap().bind(&schema()).unwrap().matches(f)
    }

    #[test]
    fn comparisons_and_logic() {
        let f = feature(Some("France"), Some(67_000_000), 551_695.5);
        assert!(check("pop > 1e6", &f));
        assert!(check("POP >= 67000000 AND name = 'France'", &f));
        assert!(check("name = 'france'", &f));
        assert!(check("name <> 'Spain' or pop < 0", &f));
        assert!(check("NOT (pop < 10)", &f));
        assert!(check("area BETWEEN 500000 AND 600000", &f));
        assert!(check("area NOT BETWEEN 0 AND 1", &f));
        assert!(check("pop / 1000000 = 67", &f));
        assert!(check("-pop < 0 and \"Name\" || 'x' = 'Francex'", &f));
        assert!(check("fid = 0", &f));
    }

    #[test]
    fn in_like_null() {
        let f = feature(Some("Côte d'Ivoire"), None, 1.0);
        assert!(check("name IN ('Ghana', 'Côte d''Ivoire')", &f));
        assert!(check("name NOT IN ('Ghana')", &f));
        assert!(check("name LIKE 'C%Ivoire'", &f));
        assert!(!check("name LIKE 'c%IVOIRE'", &f));
        assert!(check("name LIKE '_ôte%'", &f));
        assert!(!check("name NOT LIKE '%d''I%'", &f));
        assert!(check("name ILIKE 'CÔTE%'", &f));
        assert!(check("pop IS NULL", &f));
        assert!(!check("pop IS NOT NULL", &f));
        // Comparisons with null are false, and so are their negations.
        assert!(!check("pop = 1", &f));
        assert!(!check("NOT (pop = 1)", &f));
        assert!(check("pop = 1 OR area = 1", &f));
        assert!(check("'50%' LIKE '50!%' ESCAPE '!'", &f));
    }

    #[test]
    fn errors() {
        assert!(Expression::parse("pop >").is_err());
        assert!(Expression::parse("name = 'x").is_err());
        assert!(Expression::parse("(pop > 1").is_err());
        assert!(Expression::parse("pop > 1 pop").is_err());
        assert!(Expression::parse("nosuch = 1").unwrap().bind(&schema()).is_err());
    }

    #[test]
    fn select() {
        let s = Select::parse("SELECT name, pop AS population FROM countries WHERE pop > 10 ORDER BY pop DESC LIMIT 5").unwrap();
        assert_eq!(s.columns, vec![("name".into(), None), ("pop".into(), Some("population".into()))]);
        assert_eq!(s.from, "countries");
        assert_eq!(s.order_by, Some(("pop".into(), true)));
        assert_eq!(s.limit, Some(5));
        assert_eq!(s.filter.unwrap().fields(), vec!["pop"]);
        let s = Select::parse("select * from \"my layer\"").unwrap();
        assert!(s.columns.is_empty());
        assert_eq!(s.from, "my layer");
    }

    #[test]
    fn three_valued_in_and_between_with_null_match_ogr_sql() {
        let f = feature(Some("A"), Some(1), 1.0);
        let eval_truth = |expr: &str| {
            let bound = Expression::parse(expr).unwrap().bind(&schema()).unwrap();
            truth(&bound.0, &f)
        };
        // IN / NOT IN with NULL in the list (GDAL 3.13.3 OGRSQL and ISO SQL):
        assert_eq!(eval_truth("pop IN (1, NULL)"), Truth::of(true));
        assert_eq!(eval_truth("pop IN (2, NULL)"), NULL_TRUTH);
        assert_eq!(eval_truth("pop NOT IN (1, NULL)"), Truth::of(false));
        assert_eq!(eval_truth("pop NOT IN (2, NULL)"), NULL_TRUTH);
        assert!(!check("pop NOT IN (2, NULL)", &f));
        assert!(!check("NOT (pop IN (2, NULL))", &f));
        // BETWEEN / NOT BETWEEN with NULL bound (GDAL 3.13.3 OGRSQL returns NULL for both):
        assert_eq!(eval_truth("pop BETWEEN 2 AND NULL"), NULL_TRUTH);
        assert_eq!(eval_truth("pop NOT BETWEEN 2 AND NULL"), NULL_TRUTH);
        assert_eq!(eval_truth("pop BETWEEN NULL AND 0"), NULL_TRUTH);
        assert_eq!(eval_truth("pop NOT BETWEEN NULL AND 0"), NULL_TRUTH);
        assert!(!check("pop BETWEEN 2 AND NULL", &f));
        assert!(!check("pop NOT BETWEEN 2 AND NULL", &f));
        // Non-NULL incomparable operands (blob vs text) must not be treated as NULL list items
        // (verified against GDAL 3.13.3 OGRSQL: `raw NOT IN ('a', 'b')` is TRUE, while
        // `raw NOT IN ('a', NULL)` is NULL).
        let mut blob_schema = Schema::new();
        blob_schema.add_field(FieldDef::new("raw", FieldType::Blob));
        let mut blob_feature = Feature::new();
        blob_feature.attributes = vec![FieldValue::Blob(vec![0xde, 0xad, 0xbe, 0xef])];
        let eval_blob = |expr: &str| {
            let bound = Expression::parse(expr).unwrap().bind(&blob_schema).unwrap();
            truth(&bound.0, &blob_feature)
        };
        assert_eq!(eval_blob("raw IN ('a', 'b')"), Truth::of(false));
        assert_eq!(eval_blob("raw NOT IN ('a', 'b')"), Truth::of(true));
        assert_eq!(eval_blob("NOT (raw IN ('a', 'b'))"), Truth::of(true));
        assert_eq!(eval_blob("raw IN ('a', NULL)"), NULL_TRUTH);
        assert_eq!(eval_blob("raw NOT IN ('a', NULL)"), NULL_TRUTH);
    }

    #[test]
    fn deeply_nested_sql_expressions_are_rejected() {
        let parens = format!("{}pop = 1{}", "(".repeat(512), ")".repeat(512));
        assert!(Expression::parse(&parens).unwrap_err().to_string().contains("depth"));
        let nots = format!("{}pop = 1", "NOT ".repeat(512));
        assert!(Expression::parse(&nots).unwrap_err().to_string().contains("depth"));
        let unary = format!("{}1 = 1", "-".repeat(512));
        assert!(Expression::parse(&unary).unwrap_err().to_string().contains("depth"));
        let flat_add = format!("1{} = 0", " + 1".repeat(512));
        assert!(Expression::parse(&flat_add).unwrap_err().to_string().contains("depth"));
        let flat_mul = format!("1{} = 0", " * 1".repeat(512));
        assert!(Expression::parse(&flat_mul).unwrap_err().to_string().contains("depth"));
        let flat_and = format!("pop = 1{}", " AND pop = 1".repeat(512));
        assert!(Expression::parse(&flat_and).unwrap_err().to_string().contains("depth"));
        let flat_or = format!("pop = 1{}", " OR pop = 1".repeat(512));
        assert!(Expression::parse(&flat_or).unwrap_err().to_string().contains("depth"));
    }
}
