//! A small XML element tree, for the XML vector formats (GML, GPX, KML).
//!
//! Names are local names: namespace prefixes are dropped, which is how the formats' readers look
//! elements up.

use crate::{Error, Result};
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};

/// Parses an XML document and requires the format's root element, allowing namespace prefixes.
pub(crate) fn parse_document(text: &str, expected: &str, format: &str) -> Result<Element> {
    let root = parse(text).map_err(|error| if error.is_resource_refusal() { error } else { super::document_error(format, error) })?;
    if root.name != expected {
        return Err(super::document_error(format, format!("expected <{expected}> root element, found <{}>", root.name)));
    }
    Ok(root)
}

/// An XML element.
#[derive(Debug, Clone, Default)]
pub struct Element {
    /// The local name (without namespace prefix).
    pub name: String,
    /// The namespace prefix, empty when there is none.
    pub prefix: String,
    /// The attributes, by qualified name, unescaped.
    pub attrs: Vec<(String, String)>,
    /// The child elements, in document order.
    pub children: Vec<Element>,
    /// The text content directly inside the element (not its children's), unescaped.
    pub text: String,
}

impl Element {
    /// An ordinary attribute by local name, preferring an unqualified attribute.
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name && key != "xmlns")
            .or_else(|| {
                self.attrs.iter().find(|(key, _)| key != "xmlns" && !key.starts_with("xmlns:") && key.rsplit(':').next() == Some(name))
            })
            .map(|(_, value)| value.as_str())
    }

    /// A namespace declaration on this element, separate from ordinary attributes.
    pub fn namespace(&self, prefix: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| if prefix.is_empty() { key == "xmlns" } else { key.strip_prefix("xmlns:") == Some(prefix) })
            .map(|(_, value)| value.as_str())
    }

    /// The first child with a local name.
    pub fn child(&self, name: &str) -> Option<&Element> {
        self.children.iter().find(|c| c.name == name)
    }

    /// The children with a local name.
    pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Element> + 'a {
        self.children.iter().filter(move |c| c.name == name)
    }

    /// The trimmed text of the first child with a local name, when it is not empty.
    pub fn child_text(&self, name: &str) -> Option<&str> {
        self.child(name).map(|c| c.text.trim()).filter(|t| !t.is_empty())
    }

    /// The first descendant (depth first, this element included) with a local name.
    pub fn find(&self, name: &str) -> Option<&Element> {
        if self.name == name {
            return Some(self);
        }
        self.children.iter().find_map(|c| c.find(name))
    }

    /// Every descendant with a local name, in document order, not looking inside matches.
    pub fn find_all<'a>(&'a self, name: &str, out: &mut Vec<&'a Element>) {
        for c in &self.children {
            if c.name == name {
                out.push(c);
            } else {
                c.find_all(name, out);
            }
        }
    }
}

/// The local name of a qualified name.
pub(crate) fn local_name(name: &str) -> &str {
    name.rsplit_once(':').map_or(name, |(_, l)| l)
}

fn local(name: &str) -> String {
    local_name(name).to_string()
}

/// The element a start (or empty) tag opens, without children or text.
pub(crate) fn element(e: &BytesStart, strict: bool) -> Result<Element> {
    let mut attrs = Vec::new();
    for attribute in e.attributes() {
        let attribute = match attribute {
            Ok(attribute) => attribute,
            Err(error) if strict => return Err(Error::InvalidData(format!("XML attribute: {error}"))),
            Err(_) => continue,
        };
        let value = match attribute.normalized_value(XmlVersion::Implicit1_0) {
            Ok(value) => value.into_owned(),
            Err(error) if strict => return Err(Error::InvalidData(format!("XML attribute: {error}"))),
            Err(_) => String::new(),
        };
        attrs.push((attribute.key.as_ref().to_string(), value));
    }
    let name = e.name();
    let qname: &str = name.as_ref();
    let prefix = qname.rsplit_once(':').map(|(p, _)| p.to_string()).unwrap_or_default();
    Ok(Element { name: local(qname), prefix, attrs, ..Default::default() })
}

/// Decodes UTF-8, BOM-marked UTF-16, or Latin-1 when the bytes are not UTF-8.
pub fn decode(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    if (bytes.starts_with(b"\xff\xfe") || bytes.starts_with(b"\xfe\xff")) && bytes.len().is_multiple_of(2) {
        let little_endian = bytes.starts_with(b"\xff\xfe");
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| if little_endian { u16::from_le_bytes([pair[0], pair[1]]) } else { u16::from_be_bytes([pair[0], pair[1]]) })
            .collect();
        if let Ok(text) = String::from_utf16(&units) {
            return text;
        }
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => bytes.iter().map(|&b| b as char).collect(),
    }
}

/// The most element levels [`parse`] nests.
pub(crate) const MAX_DEPTH: usize = 1024;

/// Parses a document and returns its root element. Nesting is bounded at [`MAX_DEPTH`] levels.
pub fn parse(text: &str) -> Result<Element> {
    parse_with_limits(text, usize::MAX, MAX_DEPTH, false)
}

/// Parses a well-formed XML document or fragment with exactly one root element. Nesting is
/// bounded at [`MAX_DEPTH`] levels. Undeclared namespace prefixes are still allowed so embedded
/// fragments (such as `<gml:Point>` without `xmlns:gml`) parse cleanly.
pub fn parse_strict(text: &str) -> Result<Element> {
    parse_with_limits(text, usize::MAX, MAX_DEPTH, true)
}

/// Parse legacy XML with a caller-specific element bound and a 256-level nesting bound.
pub fn parse_limited(text: &str, max_elements: usize) -> Result<Element> {
    parse_with_limits(text, max_elements, 256, false)
}

