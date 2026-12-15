// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Vector layer & dataset bindings (`TrVect`).

use savvy::{
    IntegerSexp, ListSexp, LogicalSexp, NotAvailableValue, OwnedIntegerSexp, OwnedListSexp, OwnedLogicalSexp, OwnedRawSexp, OwnedRealSexp,
    OwnedStringSexp, RawSexp, RealSexp, Sexp, StringSexp, savvy,
};
use terrio::{
    Dataset, Feature, FieldDef, FieldType, FieldValue, Geometry, Layer, VectorDataset, VectorOpenOptions, VectorWriteOptions,
    crs::SpatialRef, formats::VectorDriver, info::vector_info, vector::reproject_layer,
};

use crate::adapter::{parse_srs_opt, parse_vector_driver, srs_to_sexp, to_err};
use crate::sparse::TrSparse;

#[savvy]
pub struct TrVect {
    pub(crate) ds: VectorDataset,
    pub(crate) layer_idx: usize,
}

impl TrVect {
    pub(crate) fn from_layer(layer: Layer, driver: VectorDriver) -> Self {
        Self { ds: VectorDataset::new(vec![layer], driver), layer_idx: 0 }
    }

    pub(crate) fn active_layer(&self) -> savvy::Result<&Layer> {
        self.ds.layers.get(self.layer_idx).ok_or_else(|| savvy::Error::new("VectorDataset has no layers"))
    }
}

fn select_layer_index(ds: &VectorDataset, layer_name: &str) -> savvy::Result<usize> {
    if ds.layers.is_empty() {
        return Err(savvy::Error::new("Vector dataset contains zero layers"));
    }
    if layer_name.trim().is_empty() {
        return Ok(0);
    }
    ds.layers.iter().position(|l| l.name == layer_name).ok_or_else(|| savvy::Error::new(format!("Layer '{layer_name}' not found")))
}

fn select_opened_layer_index(ds: &VectorDataset, requested_layer: &str) -> savvy::Result<usize> {
    if ds.layers.is_empty() {
        return Err(savvy::Error::new("Vector dataset contains zero layers"));
    }
    let trimmed = requested_layer.trim();
    if trimmed.is_empty() || ds.layers.len() == 1 {
        return Ok(0);
    }
    if let Some(pos) = ds.layers.iter().position(|l| l.name == trimmed) {
        return Ok(pos);
    }
    if let Some(pos) = ds.layers.iter().position(|l| l.name.eq_ignore_ascii_case(trimmed)) {
        return Ok(pos);
    }
    Err(savvy::Error::new(format!("Layer '{requested_layer}' not found")))
}

fn bbox_intersects_geom(geom: &Geometry, filter: (f64, f64, f64, f64)) -> bool {
    let Some(bb) = geom.bbox() else {
        return false;
    };
    let (q_xmin, q_ymin, q_xmax, q_ymax) = filter;
    if bb.max_y < q_ymin || bb.min_y > q_ymax {
        return false;
    }
    if q_xmin <= q_xmax {
        if bb.min_x <= bb.max_x { bb.max_x >= q_xmin && bb.min_x <= q_xmax } else { bb.max_x >= q_xmin || bb.min_x <= q_xmax }
    } else if bb.min_x <= bb.max_x {
        bb.max_x >= q_xmin || bb.min_x <= q_xmax
    } else {
        true
    }
}

fn post_filter_and_slice_dataset(ds: &mut VectorDataset, filter: Option<(f64, f64, f64, f64)>, skip: usize, max_features: Option<usize>) {
    for lyr in &mut ds.layers {
        if let Some(flt) = filter {
            lyr.features.retain(|f| f.geometry.as_ref().is_some_and(|g| bbox_intersects_geom(g, flt)));
        }
        if skip > 0 {
            if skip >= lyr.features.len() {
                lyr.features.clear();
            } else {
                lyr.features.drain(0..skip);
            }
        }
        if let Some(max_n) = max_features
            && lyr.features.len() > max_n
        {
            lyr.features.truncate(max_n);
        }
    }
}
fn parse_bbox_opt(bbox: RealSexp) -> savvy::Result<Option<(f64, f64, f64, f64)>> {
    if bbox.is_empty() {
        return Ok(None);
    }
    if bbox.len() != 4 {
        return Err(savvy::Error::new("bbox must be empty or length-4 numeric `c(xmin, ymin, xmax, ymax)`"));
    }
    let s = bbox.as_slice();
    Ok(Some((s[0], s[1], s[2], s[3])))
}

