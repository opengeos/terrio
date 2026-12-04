// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The GML open options SWAP_COORDINATES, INVERT_AXIS_ORDER_IF_LAT_LONG, GML_FIELDTYPES and XSD
//! on northing-first EPSG:2180 parcels (issues #1510 and #1511). The coordinates and field types
//! match GDAL 3.12.1 with the same options, except where noted: GDAL keeps the types an
//! application schema declares under GML_FIELDTYPES=ALWAYS_STRING and drops leading spaces.

use terrio::{FieldType, FieldValue, Geometry, Layer, VectorOpenOptions};

fn fixture(name: &str) -> String {
    format!("{}/tests/data/gml_options/{name}", env!("CARGO_MANIFEST_DIR"))
}

fn open(path: &str, options: &[(&str, &str)]) -> terrio::Result<Layer> {
    let mut open = VectorOpenOptions::default();
    for (key, value) in options {
        assert!(open.set(key, value)?, "{key}");
    }
    Ok(terrio::open_vector(path, &open)?.layers.remove(0))
}

/// The first vertex of each feature's exterior ring.
fn first_vertices(layer: &Layer) -> Vec<(f64, f64)> {
    layer
        .features
        .iter()
        .map(|f| match f.geometry.as_ref().unwrap() {
            Geometry::Polygon { exterior, .. } => (exterior.0[0].x, exterior.0[0].y),
            other => panic!("not a polygon: {other:?}"),
        })
        .collect()
}

fn field(layer: &Layer, name: &str) -> (FieldType, Vec<FieldValue>) {
    let i = layer.schema.fields().iter().position(|f| f.name == name).unwrap_or_else(|| panic!("no field {name}"));
    (layer.schema.fields()[i].field_type, layer.features.iter().map(|f| f.attributes[i].clone()).collect())
}

fn text(values: &[&str]) -> Vec<FieldValue> {
    values.iter().map(|v| FieldValue::Text((*v).into())).collect()
}

const EAST_NORTH: [(f64, f64); 2] = [(640000.25, 520000.5), (640020.25, 520020.5)];
const NORTH_EAST: [(f64, f64); 2] = [(520000.5, 640000.25), (520020.5, 640020.25)];

#[test]
fn swap_coordinates_controls_northing_first_epsg_2180() {
    let urn = fixture("parcels_urn.gml");
    let short = fixture("parcels_short.gml");
    for (path, options, expected) in [
        // A URN declares EPSG's northing-first order: AUTO swaps it to east/north.
        (&urn, &[][..], EAST_NORTH),
        (&urn, &[("SWAP_COORDINATES", "AUTO")][..], EAST_NORTH),
        (&urn, &[("SWAP_COORDINATES", "YES")][..], EAST_NORTH),
        (&urn, &[("SWAP_COORDINATES", "NO")][..], NORTH_EAST),
        (&urn, &[("INVERT_AXIS_ORDER_IF_LAT_LONG", "NO")][..], NORTH_EAST),
        (&urn, &[("INVERT_AXIS_ORDER_IF_LAT_LONG", "NO"), ("SWAP_COORDINATES", "YES")][..], EAST_NORTH),
        (&urn, &[("GML_SWAP_COORDINATES", "NO")][..], NORTH_EAST),
        // A short EPSG:2180 name keeps file order, which these servers also write northing first.
        (&short, &[][..], NORTH_EAST),
        (&short, &[("SWAP_COORDINATES", "YES")][..], EAST_NORTH),
        (&short, &[("SWAP_COORDINATES", "NO")][..], NORTH_EAST),
        (&short, &[("INVERT_AXIS_ORDER_IF_LAT_LONG", "NO")][..], NORTH_EAST),
    ] {
        let layer = open(path, options).unwrap();
        assert_eq!(first_vertices(&layer), expected, "{path} {options:?}");
        assert_eq!(layer.crs_epsg(), Some(2180), "{path} {options:?}");
    }
    // Coordinates left in a north/east file order are flagged, as their CRS no longer fits them.
    terrio::warnings::take();
    open(&urn, &[("SWAP_COORDINATES", "NO")]).unwrap();
    assert!(terrio::warnings::take().iter().any(|w| w.contains("keeps its north/east coordinates in file order")));
    open(&short, &[("SWAP_COORDINATES", "NO")]).unwrap();
    assert!(!terrio::warnings::take().iter().any(|w| w.contains("file order")));
    let error = open(&urn, &[("SWAP_COORDINATES", "MAYBE")]).unwrap_err();
    assert!(matches!(error, terrio::Error::InvalidArgument(_)), "{error}");
}

