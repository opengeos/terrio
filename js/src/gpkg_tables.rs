//! The stored tables of a GeoPackage or SQLite database: the `GpkgTables` and `StoredRows`
//! classes.
use crate::js_err;
use std::rc::Rc;
use terrio::gpkg_tables::{GpkgTables, StoredRows, StoredTableLimits, StoredValue};
use wasm_bindgen::prelude::*;

/// A GeoPackage, or any SQLite database, opened to read its stored tables: every table of the
/// schema, catalog and extension tables included, and their rows with their SQLite storage
/// classes.
#[wasm_bindgen(js_name = GpkgTables)]
pub struct JsGpkgTables {
    db: Rc<GpkgTables>,
}

/// The rows of a stored table, read as they are iterated, in rowid order: an iterator (use
/// `Iterator.from(rows)` for its helpers, or call `next()`) that ends after an error.
#[wasm_bindgen(js_name = StoredRows)]
pub struct JsStoredRows {
    rows: StoredRows<Rc<GpkgTables>>,
}

/// The limits of `options`: `maxRows`, `maxRecordBytes`, `maxRowBytes`, `maxTotalBytes`,
/// `maxSchemaBytes`, each defaulting to terrio's.
fn limits(options: &JsValue) -> Result<StoredTableLimits, JsError> {
    #[derive(serde::Deserialize, Default)]
    #[serde(default, deny_unknown_fields, rename_all = "camelCase")]
    struct Options {
        max_rows: Option<u64>,
        max_record_bytes: Option<usize>,
        max_row_bytes: Option<usize>,
        max_total_bytes: Option<u64>,
        max_schema_bytes: Option<usize>,
    }
    let o: Options = crate::parse_options(options)?;
    let d = StoredTableLimits::default();
    Ok(StoredTableLimits {
        max_rows: o.max_rows.unwrap_or(d.max_rows),
        max_record_bytes: o.max_record_bytes.unwrap_or(d.max_record_bytes),
        max_row_bytes: o.max_row_bytes.unwrap_or(d.max_row_bytes),
        max_total_bytes: o.max_total_bytes.unwrap_or(d.max_total_bytes),
        max_schema_bytes: o.max_schema_bytes.unwrap_or(d.max_schema_bytes),
    })
}

fn set(object: &js_sys::Object, key: &str, value: &JsValue) -> Result<(), JsError> {
    js_sys::Reflect::set(object, &key.into(), value).map(drop).map_err(|_| JsError::new("could not build the result"))
}

#[wasm_bindgen(js_class = GpkgTables)]
impl JsGpkgTables {
    /// Opens database bytes. Options (all optional, numbers): `maxRows`, `maxRecordBytes`,
    /// `maxRowBytes`, `maxTotalBytes`, `maxSchemaBytes`; going past one throws.
    #[wasm_bindgen(constructor)]
    pub fn new(bytes: Vec<u8>, options: JsValue) -> Result<JsGpkgTables, JsError> {
        Ok(Self { db: Rc::new(GpkgTables::from_bytes(bytes, limits(&options)?).map_err(js_err)?) })
    }

    /// Opens a `/vsimem/` file, with the options of the constructor.
    #[wasm_bindgen(js_name = openPath)]
    pub fn open_path(path: &str, options: JsValue) -> Result<JsGpkgTables, JsError> {
        Ok(Self { db: Rc::new(GpkgTables::open(path, limits(&options)?).map_err(js_err)?) })
    }

    /// The database's text encoding: `UTF-8`, `UTF-16le` or `UTF-16be`.
    #[wasm_bindgen(getter)]
    pub fn encoding(&self) -> String {
        self.db.encoding().name().into()
    }

    /// The tables of the schema, in its order: `{name, kind, columns, rowidColumn, sql}` each,
    /// `kind` being `rowid`, `without rowid` or `virtual`, `columns` `{name, type}` objects and
    /// `rowidColumn` the name of the `INTEGER PRIMARY KEY` column or null.
    pub fn tables(&self) -> Result<js_sys::Array, JsError> {
        let out = js_sys::Array::new();
        for t in self.db.tables() {
            let table = js_sys::Object::new();
            set(&table, "name", &t.name.as_str().into())?;
            set(&table, "kind", &t.kind.name().into())?;
            let columns = js_sys::Array::new();
            for c in &t.columns {
                let column = js_sys::Object::new();
                set(&column, "name", &c.name.as_str().into())?;
                set(&column, "type", &c.declared_type.as_str().into())?;
                columns.push(&column);
            }
            set(&table, "columns", &columns)?;
            set(&table, "rowidColumn", &t.rowid_column.map_or(JsValue::NULL, |c| t.columns[c].name.as_str().into()))?;
            set(&table, "sql", &t.sql.as_str().into())?;
            out.push(&table);
        }
        Ok(out)
    }

    /// The rows of a table (its name compared without regard to ASCII case). Throws for a table
    /// the database does not have, and for a WITHOUT ROWID or virtual table, or one with
    /// generated columns.
    pub fn rows(&self, table: &str) -> Result<JsStoredRows, JsError> {
        Ok(JsStoredRows { rows: StoredRows::new(self.db.clone(), table).map_err(js_err)? })
    }
}

#[wasm_bindgen(js_class = StoredRows)]
impl JsStoredRows {
    /// The table's name, as the schema spells it.
    #[wasm_bindgen(getter)]
    pub fn table(&self) -> String {
        self.rows.table().into()
    }

    /// The next row, as an iterator result: `{done: false, value: {rowid, values}}`, then
    /// `{done: true}`. `rowid` is a BigInt; each value is null, a BigInt (an integer), a number (a
    /// real), a string or a Uint8Array (a blob). Throws for a row past a limit, a corrupt page or
    /// invalid text.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<js_sys::Object, JsError> {
        let result = js_sys::Object::new();
        let Some(row) = self.rows.next().transpose().map_err(js_err)? else {
            set(&result, "done", &true.into())?;
            set(&result, "value", &JsValue::UNDEFINED)?;
            return Ok(result);
        };
        let values = js_sys::Array::new();
        for value in &row.values {
            values.push(&match value {
                StoredValue::Null => JsValue::NULL,
                StoredValue::Integer(v) => js_sys::BigInt::from(*v).into(),
                StoredValue::Real(v) => (*v).into(),
                StoredValue::Text(v) => v.as_str().into(),
                StoredValue::Blob(v) => js_sys::Uint8Array::from(v.as_slice()).into(),
            });
        }
        let value = js_sys::Object::new();
        set(&value, "rowid", &js_sys::BigInt::from(row.rowid).into())?;
        set(&value, "values", &values)?;
        set(&result, "done", &false.into())?;
        set(&result, "value", &value)?;
        Ok(result)
    }
}