pub(crate) fn field_value_to_text(fv: Option<&FieldValue>) -> Option<String> {
    match fv {
        Some(FieldValue::Text(s) | FieldValue::Date(s) | FieldValue::DateTime(s)) => Some(s.clone()),
        Some(FieldValue::Integer(v)) => Some(v.to_string()),
        Some(FieldValue::Float(v)) if !v.is_nan() => Some(v.to_string()),
        Some(FieldValue::Boolean(b)) => Some(b.to_string()),
        _ => None,
    }
}

#[savvy]
impl TrVect {
    pub fn open_path(path: &str, layer: &str, bbox: RealSexp, skip: i32, max_features: i32) -> savvy::Result<Self> {
        let filter = parse_bbox_opt(bbox)?;
        let skip_n = skip.max(0) as usize;
        let max_opt = if max_features >= 0 { Some(max_features as usize) } else { None };
        // When `bbox` is requested, defer `skip`/`max_features` until after exact bbox filtering
        // so non-filtering readers (such as GeoJSON) filter before slicing.
        let mut opts = VectorOpenOptions {
            spatial_filter: filter,
            skip_features: if filter.is_some() { 0 } else { skip_n },
            max_features: if filter.is_some() { None } else { max_opt },
            ..Default::default()
        };
        if !layer.trim().is_empty() {
            opts.layers.push(layer.to_string());
        }
        let mut ds = terrio::open_vector(path, &opts).map_err(to_err)?;
        if filter.is_some() {
            post_filter_and_slice_dataset(&mut ds, filter, skip_n, max_opt);
        }
        let idx = select_opened_layer_index(&ds, layer)?;
        Ok(Self { ds, layer_idx: idx })
    }

    pub fn open_bytes(raw: RawSexp, name: &str, layer: &str, bbox: RealSexp, skip: i32, max_features: i32) -> savvy::Result<Self> {
        let filter = parse_bbox_opt(bbox)?;
        let skip_n = skip.max(0) as usize;
        let max_opt = if max_features >= 0 { Some(max_features as usize) } else { None };
        let mut opts = VectorOpenOptions {
            spatial_filter: filter,
            skip_features: if filter.is_some() { 0 } else { skip_n },
            max_features: if filter.is_some() { None } else { max_opt },
            ..Default::default()
        };
        if !layer.trim().is_empty() {
            opts.layers.push(layer.to_string());
        }
        let mut ds = terrio::memory::open_vector_bytes(raw.as_slice().to_vec(), name, &opts).map_err(to_err)?;
        if filter.is_some() {
            post_filter_and_slice_dataset(&mut ds, filter, skip_n, max_opt);
        }
        let idx = select_opened_layer_index(&ds, layer)?;
        Ok(Self { ds, layer_idx: idx })
    }

    pub fn from_text(text: &str, name: &str, crs: &str) -> savvy::Result<Self> {
        let mut layer = terrio::memory::parse_geometries(text, name).map_err(to_err)?;
        if let Some(srs) = parse_srs_opt(crs)? {
            srs.apply_to_layer(&mut layer);
        }
        Ok(Self::from_layer(layer, VectorDriver::GeoJSON))
    }

    #[allow(unused_variables)]
    pub fn from_flatgeobuf_sparse(sparse: &TrSparse, name: &str, bbox: RealSexp) -> savvy::Result<Self> {
        #[cfg(feature = "flatgeobuf")]
        {
            let filter = parse_bbox_opt(bbox)?;
            let (_info, layer) = terrio::vector::read_flatgeobuf_sparse(&sparse.inner, name, filter).map_err(to_err)?;
            Ok(Self::from_layer(layer, VectorDriver::FlatGeobuf))
        }
        #[cfg(not(feature = "flatgeobuf"))]
        {
            Err(savvy::Error::new("terrio was compiled without the 'flatgeobuf' feature"))
        }
    }