#[test]
fn forced_swap_reads_a_layer_that_mixes_axis_declarations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mixed.gml");
    let text = std::fs::read_to_string(fixture("parcels_urn.gml")).unwrap();
    // The second parcel names its CRS the short way: AUTO cannot read one convention for both.
    let at = text.rfind("urn:ogc:def:crs:EPSG::2180").unwrap();
    std::fs::write(&path, format!("{}EPSG:2180{}", &text[..at], &text[at + "urn:ogc:def:crs:EPSG::2180".len()..])).unwrap();
    let path = path.to_str().unwrap();
    // The native reader refuses it; with the `gdal` feature, GDAL's reader takes the file instead.
    #[cfg(not(feature = "gdal"))]
    assert!(
        open(path, &[])
            .unwrap_err()
            .to_string()
            .contains("mixed coordinate axis conventions within a layer; set SWAP_COORDINATES=YES or NO")
    );
    assert_eq!(first_vertices(&open(path, &[("SWAP_COORDINATES", "YES")]).unwrap()), EAST_NORTH);
    assert_eq!(first_vertices(&open(path, &[("SWAP_COORDINATES", "NO")]).unwrap()), NORTH_EAST);
    // With options set, the refusal is final in every build: GDAL would read the file without them.
    let error = open(path, &[("GML_FIELDTYPES", "ALWAYS_STRING")]).unwrap_err().to_string();
    assert!(error.contains("mixed coordinate axis conventions") && error.ends_with("ignore the GML open options"), "{error}");

    // A URN geometry after a short first name is flagged too when it stays in file order.
    let first = text.find("urn:ogc:def:crs:EPSG::2180").unwrap();
    let path = dir.path().join("short_first.gml");
    std::fs::write(&path, format!("{}EPSG:2180{}", &text[..first], &text[first + "urn:ogc:def:crs:EPSG::2180".len()..])).unwrap();
    terrio::warnings::take();
    open(path.to_str().unwrap(), &[("SWAP_COORDINATES", "NO")]).unwrap();
    assert!(terrio::warnings::take().iter().any(|w| w.contains("keeps its north/east coordinates in file order")));
}

#[test]
fn always_string_keeps_the_source_text_of_every_attribute() {
    let urn = fixture("parcels_urn.gml");
    // Without a schema, GDAL types a number with a leading zero as text.
    let layer = open(&urn, &[]).unwrap();
    assert_eq!(field(&layer, "numer_obrebu"), (FieldType::Text, text(&["0025", "0103"])));
    assert_eq!(field(&layer, "powierzchnia"), (FieldType::Float, vec![FieldValue::Float(0.15), FieldValue::Float(12.0)]));

    let layer = open(&urn, &[("GML_FIELDTYPES", "ALWAYS_STRING")]).unwrap();
    assert_eq!(field(&layer, "numer_obrebu"), (FieldType::Text, text(&["0025", "0103"])));
    assert_eq!(field(&layer, "powierzchnia"), (FieldType::Text, text(&["0.1500", "12.0"])));
    assert_eq!(field(&layer, "opis"), (FieldType::Text, text(&[" padded ", "x"])));
    assert_eq!(field(&layer, "gml_id"), (FieldType::Text, text(&["dzialka.1", "dzialka.2"])));
    assert_eq!(first_vertices(&layer), EAST_NORTH);

    // A schema's integer and decimal types are read as such, unless every field is a string.
    let xsd = fixture("dzialka_schema.xsd");
    let layer = open(&urn, &[("XSD", &xsd)]).unwrap();
    assert_eq!(field(&layer, "numer_obrebu"), (FieldType::Integer, vec![FieldValue::Integer(25), FieldValue::Integer(103)]));
    assert_eq!(field(&layer, "powierzchnia"), (FieldType::Float, vec![FieldValue::Float(0.15), FieldValue::Float(12.0)]));
    let layer = open(&urn, &[("XSD", &xsd), ("GML_FIELDTYPES", "ALWAYS_STRING")]).unwrap();
    let names: Vec<_> = layer.schema.fields().iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["gml_id", "numer_obrebu", "powierzchnia", "opis"]);
    assert_eq!(field(&layer, "numer_obrebu"), (FieldType::Text, text(&["0025", "0103"])));
    assert_eq!(field(&layer, "powierzchnia"), (FieldType::Text, text(&["0.1500", "12.0"])));
    assert_eq!(field(&layer, "opis"), (FieldType::Text, text(&[" padded ", "x"])));
}

