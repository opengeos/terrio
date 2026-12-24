// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Vector layer & dataset bindings (`TrVect`).

use savvy::{
    IntegerSexp, ListSexp, LogicalSexp, NotAvailableValue, OwnedIntegerSexp, OwnedListSexp, OwnedLogicalSexp, OwnedRawSexp, OwnedRealSexp,
    OwnedStringSexp, RawSexp, RealSexp, Sexp, StringSexp, savvy,
};
use terrio::{
    Dataset, Feature, FieldDef, FieldType, FieldValue, Geometry, Layer, VectorDataset, VectorOpenOptions, VectorWriteOptions,
    crs::SpatialRef, formats::VectorDriver, info::vector_info,
};

use crate::adapter::{extent_to_r, parse_srs_opt, parse_vector_driver, srs_to_sexp, to_err};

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

    pub(crate) fn layer_by_name(&self, layer: &str) -> savvy::Result<&Layer> {
        let idx = select_layer_index(&self.ds, layer, false)?;
        self.ds.layers.get(idx).ok_or_else(|| savvy::Error::new("VectorDataset has no layers"))
    }
}

fn select_layer_index(ds: &VectorDataset, requested_layer: &str, single_layer_fallback: bool) -> savvy::Result<usize> {
    if ds.layers.is_empty() {
        return Err(savvy::Error::new("Vector dataset contains zero layers"));
    }
    // An exact name comes first: a layer may have surrounding spaces. When opening, "" means
    // no layer was chosen and selects the first; only a switch (`with_active_layer`, used when
    // replaying CRS overrides) selects a layer named "" by its name.
    if (!single_layer_fallback || !requested_layer.is_empty())
        && let Some(pos) = ds.layers.iter().position(|l| l.name == requested_layer)
    {
        return Ok(pos);
    }
    let trimmed = requested_layer.trim();
    if trimmed.is_empty() || (single_layer_fallback && ds.layers.len() == 1) {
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

fn build_vector_open_options(
    layer: &str,
    bbox: RealSexp,
    skip: i32,
    max_features: i32,
    oo_keys: StringSexp,
    oo_vals: StringSexp,
) -> savvy::Result<VectorOpenOptions> {
    let filter = parse_bbox_opt(bbox)?;
    let skip_n = skip.max(0) as usize;
    let max_opt = if max_features >= 0 { Some(max_features as usize) } else { None };
    let mut opts = VectorOpenOptions { spatial_filter: filter, skip_features: skip_n, max_features: max_opt, ..Default::default() };
    if !layer.trim().is_empty() {
        opts.layers.push(layer.to_string());
    }
    if oo_keys.len() != oo_vals.len() {
        return Err(savvy::Error::new("open_options keys and values must have equal length"));
    }
    for (k, v) in oo_keys.iter().zip(oo_vals.iter()) {
        if k.eq_ignore_ascii_case("OAPIF_SKIP_FEATURES") && skip > 0 && v.parse::<usize>().is_ok_and(|n| n != skip_n) {
            return Err(savvy::Error::new("conflicting `skip` and `OAPIF_SKIP_FEATURES` open option"));
        }
        if k.eq_ignore_ascii_case("OAPIF_MAX_FEATURES") && max_opt.is_some_and(|m| v.parse::<usize>().is_ok_and(|n| n != m)) {
            return Err(savvy::Error::new("conflicting `max_features` and `OAPIF_MAX_FEATURES` open option"));
        }
        if !opts.set(k, v).map_err(to_err)? {
            return Err(savvy::Error::new(format!("unknown open option '{k}'")));
        }
    }
    Ok(opts)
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

enum DecodedCol {
    Int(IntegerSexp),
    Int64(RealSexp),
    Real(RealSexp),
    Logical(LogicalSexp),
    Text(Vec<Option<String>>),
    Date(Vec<Option<String>>),
}

// Validate R attribute inputs, add typed fields to `layer`, and decode the columns.
fn decode_attribute_columns(
    layer: &mut Layer,
    col_names: StringSexp,
    col_types: StringSexp,
    cols_list: ListSexp,
    n_feat: usize,
) -> savvy::Result<Vec<DecodedCol>> {
    let n_cols = col_names.len();
    if col_types.len() != n_cols || cols_list.len() != n_cols {
        return Err(savvy::Error::new("Attribute column names, types, and values lists must have identical lengths"));
    }

    let cols_vec: Vec<Sexp> = cols_list.values_iter().collect();
    let mut decoded_cols = Vec::with_capacity(n_cols);
    for (col_idx, (nm, ty)) in col_names.iter().zip(col_types.iter()).enumerate() {
        let col_sexp_ref = cols_vec.get(col_idx).ok_or_else(|| savvy::Error::new("Missing attribute column"))?;
        let col_sexp = Sexp(col_sexp_ref.0);
        let (ftype, dc) = match ty {
            "integer" => (FieldType::Integer, DecodedCol::Int(IntegerSexp::try_from(col_sexp)?)),
            "integer64" => (FieldType::Integer, DecodedCol::Int64(RealSexp::try_from(col_sexp)?)),
            "double" => (FieldType::Float, DecodedCol::Real(RealSexp::try_from(col_sexp)?)),
            "logical" => (FieldType::Boolean, DecodedCol::Logical(LogicalSexp::try_from(col_sexp)?)),
            "date" => {
                let v = StringSexp::try_from(col_sexp)?;
                let vals = v.iter().map(|s| if s.is_na() { None } else { Some(s.to_string()) }).collect();
                (FieldType::Date, DecodedCol::Date(vals))
            }
            _ => {
                let v = StringSexp::try_from(col_sexp)?;
                let vals = v.iter().map(|s| if s.is_na() { None } else { Some(s.to_string()) }).collect();
                (FieldType::Text, DecodedCol::Text(vals))
            }
        };
        let dc_len = match &dc {
            DecodedCol::Int(sxp) => sxp.len(),
            DecodedCol::Real(sxp) | DecodedCol::Int64(sxp) => sxp.len(),
            DecodedCol::Logical(sxp) => sxp.len(),
            DecodedCol::Text(vals) | DecodedCol::Date(vals) => vals.len(),
        };
        if dc_len != n_feat {
            return Err(savvy::Error::new(format!("Attribute column length ({dc_len}) does not match geometry count ({n_feat})")));
        }
        layer.add_field(FieldDef::new(nm, ftype));
        decoded_cols.push(dc);
    }
    Ok(decoded_cols)
}

fn init_layer_with_attrs(
    layer_name: &str,
    crs: &str,
    col_names: StringSexp,
    col_types: StringSexp,
    cols_list: ListSexp,
    n_feat: usize,
) -> savvy::Result<(Layer, Vec<DecodedCol>)> {
    let lname = if layer_name.trim().is_empty() { "layer" } else { layer_name };
    let mut layer = Layer::new(lname);
    if let Some(srs) = parse_srs_opt(crs)? {
        srs.apply_to_layer(&mut layer);
    }
    let decoded_cols = decode_attribute_columns(&mut layer, col_names, col_types, cols_list, n_feat)?;
    Ok((layer, decoded_cols))
}

fn attributes_for_row(decoded_cols: &[DecodedCol], row_idx: usize) -> savvy::Result<Vec<FieldValue>> {
    let mut attrs = Vec::with_capacity(decoded_cols.len());
    for dc in decoded_cols {
        let val = match dc {
            DecodedCol::Int(sxp) => {
                let elt = *sxp.as_slice().get(row_idx).ok_or_else(|| savvy::Error::new("Attribute index out of bounds"))?;
                if elt.is_na() { FieldValue::Null } else { FieldValue::Integer(i64::from(elt)) }
            }
            DecodedCol::Int64(sxp) => {
                let bits = sxp.as_slice().get(row_idx).ok_or_else(|| savvy::Error::new("Attribute index out of bounds"))?.to_bits();
                let v = bits as i64;
                // bit64::integer64 reserves i64::MIN (0x8000_0000_0000_0000) for NA_integer64_.
                // Do NOT call elt.is_na()/is_nan(): valid large integers (including i64::MAX =
                // 0x7fff_ffff_ffff_ffff and 9218868437227407266 = R's NA_real_ bits) have NaN bit patterns!
                if v == i64::MIN { FieldValue::Null } else { FieldValue::Integer(v) }
            }
            DecodedCol::Real(sxp) => {
                let elt = *sxp.as_slice().get(row_idx).ok_or_else(|| savvy::Error::new("Attribute index out of bounds"))?;
                if elt.is_na() || elt.is_nan() { FieldValue::Null } else { FieldValue::Float(elt) }
            }
            DecodedCol::Logical(sxp) => {
                let raw_i = *sxp.as_slice_raw().get(row_idx).ok_or_else(|| savvy::Error::new("Attribute index out of bounds"))?;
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
    Ok(attrs)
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
    pub fn open_path(
        path: &str,
        layer: &str,
        bbox: RealSexp,
        skip: i32,
        max_features: i32,
        oo_keys: StringSexp,
        oo_vals: StringSexp,
    ) -> savvy::Result<Self> {
        let opts = build_vector_open_options(layer, bbox, skip, max_features, oo_keys, oo_vals)?;
        let ds = terrio::open_vector(path, &opts).map_err(to_err)?;
        let idx = select_layer_index(&ds, layer, true)?;
        Ok(Self { ds, layer_idx: idx })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn open_bytes(
        raw: RawSexp,
        name: &str,
        layer: &str,
        bbox: RealSexp,
        skip: i32,
        max_features: i32,
        oo_keys: StringSexp,
        oo_vals: StringSexp,
    ) -> savvy::Result<Self> {
        let opts = build_vector_open_options(layer, bbox, skip, max_features, oo_keys, oo_vals)?;
        let ds = terrio::memory::open_vector_bytes(raw.as_slice().to_vec(), name, &opts).map_err(to_err)?;
        let idx = select_layer_index(&ds, layer, true)?;
        Ok(Self { ds, layer_idx: idx })
    }

    pub fn from_text(text: &str, name: &str, crs: &str) -> savvy::Result<Self> {
        let mut layer = terrio::memory::parse_geometries(text, name).map_err(to_err)?;
        if let Some(srs) = parse_srs_opt(crs)? {
            srs.apply_to_layer(&mut layer);
        }
        Ok(Self::from_layer(layer, VectorDriver::GeoJSON))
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
        let (mut layer, decoded_cols) = init_layer_with_attrs(layer_name, crs, col_names, col_types, cols_list, n_feat)?;

        let wkb_vec: Vec<Sexp> = wkb_list.values_iter().collect();
        for row_idx in 0..n_feat {
            let geom_opt = match wkb_vec.get(row_idx) {
                Some(sexp) if !sexp.is_null() => {
                    let raw = RawSexp::try_from(Sexp(sexp.0))?;
                    if raw.is_empty() { None } else { Some(Geometry::from_wkb(raw.as_slice()).map_err(to_err)?) }
                }
                _ => None,
            };
            let attrs = attributes_for_row(&decoded_cols, row_idx)?;
            layer.push(Feature { fid: (row_idx + 1) as u64, geometry: geom_opt, attributes: attrs });
        }

        Ok(Self::from_layer(layer, VectorDriver::GeoJSON))
    }

    // Construct a `TrVect` of points from R coordinate vectors and typed attribute vectors.
    pub fn from_points(
        xs: RealSexp,
        ys: RealSexp,
        col_names: StringSexp,
        col_types: StringSexp,
        cols_list: ListSexp,
        crs: &str,
        layer_name: &str,
    ) -> savvy::Result<Self> {
        let n_feat = xs.len();
        if ys.len() != n_feat {
            return Err(savvy::Error::new(format!("Coordinate vectors must have equal length ({} vs {})", n_feat, ys.len())));
        }
        let (mut layer, decoded_cols) = init_layer_with_attrs(layer_name, crs, col_names, col_types, cols_list, n_feat)?;

        for row_idx in 0..n_feat {
            let x = xs.as_slice()[row_idx];
            let y = ys.as_slice()[row_idx];
            let geom_opt = if x.is_na() || x.is_nan() || y.is_na() || y.is_nan() { None } else { Some(Geometry::point(x, y)) };
            let attrs = attributes_for_row(&decoded_cols, row_idx)?;
            layer.push(Feature { fid: (row_idx + 1) as u64, geometry: geom_opt, attributes: attrs });
        }

        Ok(Self::from_layer(layer, VectorDriver::GeoJSON))
    }

    // Project a layer's attribute columns by 1-based position, preserving feature ids and geometries.
    pub fn subset_cols(&self, indices: IntegerSexp) -> savvy::Result<Self> {
        let l = self.active_layer()?;
        let fields = l.schema.fields();
        let n_fields = fields.len();
        let mut selected = Vec::with_capacity(indices.len());
        let mut seen = std::collections::HashSet::with_capacity(indices.len());
        for &idx1 in indices.iter() {
            if idx1 <= 0 || (idx1 as usize) > n_fields {
                return Err(savvy::Error::new(format!("Feature column index {idx1} out of bounds (1..={n_fields})")));
            }
            let idx = (idx1 as usize) - 1;
            if !seen.insert(idx) {
                return Err(savvy::Error::new(format!("Duplicate column index {idx1} is not allowed.")));
            }
            selected.push(idx);
        }

        let mut sub = Layer::new(l.name.clone());
        sub.geom_type = l.geom_type;
        sub.crs.clone_from(&l.crs);
        for &idx in &selected {
            sub.add_field(fields[idx].clone());
        }
        for feat in &l.features {
            let mut attrs = Vec::with_capacity(selected.len());
            for &idx in &selected {
                attrs.push(feat.attributes.get(idx).cloned().unwrap_or(FieldValue::Null));
            }
            sub.push(Feature { fid: feat.fid, geometry: feat.geometry.clone(), attributes: attrs });
        }
        Ok(Self::from_layer(sub, self.ds.driver))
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
        let idx = select_layer_index(&self.ds, layer, false)?;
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
            out.as_mut_slice().copy_from_slice(&extent_to_r(min_x, min_y, max_x, max_y));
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
        srs_to_sexp(&srs, None)
    }

    // Copy-on-modify CRS replacement returning a new `TrVect`.
    pub fn with_crs(&self, crs: &str) -> savvy::Result<Self> {
        let srs_opt = parse_srs_opt(crs)?;
        // Every layer is kept; only the active one takes the new CRS.
        let mut layers = self.ds.layers.clone();
        let layer = layers.get_mut(self.layer_idx).ok_or_else(|| savvy::Error::new("VectorDataset has no layers"))?;
        match srs_opt {
            Some(srs) => srs.apply_to_layer(layer),
            None => layer.crs = None,
        }
        Ok(Self { ds: VectorDataset::new(layers, self.ds.driver), layer_idx: self.layer_idx })
    }

    // Reproject the active layer's geometries into `crs` using pure-Rust `terrio-crs`.
    pub fn to_crs(&self, crs: &str) -> savvy::Result<Self> {
        let trimmed = crs.trim();
        if trimmed.is_empty() {
            return Err(savvy::Error::new("`crs` must be a non-empty CRS string."));
        }
        let dst = SpatialRef::parse_literal(trimmed).map_err(to_err)?;
        let layer = self.active_layer()?;
        let out = terrio::vector::reproject_layer(layer, &dst).map_err(to_err)?;
        Ok(Self::from_layer(out, self.ds.driver))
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

    pub fn attributes_df(&self, use_bit64: bool) -> savvy::Result<Sexp> {
        let l = self.active_layer()?;
        layer_attributes_to_sexp(l, use_bit64)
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

    pub fn info_text(&self) -> savvy::Result<Sexp> {
        let text = terrio::info::Info::Vector(vector_info(&self.ds)).to_text();
        let mut out = OwnedStringSexp::new(1)?;
        out.set_elt(0, &text)?;
        Ok(out.into())
    }

    pub fn write_path(&self, path: &str, driver: &str, co_keys: StringSexp, co_vals: StringSexp, all_layers: bool) -> savvy::Result<()> {
        let mut opts = VectorWriteOptions { driver: parse_vector_driver(driver)?, ..Default::default() };
        if co_keys.len() != co_vals.len() {
            return Err(savvy::Error::new("creation_options keys and values must have equal length"));
        }
        // Core rejects an unknown or duplicate option before anything is written.
        opts.set_creation_options(path, co_keys.iter().zip(co_vals.iter())).map_err(to_err)?;
        if all_layers && self.ds.layers.len() > 1 {
            terrio::write_vector(&self.ds.layers, path, &opts).map_err(to_err)
        } else {
            let layer = self.active_layer()?.clone();
            terrio::write_vector(&[layer], path, &opts).map_err(to_err)
        }
    }

    pub fn to_bytes(
        &self,
        filename: &str,
        driver: &str,
        co_keys: StringSexp,
        co_vals: StringSexp,
        all_layers: bool,
    ) -> savvy::Result<Sexp> {
        let mut opts = VectorWriteOptions { driver: parse_vector_driver(driver)?, ..Default::default() };
        if co_keys.len() != co_vals.len() {
            return Err(savvy::Error::new("creation_options keys and values must have equal length"));
        }
        opts.set_creation_options(filename, co_keys.iter().zip(co_vals.iter())).map_err(to_err)?;
        let bytes = if all_layers && self.ds.layers.len() > 1 {
            terrio::memory::write_vector_bytes(&self.ds.layers, filename, &opts).map_err(to_err)?
        } else {
            let layer = self.active_layer()?.clone();
            terrio::memory::write_vector_bytes(&[layer], filename, &opts).map_err(to_err)?
        };
        let mut out = OwnedRawSexp::new(bytes.len())?;
        out.as_mut_slice().copy_from_slice(&bytes);
        Ok(out.into())
    }
}

pub(crate) fn layer_attributes_to_owned_list(l: &Layer, use_bit64: bool) -> savvy::Result<OwnedListSexp> {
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
                    const MAX_EXACT_F64: i64 = 1_i64 << 53;
                    let fits_f64 = l.features.iter().all(|feat| match feat.get_by_index(col_idx) {
                        Some(FieldValue::Integer(v)) => v.unsigned_abs() <= MAX_EXACT_F64 as u64,
                        _ => true,
                    });
                    if fits_f64 {
                        let mut col = OwnedRealSexp::new(n_rows)?;
                        for (r, feat) in l.features.iter().enumerate() {
                            match feat.get_by_index(col_idx) {
                                Some(FieldValue::Integer(v)) => col.set_elt(r, *v as f64)?,
                                _ => col.set_na(r)?,
                            }
                        }
                        out.set_name_and_value(col_idx, &fdef.name, col)?;
                    } else {
                        if use_bit64_for_column(l, col_idx, use_bit64) {
                            let mut col = OwnedRealSexp::new(n_rows)?;
                            let slice = col.as_mut_slice();
                            for (r, feat) in l.features.iter().enumerate() {
                                let bits = match feat.get_by_index(col_idx) {
                                    Some(FieldValue::Integer(v)) => *v as u64,
                                    _ => i64::MIN as u64,
                                };
                                // bit64::integer64 stores raw i64 bits in a REALSXP without floating-point
                                // arithmetic; large values (e.g. i64::MAX, NA_real_ bits) rely on raw bit
                                // preservation, covered on CI by test-bit64.R.
                                slice[r] = f64::from_bits(bits);
                            }
                            col.set_class(["integer64"])?;
                            out.set_name_and_value(col_idx, &fdef.name, col)?;
                        } else {
                            let mut col = OwnedStringSexp::new(n_rows)?;
                            for (r, feat) in l.features.iter().enumerate() {
                                match feat.get_by_index(col_idx) {
                                    Some(FieldValue::Integer(v)) => col.set_elt(r, &v.to_string())?,
                                    _ => col.set_na(r)?,
                                }
                            }
                            out.set_name_and_value(col_idx, &fdef.name, col)?;
                        }
                    }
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
    Ok(out)
}

pub(crate) fn layer_attributes_to_sexp(l: &Layer, use_bit64: bool) -> savvy::Result<Sexp> {
    Ok(layer_attributes_to_owned_list(l, use_bit64)?.into())
}

// Whether `text` is inline geometry (JSON or WKT, not an existing file), as core reads it.
#[savvy]
pub fn tr_is_geometry_text_impl(text: &str) -> savvy::Result<Sexp> {
    let mut out = OwnedLogicalSexp::new(1)?;
    out.set_elt(0, terrio::memory::is_geometry_text(text))?;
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
    let b = s.as_bytes();
    let well_formed = b.len() == 10 && b.iter().enumerate().all(|(i, &c)| if i == 4 || i == 7 { c == b'-' } else { c.is_ascii_digit() });
    if !well_formed {
        return None;
    }
    let y: i64 = s[..4].parse().ok()?;
    let m: i64 = s[5..7].parse().ok()?;
    let d: i64 = s[8..10].parse().ok()?;
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days_in_month = match m {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return None,
    };
    if !(1..=days_in_month).contains(&d) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

pub(crate) fn use_bit64_for_column(l: &Layer, col_idx: usize, use_bit64: bool) -> bool {
    use_bit64 && !l.features.iter().any(|feat| matches!(feat.get_by_index(col_idx), Some(FieldValue::Integer(i64::MIN))))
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
        assert_eq!(iso_date_to_days("2020-01-02T10:00:00"), None);
        assert_eq!(iso_date_to_days("+020-01-01"), None);
        assert_eq!(iso_date_to_days("2020-13-01"), None);
        assert_eq!(iso_date_to_days("2021-02-31"), None);
        assert_eq!(iso_date_to_days("2021-02-29"), None);
        assert_eq!(iso_date_to_days("2020-02-29"), Some(18321));
        assert_eq!(iso_date_to_days("2021-04-31"), None);
    }

    #[test]
    fn use_bit64_falls_back_for_i64_min() {
        use super::use_bit64_for_column;
        use terrio::{Feature, FieldDef, FieldType, FieldValue, Layer};

        let mut layer = Layer::new("pts");
        layer.add_field(FieldDef::new("id", FieldType::Integer));
        layer.push(Feature { fid: 1, geometry: None, attributes: vec![FieldValue::Integer(i64::MAX)] });
        assert!(use_bit64_for_column(&layer, 0, true));
        assert!(!use_bit64_for_column(&layer, 0, false));

        layer.push(Feature { fid: 2, geometry: None, attributes: vec![FieldValue::Integer(i64::MIN)] });
        assert!(!use_bit64_for_column(&layer, 0, true));
    }
}