/// Parse well-formed service XML within the same element and nesting budgets, and a JPEG 2000
/// file's GDAL metadata box, which GDAL ignores unless it is well formed.
#[cfg(any(remote, feature = "jp2"))]
pub fn parse_strict_limited(text: &str, max_elements: usize) -> Result<Element> {
    parse_with_limits(text, max_elements, 256, true)
}

fn parse_with_limits(text: &str, max_elements: usize, max_depth: usize, strict: bool) -> Result<Element> {
    let err = |e: &dyn std::fmt::Display| Error::InvalidData(format!("XML: {e}"));
    let mut reader = Reader::from_str(text);
    reader.config_mut().check_end_names = strict;
    let mut stack: Vec<Element> = vec![Element::default()];
    let mut elements = 0usize;
    loop {
        let event = reader.read_event().map_err(|e| err(&e))?;
        if matches!(&event, Event::Start(_) | Event::Empty(_)) {
            if elements >= max_elements {
                return Err(Error::ResourceLimit(format!("XML: element count exceeds {max_elements}")));
            }
            elements += 1;
        }
        if matches!(&event, Event::Start(_) | Event::Empty(_)) && stack.len() > max_depth {
            return Err(Error::ResourceLimit(format!("XML: nesting exceeds {max_depth} element levels")));
        }
        match event {
            Event::Start(e) => stack.push(element(&e, strict)?),
            Event::Empty(e) => {
                let el = element(&e, strict)?;
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(el);
                }
            }
            Event::End(_) => {
                if stack.len() > 1 {
                    let el = stack.pop().unwrap_or_default();
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(el);
                    }
                }
            }
            Event::Text(_) | Event::CData(_) | Event::GeneralRef(_) => match stack.last_mut() {
                Some(top) => append_text(&mut top.text, &event, strict)?,
                None => append_text(&mut String::new(), &event, strict)?,
            },
            Event::Eof => break,
            _ => {}
        }
    }
    if strict && stack.len() != 1 {
        return Err(Error::InvalidData("XML: unclosed elements in a truncated document".into()));
    }
    // Preserve the legacy permissive reader for ordinary file formats.
    while stack.len() > 1 {
        let el = stack.pop().unwrap_or_default();
        if let Some(parent) = stack.last_mut() {
            parent.children.push(el);
        }
    }
    let doc = stack.pop().unwrap_or_default();
    if strict && (doc.children.len() != 1 || !doc.text.trim().is_empty()) {
        return Err(Error::InvalidData("XML: expected one root element".into()));
    }
    doc.children.into_iter().next().ok_or_else(|| Error::InvalidData("XML: no root element".into()))
}

/// Adds the text of a text, CDATA or entity reference event to an element's `text`. Unknown
/// entities are left out, or refused when `strict`.
pub(crate) fn append_text(text: &mut String, event: &Event<'_>, strict: bool) -> Result<()> {
    match event {
        Event::Text(t) => text.push_str(&t.xml10_content()),
        Event::CData(t) => text.push_str(&t.xml10_content()),
        Event::GeneralRef(r) => {
            let c = match r.resolve_char_ref().ok().flatten() {
                Some(c) => Some(c),
                None => match &**r {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    _ => None,
                },
            };
            if strict && c.is_none() {
                return Err(Error::InvalidData(format!("XML: unresolved entity reference &{};", &**r)));
            }
            text.extend(c);
        }
        _ => {}
    }
    Ok(())
}

/// Escapes text for XML content and attribute values, `'` included (unlike
/// `drivers::common::xml_escape`, which keeps it as GDAL's metadata writers do).
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn utf16_boms_preserve_document_text_and_surrogate_pairs() {
        let text = "<kml><name>café 🌍</name></kml>";
        for little_endian in [true, false] {
            let mut bytes = if little_endian { vec![0xff, 0xfe] } else { vec![0xfe, 0xff] };
            for unit in text.encode_utf16() {
                bytes.extend(if little_endian { unit.to_le_bytes() } else { unit.to_be_bytes() });
            }
            assert_eq!(super::decode(&bytes), text);
        }
    }

    #[test]
    fn caller_element_limit_counts_empty_siblings() {
        assert!(super::parse_limited("<a><b/><b/><b/></a>", 3).unwrap_err().to_string().contains("element count"));
        assert_eq!(super::parse_limited("<a><b/><b/></a>", 3).unwrap().children.len(), 2);
    }
    use super::*;

    #[test]
    fn deep_trees_fail_before_recursive_traversal_or_drop() {
        let document = "<a>".repeat(100_000);
        assert!(parse_limited(&document, 65_536).unwrap_err().to_string().contains("256 element levels"));
        let allowed = format!("{}{}", "<a>".repeat(256), "</a>".repeat(256));
        let root = parse_limited(&allowed, 65_536).unwrap();
        assert!(root.find("missing").is_none());
        let empty_leaf = format!("{}<b/>{}", "<a>".repeat(256), "</a>".repeat(256));
        assert!(parse_limited(&empty_leaf, 65_536).is_err());
        assert!(parse(&empty_leaf).is_ok());
    }
    #[test]
    fn parses_elements_text_and_entities() {
        let root = parse(r#"<?xml version="1.0"?><a:root xmlns:a="x" a:id="1"><b>T &amp; &#233;<![CDATA[<c>]]></b><b/></a:root>"#).unwrap();
        assert_eq!((root.name.as_str(), root.prefix.as_str()), ("root", "a"));
        assert_eq!(root.attr("id"), Some("1"));
        assert_eq!(root.children_named("b").count(), 2);
        assert_eq!(root.child_text("b"), Some("T & é<c>"));
        assert_eq!(escape("a<b & \"c\""), "a&lt;b &amp; &quot;c&quot;");
    }
}