#[test]
fn repeated_values_with_a_leading_zero_make_a_string_list() {
    // As GDAL 3.12.1 reads it: `0025` repeated is a StringList, as a single `0025` is a String.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("repeated.gml");
    std::fs::write(
        &path,
        r#"<FeatureCollection><featureMember><p><code>0025</code><code>0103</code></p></featureMember><featureMember><p><code>7</code></p></featureMember></FeatureCollection>"#,
    )
    .unwrap();
    let ds = terrio::open_vector(path.to_str().unwrap(), &VectorOpenOptions::default()).unwrap();
    let layer = &ds.layers[0];
    let code = layer.schema.fields().iter().position(|f| f.name == "code").unwrap();
    assert_eq!(ds.ogr_type(layer, code).field_type.name(), "StringList");
    assert_eq!(field(layer, "code").1, text(&[r#"["0025","0103"]"#, r#"["7"]"#]));
}

#[test]
fn always_string_lists_repeated_properties_as_strings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("repeated.gml");
    std::fs::write(
        &path,
        r#"<FeatureCollection><featureMember><p><code> 007</code><code>8</code><n>1.50</n></p></featureMember><featureMember><p><code>9</code><n>2</n></p></featureMember></FeatureCollection>"#,
    )
    .unwrap();
    let mut options = VectorOpenOptions::default();
    options.set("GML_FIELDTYPES", "ALWAYS_STRING").unwrap();
    let ds = terrio::open_vector(path.to_str().unwrap(), &options).unwrap();
    let layer = &ds.layers[0];
    let code = layer.schema.fields().iter().position(|f| f.name == "code").unwrap();
    assert_eq!(ds.ogr_type(layer, code).field_type.name(), "StringList");
    // List items keep their leading spaces too, as scalars do.
    assert_eq!(field(layer, "code").1, text(&[r#"[" 007","8"]"#, r#"["9"]"#]));
    assert_eq!(field(layer, "n"), (FieldType::Text, text(&["1.50", "2"])));
}

#[test]
fn wfs_services_refuse_gml_options() {
    let mut options = VectorOpenOptions::default();
    options.set("SWAP_COORDINATES", "YES").unwrap();
    let error = terrio::open_vector("WFS:https://example.invalid/wfs", &options).unwrap_err();
    assert!(matches!(&error, terrio::Error::InvalidArgument(m) if m.contains("SWAP_COORDINATES")), "{error}");
}

#[test]
fn a_refused_sidecar_schema_is_skipped_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("parcels.gml");
    std::fs::copy(fixture("parcels_urn.gml"), &path).unwrap();
    std::fs::File::create(dir.path().join("parcels.xsd")).unwrap().set_len((16 << 20) + 1).unwrap();
    terrio::warnings::take();
    let layer = open(path.to_str().unwrap(), &[]).unwrap();
    assert_eq!(field(&layer, "numer_obrebu").0, FieldType::Text);
    assert!(terrio::warnings::take().iter().any(|w| w.contains("schema next to the document is not used")));
}

#[test]
fn xsd_names_the_schema_instead_of_the_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("parcels.gml");
    std::fs::copy(fixture("parcels_urn.gml"), &path).unwrap();
    // A sidecar saying every property is a string is ignored for the one the option names.
    let schema = std::fs::read_to_string(fixture("dzialka_schema.xsd")).unwrap();
    std::fs::write(dir.path().join("parcels.xsd"), schema.replace("xs:integer", "xs:string").replace("xs:decimal", "xs:string")).unwrap();
    let path = path.to_str().unwrap();
    assert_eq!(field(&open(path, &[]).unwrap(), "numer_obrebu").0, FieldType::Text);
    let layer = open(path, &[("XSD", &fixture("dzialka_schema.xsd"))]).unwrap();
    assert_eq!(field(&layer, "numer_obrebu"), (FieldType::Integer, vec![FieldValue::Integer(25), FieldValue::Integer(103)]));

    let missing = dir.path().join("absent.xsd");
    let error = open(path, &[("XSD", missing.to_str().unwrap())]).unwrap_err();
    assert!(error.to_string().contains("cannot read the XSD schema"), "{error}");
    let large = dir.path().join("large.xsd");
    std::fs::File::create(&large).unwrap().set_len((16 << 20) + 1).unwrap();
    assert!(open(path, &[("XSD", large.to_str().unwrap())]).unwrap_err().to_string().contains("larger than"));
    let garbage = dir.path().join("garbage.xsd");
    std::fs::write(&garbage, "secret text, not XML").unwrap();
    let error = open(path, &[("XSD", garbage.to_str().unwrap())]).unwrap_err().to_string();
    assert!(error.contains("is not XML") && !error.contains("secret"), "{error}");
    let not_schema = fixture("parcels_short.gml");
    assert!(open(path, &[("XSD", &not_schema)]).unwrap_err().to_string().contains("not an XML schema"));
    // A directory or device is refused before it is read: a FIFO could block the read forever.
    let error = open(path, &[("XSD", dir.path().to_str().unwrap())]).unwrap_err().to_string();
    assert!(error.contains("not a regular file"), "{error}");
    #[cfg(unix)]
    {
        assert!(open(path, &[("XSD", "/dev/null")]).unwrap_err().to_string().contains("not a regular file"));
        // A socket fails to open (ENXIO), as a directory does on Windows: the error still names it.
        let socket = dir.path().join("schema.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let error = open(path, &[("XSD", socket.to_str().unwrap())]).unwrap_err().to_string();
        assert!(error.contains("not a regular file ("), "{error}");
        // A FIFO is refused before it is opened: opening it would wait for a writer.
        let fifo = dir.path().join("schema.fifo");
        if std::process::Command::new("mkfifo").arg(&fifo).status().is_ok_and(|status| status.success()) {
            let (send, receive) = std::sync::mpsc::channel();
            let (gml, fifo) = (path.to_string(), fifo.to_str().unwrap().to_string());
            std::thread::spawn(move || send.send(open(&gml, &[("XSD", &fifo)]).map(|_| ()).map_err(|e| e.to_string())));
            let error = receive.recv_timeout(std::time::Duration::from_secs(10)).expect("a FIFO XSD blocked the read").unwrap_err();
            assert!(error.contains("not a regular file"), "{error}");
        }
    }
}

#[test]
fn options_apply_to_gml_bytes() {
    let bytes = std::fs::read(fixture("parcels_urn.gml")).unwrap();
    let mut options = VectorOpenOptions::default();
    options.set("SWAP_COORDINATES", "NO").unwrap();
    options.set("GML_FIELDTYPES", "ALWAYS_STRING").unwrap();
    options.set("XSD", &fixture("dzialka_schema.xsd")).unwrap();
    let layer = terrio::memory::open_vector_bytes(bytes, "parcels.gml", &options).unwrap().layers.remove(0);
    assert_eq!(first_vertices(&layer), NORTH_EAST);
    assert_eq!(field(&layer, "powierzchnia"), (FieldType::Text, text(&["0.1500", "12.0"])));
}

#[cfg(all(feature = "remote", not(target_family = "wasm")))]
#[test]
fn xsd_reads_a_schema_url() {
    use std::io::{BufRead, BufReader, Write};
    let body = std::fs::read(fixture("dzialka_schema.xsd")).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            if reader.read_line(&mut first).unwrap_or(0) == 0 {
                continue;
            }
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 && !line.trim().is_empty() {
                line.clear();
            }
            record.lock().unwrap().push(first.trim().to_string());
            let found = first.contains("DescribeFeatureType");
            let status = if found { "200 OK" } else { "404 Not Found" };
            let payload: &[u8] = if found { &body } else { b"" };
            let _ =
                stream.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", payload.len()).as_bytes());
            let _ = stream.write_all(payload);
        }
    });
    let url = format!("{base}/ows?service=WFS&request=DescribeFeatureType&typeName=egb:dzialka");
    let layer = open(&fixture("parcels_urn.gml"), &[("XSD", &url)]).unwrap();
    assert_eq!(field(&layer, "numer_obrebu"), (FieldType::Integer, vec![FieldValue::Integer(25), FieldValue::Integer(103)]));
    assert_eq!(requests.lock().unwrap().len(), 1);
    let error = open(&fixture("parcels_urn.gml"), &[("XSD", &format!("{base}/missing.xsd"))]).unwrap_err();
    assert!(error.to_string().contains("status 404"), "{error}");
}
