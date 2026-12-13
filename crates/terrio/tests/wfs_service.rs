// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Native HTTP GET WFS discovery and feature reads; reference GDAL 3.13.3.
#![cfg(all(feature = "remote", not(target_family = "wasm")))]

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use terrio::vector::{FieldValue, Geometry};
use terrio::{VectorOpenOptions, formats::VectorDriver};

fn parameter<'a>(target: &'a str, key: &str) -> Option<&'a str> {
    target.split_once('?')?.1.split('&').find_map(|p| p.split_once('=').filter(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v))
}

fn capabilities(base: &str, version: &str) -> String {
    let ns = if version.starts_with('2') { "http://www.opengis.net/wfs/2.0" } else { "http://www.opengis.net/wfs" };
    let operations = if version == "1.0.0" {
        let entries = ["GetFeature", "DescribeFeatureType"]
            .iter()
            .map(|op| {
                let path = if *op == "GetFeature" { "features" } else { "schema" };
                format!(r#"<{op}><DCPType><HTTP><Get onlineResource="{base}/{path}?fixed=1&amp;encoding=UTF-8"/></HTTP></DCPType></{op}>"#)
            })
            .collect::<String>();
        format!("<Capability><Request>{entries}</Request></Capability>")
    } else {
        let entries=["GetFeature","DescribeFeatureType"].iter().map(|op| {
            let path=if *op=="GetFeature" {"features"}else{"schema"};
            format!(r#"<ows:Operation name="{op}"><ows:DCP><ows:HTTP><ows:Get xlink:href="{base}/{path}?fixed=1&amp;encoding=UTF-8"/></ows:HTTP></ows:DCP></ows:Operation>"#)
        }).collect::<String>();
        format!(
            "<ows:OperationsMetadata>{entries}<ows:Constraint name=\"ImplementsResultPaging\"><ows:DefaultValue>TRUE</ows:DefaultValue></ows:Constraint></ows:OperationsMetadata>"
        )
    };
    let srs_tag = if version == "1.0.0" {
        "SRS"
    } else if version.starts_with('2') {
        "DefaultCRS"
    } else {
        "DefaultSRS"
    };
    let srs = if version == "1.0.0" { "EPSG:4326" } else { "urn:ogc:def:crs:EPSG::4326" };
    let types = ["roads", "empty"]
        .iter()
        .map(|name| format!("<FeatureType><Name>t:{name}</Name><Title>{name}</Title><{srs_tag}>{srs}</{srs_tag}></FeatureType>"))
        .collect::<String>();
    format!(
        r#"<wfs:WFS_Capabilities xmlns:wfs="{ns}" xmlns="{ns}" xmlns:t="urn:test" xmlns:ows="http://www.opengis.net/ows" xmlns:xlink="http://www.w3.org/1999/xlink" version="{version}">{operations}<FeatureTypeList>{types}</FeatureTypeList></wfs:WFS_Capabilities>"#
    )
}

fn schema(name: &str) -> String {
    format!(
        r#"<xs:schema xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:gml="http://www.opengis.net/gml" xmlns:t="urn:test" targetNamespace="urn:test" elementFormDefault="qualified">
<xs:complexType name="{name}Type"><xs:complexContent><xs:extension base="gml:AbstractFeatureType"><xs:sequence>
<xs:element name="geom" type="gml:PointPropertyType"/><xs:element name="name" type="xs:string"/><xs:element name="rank" type="xs:int"/>
</xs:sequence></xs:extension></xs:complexContent></xs:complexType><xs:element name="{name}" type="t:{name}Type"/></xs:schema>"#
    )
}

fn page(name: &str, version: &str, offset: usize, count: usize) -> String {
    let total = if name == "empty" { 0 } else { 5 };
    let ns = if version.starts_with('2') { "http://www.opengis.net/wfs/2.0" } else { "http://www.opengis.net/wfs" };
    let mut features = String::new();
    for i in offset..offset.saturating_add(count).min(total) {
        let member = if version.starts_with('2') { "wfs:member" } else { "gml:featureMember" };
        let xy = if version == "1.0.0" {
            format!("<gml:coordinates>{},{}</gml:coordinates>", 10 + i, 50 + i)
        } else {
            format!("<gml:pos>{} {}</gml:pos>", 50 + i, 10 + i)
        };
        let srs = if version == "1.0.0" { "EPSG:4326" } else { "urn:ogc:def:crs:EPSG::4326" };
        let id = if version == "1.0.0" { "fid" } else { "gml:id" };
        features.push_str(&format!(r#"<{member}><t:{name} {id}="{name}.{}"><t:geom><gml:Point srsName="{srs}">{xy}</gml:Point></t:geom><t:name>point{}</t:name><t:rank>{}</t:rank></t:{name}></{member}>"#,i+1,i+1,i+1));
    }
    let matched = if version.starts_with('2') {
        format!(r#" numberMatched="{total}" numberReturned="{}""#, count.min(total.saturating_sub(offset)))
    } else {
        format!(r#" numberOfFeatures="{}""#, count.min(total.saturating_sub(offset)))
    };
    format!(
        r#"<wfs:FeatureCollection xmlns:wfs="{ns}" xmlns:gml="http://www.opengis.net/gml" xmlns:t="urn:test"{matched}>{features}</wfs:FeatureCollection>"#
    )
}

fn serve(version: &'static str, mode: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let endpoint = base.clone();
    let requests: Arc<Mutex<Vec<String>>> = Arc::default();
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
            let target = first.split_whitespace().nth(1).unwrap_or("/").to_string();
            record.lock().unwrap().push(target.clone());
            let operation = parameter(&target, "REQUEST").unwrap_or("");
            let body = if operation.eq_ignore_ascii_case("GetCapabilities") {
                let mut caps = capabilities(&endpoint, version);
                if mode.starts_with("projected") {
                    caps = caps.replace("EPSG::4326", "EPSG::6708").replace("EPSG:4326", "EPSG:6708");
                }
                if mode.starts_with("feature-default-") {
                    let namespace = match mode {
                        "feature-default-local" => "urn:test",
                        "feature-default-foreign" => "urn:foreign",
                        _ => "http://www.opengis.net/wfs/2.0",
                    };
                    caps = caps.replace("<Name>t:roads</Name>", &format!(r#"<wfs:Name xmlns="{namespace}">roads</wfs:Name>"#));
                }
                if mode.starts_with("no-default") {
                    caps = caps.replace("<DefaultCRS>urn:ogc:def:crs:EPSG::4326</DefaultCRS>", "");
                }
                if mode == "crs84-urn" {
                    caps = caps.replace("urn:ogc:def:crs:EPSG::4326", "urn:ogc:def:crs:OGC:1.3:CRS84");
                }
                if mode == "crs84-url" {
                    caps = caps.replace("urn:ogc:def:crs:EPSG::4326", "http://www.opengis.net/def/crs/OGC/1.3/CRS84");
                }
                if mode == "truncated" {
                    caps.truncate(caps.len() - 24);
                }
                // MapServer (wms.um.sopot.pl): `ms:` is declared only in DescribeFeatureType
                // and the feature collection, not in the capabilities.
                if matches!(mode, "unbound-prefix" | "unbound-prefix-foreign") {
                    caps = caps.replace(r#" xmlns:t="urn:test""#, "");
                }
                // GeoServer (wms2.um.warszawa.pl): the workspace prefix is `wfs`, rebinding the
                // prefix of the capabilities root to the workspace URI.
                if mode == "workspace-wfs" {
                    let ns = if version.starts_with('2') { "http://www.opengis.net/wfs/2.0" } else { "http://www.opengis.net/wfs" };
                    caps = caps.replace(&format!(r#"xmlns:wfs="{ns}""#), r#"xmlns:wfs="urn:test""#).replace("<Name>t:", "<Name>wfs:");
                }
                // The same feature type names with `wfs` still bound to the WFS namespace.
                if mode == "workspace-wfs-ogc" {
                    caps = caps.replace("<Name>t:", "<Name>wfs:");
                }
                // `wfs` bound on each Name to the WFS namespace spelled with HTTPS.
                if mode == "workspace-wfs-ogc-https" {
                    caps = caps.replace("<Name>t:", r#"<Name xmlns:wfs="https://www.opengis.net/wfs/2.0">wfs:"#);
                }
                if matches!(mode, "count-default" | "capped-matched") {
                    caps = caps.replace(
                        r#"<ows:Constraint name="ImplementsResultPaging"><ows:DefaultValue>TRUE</ows:DefaultValue></ows:Constraint>"#,
                        r#"<ows:Constraint name="CountDefault"><ows:NoValues/><ows:DefaultValue>3</ows:DefaultValue></ows:Constraint>"#,
                    );
                }
                // A non-numeric default maximum listed first does not hide the numeric one.
                if mode == "count-default" && version.starts_with('2') {
                    caps = caps.replace(
                        r#"<ows:Constraint name="CountDefault">"#,
                        r#"<ows:Constraint name="DefaultMaxFeatures"><ows:NoValues/><ows:DefaultValue>unbounded</ows:DefaultValue></ows:Constraint><ows:Constraint name="CountDefault">"#,
                    );
                }
                // MapServer's WFS 1.1 (OWS 1.0): the default maximum as a direct ows:Value.
                if mode == "count-default" && version == "1.1.0" {
                    caps = caps.replace(
                        r#"<ows:Constraint name="CountDefault"><ows:NoValues/><ows:DefaultValue>3</ows:DefaultValue></ows:Constraint>"#,
                        r#"<ows:Constraint name="DefaultMaxFeatures"><ows:Value>3</ows:Value></ows:Constraint>"#,
                    );
                }
                // Paging listed only as AllowedValues, with no DefaultValue.
                if mode == "paging-allowed-values" {
                    caps = caps.replace(
                        r#"<ows:Constraint name="ImplementsResultPaging"><ows:DefaultValue>TRUE</ows:DefaultValue></ows:Constraint>"#,
                        r#"<ows:Constraint name="ImplementsResultPaging"><ows:AllowedValues><ows:Value>TRUE</ows:Value><ows:Value>FALSE</ows:Value></ows:AllowedValues></ows:Constraint>"#,
                    );
                }
                // geoportal2 (EwMapa): WFS 2.0 without an ImplementsResultPaging constraint,
                // ignoring STARTINDEX, its prefix declared on each Name.
                if matches!(mode, "no-paging-constraint" | "repeat" | "repeat-capped" | "repeat-small-matched") {
                    caps = caps
                        .replace(
                            r#"<ows:Constraint name="ImplementsResultPaging"><ows:DefaultValue>TRUE</ows:DefaultValue></ows:Constraint>"#,
                            "",
                        )
                        .replace(r#" xmlns:t="urn:test""#, "")
                        .replace("<FeatureType><Name>", r#"<FeatureType><Name xmlns:t="urn:test">"#);
                }
                caps
            } else if operation.eq_ignore_ascii_case("DescribeFeatureType") {
                let name = if target.contains("empty") { "empty" } else { "roads" };
                let mut xsd = schema(name);
                if mode == "inline" {
                    xsd = xsd
                        .replace(
                            &format!(r#"<xs:complexType name="{name}Type">"#),
                            &format!(r#"<xs:element name="{name}"><xs:complexType>"#),
                        )
                        .replace(
                            &format!(r#"</xs:complexType><xs:element name="{name}" type="t:{name}Type"/>"#),
                            "</xs:complexType></xs:element>",
                        );
                }
                if mode == "inline" {
                    xsd = xsd
                        .replace(
                            &format!(r#"<xs:element name="{name}"><xs:complexType>"#),
                            &format!(r#"<xs:element name="{name}" xmlns:g="http://www.opengis.net/gml/3.2"><xs:complexType>"#),
                        )
                        .replace("gml:PointPropertyType", "g:PointPropertyType");
                }
                if mode == "alias" {
                    xsd = xsd
                        .replace("xmlns:gml=", "xmlns:gml32=")
                        .replace("http://www.opengis.net/gml\"", "http://www.opengis.net/gml/3.2\"")
                        .replace("gml:", "gml32:");
                }
                if mode == "local-default" {
                    xsd = xsd
                        .replace(r#"targetNamespace="urn:test""#, r#"xmlns="urn:test" targetNamespace="urn:test""#)
                        .replace(&format!(r#"type="t:{name}Type""#), &format!(r#"type="{name}Type""#));
                }
                if matches!(mode, "imported-type" | "imported-default") {
                    xsd = xsd
                        .replace(r#"targetNamespace="urn:test""#, r#"xmlns:foreign="urn:foreign" targetNamespace="urn:test""#)
                        .replace(&format!(r#"type="t:{name}Type""#), &format!(r#"type="foreign:{name}Type""#));
                    xsd = xsd.replace("<xs:complexType", r#"<xs:import namespace="urn:foreign"/><xs:complexType"#);
                    if mode == "imported-default" {
                        xsd = xsd
                            .replace(r#"targetNamespace="urn:test""#, r#"xmlns="urn:foreign" targetNamespace="urn:test""#)
                            .replace(&format!(r#"type="foreign:{name}Type""#), &format!(r#"type="{name}Type""#));
                    }
                }
                if mode == "named-scalar" {
                    xsd = xsd.replace("</xs:schema>", r#"<xs:simpleType name="int"><xs:restriction base="xs:string"/></xs:simpleType><xs:simpleType name="Code"><xs:restriction base="t:int"><xs:whiteSpace value="collapse"/></xs:restriction></xs:simpleType></xs:schema>"#)
                        .replace(r#"name="rank" type="xs:int""#, r#"name="rank" type="t:Code""#);
                }
                if matches!(mode, "bad-boolean" | "boolean") {
                    xsd = xsd.replace(r#"name="rank" type="xs:int""#, r#"name="rank" type="xs:boolean""#);
                }
                if mode == "bad-float" {
                    xsd = xsd.replace(r#"name="rank" type="xs:int""#, r#"name="rank" type="xs:double""#);
                }
                if mode == "gml-code" {
                    xsd = xsd.replace(r#"name="rank" type="xs:int""#, r#"name="rank" type="gml:CodeType""#);
                }
                if mode == "inherited" {
                    xsd = xsd.replace(r#"<xs:element name="rank" type="xs:int"/>"#, "")
                        .replace(r#"base="gml:AbstractFeatureType""#, r#"base="t:Base""#)
                        .replace("</xs:schema>", r#"<xs:complexType name="Base"><xs:complexContent><xs:extension base="gml:AbstractFeatureType"><xs:sequence><xs:element name="rank" type="xs:int"/></xs:sequence></xs:extension></xs:complexContent></xs:complexType></xs:schema>"#);
                }
                if mode == "external-base" {
                    xsd = xsd.replace(r#"base="gml:AbstractFeatureType""#, r#"xmlns:f="urn:foreign" base="f:Base""#);
                }
                if mode == "cyclic-base" {
                    xsd = xsd.replace(r#"base="gml:AbstractFeatureType""#, &format!(r#"base="t:{name}Type""#));
                }
                if mode == "omitted-form" {
                    xsd = xsd.replace(r#" elementFormDefault="qualified""#, "");
                }
                if mode == "unsigned-long" {
                    xsd = xsd.replace(r#"name="rank" type="xs:int""#, r#"name="rank" type="xs:unsignedLong""#);
                }
                if mode == "unqualified" {
                    xsd = xsd.replace(r#"elementFormDefault="qualified""#, r#"elementFormDefault="unqualified""#);
                }
                if mode == "form-override" {
                    xsd = xsd.replace(r#"name="name" type="xs:string""#, r#"name="name" type="xs:string" form="unqualified""#);
                }
                if mode == "global-ref" {
                    xsd = xsd
                        .replace(r#"<xs:element name="name" type="xs:string"/>"#, r#"<xs:element ref="t:name"/>"#)
                        .replace("</xs:schema>", r#"<xs:element name="name" type="xs:string"/></xs:schema>"#);
                }
                if mode == "dense" {
                    let fields =
                        (0..5000).map(|i| format!(r#"<xs:element name="f{i}" type="xs:string" minOccurs="0"/>"#)).collect::<String>();
                    xsd = xsd.replace("</xs:sequence>", &format!("{fields}</xs:sequence>"));
                }
                xsd
            } else if operation.eq_ignore_ascii_case("GetFeature") {
                if mode == "retry-exception" && record.lock().unwrap().iter().filter(|request| request.contains("GetFeature")).count() > 1 {
                    r#"<ows:ExceptionReport xmlns:ows="http://www.opengis.net/ows"><ows:Exception><ows:ExceptionText>Final exception after retry</ows:ExceptionText></ows:Exception></ows:ExceptionReport>"#.into()
                } else if matches!(mode, "exception" | "exception-status" | "retry-exception") {
                    r#"<ows:ExceptionReport xmlns:ows="http://www.opengis.net/ows"><ows:Exception><ows:ExceptionText>Layer unavailable</ows:ExceptionText></ows:Exception></ows:ExceptionReport>"#.into()
                } else {
                    let offset = if matches!(mode, "repeat" | "repeat-no-ids" | "repeat-capped" | "repeat-small-matched") {
                        0
                    } else {
                        parameter(&target, "STARTINDEX").and_then(|s| s.parse().ok()).unwrap_or(0)
                    };
                    let mut count =
                        parameter(&target, "COUNT").or_else(|| parameter(&target, "MAXFEATURES")).and_then(|s| s.parse().ok()).unwrap_or(
                            // A server capping unpaged responses below its numberMatched.
                            if matches!(mode, "repeat-capped" | "count-default") { 3 } else { 5 },
                        );
                    // Servers whose maximum of 3 also caps a larger requested COUNT.
                    if matches!(mode, "count-default" | "capped-matched") {
                        count = count.min(3);
                    }
                    if mode == "dense" {
                        let features = (0..500)
                            .map(|i| {
                                format!(
                                    r#"<wfs:member><t:roads gml:id="r{i}"><t:name>r{i}</t:name><t:rank>{i}</t:rank></t:roads></wfs:member>"#
                                )
                            })
                            .collect::<String>();
                        format!(
                            r#"<wfs:FeatureCollection xmlns:wfs="http://www.opengis.net/wfs/2.0" xmlns:gml="http://www.opengis.net/gml" xmlns:t="urn:test" numberMatched="500">{features}</wfs:FeatureCollection>"#
                        )
                    } else {
                        let mut data = page(if target.contains("empty") { "empty" } else { "roads" }, version, offset, count);
                        if mode.starts_with("projected") {
                            data = data.replace("EPSG::4326", "EPSG::6708").replace("EPSG:4326", "EPSG:6708");
                        }
                        if mode == "projected-mixed-axis" {
                            data = data
                                .replace(r#"srsName="urn:ogc:def:crs:EPSG::6708"><gml:pos>51 11"#, r#"srsName="EPSG:6708"><gml:pos>11 51"#);
                        }
                        if matches!(mode, "bad-integer" | "bad-float" | "bad-boolean") {
                            data = data.replace("<t:rank>1</t:rank>", "<t:rank>abc</t:rank>");
                        }
                        if mode == "unsigned-long" {
                            data = data.replace("<t:rank>1</t:rank>", "<t:rank>18446744073709551615</t:rank>");
                        }
                        if mode == "no-default-empty-crs" {
                            data = data.replace("</wfs:FeatureCollection>", r#"<gml:boundedBy><gml:Envelope srsName="urn:ogc:def:crs:EPSG::4326"><gml:lowerCorner>49 9</gml:lowerCorner><gml:upperCorner>52 12</gml:upperCorner></gml:Envelope></gml:boundedBy></wfs:FeatureCollection>"#);
                        }
                        if mode.starts_with("member-") {
                            let (container, member, geometry) = match mode {
                                "member-point" => ("MultiPoint", "pointMember", "LineString"),
                                "member-point-array" => ("MultiPoint", "pointMembers", "LineString"),
                                "member-line" => ("MultiCurve", "curveMember", "Point"),
                                "member-surface" => ("MultiSurface", "surfaceMember", "Point"),
                                "member-invalid-point" => ("MultiPoint", "pointMember", "Point"),
                                "member-valid-point" => ("MultiPoint", "pointMember", "Point"),
                                _ => unreachable!(),
                            };
                            let position = if mode == "member-invalid-point" { "invalid" } else { "50 10" };
                            let replacement = format!(
                                "<t:geom><gml:{container} srsName=\"urn:ogc:def:crs:EPSG::4326\"><gml:{member}><gml:{geometry}><gml:pos>{position}</gml:pos></gml:{geometry}></gml:{member}></gml:{container}></t:geom>"
                            );
                            for i in 0..5 {
                                data = data.replace(&format!(r#"<t:geom><gml:Point srsName="urn:ogc:def:crs:EPSG::4326"><gml:pos>{} {}</gml:pos></gml:Point></t:geom>"#,50+i,10+i), &replacement);
                            }
                        }
                        if mode == "boolean" {
                            for i in 1..=5 {
                                data = data.replace(
                                    &format!("<t:rank>{i}</t:rank>"),
                                    match i {
                                        1 => "<t:rank>true</t:rank>",
                                        2 => "<t:rank>0</t:rank>",
                                        3 => "<t:rank>1</t:rank>",
                                        _ => "<t:rank>false</t:rank>",
                                    },
                                );
                            }
                        }
                        if mode == "large-page" {
                            // A trailing comment makes the page larger than any metadata document.
                            data.push_str(&format!("<!--{}-->", " ".repeat(8000)));
                        }
                        // Every feature with the same name and rank: only gml:id and geometry differ.
                        if mode == "same-attributes" {
                            for i in 1..=5 {
                                data = data
                                    .replace(&format!("<t:name>point{i}</t:name>"), "<t:name>same</t:name>")
                                    .replace(&format!("<t:rank>{i}</t:rank>"), "<t:rank>1</t:rank>");
                            }
                        }
                        if mode == "repeat-small-matched" {
                            data = data.replace(r#" numberMatched="5""#, r#" numberMatched="4""#);
                        }
                        if mode == "count-default" {
                            data = data.replace(r#" numberMatched="5""#, "");
                        }
                        if mode == "srsname" && target.contains("6708") {
                            data = data.replace("EPSG::4326", "EPSG::6708");
                        }
                        if mode == "legacy-srs" {
                            data = data.replace("EPSG:4326", "http://www.opengis.net/gml/srs/epsg.xml#4326");
                        }
                        if matches!(mode, "named-scalar" | "gml-code") {
                            data = data.replace("<t:rank>1</t:rank>", "<t:rank>  007  </t:rank>");
                        }
                        if matches!(mode, "unqualified" | "omitted-form") {
                            for property in ["geom", "name", "rank"] {
                                data = data.replace(&format!("t:{property}"), property);
                            }
                        }
                        if mode == "form-override" {
                            data = data.replace("t:name", "name");
                        }
                        if mode == "foreign-scalar" {
                            data = data.replace("<t:name>", r#"<t:name xmlns:t="urn:foreign">"#);
                        }
                        if mode == "foreign-geometry" {
                            data = data.replace("<t:geom>", r#"<t:geom xmlns:t="urn:foreign">"#);
                        }
                        if mode == "gml-metadata" {
                            data = data.replace("</t:roads>", "<gml:name>metadata name</gml:name><gml:description>metadata description</gml:description><gml:identifier>external id</gml:identifier><gml:metaDataProperty><t:any><gml:Point srsName=\"EPSG:3857\"><gml:pos>0 0</gml:pos></gml:Point></t:any></gml:metaDataProperty></t:roads>");
                        }
                        if mode == "empty-geometry" {
                            for i in 0..5 {
                                data = data.replace(&format!(r#"<t:geom><gml:Point srsName="urn:ogc:def:crs:EPSG::4326"><gml:pos>{} {}</gml:pos></gml:Point></t:geom>"#, 50+i, 10+i), "<t:geom/>");
                            }
                        }
                        if matches!(mode, "id-first" | "id-last") {
                            data = data.replace(
                                r#"gml:id="roads.1""#,
                                if mode == "id-first" { r#"id="wrong" gml:id="roads.1""# } else { r#"gml:id="roads.1" id="wrong""# },
                            );
                        }
                        if mode == "id-alias" {
                            data = data
                                .replace("xmlns:gml=", "xmlns:alias=\"http://www.opengis.net/gml\" xmlns:gml=")
                                .replace("gml:id=", "alias:id=");
                        }
                        if mode == "foreign-id" {
                            data = data.replace("gml:id=", "xmlns:f=\"urn:foreign\" f:id=");
                        }
                        if mode == "mixed-points" && offset == 2 {
                            data = data
                                .replace("<t:geom>", "<t:geom><gml:MultiPoint><gml:pointMember>")
                                .replace("</t:geom>", "</gml:pointMember></gml:MultiPoint></t:geom>");
                        }
                        if mode == "no-features" {
                            data = page("empty", version, 0, 0);
                        }
                        if matches!(mode, "wrong-namespace" | "unbound-prefix-foreign") {
                            data = data.replace("urn:test", "urn:other");
                        }
                        if mode == "namespace-alias" {
                            data = data.replace("xmlns:t=", "xmlns:b=\"urn:test\" xmlns:t=").replace("t:roads", "b:roads");
                        }
                        if mode == "bad-point" {
                            data = data.replace("<gml:pos>50 10</gml:pos>", "<gml:pos>invalid coordinates</gml:pos>");
                        }
                        if matches!(mode, "wrong-crs" | "no-default-mixed") {
                            data = data.replace(
                                r#"srsName="urn:ogc:def:crs:EPSG::4326"><gml:pos>51 11"#,
                                r#"srsName="urn:ogc:def:crs:EPSG::3857"><gml:pos>51 11"#,
                            );
                        }
                        if mode == "no-default-axis" {
                            data = data
                                .replace(r#"srsName="urn:ogc:def:crs:EPSG::4326"><gml:pos>51 11"#, r#"srsName="EPSG:4326"><gml:pos>11 51"#);
                        }
                        if mode == "shadow-ns" {
                            data = data.replace(r#"xmlns:t="urn:test""#, r#"xmlns:o="urn:noise" o:t="urn:test" xmlns:t="urn:other""#);
                        }
                        if mode == "shadow-ns-good" {
                            data = data.replace(r#"xmlns:t="urn:test""#, r#"xmlns:o="urn:noise" o:t="urn:other" xmlns:t="urn:test""#);
                        }
                        if mode == "scalar-geometry" {
                            data = data.replace(r#"<t:geom><gml:Point srsName="urn:ogc:def:crs:EPSG::4326"><gml:pos>50 10</gml:pos></gml:Point></t:geom>"#, "")
                                .replace("<t:name>point1</t:name>", "<t:name><gml:Point><gml:pos>50 10</gml:pos></gml:Point></t:name>");
                        }
                        if mode == "bad-entity-attribute" {
                            data = data.replace("roads.1", "a&unknown;b");
                        }
                        if mode == "bad-entity" {
                            data = data.replace("point1", "a&unknown;b");
                        }
                        if mode == "good-entity" {
                            data = data.replace("point1", "a&amp;&#x62;");
                        }
                        if mode == "complex" {
                            data = data.replace("<t:name>point1</t:name>", "<t:name><t:nested>point1</t:nested></t:name>");
                        }
                        if matches!(mode, "curve" | "spline") {
                            data =
                                data.replace("<gml:pos>50 10</gml:pos>", "<gml:Arc><gml:posList>50 10 51 11 52 12</gml:posList></gml:Arc>");
                        }
                        if mode == "spline" {
                            data = data
                                .replace("<gml:Arc>", "<gml:Curve><gml:segments><gml:CubicSpline>")
                                .replace("</gml:Arc>", "</gml:CubicSpline></gml:segments></gml:Curve>");
                        }
                        if mode == "restart-ids" {
                            // A server numbering its identifiers per response: distinct pages share them.
                            for i in offset + 1..=offset + count {
                                data = data.replace(&format!(r#"gml:id="roads.{i}""#), &format!(r#"gml:id="roads.{}""#, i - offset));
                            }
                        }
                        if mode == "repeat-no-ids" {
                            data = data.replace(r#"numberMatched="5""#, r#"numberMatched="4""#);
                            for i in 1..=5 {
                                data = data.replace(&format!(r#" gml:id="roads.{i}""#), "");
                            }
                        }
                        data
                    }
                }
            } else {
                "unknown operation".into()
            };
            let status = if mode == "retry-exception" && operation.eq_ignore_ascii_case("GetFeature") {
                if record.lock().unwrap().iter().filter(|request| request.contains("GetFeature")).count() == 1 {
                    "503 Service Unavailable"
                } else {
                    "400 Bad Request"
                }
            } else if mode == "exception-status" && operation.eq_ignore_ascii_case("GetFeature") {
                "400 Bad Request"
            } else {
                "200 OK"
            };
            let header = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(body.as_bytes());
        }
    });
    (format!("WFS:{base}/service?map=demo"), requests)
}

#[test]
fn capabilities_info_and_layer_listing_fetch_no_features() {
    for version in ["1.0.0", "1.1.0", "2.0.0", "2.0.2"] {
        let (source, requests) = serve(version, "normal");
        let info = terrio::info::info_path(&source, &Default::default()).unwrap();
        let value = serde_json::to_value(info).unwrap();
        assert_eq!(value["type"], "vector");
        assert_eq!(value["driver"], "WFS");
        assert_eq!(value["metadata_only"], true);
        assert_eq!(value["layers"].as_array().unwrap().len(), 2);
        assert!(value["layers"][0]["feature_count"].is_null());
        assert_eq!(requests.lock().unwrap().len(), 1);
        requests.lock().unwrap().clear();
        assert_eq!(terrio::list_layers(&source).unwrap(), ["t:roads", "t:empty"]);
        assert_eq!(requests.lock().unwrap().len(), 1);
        requests.lock().unwrap().clear();
        assert_eq!(terrio::inspection::identify(&source, false).unwrap().unwrap().driver, "WFS");
        assert_eq!(requests.lock().unwrap().len(), 1);
    }
}

#[test]
fn versions_schemas_paging_and_authority_axis_order_are_read() {
    for version in ["1.0.0", "1.1.0", "2.0.0", "2.0.2"] {
        let (source, requests) = serve(version, "normal");
        let mut options = VectorOpenOptions { layers: vec!["t:roads".into()], ..Default::default() };
        options.wfs.page_size = 2;
        let ds = terrio::open_vector(&source, &options).unwrap();
        assert_eq!(ds.driver, VectorDriver::WFS);
        let layer = &ds.layers[0];
        assert_eq!(layer.name, "t:roads");
        assert_eq!(layer.features.len(), 5);
        assert_eq!(layer.crs_epsg(), Some(4326));
        for (i, f) in layer.features.iter().enumerate() {
            assert_eq!(f.fid, i as u64);
            assert_eq!(f.attributes[2], FieldValue::Integer((i + 1) as i64));
            assert!(matches!(&f.geometry,Some(Geometry::Point(c)) if c.x==10.0+i as f64 && c.y==50.0+i as f64));
        }
        let requests = requests.lock().unwrap();
        let pages: Vec<_> = requests.iter().filter(|q| q.contains("REQUEST=GetFeature")).collect();
        assert_eq!(pages.len(), if version.starts_with('2') { 3 } else { 1 }, "{requests:?}");
        assert!(requests.iter().all(|q| q.contains("map=demo")), "{requests:?}");
        assert!(requests.iter().all(|q| !q.contains("amp;")), "{requests:?}");
        assert!(pages.iter().all(|q| q.contains(if version.starts_with('2') { "TYPENAMES=t%3Aroads" } else { "TYPENAME=t%3Aroads" })));
    }
}

#[test]
fn selected_ranges_and_empty_layers_keep_schema_and_crs() {
    let (source, _) = serve("2.0.0", "normal");
    let mut options = VectorOpenOptions { layers: vec!["roads".into()], skip_features: 1, max_features: Some(2), ..Default::default() };
    options.wfs.page_size = 1;
    let ds = terrio::open_vector(&source, &options).unwrap();
    assert_eq!(ds.layers[0].features.len(), 2);
    assert!(ds.layers[0].schema.fields()[0].nullable);
    assert_eq!(ds.layers[0].features[0].attributes[2], FieldValue::Integer(2));
    assert_eq!(ds.layers[0].features.iter().map(|feature| feature.fid).collect::<Vec<_>>(), [1, 2]);
    let empty = terrio::open_vector(&source, &VectorOpenOptions { layers: vec!["empty".into()], ..Default::default() }).unwrap();
    assert!(empty.layers[0].features.is_empty());
    assert_eq!(empty.layers[0].schema.fields().len(), 3);
    assert_eq!(empty.layers[0].crs_epsg(), Some(4326));
}

#[test]
fn repeated_pages_and_service_exceptions_are_errors() {
    for (mode, needle) in [("repeat", "STARTINDEX"), ("exception", "Layer unavailable"), ("truncated", "XML")] {
        let (source, _) = serve("2.0.0", mode);
        let mut options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
        options.wfs.page_size = 2;
        options.wfs.paging = Some(true);
        options.wfs.paging_fallback = false;
        let error = terrio::open_vector(&source, &options).unwrap_err().to_string();
        assert!(error.contains(needle), "{error}");
    }
}

#[test]
fn retained_budget_refusals_are_terminal_before_feature_fetch() {
    let (source, requests) = serve("2.0.0", "normal");
    let mut options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    options.wfs.max_vector_bytes = 1;
    assert!(matches!(terrio::open_vector(&source, &options), Err(terrio::Error::ResourceLimit(_))));
    assert_eq!(requests.lock().unwrap().len(), 2);
    assert!(!requests.lock().unwrap().iter().any(|q| q.contains("REQUEST=GetFeature")));
}

#[test]
fn disabled_paging_ranges_include_skipped_features() {
    let (source, _) = serve("2.0.0", "normal");
    let mut options = VectorOpenOptions { layers: vec!["roads".into()], skip_features: 2, max_features: Some(2), ..Default::default() };
    options.wfs.paging = Some(false);
    let ds = terrio::open_vector(&source, &options).unwrap();
    assert_eq!(ds.layers[0].features.len(), 2);
    assert_eq!(ds.layers[0].features[0].attributes[2], FieldValue::Integer(3));
    assert_eq!(ds.layers[0].features.iter().map(|feature| feature.fid).collect::<Vec<_>>(), [2, 3]);
}

/// GDAL 3.12.1 WFS convention: 1.0 uses XY; 1.1/2.0 use declared N-E axis order.
#[test]
fn projected_northing_first_reads_and_filters_follow_wfs_version() {
    for version in ["1.0.0", "1.1.0", "2.0.0"] {
        let (source, requests) = serve(version, "projected");
        let options = VectorOpenOptions {
            layers: vec!["roads".into()],
            max_features: Some(1),
            spatial_filter: Some((9., 49., 12., 52.)),
            ..Default::default()
        };
        let ds = terrio::open_vector(&source, &options).unwrap();
        assert_eq!(ds.layers[0].crs_epsg(), Some(6708));
        assert_eq!(ds.layers[0].features[0].geometry, Some(Geometry::point(10., 50.)));
        let requests = requests.lock().unwrap();
        let feature = requests.iter().find(|q| q.contains("REQUEST=GetFeature")).unwrap();
        let bbox = if version == "1.0.0" { "BBOX=9%2C49%2C12%2C52" } else { "BBOX=49%2C9%2C52%2C12%2C" };
        assert!(feature.contains(bbox), "{version}: {feature}");
    }
}

#[test]
fn projected_pages_refuse_mixed_axis_order_conventions() {
    let (source, requests) = serve("2.0.0", "projected-mixed-axis");
    let options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    let error = terrio::open_vector(&source, &options).unwrap_err();
    assert!(error.to_string().contains("mixed geometry axis orders"), "{error}");
    assert_eq!(requests.lock().unwrap().len(), 3);
}

#[test]
fn crs84_filters_keep_longitude_latitude_order() {
    for mode in ["crs84-urn", "crs84-url"] {
        let (source, requests) = serve("2.0.0", mode);
        let options = VectorOpenOptions {
            layers: vec!["roads".into()],
            max_features: Some(1),
            spatial_filter: Some((9., 49., 12., 52.)),
            ..Default::default()
        };
        terrio::open_vector(&source, &options).unwrap();
        let requests = requests.lock().unwrap();
        let feature = requests.iter().find(|q| q.contains("REQUEST=GetFeature")).unwrap();
        assert!(feature.contains("BBOX=9%2C49%2C12%2C52%2C"), "{feature}");
    }
}

/// Catches a page taken for a repeat by its identifiers alone: a server that numbers them per
/// response returns distinct pages with the same identifiers, which are read as pages.
#[test]
fn pages_with_identifiers_numbered_per_response_are_not_repeats() {
    let (source, _) = serve("2.0.0", "restart-ids");
    let mut options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    options.set("WFS_PAGING", "YES").unwrap();
    options.set("WFS_PAGE_SIZE", "2").unwrap();
    options.wfs.paging_fallback = false;
    let ds = terrio::open_vector(&source, &options).unwrap();
    let names: Vec<_> = ds.layers[0].features.iter().map(|f| f.attributes[1].clone()).collect();
    assert_eq!(names.len(), 5, "{names:?}");
    assert_eq!(names[4], terrio::FieldValue::Text("point5".into()), "{names:?}");
}

#[test]
fn repeated_pages_without_ids_are_refused() {
    let (source, _) = serve("2.0.0", "repeat-no-ids");
    let mut options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    options.wfs.page_size = 2;
    options.wfs.paging_fallback = false;
    let error = terrio::open_vector(&source, &options).unwrap_err();
    assert!(error.to_string().contains("STARTINDEX"), "{error}");
}

#[test]
fn sparse_pages_preflight_the_dense_field_matrix() {
    let (source, _) = serve("2.0.0", "dense");
    let mut options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    options.wfs.max_vector_bytes = 1_000_000;
    let error = terrio::open_vector(&source, &options).unwrap_err();
    assert!(matches!(&error,terrio::Error::ResourceLimit(message) if message.contains("dense")), "{error}");
}

#[cfg(target_os = "linux")]
#[test]
fn dense_field_allocation_failure_is_a_resource_error() {
    const CHILD: &str = "TERRIO_WFS_DENSE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "dense_field_allocation_failure_is_a_resource_error", "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(result.status.success(), "{}\n{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
        return;
    }
    let (source, _) = serve("2.0.0", "dense");
    let mut options = VectorOpenOptions { layers: vec!["roads".into()], max_features: Some(0), ..Default::default() };
    terrio::open_vector(&source, &options).unwrap();
    options.max_features = None;
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let used =
        status.lines().find(|line| line.starts_with("VmSize:")).unwrap().split_whitespace().nth(1).unwrap().parse::<u64>().unwrap() * 1024;
    let limit = libc::rlimit { rlim_cur: used + (40 << 20), rlim_max: used + (40 << 20) };
    let no_core = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: valid pointers; these limits affect only this isolated test child.
    unsafe {
        assert_eq!(libc::setrlimit(libc::RLIMIT_CORE, &no_core), 0);
        assert_eq!(libc::setrlimit(libc::RLIMIT_AS, &limit), 0);
    }
    let error = terrio::open_vector(&source, &options).unwrap_err();
    assert!(matches!(&error, terrio::Error::ResourceLimit(_)), "{error}");
}

#[test]
fn unsupported_complex_and_curved_features_are_explicit_errors() {
    for mode in ["complex", "curve", "spline"] {
        let (source, _) = serve("2.0.0", mode);
        let options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
        let error = terrio::open_vector(&source, &options).unwrap_err();
        assert!(matches!(&error, terrio::Error::Unsupported(_)), "{error}");
    }
}

#[test]
fn schema_namespace_aliases_preserve_fields_and_empty_geometry_types() {
    let (source, _) = serve("2.0.0", "alias");
    let ds = terrio::open_vector(&source, &Default::default()).unwrap();
    for layer in &ds.layers {
        assert_eq!(layer.schema.fields().iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["gml_id", "name", "rank"]);
        assert_eq!(layer.geom_type, Some(terrio::vector::GeometryType::Point));
        assert!(layer.schema.fields()[0].nullable);
    }
    assert_eq!(ds.layers[1].features.len(), 0);
}

#[test]
fn getfeature_urls_report_service_exception_text_without_fallback() {
    let (source, requests) = serve("2.0.0", "exception");
    let url = format!("{}&SERVICE=WFS&REQUEST=GetFeature", source.strip_prefix("WFS:").unwrap());
    let error = terrio::open_vector(&url, &Default::default()).unwrap_err();
    assert!(matches!(&error, terrio::Error::InvalidData(message) if message.contains("Layer unavailable")), "{error}");
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[test]
fn incomplete_single_pages_warn_instead_of_silently_truncating() {
    let (source, _) = serve("2.0.0", "normal");
    let mut options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    options.wfs.paging = Some(false);
    options.wfs.page_size = 2;
    terrio::warnings::take();
    let ds = terrio::open_vector(&source, &options).unwrap();
    assert_eq!(ds.layers[0].features.len(), 2);
    assert!(terrio::warnings::take().iter().any(|w| w.contains("2 of 5") && w.contains("WFS_PAGING=YES")));
}

#[test]
fn anonymous_application_schemas_preserve_nonempty_and_empty_layers() {
    let (source, _) = serve("2.0.0", "inline");
    let ds = terrio::open_vector(&source, &Default::default()).unwrap();
    assert_eq!(ds.layers[0].features.len(), 5);
    assert!(ds.layers[1].features.is_empty());
    for layer in &ds.layers {
        assert_eq!(layer.schema.fields().len(), 3);
        assert_eq!(layer.geom_type, Some(terrio::vector::GeometryType::Point));
        assert!(layer.schema.fields()[0].nullable);
        assert_eq!(layer.schema.fields()[2].field_type, terrio::vector::FieldType::Integer);
    }
}

#[test]
fn malformed_geometry_namespace_crs_and_entities_are_terminal_errors() {
    for mode in ["bad-point", "wrong-namespace", "wrong-crs", "bad-entity", "bad-entity-attribute"] {
        let (source, requests) = serve("2.0.0", mode);
        let options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
        let error = terrio::open_vector(&source, &options).unwrap_err();
        assert!(matches!(error, terrio::Error::InvalidData(_)), "{mode}: {error}");
        assert_eq!(requests.lock().unwrap().len(), 3, "no retry after a rejected first page");
    }
}

#[test]
fn namespace_aliases_and_valid_xml_entities_remain_supported() {
    for mode in ["namespace-alias", "good-entity", "local-default"] {
        let (source, _) = serve("2.0.0", mode);
        let options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
        let ds = terrio::open_vector(&source, &options).unwrap();
        assert_eq!(ds.layers[0].features.len(), 5);
        if mode == "good-entity" {
            assert_eq!(ds.layers[0].features[0].attributes[1], FieldValue::Text("a&b".into()));
        }
    }
}

#[test]
fn generated_bbox_replaces_source_bbox_and_otherwise_keeps_it() {
    for replace in [false, true] {
        let (source, requests) = serve("2.0.0", "normal");
        let source = format!("{source}&bBoX=0%2C0%2C1%2C1");
        let options = VectorOpenOptions {
            layers: vec!["roads".into()],
            max_features: Some(1),
            spatial_filter: replace.then_some((9., 49., 12., 52.)),
            ..Default::default()
        };
        terrio::open_vector(&source, &options).unwrap();
        let seen = requests.lock().unwrap();
        let request = seen.iter().find(|q| q.contains("REQUEST=GetFeature")).unwrap();
        assert_eq!(request.to_ascii_uppercase().matches("BBOX=").count(), 1, "{request}");
        assert!(request.contains(if replace { "BBOX=49%2C9%2C52%2C12%2C" } else { "bBoX=0%2C0%2C1%2C1" }), "{request}");
    }
}

#[test]
fn malformed_recognized_getfeature_does_not_retry_through_gdal() {
    let (source, requests) = serve("2.0.0", "no-features");
    let url = format!("{}&SERVICE=WFS&REQUEST=GetFeature", source.strip_prefix("WFS:").unwrap());
    let error = terrio::open_vector(&url, &Default::default()).unwrap_err();
    assert!(matches!(error, terrio::Error::InvalidData(_)), "{error}");
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[test]
fn schema_geometry_hints_do_not_mislabel_mixed_pages() {
    let (source, _) = serve("2.0.0", "mixed-points");
    let mut options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    options.wfs.page_size = 2;
    let ds = terrio::open_vector(&source, &options).unwrap();
    assert!(matches!(ds.layers[0].features[0].geometry, Some(Geometry::Point(_))));
    assert!(matches!(ds.layers[0].features[2].geometry, Some(Geometry::MultiPoint(_))));
    assert_eq!(terrio::vector::geometry_type_name(&ds.layers[0]), "MultiPoint");
}

#[test]
fn foreign_schema_type_names_cannot_resolve_to_local_collisions() {
    for mode in ["imported-type", "imported-default"] {
        let (source, requests) = serve("2.0.0", mode);
        let options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
        let error = terrio::open_vector(&source, &options).unwrap_err();
        assert!(matches!(&error, terrio::Error::Unsupported(message) if message.contains("external application-schema")), "{error}");
        assert_eq!(requests.lock().unwrap().len(), 2, "reject before fetching features or following imports");
    }
}

#[test]
fn undeclared_default_crs_uses_the_first_geometry_and_refuses_later_mismatches() {
    let (source, _) = serve("2.0.0", "no-default");
    let options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    let ds = terrio::open_vector(&source, &options).unwrap();
    assert_eq!(ds.layers[0].crs_epsg(), Some(4326));
    assert!(matches!(&ds.layers[0].features[0].geometry, Some(Geometry::Point(point)) if point.x == 10. && point.y == 50.));
    for page_size in [1, 1000] {
        let (source, _) = serve("2.0.0", "no-default-mixed");
        let mut options = options.clone();
        options.wfs.page_size = page_size;
        let error = terrio::open_vector(&source, &options).unwrap_err();
        assert!(error.to_string().contains("CRS differs"), "{error}");
    }
    let (source, _) = serve("2.0.0", "no-default-axis");
    assert!(terrio::open_vector(&source, &options).unwrap_err().to_string().contains("axis orders"));
}

#[test]
fn geometry_in_a_scalar_property_is_an_error() {
    let (source, _) = serve("2.0.0", "scalar-geometry");
    let options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    let error = terrio::open_vector(&source, &options).unwrap_err();
    assert!(error.to_string().contains("scalar property"), "{error}");
}

#[test]
fn ordinary_attributes_cannot_shadow_namespace_declarations() {
    let (source, _) = serve("2.0.0", "shadow-ns-good");
    let options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    assert_eq!(terrio::open_vector(&source, &options).unwrap().layers[0].features.len(), 5);
    let (source, _) = serve("2.0.0", "shadow-ns");
    let error = terrio::open_vector(&source, &options).unwrap_err();
    assert!(error.to_string().contains("feature namespace"), "{error}");
}

#[test]
fn schema_scalar_types_and_inheritance_preserve_values() {
    for mode in ["named-scalar", "gml-code", "inherited", "unqualified", "omitted-form", "form-override", "global-ref", "gml-metadata"] {
        let (source, _) = serve("2.0.0", mode);
        let options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
        let ds = terrio::open_vector(&source, &options).unwrap_or_else(|error| panic!("{mode}: {error}"));
        let layer = &ds.layers[0];
        let rank = layer.schema.field_index("rank").unwrap();
        let expected = match mode {
            "named-scalar" => FieldValue::Text("007".into()),
            "gml-code" => FieldValue::Text("  007  ".into()),
            _ => FieldValue::Integer(1),
        };
        assert_eq!(layer.features[0].attributes[rank], expected, "{mode}");
        let name = layer.schema.field_index("name").unwrap();
        assert_eq!(layer.features[0].attributes[name], FieldValue::Text("point1".into()), "{mode}");
        assert_eq!(layer.schema.fields().len(), 3, "{mode}");
        assert_eq!(layer.features[0].geometry, Some(Geometry::point(10., 50.)), "{mode}");
    }
}

#[test]
fn unsupported_bases_cycles_and_foreign_properties_are_refused() {
    for mode in ["external-base", "cyclic-base", "foreign-scalar", "foreign-geometry"] {
        let (source, _) = serve("2.0.0", mode);
        let options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
        let error = terrio::open_vector(&source, &options).unwrap_err();
        assert!(matches!(error, terrio::Error::Unsupported(_) | terrio::Error::InvalidData(_)), "{mode}: {error}");
    }
}

#[test]
fn declared_empty_geometry_and_source_id_namespaces_are_preserved() {
    for mode in ["empty-geometry", "id-first", "id-last", "id-alias", "foreign-id"] {
        let (source, _) = serve("2.0.0", mode);
        let options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
        let ds = terrio::open_vector(&source, &options).unwrap_or_else(|error| panic!("{mode}: {error}"));
        let feature = &ds.layers[0].features[0];
        assert_eq!(
            feature.attributes[0],
            if mode == "foreign-id" { FieldValue::Null } else { FieldValue::Text("roads.1".into()) },
            "{mode}"
        );
        assert_eq!(feature.geometry.is_none(), mode == "empty-geometry", "{mode}");
    }
}

#[test]
fn legacy_bbox_has_four_coordinates() {
    let (source, requests) = serve("1.0.0", "normal");
    let options = VectorOpenOptions { layers: vec!["roads".into()], spatial_filter: Some((9., 49., 12., 52.)), ..Default::default() };
    terrio::open_vector(&source, &options).unwrap();
    let requests = requests.lock().unwrap();
    let request = requests.iter().find(|request| request.contains("REQUEST=GetFeature")).unwrap();
    assert_eq!(parameter(request, "BBOX"), Some("9%2C49%2C12%2C52"));
}

#[test]
fn http_error_status_retains_service_exception_without_retry() {
    for direct in [false, true] {
        let (source, requests) = serve("2.0.0", "exception-status");
        let source = if direct { format!("{}&SERVICE=WFS&REQUEST=GetFeature", source.strip_prefix("WFS:").unwrap()) } else { source };
        let options = VectorOpenOptions { layers: if direct { vec![] } else { vec!["roads".into()] }, ..Default::default() };
        let error = terrio::open_vector(&source, &options).unwrap_err();
        assert!(error.to_string().contains("Layer unavailable"), "{error}");
        assert_eq!(requests.lock().unwrap().len(), if direct { 1 } else { 3 });
    }
}

#[test]
fn legacy_returned_count_is_not_a_matching_total() {
    let (source, requests) = serve("1.1.0", "normal");
    let mut options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    options.wfs.page_size = 2;
    options.wfs.paging = Some(true);
    let dataset = terrio::open_vector(&source, &options).unwrap();
    assert_eq!(dataset.layers[0].features.len(), 5);
    let requests = requests.lock().unwrap();
    let features: Vec<_> = requests.iter().filter(|request| request.contains("REQUEST=GetFeature")).collect();
    assert_eq!(features.len(), 4, "fetches the final empty page with no advertised total");
}

#[test]
fn unprefixed_feature_names_honor_application_default_namespace() {
    for mode in ["feature-default-local", "feature-default-foreign", "feature-default-wfs"] {
        let (source, requests) = serve("2.0.0", mode);
        let options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
        let result = terrio::open_vector(&source, &options);
        if mode == "feature-default-foreign" {
            let error = result.unwrap_err();
            assert!(error.to_string().contains("different feature namespace"), "{error}");
            assert_eq!(requests.lock().unwrap().len(), 2, "refuse the schema mismatch before fetching features");
        } else {
            assert_eq!(result.unwrap().layers[0].features.len(), 5, "{mode}");
        }
    }
}

#[test]
fn legacy_gml_crs_identifiers_are_valid_in_service_responses() {
    let (source, _) = serve("1.0.0", "legacy-srs");
    let options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    let dataset = terrio::open_vector(&source, &options).unwrap();
    assert_eq!(dataset.layers[0].crs_epsg(), Some(4326));
    assert_eq!(dataset.layers[0].features[0].geometry, Some(Geometry::point(10., 50.)));
}

#[test]
fn transient_service_errors_retry_before_returning_exception() {
    for direct in [false, true] {
        let (source, requests) = serve("2.0.0", "retry-exception");
        let source = if direct { format!("{}&SERVICE=WFS&REQUEST=GetFeature", source.strip_prefix("WFS:").unwrap()) } else { source };
        let options = VectorOpenOptions { layers: if direct { vec![] } else { vec!["roads".into()] }, ..Default::default() };
        terrio::config::push_scope(std::collections::HashMap::from([
            ("TERRIO_HTTP_MAX_RETRY".into(), Some("1".into())),
            ("TERRIO_HTTP_RETRY_DELAY".into(), Some("0".into())),
        ]));
        let result = terrio::open_vector(&source, &options);
        terrio::config::pop_scope();
        let error = result.unwrap_err();
        assert!(error.to_string().contains("Final exception after retry"), "{error}");
        assert_eq!(requests.lock().unwrap().len(), if direct { 2 } else { 4 });
    }
}

#[test]
fn declared_numeric_and_boolean_fields_refuse_malformed_values() {
    for mode in ["bad-integer", "bad-float", "bad-boolean", "boolean"] {
        let (source, _) = serve("2.0.0", mode);
        let options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
        let result = terrio::open_vector(&source, &options);
        if mode == "boolean" {
            let dataset = result.unwrap();
            assert_eq!(dataset.layers[0].features[0].attributes[2], FieldValue::Boolean(true));
            assert_eq!(dataset.layers[0].features[1].attributes[2], FieldValue::Boolean(false));
            assert_eq!(dataset.layers[0].features[2].attributes[2], FieldValue::Boolean(true));
            assert_eq!(dataset.layers[0].features[3].attributes[2], FieldValue::Boolean(false));
        } else {
            let error = result.unwrap_err();
            assert!(matches!(error, terrio::Error::InvalidData(_)), "{mode}: {error}");
            assert!(error.to_string().contains("malformed value for field rank"), "{mode}: {error}");
        }
    }
}

#[test]
fn unsigned_long_values_and_empty_response_crs_are_preserved() {
    let (source, _) = serve("2.0.0", "unsigned-long");
    for layer in ["roads", "empty"] {
        let dataset = terrio::open_vector(&source, &VectorOpenOptions { layers: vec![layer.into()], ..Default::default() }).unwrap();
        let layer = &dataset.layers[0];
        assert_eq!(layer.schema.fields()[2].field_type, terrio::vector::FieldType::Text);
        assert!(layer.schema.fields()[0].nullable);
        if !layer.features.is_empty() {
            assert_eq!(layer.features[0].attributes[2], FieldValue::Text("18446744073709551615".into()));
        }
    }
    let (source, _) = serve("2.0.0", "no-default-empty-crs");
    let dataset = terrio::open_vector(&source, &VectorOpenOptions { layers: vec!["empty".into()], ..Default::default() }).unwrap();
    assert!(dataset.layers[0].features.is_empty());
    assert_eq!(dataset.layers[0].crs_epsg(), Some(4326));
}

#[test]
fn incompatible_multi_geometry_members_are_refused() {
    for mode in ["member-point", "member-point-array", "member-line", "member-surface", "member-invalid-point", "member-valid-point"] {
        let (source, _) = serve("2.0.0", mode);
        let result = terrio::open_vector(&source, &VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() });
        if mode == "member-valid-point" {
            assert!(matches!(result.unwrap().layers[0].features[0].geometry, Some(Geometry::MultiPoint(_))));
        } else {
            let error = result.unwrap_err();
            assert!(matches!(error, terrio::Error::InvalidData(_)), "{mode}: {error}");
            assert!(error.to_string().contains("geometry member"), "{mode}: {error}");
        }
    }
}

/// MapServer (wms.um.sopot.pl, `ms:dzialki`) declares `ms:` only in DescribeFeatureType and
/// GetFeature. GDAL 3.13.3 reads it; the target namespace of the schema identifies the type.
#[test]
fn feature_type_prefixes_unbound_in_capabilities_use_the_schema_namespace() {
    for (version, layer) in [("1.1.0", "t:roads"), ("1.1.0", "roads"), ("2.0.0", "roads")] {
        let (source, _) = serve(version, "unbound-prefix");
        assert_eq!(terrio::list_layers(&source).unwrap(), ["t:roads", "t:empty"]);
        let options = VectorOpenOptions { layers: vec![layer.into()], ..Default::default() };
        let ds = terrio::open_vector(&source, &options).unwrap();
        assert_eq!(ds.layers[0].name, "t:roads");
        assert_eq!(ds.layers[0].features.len(), 5, "{version} {layer}");
    }
    // The schema's target namespace binds the type: features in another namespace are refused.
    let (source, _) = serve("2.0.0", "unbound-prefix-foreign");
    let options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    let error = terrio::open_vector(&source, &options).unwrap_err();
    assert!(error.to_string().contains("GetFeature returned a different feature namespace"), "{error}");
}

/// GeoServer (wms2.um.warszawa.pl, `wfs:dzialki`): the workspace prefix `wfs` rebinds the
/// capabilities root, which GDAL 3.13.3 accepts by ignoring its namespace.
#[test]
fn capabilities_whose_wfs_prefix_names_a_workspace_are_read() {
    for mode in ["workspace-wfs", "workspace-wfs-ogc", "workspace-wfs-ogc-https"] {
        for version in ["1.1.0", "2.0.0"] {
            let (source, _) = serve(version, mode);
            let info = serde_json::to_value(terrio::info::info_path(&source, &Default::default()).unwrap()).unwrap();
            assert_eq!(info["layers"][0]["name"], "wfs:roads", "{mode} {version}");
            let options = VectorOpenOptions { layers: vec!["wfs:roads".into()], ..Default::default() };
            let ds = terrio::open_vector(&source, &options).unwrap();
            assert_eq!(ds.layers[0].features.len(), 5, "{mode} {version}");
        }
    }
}

/// geoportal2 (EwMapa) advertises no ImplementsResultPaging, as GDAL 3.13.3 requires before
/// it pages a WFS 2 service: the default read is one request without STARTINDEX.
#[test]
fn unadvertised_paging_reads_one_unpaged_request() {
    let (source, requests) = serve("2.0.0", "no-paging-constraint");
    let options = VectorOpenOptions { layers: vec!["t:roads".into()], max_features: Some(3), ..Default::default() };
    let ds = terrio::open_vector(&source, &options).unwrap();
    assert_eq!(ds.layers[0].features.len(), 3);
    let requests = requests.lock().unwrap();
    let pages: Vec<_> = requests.iter().filter(|q| q.contains("REQUEST=GetFeature")).collect();
    assert_eq!(pages.len(), 1, "{requests:?}");
    assert!(pages[0].contains("COUNT=3") && !pages[0].contains("STARTINDEX"), "{requests:?}");
}

/// ImplementsResultPaging listed only as AllowedValues does not turn paging on: GDAL 3.13.3
/// reads its DefaultValue alone.
#[test]
fn paging_listed_only_in_allowed_values_reads_one_unpaged_request() {
    let (source, requests) = serve("2.0.0", "paging-allowed-values");
    let options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    assert_eq!(terrio::open_vector(&source, &options).unwrap().layers[0].features.len(), 5);
    let requests = requests.lock().unwrap();
    let pages: Vec<_> = requests.iter().filter(|q| q.contains("REQUEST=GetFeature")).collect();
    assert_eq!(pages.len(), 1, "{requests:?}");
    assert!(!pages[0].contains("STARTINDEX") && !pages[0].contains("COUNT="), "{requests:?}");
}

/// A server that ignores STARTINDEX (geoportal2 with WFS_PAGING=YES) is read again with one
/// unpaged request and a warning, unless WFS_PAGING_FALLBACK=NO.
#[test]
fn ignored_startindex_falls_back_to_one_unpaged_request() {
    let (source, requests) = serve("2.0.0", "repeat");
    let mut options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    assert!(options.set("WFS_PAGING", "YES").unwrap());
    assert!(options.set("WFS_PAGE_SIZE", "2").unwrap());
    terrio::warnings::take();
    let ds = terrio::open_vector(&source, &options).unwrap();
    let layer = &ds.layers[0];
    assert_eq!(layer.features.len(), 5);
    assert_eq!(layer.features.iter().map(|f| f.fid).collect::<Vec<_>>(), [0, 1, 2, 3, 4]);
    assert_eq!(layer.features[4].attributes[2], FieldValue::Integer(5));
    assert!(terrio::warnings::take().iter().any(|w| w.contains("ignoring STARTINDEX") && w.contains("unpaged")));
    let requests = requests.lock().unwrap();
    let pages: Vec<_> = requests.iter().filter(|q| q.contains("REQUEST=GetFeature")).collect();
    assert_eq!(pages.len(), 3, "{requests:?}");
    assert!(!pages[2].contains("STARTINDEX") && !pages[2].contains("COUNT"), "{requests:?}");

    // A feature limit bounds the unpaged request.
    let (source, requests) = serve("2.0.0", "repeat");
    let mut limited = options.clone();
    limited.max_features = Some(3);
    limited.skip_features = 1;
    limited.wfs.page_size = 1;
    let ds = terrio::open_vector(&source, &limited).unwrap();
    assert_eq!(ds.layers[0].features.iter().map(|f| f.fid).collect::<Vec<_>>(), [1, 2, 3]);
    assert!(requests.lock().unwrap().last().unwrap().contains("COUNT=4"));

    // A repeated page that also overruns numberMatched (4, pages of 3) falls back instead of
    // failing the range check first.
    let (source, _) = serve("2.0.0", "repeat-small-matched");
    let mut overrun = options.clone();
    overrun.wfs.page_size = 3;
    terrio::warnings::take();
    assert_eq!(terrio::open_vector(&source, &overrun).unwrap().layers[0].features.len(), 5);
    assert!(terrio::warnings::take().iter().any(|w| w.contains("ignoring STARTINDEX")));

    // A capped unpaged response still warns, without suggesting paging.
    let (source, _) = serve("2.0.0", "repeat-capped");
    terrio::warnings::take();
    assert_eq!(terrio::open_vector(&source, &options).unwrap().layers[0].features.len(), 3);
    let warnings = terrio::warnings::take();
    assert!(
        warnings.iter().any(|w| w.contains("3 of 5") && w.contains("ignores STARTINDEX") && !w.contains("WFS_PAGING=YES")),
        "{warnings:?}"
    );

    assert!(options.set("WFS_PAGING_FALLBACK", "NO").unwrap());
    let (source, _) = serve("2.0.0", "repeat");
    let error = terrio::open_vector(&source, &options).unwrap_err().to_string();
    assert!(error.contains("ignores STARTINDEX") && error.contains("WFS_PAGING_FALLBACK"), "{error}");
}

/// WFS_VERSION replaces the VERSION of the GetCapabilities request, as GDAL's VERSION in the
/// connection string does; a different answer is read with a warning.
#[test]
fn wfs_version_option_selects_the_requested_version() {
    let (source, requests) = serve("1.1.0", "normal");
    let mut options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    assert!(options.set("wfs_version", "1.1.0").unwrap());
    let ds = terrio::open_vector(&format!("{source}&VERSION=2.0.0"), &options).unwrap();
    assert_eq!(ds.layers[0].features.len(), 5);
    let requests = requests.lock().unwrap();
    assert!(requests[0].contains("REQUEST=GetCapabilities") && requests[0].contains("VERSION=1.1.0"), "{requests:?}");
    assert!(!requests[0].contains("VERSION=2.0.0"), "{requests:?}");
    assert!(requests.iter().filter(|q| q.contains("GetFeature")).all(|q| q.contains("VERSION=1.1.0")));
    drop(requests);

    let (source, _) = serve("1.1.0", "normal");
    let mut other = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    other.set("WFS_VERSION", "2.0.0").unwrap();
    terrio::warnings::take();
    assert_eq!(terrio::open_vector(&source, &other).unwrap().layers[0].features.len(), 5);
    assert!(terrio::warnings::take().iter().any(|w| w.contains("requested version 2.0.0")));
    assert!(VectorOpenOptions::default().set("WFS_VERSION", "3.0.0").is_err());
    let (source, requests) = serve("1.1.0", "normal");
    let mut direct = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    direct.wfs.version = Some("1.1.0&x=1".into());
    assert!(matches!(terrio::open_vector(&source, &direct), Err(terrio::Error::InvalidArgument(_))));
    assert!(requests.lock().unwrap().is_empty());
    // A directly assigned version is trimmed, as `set` trims it.
    let (source, requests) = serve("1.1.0", "normal");
    direct.wfs.version = Some(" 1.1.0 ".into());
    assert_eq!(terrio::open_vector(&source, &direct).unwrap().layers[0].features.len(), 5);
    let requests = requests.lock().unwrap();
    assert!(requests.iter().all(|q| q.contains("VERSION=1.1.0") && !q.contains("%20")), "{requests:?}");
}

/// WFS_SRSNAME replaces the advertised default CRS in GetFeature, its BBOX and CRS checks.
#[test]
fn wfs_srsname_option_overrides_the_default_crs() {
    // Through `set`, and assigned directly with surrounding spaces, which are trimmed alike.
    for direct in [false, true] {
        let (source, requests) = serve("2.0.0", "srsname");
        let mut options = VectorOpenOptions {
            layers: vec!["roads".into()],
            spatial_filter: Some((100000.0, 200000.0, 300000.0, 400000.0)),
            ..Default::default()
        };
        if direct {
            options.wfs.srs_name = Some(" urn:ogc:def:crs:EPSG::6708 ".into());
        } else {
            assert!(options.set("WFS_SRSNAME", "urn:ogc:def:crs:EPSG::6708").unwrap());
        }
        let ds = terrio::open_vector(&source, &options).unwrap();
        assert_eq!(ds.layers[0].crs_epsg(), Some(6708));
        let requests = requests.lock().unwrap();
        let page = requests.iter().find(|q| q.contains("REQUEST=GetFeature")).unwrap();
        assert!(
            page.contains("SRSNAME=urn%3Aogc%3Adef%3Acrs%3AEPSG%3A%3A6708&")
                || page.ends_with("SRSNAME=urn%3Aogc%3Adef%3Acrs%3AEPSG%3A%3A6708"),
            "{page}"
        );
        // EPSG:6708 is northing first, as the advertised URN form declares.
        assert!(page.contains("BBOX=200000%2C100000%2C400000%2C300000%2Curn%3Aogc%3Adef%3Acrs%3AEPSG%3A%3A6708"), "{page}");
        assert!(!page.contains("%20") && !page.contains('+'), "{page}");
    }

    // WFS 1.0 has no SRSNAME parameter and its BBOX carries no CRS, so it cannot follow the
    // override, with or without a spatial filter.
    for spatial_filter in [Some((10.0, 50.0, 12.0, 52.0)), None] {
        let (source, requests) = serve("1.0.0", "normal");
        let mut legacy = VectorOpenOptions { layers: vec!["roads".into()], spatial_filter, ..Default::default() };
        legacy.set("WFS_SRSNAME", "EPSG:3857").unwrap();
        let error = terrio::open_vector(&source, &legacy).unwrap_err();
        assert!(matches!(error, terrio::Error::InvalidArgument(_)) && error.to_string().contains("WFS 1.0"), "{error}");
        assert!(!requests.lock().unwrap().iter().any(|q| q.contains("GetFeature")));
    }

    // `set` refuses an unrecognized CRS at once; `open` refuses one assigned directly.
    let mut bad = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    for value in ["not a crs", " "] {
        let error = bad.set("WFS_SRSNAME", value).unwrap_err();
        assert!(matches!(error, terrio::Error::InvalidArgument(_)) && error.to_string().contains("not a recognized CRS"), "{error}");
    }
    bad.wfs.srs_name = Some("not a crs".into());
    let (source, requests) = serve("2.0.0", "normal");
    assert!(matches!(terrio::open_vector(&source, &bad), Err(terrio::Error::InvalidArgument(_))));
    assert!(requests.lock().unwrap().is_empty(), "refused before any request");
}

/// A WFS 2 service that advertises no paging, caps a response at its CountDefault and reports
/// no numberMatched warns instead of returning a silently short layer.
#[test]
fn unpaged_responses_at_the_advertised_default_maximum_warn() {
    // WFS 2 CountDefault, and MapServer's WFS 1.1 DefaultMaxFeatures as a direct ows:Value.
    for version in ["2.0.0", "1.1.0"] {
        let (source, requests) = serve(version, "count-default");
        let options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
        terrio::warnings::take();
        assert_eq!(terrio::open_vector(&source, &options).unwrap().layers[0].features.len(), 3, "{version}");
        let warnings = terrio::warnings::take();
        assert!(warnings.iter().any(|w| w.contains("returned 3 features, the service's default maximum")), "{version}: {warnings:?}");
        assert_eq!(requests.lock().unwrap().iter().filter(|q| q.contains("REQUEST=GetFeature")).count(), 1);
    }
    // A COUNT that the client requested is not named a server cap, but a full page read with
    // paging disabled and no total still warns: the page size itself may have cut the layer,
    // whether it was set or left at its default.
    for page_size in [Some("3"), None] {
        let (source, _) = serve("2.0.0", "count-default");
        let mut single = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
        single.set("WFS_PAGING", "NO").unwrap();
        if let Some(size) = page_size {
            single.set("WFS_PAGE_SIZE", size).unwrap();
        }
        assert_eq!(terrio::open_vector(&source, &single).unwrap().layers[0].features.len(), 3);
        let warnings = terrio::warnings::take();
        assert!(warnings.iter().any(|w| w.contains("default maximum") || w.contains("full page of 3")), "{page_size:?}: {warnings:?}");
    }
    // An explicit limit is not a truncation.
    let (source, _) = serve("2.0.0", "count-default");
    let limited = VectorOpenOptions { layers: vec!["roads".into()], max_features: Some(3), ..Default::default() };
    terrio::open_vector(&source, &limited).unwrap();
    assert!(!terrio::warnings::take().iter().any(|w| w.contains("default maximum")));
}

/// An explicit limit larger than a non-paging server's cap warns rather than returning the
/// cap silently, with or without numberMatched; a limit the server meets does not.
#[test]
fn explicit_limits_above_a_server_cap_warn() {
    for (mode, needle) in [("capped-matched", "returned 3 of 5 matching features"), ("count-default", "the service's default maximum")] {
        let (source, requests) = serve("2.0.0", mode);
        let options = VectorOpenOptions { layers: vec!["roads".into()], max_features: Some(5), ..Default::default() };
        terrio::warnings::take();
        assert_eq!(terrio::open_vector(&source, &options).unwrap().layers[0].features.len(), 3, "{mode}");
        let warnings = terrio::warnings::take();
        assert!(warnings.iter().any(|w| w.contains(needle)), "{mode}: {warnings:?}");
        assert!(requests.lock().unwrap().iter().any(|q| q.contains("COUNT=5")), "{mode}");

        let (source, _) = serve("2.0.0", mode);
        let met = VectorOpenOptions { layers: vec!["roads".into()], max_features: Some(2), ..Default::default() };
        assert_eq!(terrio::open_vector(&source, &met).unwrap().layers[0].features.len(), 2, "{mode}");
        let warnings = terrio::warnings::take();
        assert!(!warnings.iter().any(|w| w.contains("paging disabled")), "{mode}: {warnings:?}");
    }
}

/// An unpaged response over the per-response cap names the option that reads it in pages.
#[test]
fn oversized_unpaged_responses_suggest_paging() {
    let (source, _) = serve("2.0.0", "large-page");
    let mut options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    options.wfs.paging = Some(false);
    terrio::config::push_scope(std::collections::HashMap::from([("TERRIO_JSON_MAX_SIZE".into(), Some("6000".into()))]));
    let result = terrio::open_vector(&source, &options);
    terrio::config::pop_scope();
    let error = result.unwrap_err().to_string();
    assert!(error.contains("larger than the 6000 bytes allowed") && error.contains("set WFS_PAGING=YES"), "{error}");
}

/// Features returned for a BBOX that all lie outside it in the coordinates as read warn, so
/// every caller of the reader learns why a spatial filter on the same box keeps none.
#[test]
fn bbox_matches_outside_the_box_as_read_warn() {
    for (bbox, warns) in [((1000.0, 1000.0, 1001.0, 1001.0), true), ((-180.0, -90.0, 180.0, 90.0), false)] {
        let (source, requests) = serve("2.0.0", "normal");
        let options = VectorOpenOptions { layers: vec!["roads".into()], spatial_filter: Some(bbox), ..Default::default() };
        terrio::warnings::take();
        let read = terrio::open_vector(&source, &options).unwrap().layers[0].features.len();
        let warnings = terrio::warnings::take();
        assert!(requests.lock().unwrap().iter().any(|q| q.contains("BBOX=")), "{bbox:?}");
        let warned = warnings.iter().any(|w| w.contains("intersects the BBOX"));
        // The mock ignores BBOX, returning its five features either way.
        assert_eq!(read, 5);
        assert_eq!(warned, warns, "{bbox:?} {warnings:?}");
    }
    // Features without geometries say nothing about the axes: no warning.
    let (source, _) = serve("2.0.0", "empty-geometry");
    let options =
        VectorOpenOptions { layers: vec!["roads".into()], spatial_filter: Some((1000.0, 1000.0, 1001.0, 1001.0)), ..Default::default() };
    terrio::warnings::take();
    assert_eq!(terrio::open_vector(&source, &options).unwrap().layers[0].features.len(), 5);
    let warnings = terrio::warnings::take();
    assert!(!warnings.iter().any(|w| w.contains("intersects the BBOX")), "{warnings:?}");
}

/// The WFS options apply to a WFS service, and a GML option beside them is refused by name
/// before any request, as the service reader does not apply GML options.
#[test]
fn wfs_options_coexist_with_the_refusal_of_gml_options() {
    let (source, requests) = serve("2.0.0", "normal");
    let mut options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    assert!(options.set("WFS_VERSION", "2.0.0").unwrap());
    assert!(options.set("WFS_SRSNAME", "urn:ogc:def:crs:EPSG::4326").unwrap());
    assert_eq!(terrio::open_vector(&source, &options).unwrap().layers[0].features.len(), 5);
    drop(requests);

    let (source, requests) = serve("2.0.0", "normal");
    assert!(options.set("SWAP_COORDINATES", "YES").unwrap());
    let error = terrio::open_vector(&source, &options).unwrap_err();
    assert!(error.to_string().contains("SWAP_COORDINATES") && error.to_string().contains("WFS"), "{error}");
    assert!(requests.lock().unwrap().is_empty());
}

/// Pages whose features share every text attribute but their gml:id are not repeats: features
/// are compared by identifier, so a constant column such as a category code reads normally.
#[test]
fn pages_sharing_attributes_but_not_identifiers_are_not_repeats() {
    let (source, requests) = serve("2.0.0", "same-attributes");
    let mut options = VectorOpenOptions { layers: vec!["roads".into()], ..Default::default() };
    options.set("WFS_PAGING", "YES").unwrap();
    options.set("WFS_PAGE_SIZE", "2").unwrap();
    terrio::warnings::take();
    let ds = terrio::open_vector(&source, &options).unwrap();
    assert_eq!(ds.layers[0].features.len(), 5);
    assert!(ds.layers[0].features.iter().all(|f| f.attributes[1] == FieldValue::Text("same".into())));
    let warnings = terrio::warnings::take();
    assert!(!warnings.iter().any(|w| w.contains("repeats")), "{warnings:?}");
    assert!(requests.lock().unwrap().iter().any(|q| q.contains("STARTINDEX=4")));
}
