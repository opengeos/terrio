// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

// The statements `ili2gpkg` 5.3.1 leaves in `sqlite_master`, with the columns of their automatic indexes.

/// A table of fixed declaration: name, statement and the columns of its constraints' indexes.
pub(super) type Declared = (&'static str, &'static str, &'static [&'static [usize]]);

/// The GeoPackage tables, which come before the tables of the classes.
pub(super) const GEOPACKAGE: &[Declared] = &[
    (
        "gpkg_spatial_ref_sys",
        r#"CREATE TABLE gpkg_spatial_ref_sys ( srs_name TEXT NOT NULL, srs_id INTEGER NOT NULL PRIMARY KEY, organization TEXT NOT NULL, organization_coordsys_id INTEGER NOT NULL, definition TEXT NOT NULL, description TEXT)"#,
        &[],
    ),
    (
        "gpkg_contents",
        r#"CREATE TABLE gpkg_contents ( table_name TEXT NOT NULL PRIMARY KEY, data_type TEXT NOT NULL, identifier TEXT UNIQUE, description TEXT DEFAULT '', last_change DATETIME NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now' )), min_x DOUBLE, min_y DOUBLE, max_x DOUBLE, max_y DOUBLE, srs_id INTEGER, CONSTRAINT fk_gc_r_srs_id FOREIGN KEY (srs_id) REFERENCES gpkg_spatial_ref_sys(srs_id))"#,
        &[&[0], &[2]],
    ),
    (
        "gpkg_geometry_columns",
        r#"CREATE TABLE gpkg_geometry_columns ( table_name TEXT NOT NULL, column_name TEXT NOT NULL, geometry_type_name TEXT NOT NULL, srs_id INTEGER NOT NULL, z TINYINT NOT NULL, m TINYINT NOT NULL, CONSTRAINT pk_geom_cols PRIMARY KEY (table_name, column_name), CONSTRAINT uk_gc_table_name UNIQUE (table_name), CONSTRAINT fk_gc_tn FOREIGN KEY (table_name) REFERENCES gpkg_contents(table_name), CONSTRAINT fk_gc_srs FOREIGN KEY (srs_id) REFERENCES gpkg_spatial_ref_sys (srs_id))"#,
        &[&[0, 1], &[0]],
    ),
    (
        "gpkg_extensions",
        r#"CREATE TABLE gpkg_extensions (table_name TEXT,column_name TEXT,extension_name TEXT NOT NULL,definition TEXT NOT NULL,scope TEXT NOT NULL,CONSTRAINT ge_tce UNIQUE (table_name, column_name, extension_name))"#,
        &[&[0, 1, 2]],
    ),
    (
        "gpkg_data_columns",
        r#"CREATE TABLE gpkg_data_columns (table_name TEXT NOT NULL, column_name TEXT NOT NULL,  name TEXT UNIQUE,  title TEXT,  description TEXT,  mime_type TEXT,  constraint_name TEXT,  CONSTRAINT pk_gdc PRIMARY KEY (table_name, column_name),  CONSTRAINT fk_gdc_tn FOREIGN KEY (table_name) REFERENCES gpkg_contents(table_name))"#,
        &[&[2], &[0, 1]],
    ),
    (
        "gpkg_data_column_constraints",
        r#"CREATE TABLE gpkg_data_column_constraints (  constraint_name TEXT NOT NULL,  constraint_type TEXT NOT NULL,  value TEXT,  min NUMERIC,  min_is_inclusive BOOLEAN,  max NUMERIC,  max_is_inclusive BOOLEAN,  description TEXT,  CONSTRAINT gdcc_ntv UNIQUE (constraint_name, constraint_type, value))"#,
        &[&[0, 1, 2]],
    ),
];