    // Construct a `TrVect` from a list of raw WKB geometries and typed R attribute vectors.
    pub fn from_wkb(
        wkb_list: ListSexp,
        col_names: StringSexp,
        col_types: StringSexp,
        cols_list: ListSexp,
        crs: &str,
        layer_name: &str,
    ) -> savvy::Result<Self> {
        let n_feat = wkb_list.len();
        let n_cols = col_names.len();
        if col_types.len() != n_cols || cols_list.len() != n_cols {
            return Err(savvy::Error::new("Attribute column names, types, and values lists must have identical lengths"));
        }

        let lname = if layer_name.trim().is_empty() { "layer" } else { layer_name };
        let mut layer = Layer::new(lname);
        if let Some(srs) = parse_srs_opt(crs)? {
            srs.apply_to_layer(&mut layer);
        }

        for (nm, ty) in col_names.iter().zip(col_types.iter()) {
            let ftype = match ty {
                "integer" => FieldType::Integer,
                "double" => FieldType::Float,
                "logical" => FieldType::Boolean,
                "date" => FieldType::Date,
                _ => FieldType::Text,
            };
            layer.add_field(FieldDef::new(nm, ftype));
        }

        enum DecodedCol {
            Int(IntegerSexp),
            Real(RealSexp),
            Logical(LogicalSexp),
            Text(Vec<Option<String>>),
            Date(Vec<Option<String>>),
        }

        let wkb_vec: Vec<Sexp> = wkb_list.values_iter().collect();
        let cols_vec: Vec<Sexp> = cols_list.values_iter().collect();
        let mut decoded_cols = Vec::with_capacity(n_cols);
        for (col_idx, ty) in col_types.iter().enumerate() {
            let col_sexp_ref = cols_vec.get(col_idx).ok_or_else(|| savvy::Error::new("Missing attribute column"))?;
            let col_sexp = Sexp(col_sexp_ref.0);
            let dc = match ty {
                "integer" => DecodedCol::Int(IntegerSexp::try_from(col_sexp)?),
                "double" => DecodedCol::Real(RealSexp::try_from(col_sexp)?),
                "logical" => DecodedCol::Logical(LogicalSexp::try_from(col_sexp)?),
                _ => {
                    let v = StringSexp::try_from(col_sexp)?;
                    let vals = v.iter().map(|s| if s.is_na() { None } else { Some(s.to_string()) }).collect();
                    if ty == "date" { DecodedCol::Date(vals) } else { DecodedCol::Text(vals) }
                }
            };
            decoded_cols.push(dc);
        }

        for row_idx in 0..n_feat {
            let geom_opt = match wkb_vec.get(row_idx) {
                Some(sexp) if !sexp.is_null() => {
                    let raw = RawSexp::try_from(Sexp(sexp.0))?;
                    if raw.is_empty() { None } else { Some(Geometry::from_wkb(raw.as_slice()).map_err(to_err)?) }
                }
                _ => None,
            };

            let mut attrs = Vec::with_capacity(n_cols);
            for dc in &decoded_cols {
                let val = match dc {
                    DecodedCol::Int(sxp) => {
                        let elt = sxp.as_slice()[row_idx];
                        if elt.is_na() { FieldValue::Null } else { FieldValue::Integer(i64::from(elt)) }
                    }
                    DecodedCol::Real(sxp) => {
                        let elt = sxp.as_slice()[row_idx];
                        if elt.is_na() || elt.is_nan() { FieldValue::Null } else { FieldValue::Float(elt) }
                    }
                    DecodedCol::Logical(sxp) => {
                        let raw_i = sxp.as_slice_raw()[row_idx];
                        if raw_i.is_na() { FieldValue::Null } else { FieldValue::Boolean(raw_i != 0) }
                    }
                    DecodedCol::Text(vals) => match vals.get(row_idx).and_then(Option::as_ref) {
                        Some(s) => FieldValue::Text(s.clone()),
                        None => FieldValue::Null,
                    },
                    DecodedCol::Date(vals) => match vals.get(row_idx).and_then(Option::as_ref) {
                        Some(s) => FieldValue::Date(s.clone()),
                        None => FieldValue::Null,
                    },
                };
                attrs.push(val);
            }

            layer.push(Feature { fid: (row_idx + 1) as u64, geometry: geom_opt, attributes: attrs });
        }

        Ok(Self::from_layer(layer, VectorDriver::GeoJSON))
    }

