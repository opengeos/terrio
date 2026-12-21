//! The options of the FlatGeobuf writer, whatever a build includes.

use crate::{Error, Result};

/// Options for writing FlatGeobuf files: GDAL 3.13.3's layer creation options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatGeobufOptions {
    /// Whether a packed R-tree is written and the features stored in its Hilbert order
    /// (`SPATIAL_INDEX`): on by default, as GDAL. Without it the header declares an index node
    /// size of 0 and the features keep their input order. A layer whose features lack a bounding
    /// box is never indexed.
    pub spatial_index: bool,
    /// The layer title written in the header (`TITLE`); none by default.
    pub title: Option<String>,
    /// The layer description written in the header (`DESCRIPTION`); none by default.
    pub description: Option<String>,
}

impl Default for FlatGeobufOptions {
    fn default() -> Self {
        Self { spatial_index: true, title: None, description: None }
    }
}

impl FlatGeobufOptions {
    /// Sets a layer creation option, as GDAL names it. Returns `false` for other names.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for a `SPATIAL_INDEX` that is not a boolean (`YES`/`NO`, `TRUE`/`FALSE`,
    /// `ON`/`OFF` or `1`/`0` are accepted, as GDAL's boolean options do): GDAL warns and writes the index. An empty `TITLE` or `DESCRIPTION`
    /// leaves the header without one, as GDAL.
    pub fn set(&mut self, key: &str, value: &str) -> Result<bool> {
        let text = || Some(value.to_string()).filter(|v| !v.is_empty());
        match key.to_ascii_uppercase().as_str() {
            "SPATIAL_INDEX" => {
                self.spatial_index = crate::config::parse_bool(value)
                    .ok_or_else(|| Error::InvalidArgument(format!("FlatGeobuf SPATIAL_INDEX '{value}' is not YES or NO")))?
            }
            "TITLE" => self.title = text(),
            "DESCRIPTION" => self.description = text(),
            _ => return Ok(false),
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_follow_gdal_names_and_defaults() {
        let mut o = FlatGeobufOptions::default();
        assert_eq!((o.spatial_index, o.title.as_deref(), o.description.as_deref()), (true, None, None));
        assert!(o.set("spatial_index", "no").unwrap());
        assert!(o.set("Title", "Rivers").unwrap());
        assert!(o.set("DESCRIPTION", "Main rivers").unwrap());
        assert_eq!((o.spatial_index, o.title.as_deref(), o.description.as_deref()), (false, Some("Rivers"), Some("Main rivers")));
        assert!(o.set("TITLE", "").unwrap());
        assert_eq!(o.title, None);
        assert!(o.set("SPATIAL_INDEX", "YES").unwrap());
        assert!(o.spatial_index);
        for (value, indexed) in [("false", false), ("OFF", false), ("0", false), ("TRUE", true), ("on", true), ("1", true)] {
            assert!(o.set("SPATIAL_INDEX", value).unwrap());
            assert_eq!(o.spatial_index, indexed, "{value}");
        }
        // Not trimmed, and an unknown word is refused with its text, as before.
        for word in ["maybe", "", " YES", "YES ", "y", "2"] {
            let err = o.set("SPATIAL_INDEX", word).unwrap_err().to_string();
            assert!(err.contains(&format!("FlatGeobuf SPATIAL_INDEX '{word}' is not YES or NO")), "{word}: {err}");
        }
        assert!(o.spatial_index, "a refused value leaves the option as it was");
        assert!(!o.set("TEMPORARY_DIR", "/tmp").unwrap());
    }
}