/// The system tables, which come after them.
pub(super) const SYSTEM: &[Declared] = &[
    (
        "T_ILI2DB_BASKET",
        r#"CREATE TABLE T_ILI2DB_BASKET (
  T_Id INTEGER NOT NULL PRIMARY KEY
  ,dataset INTEGER NULL CONSTRAINT T_ILI2DB_BASKET_dataset_fkey REFERENCES T_ILI2DB_DATASET DEFERRABLE INITIALLY DEFERRED
  ,topic TEXT(200) NOT NULL
  ,T_Ili_Tid TEXT(200) NULL
  ,attachmentKey TEXT(200) NOT NULL
  ,domains TEXT(1024) NULL
)"#,
        &[],
    ),
    (
        "T_ILI2DB_DATASET",
        r#"CREATE TABLE T_ILI2DB_DATASET (
  T_Id INTEGER NOT NULL PRIMARY KEY
  ,datasetName TEXT(200) NULL
  ,CONSTRAINT T_ILI2DB_DATASET_datasetName_key UNIQUE (datasetName)
)"#,
        &[&[1]],
    ),
    (
        "T_ILI2DB_INHERITANCE",
        r#"CREATE TABLE T_ILI2DB_INHERITANCE (
  thisClass TEXT(1024) NOT NULL PRIMARY KEY
  ,baseClass TEXT(1024) NULL
)"#,
        &[&[0]],
    ),
    (
        "T_ILI2DB_SETTINGS",
        r#"CREATE TABLE T_ILI2DB_SETTINGS (
  tag TEXT(60) NOT NULL PRIMARY KEY
  ,setting TEXT(8000) NULL
)"#,
        &[&[0]],
    ),
    (
        "T_ILI2DB_TRAFO",
        r#"CREATE TABLE T_ILI2DB_TRAFO (
  iliname TEXT(1024) NOT NULL
  ,tag TEXT(1024) NOT NULL
  ,setting TEXT(1024) NOT NULL
)"#,
        &[],
    ),
    (
        "T_ILI2DB_MODEL",
        r#"CREATE TABLE T_ILI2DB_MODEL (
  filename TEXT(250) NOT NULL
  ,iliversion TEXT(3) NOT NULL
  ,modelName TEXT NOT NULL
  ,content TEXT NOT NULL
  ,importDate DATETIME NOT NULL
  ,CONSTRAINT T_ILI2DB_MODEL_iliversion_modelName_key UNIQUE (iliversion,modelName)
  ,PRIMARY KEY (iliversion,modelName)
)"#,
        &[&[1, 2]],
    ),
    (
        "T_ILI2DB_CLASSNAME",
        r#"CREATE TABLE T_ILI2DB_CLASSNAME (
  IliName TEXT(1024) NOT NULL PRIMARY KEY
  ,SqlName TEXT(1024) NOT NULL
)"#,
        &[&[0]],
    ),
    (
        "T_ILI2DB_ATTRNAME",
        r#"CREATE TABLE T_ILI2DB_ATTRNAME (
  IliName TEXT(1024) NOT NULL
  ,SqlName TEXT(1024) NOT NULL
  ,ColOwner TEXT(1024) NOT NULL
  ,Target TEXT(1024) NULL
  ,CONSTRAINT T_ILI2DB_ATTRNAME_ColOwner_SqlName_key UNIQUE (ColOwner,SqlName)
  ,PRIMARY KEY (ColOwner,SqlName)
)"#,
        &[&[2, 1]],
    ),
    (
        "T_ILI2DB_COLUMN_PROP",
        r#"CREATE TABLE T_ILI2DB_COLUMN_PROP (
  tablename TEXT(255) NOT NULL
  ,subtype TEXT(255) NULL
  ,columnname TEXT(255) NOT NULL
  ,tag TEXT(1024) NOT NULL
  ,setting TEXT(8000) NOT NULL
)"#,
        &[],
    ),
    (
        "T_ILI2DB_TABLE_PROP",
        r#"CREATE TABLE T_ILI2DB_TABLE_PROP (
  tablename TEXT(255) NOT NULL
  ,tag TEXT(1024) NOT NULL
  ,setting TEXT(8000) NOT NULL
)"#,
        &[],
    ),
    (
        "T_KEY_OBJECT",
        r#"CREATE TABLE T_KEY_OBJECT (
  T_Key TEXT(30) NOT NULL PRIMARY KEY
  ,T_LastUniqueId INTEGER NOT NULL
  ,T_LastChange DATETIME NOT NULL
  ,T_CreateDate DATETIME NOT NULL
  ,T_User TEXT(40) NOT NULL
)"#,
        &[&[0]],
    ),
];

/// The name of the index of the basket table, and of the class tables (one place, for the schema and the collision check).
pub(super) const BASKET_INDEX_NAME: &str = "T_ILI2DB_BASKET_dataset_idx";
pub(super) fn class_basket_index(table: &str) -> String {
    format!("{table}_t_basket_idx")
}

pub(super) const BASKET_INDEX: &str = "CREATE INDEX T_ILI2DB_BASKET_dataset_idx ON t_ili2db_basket ( dataset )";

/// The tag of the program that wrote the file.
pub(super) const SENDER: &str = "ch.ehi.ili2db.sender";

/// The rows of `T_ILI2DB_SETTINGS`, in their order. The value of [`SENDER`] is empty here and filled in when written.
pub(super) const SETTINGS: &[(&str, &str)] = &[
    ("ch.interlis.ili2c.ilidirs", "%ILI_FROM_DB;%XTF_DIR;http://models.interlis.ch/;%JAR_DIR"),
    ("ch.ehi.ili2db.arrayTrafo", "coalesce"),
    ("ch.ehi.ili2db.createForeignKeyIndex", "yes"),
    ("ch.ehi.ili2db.nameOptimization", "topic"),
    ("ch.ehi.ili2db.localisedTrafo", "expand"),
    ("ch.ehi.ili2db.jsonTrafo", "coalesce"),
    (SENDER, ""),
    ("ch.ehi.ili2db.BasketHandling", "readWrite"),
    ("ch.ehi.ili2db.createForeignKey", "yes"),
    ("ch.ehi.ili2db.createEnumDefs", "multiTable"),
    ("ch.ehi.ili2db.defaultSrsAuthority", "EPSG"),
    ("ch.ehi.ili2db.maxSqlNameLength", "60"),
    ("ch.ehi.ili2db.inheritanceTrafo", "smart1"),
    ("ch.ehi.ili2db.catalogueRefTrafo", "coalesce"),
    ("ch.ehi.ili2db.geomAttrPerTable", "oneGeomAttrPerTable"),
    ("ch.ehi.ili2db.multiPointTrafo", "coalesce"),
    ("ch.ehi.ili2db.multiLineTrafo", "coalesce"),
    ("ch.ehi.ili2db.multiSurfaceTrafo", "coalesce"),
    ("ch.ehi.ili2db.multilingualTrafo", "expand"),
];