    pub fn layer_names(&self) -> savvy::Result<Sexp> {
        let mut out = OwnedStringSexp::new(self.ds.layers.len())?;
        for (i, l) in self.ds.layers.iter().enumerate() {
            out.set_elt(i, &l.name)?;
        }
        Ok(out.into())
    }

    pub fn active_layer_name(&self) -> savvy::Result<Sexp> {
        let l = self.active_layer()?;
        let mut out = OwnedStringSexp::new(1)?;
        out.set_elt(0, &l.name)?;
        Ok(out.into())
    }

    // Return a new `TrVect` pointing at `layer` without mutating the original object.
    pub fn with_active_layer(&self, layer: &str) -> savvy::Result<Self> {
        let idx = select_layer_index(&self.ds, layer)?;
        Ok(Self { ds: VectorDataset::new(self.ds.layers.clone(), self.ds.driver), layer_idx: idx })
    }

    pub fn driver_name(&self) -> savvy::Result<Sexp> {
        let mut out = OwnedStringSexp::new(1)?;
        out.set_elt(0, self.ds.driver.info().name)?;
        Ok(out.into())
    }

    pub fn dims(&self) -> savvy::Result<Sexp> {
        let l = self.active_layer()?;
        let mut out = OwnedIntegerSexp::new(2)?;
        out.set_elt(0, l.len() as i32)?;
        out.set_elt(1, l.schema.len() as i32)?;
        Ok(out.into())
    }

    pub fn geom_type(&self) -> savvy::Result<Sexp> {
        let l = self.active_layer()?;
        let gname = terrio::vector::geometry_type_name(l);
        let mut out = OwnedStringSexp::new(1)?;
        out.set_elt(0, &gname)?;
        Ok(out.into())
    }

    pub fn extent(&self) -> savvy::Result<Sexp> {
        let l = self.active_layer()?;
        let mut out = OwnedRealSexp::new(4)?;
        if let Some((min_x, min_y, max_x, max_y)) = terrio::vector::layer_extent(l) {
            out.as_mut_slice().copy_from_slice(&[min_x, max_x, min_y, max_y]);
        } else {
            for i in 0..4 {
                out.set_na(i)?;
            }
        }
        Ok(out.into())
    }

    pub fn crs_info(&self) -> savvy::Result<Sexp> {
        let l = self.active_layer()?;
        let srs = SpatialRef::from_layer(l);
        srs_to_sexp(&srs)
    }

    // Copy-on-modify CRS replacement returning a new `TrVect`.
    pub fn with_crs(&self, crs: &str) -> savvy::Result<Self> {
        let srs_opt = parse_srs_opt(crs)?;
        let mut layer = self.active_layer()?.clone();
        match srs_opt {
            Some(srs) => srs.apply_to_layer(&mut layer),
            None => layer.crs = None,
        }
        Ok(Self::from_layer(layer, self.ds.driver))
    }

    pub fn reproject(&self, target_crs: &str) -> savvy::Result<Self> {
        let dst = SpatialRef::parse(target_crs).map_err(to_err)?;
        let layer = self.active_layer()?;
        let src = SpatialRef::from_layer(layer);
        if src.is_unknown() {
            return Err(savvy::Error::new("Cannot reproject a vector layer with unknown source CRS"));
        }
        let reproj = reproject_layer(layer, &dst).map_err(to_err)?;
        Ok(Self::from_layer(reproj, self.ds.driver))
    }

