//! The grids and swaths of HDF-EOS2, which the file's `StructMetadata` attributes describe.

use crate::drivers::hdfeos::{Dim, Grid, Node, dims_of, parse_odl};

/// The fields of a file's grids and swaths, in its order.
pub(super) struct Structure {
    pub fields: Vec<Field>,
}

/// A data field of a grid or a swath.
#[derive(Debug, Clone)]
pub(super) struct Field {
    /// The name of its grid or swath, and its own.
    pub parent: String,
    pub name: String,
    /// The names of its dimensions, in storage order.
    pub dims: Vec<String>,
    /// Which of them the columns and the rows are along, if it has both: those of the grid, or of
    /// the swath's longitudes.
    pub columns_rows: Option<(usize, usize)>,
    /// Its grid; none for a field of a swath.
    pub grid: Option<std::sync::Arc<Grid>>,
    /// The size of its first dimension, where the structure says it.
    pub bands: Option<usize>,
    /// The dataset it is stored in with others of its type, one after another along the first
    /// dimension, and where in it: a field of two dimensions counts as one there, and one of three as
    /// many as its first dimension has.
    pub merged: Option<(String, usize)>,
}

impl Structure {
    /// `None` when the text describes neither.
    pub fn parse(text: &str) -> Option<Self> {
        let root = parse_odl(text);
        let mut fields = Vec::new();
        for (structure, key, grids) in [("GridStructure", "GridName", true), ("SwathStructure", "SwathName", false)] {
            for node in children(&root, structure) {
                let Some(parent) = node.text(key) else { continue };
                let mut dims = dims_of(node.child("Dimension"));
                let grid = grids.then(|| {
                    for name in ["XDim", "YDim"] {
                        let size = node.int(name).and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
                        dims.retain(|d| d.name != name);
                        dims.push(Dim { name: name.into(), size });
                    }
                    // GDAL places every grid by its upper left corner, whatever its origin says.
                    let mut grid = Grid::of(node, dims.clone());
                    grid.origin.clear();
                    std::sync::Arc::new(grid)
                });
                // For each dimension of the longitudes, the ones its values are repeated along.
                let maps: Vec<(&str, &str)> = children(node, "DimensionMap")
                    .iter()
                    .filter_map(|m| Some((m.text("GeoDimension")?, m.text("DataDimension")?)))
                    .collect();
                let longitudes = children(node, "GeoField").iter().find(|f| f.text("GeoFieldName") == Some("Longitude"));
                let longitudes = longitudes.map(|f| f.list("DimList")).unwrap_or_default();
                let along = |dim: &str, wanted: usize| {
                    if grids {
                        return dim == if wanted == 1 { "XDim" } else { "YDim" };
                    }
                    let geo = longitudes.get(wanted).filter(|_| longitudes.len() == 2).map(String::as_str);
                    geo.is_some_and(|geo| dim == geo || maps.contains(&(geo, dim)))
                };
                let merged = merged_fields(node, &dims);
                let sizes = dims;
                for field in children(node, "DataField") {
                    let Some(name) = field.text("DataFieldName") else { continue };
                    let dims = field.list("DimList");
                    let place = |wanted| dims.iter().position(|d| along(d, wanted));
                    fields.push(Field {
                        parent: parent.to_owned(),
                        name: name.to_owned(),
                        bands: dims.first().and_then(|n| sizes.iter().find(|d| d.name == *n)).map(|d| d.size),
                        columns_rows: place(1).zip(place(0)).filter(|(x, y)| x != y),
                        dims,
                        grid: grid.clone(),
                        merged: merged.iter().find(|m| m.0 == name).map(|m| (m.1.clone(), m.2)),
                    });
                }
            }
        }
        (!fields.is_empty()).then_some(Self { fields })
    }
}

/// The nodes in the one with this name.
fn children<'a>(node: &'a Node, name: &str) -> &'a [Node] {
    node.child(name).map(|n| n.children.as_slice()).unwrap_or_default()
}

/// The fields of a grid or swath stored in one dataset with others: each with that dataset and its
/// place there.
fn merged_fields(node: &Node, dims: &[Dim]) -> Vec<(String, String, usize)> {
    let mut out = Vec::new();
    let fields = children(node, "DataField");
    for merged in children(node, "MergedFields") {
        let Some(dataset) = merged.text("MergedFieldName") else { continue };
        let mut at = 0_usize;
        for name in merged.list("FieldList") {
            let names = fields.iter().find(|f| f.text("DataFieldName") == Some(&name)).map(|f| f.list("DimList")).unwrap_or_default();
            let first = names.first().filter(|_| names.len() > 2).and_then(|n| dims.iter().find(|d| d.name == *n));
            out.push((name, dataset.to_owned(), at));
            at = at.saturating_add(first.map_or(1, |d| d.size));
        }
    }
    out
}

/// The items of an attribute that holds ODL statements (`CoreMetadata.0`), as GDAL lists them: the
/// value of each object under its name, or under that and its class. An additional attribute's
/// value is listed under the attribute's name.
pub(super) fn items(text: &str) -> Vec<(String, String)> {
    fn add(node: &Node, named: &mut Option<String>, out: &mut Vec<(String, String)>) {
        if node.values.iter().any(|(k, _)| k == "VALUE") {
            let value = node.list("VALUE").iter().map(|v| v.trim()).collect::<Vec<_>>().join(", ");
            if node.name == "ADDITIONALATTRIBUTENAME" {
                *named = Some(value);
            } else {
                let name = match named.take().filter(|_| node.name == "PARAMETERVALUE") {
                    Some(name) => name,
                    None => match node.text("CLASS") {
                        Some(class) => format!("{}.{class}", node.name),
                        None => node.name.clone(),
                    },
                };
                out.push((name, value));
            }
        }
        node.children.iter().for_each(|child| add(child, named, out));
    }
    let mut out = Vec::new();
    add(&parse_odl(text), &mut None, &mut out);
    out
}