    pub fn field_names(&self) -> savvy::Result<Sexp> {
        let l = self.active_layer()?;
        let fields = l.schema.fields();
        let mut out = OwnedStringSexp::new(fields.len())?;
        for (i, f) in fields.iter().enumerate() {
            out.set_elt(i, &f.name)?;
        }
        Ok(out.into())
    }

    // Extract exact `(x, y)` coordinates from a `Point` vector layer (`None` -> `NA_real_`).
    pub fn point_xy(&self) -> savvy::Result<Sexp> {
        let l = self.active_layer()?;
        let n = l.features.len();
        let mut xs = OwnedRealSexp::new(n)?;
        let mut ys = OwnedRealSexp::new(n)?;

        for (i, feat) in l.features.iter().enumerate() {
            match &feat.geometry {
                None => {
                    xs.set_na(i)?;
                    ys.set_na(i)?;
                }
                Some(Geometry::Point(c)) if !c.x.is_nan() && !c.y.is_nan() => {
                    xs.set_elt(i, c.x)?;
                    ys.set_elt(i, c.y)?;
                }
                Some(Geometry::Point(_)) => {
                    xs.set_na(i)?;
                    ys.set_na(i)?;
                }
                Some(other) => {
                    return Err(savvy::Error::new(format!(
                        "`tr_sample()` expects Point geometries, got {:?} at feature {}",
                        other.geom_type(),
                        i + 1
                    )));
                }
            }
        }

        let mut out = OwnedListSexp::new(2, true)?;
        out.set_name_and_value(0, "x", xs)?;
        out.set_name_and_value(1, "y", ys)?;
        Ok(out.into())
    }

    pub fn wkb_list(&self) -> savvy::Result<Sexp> {
        let l = self.active_layer()?;
        let mut out = OwnedListSexp::new(l.features.len(), false)?;
        for (i, feat) in l.features.iter().enumerate() {
            if let Some(g) = &feat.geometry {
                let bytes = g.to_wkb();
                let mut raw = OwnedRawSexp::new(bytes.len())?;
                raw.as_mut_slice().copy_from_slice(&bytes);
                out.set_value(i, raw)?;
            } else {
                let empty = OwnedRawSexp::new(0)?;
                out.set_value(i, empty)?;
            }
        }
        Ok(out.into())
    }

    pub fn wkt_vec(&self) -> savvy::Result<Sexp> {
        let l = self.active_layer()?;
        let mut out = OwnedStringSexp::new(l.features.len())?;
        for (i, feat) in l.features.iter().enumerate() {
            if let Some(g) = &feat.geometry {
                out.set_elt(i, &g.to_wkt())?;
            } else {
                out.set_na(i)?;
            }
        }
        Ok(out.into())
    }

    pub fn attributes_df(&self) -> savvy::Result<Sexp> {
        let l = self.active_layer()?;
        layer_attributes_to_sexp(l)
    }

    pub fn subset_rows(&self, indices_1based: IntegerSexp) -> savvy::Result<Self> {
        let l = self.active_layer()?;
        let mut sub = Layer::new(l.name.clone());
        sub.geom_type = l.geom_type;
        sub.crs.clone_from(&l.crs);
        sub.schema.clone_from(&l.schema);

        for &idx1 in indices_1based.iter() {
            if idx1 <= 0 || (idx1 as usize) > l.features.len() {
                return Err(savvy::Error::new(format!("Feature row index {idx1} out of bounds (1..={})", l.features.len())));
            }
            sub.push(l.features[(idx1 as usize) - 1].clone());
        }
        Ok(Self::from_layer(sub, self.ds.driver))
    }

    pub fn info_json(&self) -> savvy::Result<Sexp> {
        let vinfo = vector_info(&self.ds);
        let json = serde_json::to_string(&terrio::info::Info::Vector(vinfo)).map_err(to_err)?;
        let mut out = OwnedStringSexp::new(1)?;
        out.set_elt(0, &json)?;
        Ok(out.into())
    }

    pub fn write_path(&self, path: &str, driver: &str, co_keys: StringSexp, co_vals: StringSexp, all_layers: bool) -> savvy::Result<()> {
        let mut opts = VectorWriteOptions { driver: parse_vector_driver(driver)?, ..Default::default() };
        if co_keys.len() != co_vals.len() {
            return Err(savvy::Error::new("creation_options keys and values must have equal length"));
        }
        for (k, v) in co_keys.iter().zip(co_vals.iter()) {
            opts.set_creation_option(path, k, v).map_err(to_err)?;
        }
        if all_layers && self.ds.layers.len() > 1 {
            terrio::write_vector(&self.ds.layers, path, &opts).map_err(to_err)
        } else {
            let layer = self.active_layer()?.clone();
            terrio::write_vector(&[layer], path, &opts).map_err(to_err)
        }
    }

    pub fn write_bytes(&self, name: &str, driver: &str) -> savvy::Result<Sexp> {
        let opts = VectorWriteOptions { driver: parse_vector_driver(driver)?, ..Default::default() };
        let layer = self.active_layer()?.clone();
        let bytes = terrio::memory::write_vector_bytes(&[layer], name, &opts).map_err(to_err)?;
        let mut out = OwnedRawSexp::new(bytes.len())?;
        out.as_mut_slice().copy_from_slice(&bytes);
        Ok(out.into())
    }
}

pub(crate) fn layer_attributes_to_sexp(l: &Layer) -> savvy::Result<Sexp> {
    let n_rows = l.features.len();
    let fields = l.schema.fields();
    let n_cols = fields.len();
    let mut out = OwnedListSexp::new(n_cols, true)?;

    for (col_idx, fdef) in fields.iter().enumerate() {
        match fdef.field_type {
            FieldType::Integer => {
                let fits_i32 = l.features.iter().all(|feat| match feat.get_by_index(col_idx) {
                    Some(FieldValue::Integer(v)) => *v > i64::from(i32::MIN) && *v <= i64::from(i32::MAX),
                    _ => true,
                });
                if fits_i32 {
                    let mut col = OwnedIntegerSexp::new(n_rows)?;
                    for (r, feat) in l.features.iter().enumerate() {
                        match feat.get_by_index(col_idx) {
                            Some(FieldValue::Integer(v)) => col.set_elt(r, *v as i32)?,
                            _ => col.set_na(r)?,
                        }
                    }
                    out.set_name_and_value(col_idx, &fdef.name, col)?;
                } else {
                    let mut col = OwnedRealSexp::new(n_rows)?;
                    for (r, feat) in l.features.iter().enumerate() {
                        match feat.get_by_index(col_idx) {
                            Some(FieldValue::Integer(v)) => col.set_elt(r, *v as f64)?,
                            _ => col.set_na(r)?,
                        }
                    }
                    out.set_name_and_value(col_idx, &fdef.name, col)?;
                }
            }
            FieldType::Float => {
                let mut col = OwnedRealSexp::new(n_rows)?;
                for (r, feat) in l.features.iter().enumerate() {
                    match feat.get_by_index(col_idx) {
                        Some(FieldValue::Float(v)) if !v.is_nan() => col.set_elt(r, *v)?,
                        Some(FieldValue::Integer(v)) => col.set_elt(r, *v as f64)?,
                        _ => col.set_na(r)?,
                    }
                }
                out.set_name_and_value(col_idx, &fdef.name, col)?;
            }
            FieldType::Boolean => {
                let mut col = OwnedLogicalSexp::new(n_rows)?;
                for (r, feat) in l.features.iter().enumerate() {
                    match feat.get_by_index(col_idx) {
                        Some(FieldValue::Boolean(b)) => col.set_elt(r, *b)?,
                        _ => col.set_na(r)?,
                    }
                }
                out.set_name_and_value(col_idx, &fdef.name, col)?;
            }
            FieldType::Blob => {
                let mut col = OwnedListSexp::new(n_rows, false)?;
                for (r, feat) in l.features.iter().enumerate() {
                    if let Some(FieldValue::Blob(bytes)) = feat.get_by_index(col_idx) {
                        let mut raw = OwnedRawSexp::new(bytes.len())?;
                        raw.as_mut_slice().copy_from_slice(bytes);
                        col.set_value(r, raw)?;
                    }
                }
                out.set_name_and_value(col_idx, &fdef.name, col)?;
            }
            FieldType::Date if date_column_days(l, col_idx).is_some() => {
                let days = date_column_days(l, col_idx).unwrap_or_default();
                let mut col = OwnedRealSexp::new(n_rows)?;
                for (r, d) in days.iter().enumerate() {
                    match d {
                        Some(v) => col.set_elt(r, *v as f64)?,
                        None => col.set_na(r)?,
                    }
                }
                col.set_class(["Date"])?;
                out.set_name_and_value(col_idx, &fdef.name, col)?;
            }
            FieldType::Text | FieldType::Date | FieldType::DateTime | FieldType::Json => {
                let mut col = OwnedStringSexp::new(n_rows)?;
                for (r, feat) in l.features.iter().enumerate() {
                    if let Some(s) = field_value_to_text(feat.get_by_index(col_idx)) {
                        col.set_elt(r, &s)?;
                    } else {
                        col.set_na(r)?;
                    }
                }
                out.set_name_and_value(col_idx, &fdef.name, col)?;
            }
        }
    }
    Ok(out.into())
}

#[savvy]
pub fn tr_list_layers_impl(path: &str) -> savvy::Result<Sexp> {
    let names = terrio::list_layers(path).map_err(to_err)?;
    let mut out = OwnedStringSexp::new(names.len())?;
    for (i, nm) in names.iter().enumerate() {
        out.set_elt(i, nm)?;
    }
    Ok(out.into())
}

#[savvy]
pub fn tr_info_path_impl(path: &str, stats: bool) -> savvy::Result<Sexp> {
    let opts = terrio::info::InfoOptions { statistics: stats, histogram: false };
    let info = if stats {
        let ds = terrio::open(path).map_err(to_err)?;
        match ds {
            Dataset::Raster(_) | Dataset::Vector(_) => terrio::info::info(&ds, &opts),
        }
    } else {
        terrio::info::info_path(path, &opts).map_err(to_err)?
    };
    let json = serde_json::to_string(&info).map_err(to_err)?;
    let mut out = OwnedStringSexp::new(1)?;
    out.set_elt(0, &json)?;
    Ok(out.into())
}

// Days since 1970-01-01 for every row of a `Date` field, or `None` if any non-null value
// is not an ISO `YYYY-MM-DD` date (the column is then returned as text).
fn date_column_days(l: &Layer, col_idx: usize) -> Option<Vec<Option<i64>>> {
    l.features
        .iter()
        .map(|feat| match feat.get_by_index(col_idx) {
            None | Some(FieldValue::Null) => Some(None),
            Some(FieldValue::Date(s) | FieldValue::Text(s)) => iso_date_to_days(s).map(Some),
            Some(_) => None,
        })
        .collect()
}

// Howard Hinnant's days_from_civil for the proleptic Gregorian calendar.
fn iso_date_to_days(s: &str) -> Option<i64> {
    let s = s.get(..10)?;
    let b = s.as_bytes();
    if b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y: i64 = s[..4].parse().ok()?;
    let m: i64 = s[5..7].parse().ok()?;
    let d: i64 = s[8..10].parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

#[cfg(test)]
mod date_tests {
    use super::iso_date_to_days;

    #[test]
    fn iso_dates_convert_to_unix_days() {
        assert_eq!(iso_date_to_days("1970-01-01"), Some(0));
        assert_eq!(iso_date_to_days("2020-01-02"), Some(18263));
        assert_eq!(iso_date_to_days("1969-12-31"), Some(-1));
        assert_eq!(iso_date_to_days("2020/01/02"), None);
        assert_eq!(iso_date_to_days("2020-13-01"), None);
    }
}
