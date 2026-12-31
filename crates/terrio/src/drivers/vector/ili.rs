// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The part of the INTERLIS 2.3 language (`.ili` models) that says how a transfer file is typed:
//! models, topics, classes, structures, associations, attributes and domains, read from the
//! reference manual (edition 2006-04-13, chapter 2).
//!
//! What is read is parsed to the manual's grammar and nothing is guessed: a construct the reader
//! does not know, a string or comment that does not end, a character outside the language, a
//! model that stops short or nests deeper than [`MAX_NESTING`] is an error that names its line.
//! What does not describe data (units, functions, views, graphics, constraints, parameters and meta
//! data baskets) is skipped by its own end when it is read for the typing, and then read again by
//! [`syntax`], which checks the whole file against the syntax of the manual.
//!
//! The file is UTF-8, or Latin-1 when it is not (models in use have accented comments); outside
//! comments and strings the language is ASCII (manual 2.2.1).
//!
//! Written from the manual; no code is translated.

mod syntax;

use super::xml;
use crate::{Error, Result};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

/// The deepest nesting of enumerations read, and of definitions followed through domains,
/// structures and base classes. Real models nest 3 levels.
pub(crate) const MAX_NESTING: usize = 32;

/// The longest name (manual 2.2.2). ili2c has no such limit (it reads names of 257 letters): this one
/// is kept as a safety limit, and a model with a longer name is refused here and not there.
const MAX_NAME: usize = 256;

#[derive(Debug, Clone, PartialEq, Hash)]
enum Tok {
    Id(String),
    Num(String),
    Str(String),
    Sym(&'static str),
}

/// A model: its imports, topics, and the domains and structures that live outside any topic.
#[derive(Debug, Clone, Default)]
pub(crate) struct Model {
    pub name: String,
    /// Where a [`Catalog`] read it from; unset for a model that [`parse`] returns.
    pub origin: Origin,
    pub imports: Vec<Import>,
    pub domains: Vec<Domain>,
    /// Classes and structures outside any topic.
    pub classes: Vec<Class>,
    pub topics: Vec<Topic>,
    /// A `VIEW`, `GRAPHIC`, `SIGN` or `REFSYSTEM` definition of the model, which is skipped.
    pub unmapped: Option<&'static str>,
    /// The first `!!@` annotation of its file that `ili2gpkg` refuses to read, as its error says.
    pub malformed: Option<String>,
    /// A hash of what the model says, without comments or layout: two models with the same name are the
    /// same when this is (a collision, 2^-64, would keep the first). The tokens are not kept: they are
    /// several times the size of the file.
    digest: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct Import {
    pub model: String,
    pub unqualified: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Topic {
    pub name: String,
    pub is_abstract: bool,
    /// `VIEW TOPIC`: declares views rather than ordinary data classes.
    pub is_view_topic: bool,
    pub extends: Option<String>,
    /// `OID AS` or `BASKET OID AS`: the objects or baskets of the topic have explicit identifiers.
    pub has_oid: bool,
    /// `OID AS INTERLIS.UUIDOID;` alone (not counted in `has_oid`).
    pub uuid_oid: bool,
    /// The topics named by `DEPENDS ON`.
    pub depends: Vec<String>,
    pub domains: Vec<Domain>,
    /// Classes and structures.
    pub classes: Vec<Class>,
    pub associations: Vec<Association>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Class {
    pub name: String,
    pub is_structure: bool,
    pub is_abstract: bool,
    /// `(EXTENDED)`: the class of the same name in the base topic, extended.
    pub extended: bool,
    pub extends: Option<String>,
    /// `OID AS`: the class gives its objects identifiers of a type.
    pub has_oid: bool,
    /// The text of the `/** */` comments before the class.
    pub description: Option<String>,
    /// The `!!@ ili2db.dispName` before the class.
    pub display_name: Option<String>,
    /// The `!!@ ili2db.mapping` before the class: how `ili2gpkg` writes a structure (`MultiSurface`, `MultiLine`...).
    pub mapping: Option<String>,
    pub attributes: Vec<Attribute>,
}

#[derive(Debug, Clone)]
pub(crate) struct Domain {
    pub name: String,
    /// `(FINAL)`: no domain extends it.
    pub is_final: bool,
    pub extends: Option<String>,
    /// `None`: `= MANDATORY;` alone, which takes the type of the base domain.
    pub ty: Option<Type>,
    /// `= MANDATORY ...`: an attribute of the domain must have a value.
    pub mandatory: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct Attribute {
    pub name: String,
    pub mandatory: bool,
    /// `X : MANDATORY;` alone, which in an extension only demands the value and keeps the type of the
    /// attribute it extends (manual 2.6.1).
    pub only_mandatory: bool,
    /// `(EXTENDED)`: the attribute extends the one of the same name of a base class (manual 2.6.1).
    pub extended: bool,
    /// `(TRANSIENT)`: computed attribute not stored in transfer tables.
    pub transient: bool,
    pub ty: Type,
    /// The `!!@ ili2db.dispName` before the attribute.
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Association {
    /// The name given, or the names of the roles one after another (manual 2.7.1).
    pub name: String,
    /// `(OID)` or `OID AS`: the association has identifiers of its own, so it is not embedded.
    pub has_oid: bool,
    /// `(EXTENDED)`: the association of the same name in the topic that is extended.
    pub extended: bool,
    /// `EXTENDS`: the association it extends, which gives the roles and attributes it does not write again.
    pub extends: Option<String>,
    pub roles: Vec<Role>,
    pub attributes: Vec<Attribute>,
    /// How many classes the topic had written before it, which places it among them.
    pub after: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct Role {
    pub name: String,
    /// The classes the role may point to: its alternatives (`OR`), each narrowed by `RESTRICTION`.
    pub targets: Vec<String>,
    /// The most objects a role admits; `None` is unbounded.
    pub max: Option<u32>,
    /// The fewest objects a role admits.
    pub min: u32,
    /// `(ORDERED)`: the objects of the role keep an order.
    pub ordered: bool,
    /// `(EXTERNAL)`: the role may point to a class of another topic.
    pub external: bool,
    /// The cardinality is written; an extension that does not write it keeps the inherited one (manual 2.7.3).
    pub stated: bool,
}

/// The elements of an enumeration, as written.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Enumeration {
    pub elements: Vec<Element>,
    /// `: FINAL`: an extension adds no elements next to these.
    pub is_final: bool,
    /// `ORDERED` or `CIRCULAR`.
    pub ordered: bool,
}

/// An element of an enumeration, with the elements under it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Element {
    /// A name, or in an extension the path to the element of the base that it extends.
    pub name: String,
    pub description: Option<String>,
    pub display_name: Option<String>,
    pub children: Vec<Element>,
    /// `: FINAL` or `(FINAL)` under it: an extension adds no elements next to its children.
    pub is_final: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Type {
    /// `NAME`, `URI`, formatted values, object identifiers, black boxes, class
    /// types and text alignments: values written as text.
    Text,
    /// `TEXT` and `MTEXT` (the flag is `MTEXT`), with the length of `*n`; values written as text.
    String {
        max: Option<u32>,
        multiline: bool,
    },
    Boolean,
    /// `integer`: the bounds are whole numbers, written without scaling. `unit` is the short name of
    /// the unit in `[ ]`, as the model writes the last part of it (`m` for `[INTERLIS.m]`).
    Numeric {
        integer: bool,
        unit: Option<String>,
    },
    /// An enumeration: its values are text in the file.
    Enumeration(Enumeration),
    /// `ALL OF` an enumeration domain, the name written: its values are text in the file.
    AllOf(String),
    /// `COORD`, `POLYLINE`, `SURFACE` and `AREA`.
    Geometry(Geometry),
    /// A domain, structure or class, by the name written.
    Named(String),
    /// `BAG` or `LIST` of structures.
    Collection(Box<Type>),
    /// `ANYSTRUCTURE`.
    AnyStructure,
}

/// What of a geometry type the ili2db layout writes.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Geometry {
    pub kind: GeometryKind,
    /// The `min .. max` of each axis of a `COORD` as the model writes them (`None` for an unbounded
    /// `NUMERIC` axis); empty for a line type.
    pub axes: Vec<Option<Bounds>>,
    /// The domain after `VERTEX` of a line type.
    pub vertex: Option<String>,
}

/// The `min .. max` of an axis, as the model writes them.
pub(crate) type Bounds = (String, String);

/// A resolved geometry type: its kind, the bounds of each axis (`None` for an unbounded `NUMERIC`
/// axis), and whether resolving it (or its `VERTEX` domain) crossed into another model.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GeometryShape {
    pub kind: GeometryKind,
    pub axes: Vec<Option<Bounds>>,
    pub foreign: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GeometryKind {
    Coord,
    Polyline,
    Surface,
    Area,
    /// A structure that holds a list of structures of one surface each (the `GM_MultiSurface` of ISO 19107).
    MultiSurface,
    /// The same of lines (`GM_MultiCurve`).
    MultiPolyline,
}

// ---------------------------------------------------------------------------------------------
// Lexer

type Res<T> = std::result::Result<T, String>;

#[derive(Debug)]
enum Note {
    /// The text of a `/** */` comment.
    Documentation(String),
    /// The value of `!!@ ili2db.dispName`: never empty.
    DisplayName(String),
    /// The value of `!!@ ili2db.mapping`: never empty.
    Mapping(String),
}

#[derive(Debug)]
struct Lexed {
    tokens: Vec<(Tok, u32)>,
    /// The line where the text ends.
    end: u32,
    /// The comments that reach the database, with the index of the token that follows each.
    notes: Vec<(usize, Note)>,
    /// The index of the token after each `!!@` annotation that is not `key=value` pairs.
    malformed: Vec<usize>,
    /// What the tokens do not show and [`syntax`] needs.
    marks: Marks,
}

/// What the lexer saw and the tokens do not say, for [`syntax`]: the parser does not walk these.
#[derive(Debug, Default)]
struct Marks {
    /// The explanations `// ... //`, each with the index of the token that follows it and its line.
    explanations: Vec<(usize, u32)>,
    /// The index of each `+` or `-` token that is followed by a digit at once: with a space between,
    /// the compiler reads a sign and a number, and refuses it where a signed number is.
    glued_signs: Vec<usize>,
}

fn is_blank(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n' | '\u{b}' | '\u{c}')
}

/// The reserved words: the ones of the manual (2.2.7) that the compiler `ili2c` makes keywords. It accepts
/// as names the others (`DATE`, `CODE`, `TABLE`, `TID`, ...), and a model that uses one is a model.
const RESERVED: &str = "\
    ABSTRACT ACCORDING AGGREGATES AGGREGATION ALL AND ANY ANYCLASS ANYSTRUCTURE ARCS AREA AS \
    ASSOCIATION AT ATTRIBUTE ATTRIBUTES BAG BASE BASED BASKET BINARY BLACKBOX BOOLEAN BY \
    CARDINALITY CIRCULAR CLASS CLOCKWISE CONSTRAINT CONSTRAINTS CONTINUOUS CONTRACTED COORD \
    COUNTERCLOCKWISE DATA DEFINED DEPENDS DERIVED DIRECTED DOMAIN END ENUMTREEVAL ENUMVAL EQUAL \
    EXISTENCE EXTENDED EXTENDS EXTERNAL FINAL FIRST FORM FORMAT FROM FUNCTION GRAPHIC HALIGNMENT \
    HIDING IMPORTS IN INHERITANCE INSPECTION INTERLIS JOIN LAST LINE LIST LNBASE LOCAL MANDATORY \
    METAOBJECT MODEL MTEXT NAME NO NOT NULL NUMERIC OBJECT OBJECTS OF OID ON OR ORDERED OTHERS \
    OVERLAPS PARAMETER PARENT PI POLYLINE PROJECTION REFERENCE REFSYSTEM REQUIRED RESTRICTION \
    ROTATION SET SIGN STRAIGHTS STRUCTURE SUBDIVISION SURFACE SYMBOLOGY TEXT THATAREA THIS \
    THISAREA TO TOPIC TRANSIENT TRANSLATION TYPE UNDEFINED UNION UNIQUE UNIT UNQUALIFIED URI \
    VALIGNMENT VERSION VERTEX VIEW WHEN WHERE WITH WITHOUT XML";

fn reserved(word: &str) -> bool {
    RESERVED.split_whitespace().any(|w| w == word)
}

fn lex(text: &str) -> Res<Lexed> {
    let c: Vec<char> = text.chars().collect();
    let (mut i, mut line) = (0usize, 1u32);
    let mut tokens: Vec<(Tok, u32)> = Vec::new();
    let mut notes: Vec<(usize, Note)> = Vec::new();
    let mut marks = Marks::default();
    // The text of each `!!@` line, with the index of the token that follows it.
    let mut annotations: Vec<(usize, &[char])> = Vec::new();
    // A CR alone ends a line too; CR LF ends one.
    let breaks = |i: usize| c[i] == '\n' || (c[i] == '\r' && c.get(i + 1) != Some(&'\n'));
    while i < c.len() {
        let ch = c[i];
        let next = c.get(i + 1).copied();
        match ch {
            _ if is_blank(ch) => {
                line += u32::from(breaks(i));
                i += 1;
            }
            // A block comment nests, as ili2c reads it, and must end.
            '/' if next == Some('*') => {
                let opened = line;
                i += 2;
                let start = i;
                let mut depth = 1;
                loop {
                    match (c.get(i), c.get(i + 1)) {
                        (Some('/'), Some('*')) => {
                            depth += 1;
                            i += 2;
                        }
                        (Some('*'), Some('/')) => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                            i += 2;
                        }
                        (Some(_), _) => {
                            line += u32::from(breaks(i));
                            i += 1;
                        }
                        (None, _) => return Err(format!("line {opened}: a /* comment does not end")),
                    }
                }
                if c.get(start) == Some(&'*') && i > start {
                    notes.push((tokens.len(), Note::Documentation(documentation(&c[start + 1..i]))));
                }
                i += 2;
            }
            // A line comment, which includes `!!@` annotations: of those, only the display name reaches
            // a database.
            '!' if next == Some('!') => {
                let start = i;
                let annotation = c.get(start + 2) == Some(&'@');
                i += 2;
                // A line break right after `!!` belongs to the comment, which goes on to the end of the
                // next line (an annotation starts with `@`, so it is never this case).
                if matches!(c.get(i), Some('\n' | '\r')) {
                    line += u32::from(breaks(i));
                    i += 1;
                }
                // The text of an annotation is the rest of the line, up to a CR (alone or before the LF).
                while i < c.len() && c[i] != '\n' && c[i] != '\r' {
                    i += 1;
                }
                if annotation {
                    annotations.push((tokens.len(), &c[start + 3..i]));
                }
            }
            // An explanation, `// ... //` (manual 2.2.6), is a comment too.
            '/' if next == Some('/') => {
                let opened = line;
                i += 2;
                loop {
                    match (c.get(i), c.get(i + 1)) {
                        (Some('/'), Some('/')) => break,
                        (Some(_), _) => {
                            line += u32::from(breaks(i));
                            i += 1;
                        }
                        (None, _) => return Err(format!("line {opened}: a // explanation does not end")),
                    }
                }
                marks.explanations.push((tokens.len(), opened));
                i += 2;
            }
            '"' => {
                let opened = line;
                let mut s = String::new();
                i += 1;
                loop {
                    match c.get(i) {
                        Some('"') => break,
                        None | Some('\n') => return Err(format!("line {opened}: a string does not end on its line")),
                        Some('\\') => {
                            i += 1;
                            match c.get(i) {
                                Some('"') => s.push('"'),
                                Some('\\') => s.push('\\'),
                                Some('u') => {
                                    let (unit, used) =
                                        hex4(&c, i + 1).ok_or_else(|| format!("line {line}: \\u needs four hexadecimal digits"))?;
                                    i += used;
                                    // Beyond U+FFFF the text gives two surrogates.
                                    if (0xd800..0xdc00).contains(&unit) {
                                        let low = (c.get(i + 1) == Some(&'\\') && c.get(i + 2) == Some(&'u'))
                                            .then(|| hex4(&c, i + 3))
                                            .flatten()
                                            .filter(|(low, _)| (0xdc00..0xe000).contains(low))
                                            .ok_or_else(|| format!("line {line}: a high surrogate without its low one"))?;
                                        i += 2 + low.1;
                                        s.push(char::from_u32(0x10000 + ((unit - 0xd800) << 10) + (low.0 - 0xdc00)).unwrap_or('\u{fffd}'));
                                    } else {
                                        s.push(char::from_u32(unit).ok_or_else(|| format!("line {line}: a lone surrogate in a string"))?);
                                    }
                                }
                                _ => return Err(format!("line {line}: a string allows only \\\", \\\\ and \\u")),
                            }
                            i += 1;
                        }
                        Some(&x) => {
                            line += u32::from(breaks(i));
                            s.push(x);
                            i += 1;
                        }
                    }
                }
                i += 1;
                tokens.push((Tok::Str(s), opened));
            }
            _ if ch.is_ascii_digit() => {
                let start = i;
                while c.get(i).is_some_and(char::is_ascii_digit) {
                    i += 1;
                }
                // A decimal point is part of the number only when digits follow it (not `..`).
                if c.get(i) == Some(&'.') && c.get(i + 1).is_some_and(char::is_ascii_digit) {
                    i += 1;
                    while c.get(i).is_some_and(char::is_ascii_digit) {
                        i += 1;
                    }
                }
                // Scaling (manual 2.2.4): `1E2`, `0.1e7`, `0.987e-100`.
                if matches!(c.get(i), Some('e' | 'E')) {
                    let sign = usize::from(matches!(c.get(i + 1), Some('+' | '-')));
                    if c.get(i + 1 + sign).is_some_and(char::is_ascii_digit) {
                        i += 1 + sign;
                        while c.get(i).is_some_and(char::is_ascii_digit) {
                            i += 1;
                        }
                    }
                }
                tokens.push((Tok::Num(c[start..i].iter().collect()), line));
            }
            _ if ch.is_ascii_alphabetic() => {
                let start = i;
                while c.get(i).is_some_and(|x| x.is_ascii_alphanumeric() || *x == '_') {
                    i += 1;
                }
                if i - start > MAX_NAME {
                    return Err(format!("line {line}: a name is longer than {MAX_NAME} characters"));
                }
                tokens.push((Tok::Id(c[start..i].iter().collect()), line));
            }
            _ => {
                let rest: String = c[i..(i + 4).min(c.len())].iter().collect();
                let multi =
                    ["-<#>", "-<>", "..", "--", "->", ":=", "<=", ">=", "==", "!=", "<>", ">>"].into_iter().find(|s| rest.starts_with(s));
                let (sym, len) = match multi {
                    Some(sym) => (sym, sym.len()),
                    None => (single(ch).ok_or_else(|| format!("line {line}: a character that is not part of the language"))?, 1),
                };
                if matches!(sym, "+" | "-") && next.is_some_and(|d| d.is_ascii_digit()) {
                    marks.glued_signs.push(tokens.len());
                }
                tokens.push((Tok::Sym(sym), line));
                i += len;
            }
        }
    }
    // The `!!@` lines before one token are one annotation, joined with `;`, as ili2c 5.6.3 reads them.
    let mut malformed = Vec::new();
    for group in annotations.chunk_by(|x, y| x.0 == y.0) {
        let at = group[0].0;
        let lines: Vec<&[char]> = group.iter().map(|g| g.1).collect();
        let text = join_lines(&lines);
        match metavalue(&text) {
            Ok(name) => {
                if let Some(name) = name {
                    notes.push((at, Note::DisplayName(name)));
                }
                if let Ok(Some(mapping)) = metavalue_of(&text, "ili2db.mapping") {
                    notes.push((at, Note::Mapping(mapping)));
                }
            }
            Err(()) => malformed.push(at),
        }
    }
    notes.sort_by_key(|n| n.0);
    Ok(Lexed { tokens, end: line, notes, malformed, marks })
}

/// Every character up to U+0020 is dropped at both ends: of a whole annotation, of each of its lines
/// and of a stored display name.
fn trim(s: &[char]) -> &[char] {
    let a = s.iter().position(|&x| x > ' ').unwrap_or(s.len());
    let b = s.iter().rposition(|&x| x > ' ').map_or(a, |p| p + 1);
    &s[a..b]
}

/// The `!!@` lines before one token: each one trimmed, then all joined with `;`, empty ones included.
fn join_lines(lines: &[&[char]]) -> Vec<char> {
    lines.iter().map(|l| trim(l)).collect::<Vec<_>>().join(&';')
}

/// What separates the parts of an annotation: a space, a tab or a form feed, and no other character.
fn is_sep(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\x0c')
}

/// A character of an unquoted key or value: any but a separator, `"`, `,`, `;` and `=`.
fn is_tok(c: char) -> bool {
    !is_sep(c) && !matches!(c, '"' | ',' | ';' | '=')
}

/// The `ili2db.dispName` of the `key=value; ...` pairs of an annotation (the joined and trimmed text of
/// its lines), as `ili2gpkg` 5.3.1 and `ili2c` 5.6.3 read it. `Ok(None)` when the pairs are well formed
/// and give no name, `Err` when the tools refuse them. The key is case sensitive and the last of two
/// wins; the value is stored as written between its quotes, escapes not decoded, without the characters
/// up to U+0020 at its ends, and an empty one clears the name. A key or an unquoted value is made of
/// token characters; a quoted one may hold anything but `"` and `\`, which only opens `\"`, `\\` or `\u`
/// and four hexadecimal digits. The pairs are separated by `;`, which may repeat and may end the text but
/// not start it.
fn metavalue(c: &[char]) -> std::result::Result<Option<String>, ()> {
    metavalue_of(c, "ili2db.dispName")
}

/// The value of the pairs of an annotation for `wanted`, read as `metavalue` reads the display name.
fn metavalue_of(c: &[char], wanted: &str) -> std::result::Result<Option<String>, ()> {
    let c = trim(c);
    let skip = |mut i: usize| {
        while c.get(i).copied().is_some_and(is_sep) {
            i += 1;
        }
        i
    };
    let token = |i: usize| c[i..].iter().take_while(|&&x| is_tok(x)).count();
    let mut name = None;
    let mut i = 0;
    let mut first = true;
    loop {
        i = skip(i);
        if i >= c.len() {
            break;
        }
        if c[i] == ';' {
            if first {
                return Err(());
            }
            i += 1;
            continue;
        }
        let n = token(i);
        let key = &c[i..i + n];
        i = skip(i + n);
        if n == 0 || c.get(i) != Some(&'=') {
            return Err(());
        }
        i = skip(i + 1);
        let value = if c.get(i) == Some(&'"') {
            let start = i + 1;
            i = start;
            loop {
                match c.get(i) {
                    None => return Err(()),
                    Some('"') => break,
                    Some('\\') => match c.get(i + 1) {
                        Some('"' | '\\') => i += 2,
                        Some('u') => {
                            hex4(c, i + 2).ok_or(())?;
                            i += 6;
                        }
                        _ => return Err(()),
                    },
                    Some(_) => i += 1,
                }
            }
            i += 1;
            &c[start..i - 1]
        } else {
            let n = token(i);
            if n == 0 {
                return Err(());
            }
            i += n;
            &c[i - n..i]
        };
        if key.iter().copied().eq(wanted.chars()) {
            let value: String = trim(value).iter().collect();
            name = Some(value).filter(|v| !v.is_empty());
        }
        i = skip(i);
        first = false;
        match c.get(i) {
            None => break,
            Some(';') => i += 1,
            Some(_) => return Err(()),
        }
    }
    Ok(name)
}

/// The text of a `/** */` comment as `ili2gpkg` keeps it: each line without its indentation and its
/// leading `*`, and no empty line at either end.
fn documentation(body: &[char]) -> String {
    let text: String = body.iter().collect();
    let lines: Vec<&str> = text.lines().map(|l| l.trim().strip_prefix('*').map_or(l.trim(), str::trim)).collect();
    lines.join("\n").trim_matches('\n').to_string()
}

/// Four hexadecimal digits from `at`: the value, and the characters used (4).
fn hex4(c: &[char], at: usize) -> Option<(u32, usize)> {
    let digits: String = c.get(at..at + 4)?.iter().collect();
    digits.chars().all(|d| d.is_ascii_hexdigit()).then(|| u32::from_str_radix(&digits, 16).ok()).flatten().map(|v| (v, 4))
}

/// The one-character symbols.
const SINGLES: &str = ";:,.(){}[]=*-+/<>#~%@!\\?'^";

fn single(ch: char) -> Option<&'static str> {
    SINGLES.find(ch).map(|i| &SINGLES[i..=i])
}

// ---------------------------------------------------------------------------------------------
// Parser

struct Parser {
    t: Vec<(Tok, u32)>,
    end: u32,
    i: usize,
    notes: Vec<(usize, Note)>,
    /// The first definition of the model being read that may reach a database and is not kept.
    unmapped: Option<&'static str>,
    /// The tokens that follow a `!!@` annotation that is not `key=value` pairs, in order.
    malformed: Vec<usize>,
    /// The first of them that `ili2c` reads, in the model being read, as its error says.
    refused: Option<String>,
}

impl Parser {
    /// Records that `ili2c` reads the annotation before the current token, which it refuses when it is
    /// not `key=value` pairs; the line is the one of the token that reads it, as `ili2c` reports. It reads
    /// them at the first token of a model, of a topic, class, structure, association, view, graphic or
    /// function, of a `SIGN` or `REFSYSTEM` basket, of a constraint, of an attribute, and at the name of a
    /// unit, a parameter, a domain, a role or an enumeration element; at no other token.
    fn reads(&mut self) {
        if self.refused.is_none() && self.malformed.binary_search(&self.i).is_ok() {
            // Without the text: a file that is not a model must not give its content back.
            self.refused = Some(format!("line {}: failed to parse Metavalue", self.line()));
        }
    }

    fn line(&self) -> u32 {
        self.t.get(self.i).map_or(self.end, |t| t.1)
    }

    fn fail<T>(&self, what: impl std::fmt::Display) -> Res<T> {
        // The token found is not echoed: a path that is not a model must not give its content back in an error. (The names of definitions already read are.)
        let at = if self.t.get(self.i).is_none() { " (at the end of the file)" } else { "" };
        Err(format!("line {}: {what}{at}", self.line()))
    }

    fn peek(&self) -> Option<&Tok> {
        self.t.get(self.i).map(|t| &t.0)
    }

    fn peek_at(&self, k: usize) -> Option<&Tok> {
        self.t.get(self.i + k).map(|t| &t.0)
    }

    fn is_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Some(Tok::Id(s)) if s == kw)
    }

    fn is_sym(&self, sym: &str) -> bool {
        matches!(self.peek(), Some(Tok::Sym(s)) if *s == sym)
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        let found = self.is_kw(kw);
        self.i += usize::from(found);
        found
    }

    fn eat_sym(&mut self, sym: &str) -> bool {
        let found = self.is_sym(sym);
        self.i += usize::from(found);
        found
    }

    fn expect_sym(&mut self, sym: &str) -> Res<()> {
        if self.eat_sym(sym) { Ok(()) } else { self.fail(format!("expected `{sym}`")) }
    }

    fn expect_kw(&mut self, kw: &str) -> Res<()> {
        if self.eat_kw(kw) { Ok(()) } else { self.fail(format!("expected `{kw}`")) }
    }

    /// The name of what is declared: a reserved word is not one (a reference such as `INTERLIS.m`
    /// may start with one, so those are read with [`Self::ident`]).
    fn name(&mut self) -> Res<String> {
        if matches!(self.peek(), Some(Tok::Id(k)) if reserved(k)) {
            return self.fail("expected a name, and a reserved word is not one");
        }
        self.ident()
    }

    fn ident(&mut self) -> Res<String> {
        match self.peek() {
            Some(Tok::Id(s)) => {
                let s = s.clone();
                self.i += 1;
                Ok(s)
            }
            _ => self.fail("expected a name"),
        }
    }

    fn string(&mut self) -> Res<String> {
        match self.peek() {
            Some(Tok::Str(s)) => {
                let s = s.clone();
                self.i += 1;
                Ok(s)
            }
            _ => self.fail("expected a string"),
        }
    }

    /// `A.B.C`.
    fn qname(&mut self) -> Res<String> {
        let mut name = self.ident()?;
        while self.is_sym(".") && matches!(self.peek_at(1), Some(Tok::Id(_))) {
            self.i += 1;
            name.push('.');
            name.push_str(&self.ident()?);
        }
        Ok(name)
    }

    /// Skips to the `;` that ends the statement, and past it. Brackets must balance and the file
    /// must not end first.
    fn skip_statement(&mut self) -> Res<()> {
        let mut depth = 0i32;
        let start = self.line();
        while let Some(tok) = self.peek() {
            match tok {
                Tok::Sym("(" | "[" | "{") => depth += 1,
                Tok::Sym(")" | "]" | "}") => depth -= 1,
                Tok::Sym(";") if depth <= 0 => {
                    self.i += 1;
                    return Ok(());
                }
                _ => {}
            }
            self.i += 1;
        }
        Err(format!("line {start}: a statement does not end with `;`"))
    }

    /// Skips a definition that closes with `END name ;` (views, graphics), whose body holds `;`.
    fn skip_to_end(&mut self, name: &str) -> Res<()> {
        let start = self.line();
        while self.i < self.t.len() {
            if self.is_kw("END")
                && matches!(self.peek_at(1), Some(Tok::Id(n)) if n == name)
                && matches!(self.peek_at(2), Some(Tok::Sym(";")))
            {
                self.i += 3;
                return Ok(());
            }
            self.i += 1;
        }
        Err(format!("line {start}: `{name}` does not end with `END {name};`"))
    }

    /// `(ABSTRACT)`, `(EXTENDED, FINAL)`: the properties, if any. Each construct admits some (manual
    /// 2.2.5); a property that is not one of them is an error, not ignored.
    fn properties(&mut self, allowed: &[&str]) -> Res<Vec<String>> {
        let mut flags = Vec::new();
        if self.eat_sym("(") {
            loop {
                let flag = self.ident()?;
                if !allowed.contains(&flag.as_str()) {
                    self.i -= 1;
                    return self.fail(format!("this property is not admitted here (it admits {})", allowed.join(", ")));
                }
                flags.push(flag);
                if !self.eat_sym(",") {
                    break;
                }
            }
            self.expect_sym(")")?;
        }
        Ok(flags)
    }

    fn models(&mut self) -> Res<Vec<Model>> {
        // `INTERLIS 2.3;` (manual 2.3): other versions have other constructs.
        self.expect_kw("INTERLIS")?;
        match self.peek() {
            Some(Tok::Num(v)) if v == "2.3" => self.i += 1,
            _ => return self.fail("only INTERLIS 2.3 models are read"),
        }
        self.expect_sym(";")?;
        let mut models = Vec::new();
        while self.peek().is_some() {
            models.push(self.model()?);
        }
        Ok(models)
    }

    fn model(&mut self) -> Res<Model> {
        let first = self.i;
        self.unmapped = None;
        self.refused = None;
        self.reads();
        let mut model = self.model_body()?;
        model.unmapped = self.unmapped;
        model.malformed = self.refused.take();
        let mut hasher = std::hash::DefaultHasher::new();
        self.t[first..self.i].iter().for_each(|t| t.0.hash(&mut hasher));
        model.digest = hasher.finish();
        Ok(model)
    }

    fn model_body(&mut self) -> Res<Model> {
        self.eat_kw("CONTRACTED");
        let _ = self.eat_kw("TYPE") || self.eat_kw("REFSYSTEM") || self.eat_kw("SYMBOLOGY");
        self.expect_kw("MODEL")?;
        let mut model = Model { name: self.name()?, ..Default::default() };
        if self.eat_sym("(") {
            self.ident()?;
            self.expect_sym(")")?;
        }
        self.expect_kw("AT")?;
        self.string()?;
        self.expect_kw("VERSION")?;
        self.string()?;
        if self.eat_kw("TRANSLATION") {
            // `ili2gpkg` also writes the model that it translates.
            self.unmapped = self.unmapped.or(Some("TRANSLATION OF"));
            self.expect_kw("OF")?;
            self.ident()?;
            if self.eat_sym("[") {
                self.string()?;
                self.expect_sym("]")?;
            }
        }
        self.expect_sym("=")?;
        loop {
            match self.peek() {
                None => return self.fail("the model does not end (`END` is missing)"),
                Some(Tok::Id(k)) => match k.as_str() {
                    "END" => {
                        self.i += 1;
                        if self.ident()? != model.name {
                            self.i -= 1;
                            return self.fail(format!("expected `END {}.`", model.name));
                        }
                        self.expect_sym(".")?;
                        return Ok(model);
                    }
                    "IMPORTS" => {
                        self.i += 1;
                        loop {
                            let unqualified = self.eat_kw("UNQUALIFIED");
                            model.imports.push(Import { model: self.ident()?, unqualified });
                            if !self.eat_sym(",") {
                                break;
                            }
                        }
                        self.expect_sym(";")?;
                    }
                    "TOPIC" => {
                        self.reads();
                        model.topics.push(self.topic()?);
                    }
                    "VIEW" if matches!(self.peek_at(1), Some(Tok::Id(k)) if k == "TOPIC") => {
                        self.reads();
                        self.i += 1;
                        let mut topic = self.topic()?;
                        topic.is_view_topic = true;
                        model.topics.push(topic);
                    }
                    "STRUCTURE" | "CLASS" => model.classes.push(self.class()?),
                    _ => self.definition(&mut model.domains)?,
                },
                Some(_) => return self.fail("unexpected token in a model"),
            }
        }
    }

    /// A definition that a model and a topic share: domains, and what does not describe data.
    fn definition(&mut self, domains: &mut Vec<Domain>) -> Res<()> {
        let Some(Tok::Id(k)) = self.peek() else { return self.fail("unexpected token") };
        match k.as_str() {
            "DOMAIN" => {
                self.i += 1;
                self.domains(domains)
            }
            "UNIT" | "PARAMETER" => self.section(true),
            "LINE" if matches!(self.peek_at(1), Some(Tok::Id(k)) if k == "FORM") => self.section(false),
            "FUNCTION" => {
                self.reads();
                self.skip_statement()
            }
            "SIGN" | "REFSYSTEM" => {
                self.reads();
                self.unmapped = self.unmapped.or(Some("SIGN and REFSYSTEM baskets"));
                self.skip_statement()
            }
            "VIEW" | "GRAPHIC" => {
                self.reads();
                self.unmapped = self.unmapped.or(Some("VIEW and GRAPHIC definitions"));
                self.i += 1;
                let name = self.name()?;
                self.skip_to_end(&name)
            }
            "CONSTRAINTS" => {
                let start = self.line();
                // `CONSTRAINTS OF name = constraint; ...`: each constraint starts after the `=` or a `;`.
                // A `;` inside brackets (`RESTRICTION (A; B)`) ends none.
                let (mut body, mut starts, mut depth) = (false, false, 0i32);
                while !(self.is_kw("END") && matches!(self.peek_at(1), Some(Tok::Sym(";")))) {
                    if self.peek().is_none() {
                        return Err(format!("line {start}: CONSTRAINTS OF does not end with `END;`"));
                    }
                    if starts {
                        self.reads();
                        starts = false;
                    }
                    match self.peek() {
                        Some(Tok::Sym("(" | "[" | "{")) => depth += 1,
                        Some(Tok::Sym(")" | "]" | "}")) => depth -= 1,
                        _ => {}
                    }
                    if (!body && self.is_sym("=")) || (body && depth <= 0 && self.is_sym(";")) {
                        body = true;
                        starts = true;
                    }
                    self.i += 1;
                }
                self.i += 2;
                Ok(())
            }
            _ => self.fail("unknown definition"),
        }
    }

    /// A section of statements that do not describe data (units, line forms, run time
    /// parameters): each ends with `;`, and the section with the keyword of the next definition.
    /// `reads`: the annotation before the name that starts each statement is read (units and parameters).
    fn section(&mut self, reads: bool) -> Res<()> {
        self.i += 1;
        while let Some(Tok::Id(k)) = self.peek() {
            if matches!(
                k.as_str(),
                "TOPIC"
                    | "DOMAIN"
                    | "STRUCTURE"
                    | "CLASS"
                    | "ASSOCIATION"
                    | "END"
                    | "IMPORTS"
                    | "UNIT"
                    | "FUNCTION"
                    | "VIEW"
                    | "GRAPHIC"
                    | "CONSTRAINTS"
                    | "SIGN"
                    | "REFSYSTEM"
                    | "PARAMETER"
                    | "LINE"
                    | "CONTRACTED"
                    | "TYPE"
                    | "MODEL"
                    | "SYMBOLOGY"
            ) {
                break;
            }
            if reads {
                self.reads();
            }
            self.skip_statement()?;
        }
        Ok(())
    }

    fn domains(&mut self, out: &mut Vec<Domain>) -> Res<()> {
        // Domains until a reserved word, which opens another definition.
        while let Some(Tok::Id(k)) = self.peek() {
            if reserved(k) {
                break;
            }
            self.reads();
            let mut domain = Domain { name: self.name()?, is_final: false, extends: None, ty: None, mandatory: false };
            domain.is_final = self.properties(&["ABSTRACT", "FINAL"])?.iter().any(|f| f == "FINAL");
            if self.eat_kw("EXTENDS") {
                domain.extends = Some(self.qname()?);
            }
            self.expect_sym("=")?;
            if self.eat_kw("MANDATORY") {
                domain.mandatory = true;
                if !self.is_sym(";") {
                    domain.ty = Some(self.ty(false)?);
                } else if domain.extends.is_none() {
                    return self.fail("`MANDATORY` alone is only admissible in an extension of a domain (manual 2.8)");
                }
            } else {
                domain.ty = Some(self.ty(false)?);
            }
            self.expect_sym(";")?;
            out.push(domain);
        }
        Ok(())
    }

    fn topic(&mut self) -> Res<Topic> {
        self.expect_kw("TOPIC")?;
        let mut topic = Topic { name: self.name()?, ..Default::default() };
        topic.is_abstract = self.properties(&["ABSTRACT", "FINAL"])?.iter().any(|f| f == "ABSTRACT");
        if self.eat_kw("EXTENDS") {
            topic.extends = Some(self.qname()?);
        }
        self.expect_sym("=")?;
        loop {
            match self.peek() {
                None => return self.fail("the topic does not end (`END` is missing)"),
                Some(Tok::Id(k)) => match k.as_str() {
                    "END" => {
                        self.i += 1;
                        if self.ident()? != topic.name {
                            self.i -= 1;
                            return self.fail(format!("expected `END {};`", topic.name));
                        }
                        self.expect_sym(";")?;
                        return Ok(topic);
                    }
                    "OID" | "BASKET" => {
                        // `OID AS INTERLIS.UUIDOID;` is the one form `--ili2db` writes: a `T_Ili_Tid TEXT(36)` column.
                        let uuid = matches!(
                            (self.peek_at(0), self.peek_at(1), self.peek_at(2), self.peek_at(3), self.peek_at(4), self.peek_at(5)),
                            (
                                Some(Tok::Id(o)),
                                Some(Tok::Id(a)),
                                Some(Tok::Id(i)),
                                Some(Tok::Sym(".")),
                                Some(Tok::Id(u)),
                                Some(Tok::Sym(";"))
                            ) if o == "OID" && a == "AS" && i == "INTERLIS" && u == "UUIDOID"
                        );
                        if uuid {
                            topic.uuid_oid = true;
                        } else {
                            topic.has_oid = true;
                        }
                        self.skip_statement()?;
                    }
                    "DEPENDS" => {
                        self.i += 1;
                        self.expect_kw("ON")?;
                        loop {
                            topic.depends.push(self.qname()?);
                            if !self.eat_sym(",") {
                                break;
                            }
                        }
                        self.expect_sym(";")?;
                    }
                    "STRUCTURE" | "CLASS" => topic.classes.push(self.class()?),
                    "ASSOCIATION" => {
                        let mut association = self.association()?;
                        association.after = topic.classes.len();
                        topic.associations.push(association);
                    }
                    _ => self.definition(&mut topic.domains)?,
                },
                Some(_) => return self.fail("unexpected token in a topic"),
            }
        }
    }

    fn class(&mut self) -> Res<Class> {
        self.reads();
        let is_structure = self.is_kw("STRUCTURE");
        let description = self.documentation_here();
        let display_name = self.display_name_here();
        let mapping = self.notes_here().filter_map(|n| if let Note::Mapping(m) = n { Some(m.clone()) } else { None }).last();
        self.i += 1;
        let mut class = Class { name: self.name()?, is_structure, description, display_name, mapping, ..Default::default() };
        let flags = self.properties(&["ABSTRACT", "EXTENDED", "FINAL"])?;
        class.is_abstract = flags.iter().any(|f| f == "ABSTRACT");
        class.extended = flags.iter().any(|f| f == "EXTENDED");
        if self.eat_kw("EXTENDS") {
            if class.extended {
                return self.fail(format!("`{}` is both EXTENDED and EXTENDS, which exclude one another (manual 2.5.3)", class.name));
            }
            class.extends = Some(self.qname()?);
        }
        self.expect_sym("=")?;
        loop {
            match self.peek() {
                None => return self.fail(format!("`{}` does not end (`END` is missing)", class.name)),
                Some(Tok::Id(k)) => match k.as_str() {
                    "END" => {
                        self.i += 1;
                        if self.ident()? != class.name {
                            self.i -= 1;
                            return self.fail(format!("expected `END {};`", class.name));
                        }
                        self.expect_sym(";")?;
                        return Ok(class);
                    }
                    "OID" => {
                        class.has_oid = true;
                        self.skip_statement()?;
                    }
                    // The grammar has only `NO OID`.
                    "NO" => {
                        self.i += 1;
                        self.expect_kw("OID")?;
                        self.skip_statement()?;
                    }
                    "MANDATORY" | "CONSTRAINT" | "EXISTENCE" | "UNIQUE" | "SET" => {
                        self.reads();
                        self.skip_statement()?;
                    }
                    // A `!!@` before the keyword is not the attribute's: `ili2gpkg` drops it too.
                    "ATTRIBUTE" => self.i += 1,
                    // Parameters have the form of attributes and are not part of the data.
                    "PARAMETER" => {
                        self.i += 1;
                        while !self.is_kw("END") {
                            if self.peek().is_none() {
                                return self.fail("PARAMETER does not end");
                            }
                            self.reads();
                            self.skip_statement()?;
                        }
                    }
                    _ => class.attributes.push(self.attribute()?),
                },
                Some(_) => return self.fail("unexpected token in a class"),
            }
        }
    }

    /// The notes before the current token.
    fn notes_here(&self) -> impl Iterator<Item = &Note> {
        // The notes are in the order of the tokens they precede.
        let from = self.notes.partition_point(|n| n.0 < self.i);
        self.notes[from..].iter().take_while(|n| n.0 == self.i).map(|n| &n.1)
    }

    /// The `/** */` comments before the current token, one per line.
    fn documentation_here(&self) -> Option<String> {
        let docs: Vec<&str> = self
            .notes_here()
            .filter_map(|n| match n {
                Note::Documentation(d) if !d.is_empty() => Some(d.as_str()),
                _ => None,
            })
            .collect();
        (!docs.is_empty()).then(|| docs.join("\n"))
    }

    /// The last display name before the current token.
    fn display_name_here(&self) -> Option<String> {
        let names = self.notes_here().filter_map(|n| match n {
            Note::DisplayName(name) => Some(name.clone()),
            Note::Documentation(_) | Note::Mapping(_) => None,
        });
        names.last()
    }

    fn attribute(&mut self) -> Res<Attribute> {
        // The annotation is read before the first token of the attribute: `CONTINUOUS`, `SUBDIVISION` or the
        // name; not between them.
        self.reads();
        let display_name = self.display_name_here();
        // `CONTINUOUS` alone, or twice, is an error.
        if self.eat_kw("CONTINUOUS") {
            self.expect_kw("SUBDIVISION")?;
        } else {
            self.eat_kw("SUBDIVISION");
        }
        let name = self.name()?;
        let flags = self.properties(&["ABSTRACT", "EXTENDED", "FINAL", "TRANSIENT"])?;
        let extended = flags.iter().any(|f| f == "EXTENDED");
        let transient = flags.iter().any(|f| f == "TRANSIENT");
        self.expect_sym(":")?;
        let mandatory = self.eat_kw("MANDATORY");
        let only_mandatory = mandatory && (self.is_sym(";") || self.is_sym(":="));
        let ty = if only_mandatory { Type::Text } else { self.ty(true)? };
        // `:= factor, ...` computes the value in a view.
        if self.eat_sym(":=") {
            while !self.is_sym(";") {
                if self.peek().is_none() {
                    return self.fail("the attribute does not end with `;`");
                }
                self.i += 1;
            }
        }
        self.expect_sym(";")?;
        Ok(Attribute { name, mandatory, only_mandatory, extended, transient, ty, display_name })
    }

    fn association(&mut self) -> Res<Association> {
        self.reads();
        self.expect_kw("ASSOCIATION")?;
        let mut association = Association::default();
        let mut named = None;
        if matches!(self.peek(), Some(Tok::Id(k)) if !reserved(k)) {
            named = Some(self.ident()?);
        }
        let flags = self.properties(&["ABSTRACT", "EXTENDED", "FINAL", "OID"])?;
        association.has_oid = flags.iter().any(|f| f == "OID");
        association.extended = flags.iter().any(|f| f == "EXTENDED");
        if self.eat_kw("EXTENDS") {
            association.extends = Some(self.qname()?);
        }
        if self.eat_kw("DERIVED") {
            self.expect_kw("FROM")?;
            self.qname()?;
            while !self.is_sym("=") {
                if self.peek().is_none() {
                    return self.fail("the association has no `=`");
                }
                self.i += 1;
            }
        }
        self.expect_sym("=")?;
        loop {
            match self.peek() {
                None => return self.fail("the association does not end (`END` is missing)"),
                Some(Tok::Id(k)) => match k.as_str() {
                    "END" => {
                        self.i += 1;
                        // Without a name it is named by the roles it declares, one after another (manual 2.7.1),
                        // and `ili2c` takes that name after `END` too.
                        association.name = named.unwrap_or_else(|| association.roles.iter().map(|r| r.name.as_str()).collect());
                        if let Some(Tok::Id(_)) = self.peek()
                            && self.ident()? != association.name
                        {
                            self.i -= 1;
                            return self.fail("`END` names another association");
                        }
                        self.expect_sym(";")?;
                        return Ok(association);
                    }
                    "OID" => {
                        association.has_oid |= matches!(self.peek_at(1), Some(Tok::Id(k)) if k == "AS");
                        self.skip_statement()?;
                    }
                    "NO" => {
                        self.i += 1;
                        self.expect_kw("OID")?;
                        self.skip_statement()?;
                    }
                    "CARDINALITY" => self.skip_statement()?,
                    "MANDATORY" | "CONSTRAINT" | "EXISTENCE" | "UNIQUE" | "SET" => {
                        self.reads();
                        self.skip_statement()?;
                    }
                    "ATTRIBUTE" => self.i += 1,
                    _ => {
                        let role = matches!(self.peek_at(1), Some(Tok::Sym("--" | "-<>" | "-<#>")))
                            || (matches!(self.peek_at(1), Some(Tok::Sym("("))) && self.role_ahead());
                        if role {
                            association.roles.push(self.role()?);
                        } else {
                            association.attributes.push(self.attribute()?);
                        }
                    }
                },
                Some(_) => return self.fail("unexpected token in an association"),
            }
        }
    }

    /// Whether the tokens ahead, `name (properties)`, are followed by a role's symbol.
    fn role_ahead(&self) -> bool {
        let mut k = 2;
        while !matches!(self.peek_at(k), Some(Tok::Sym(")")) | None) {
            k += 1;
        }
        matches!(self.peek_at(k + 1), Some(Tok::Sym("--" | "-<>" | "-<#>")))
    }

    fn role(&mut self) -> Res<Role> {
        self.reads();
        let name = self.name()?;
        let properties = self.properties(&["ABSTRACT", "EXTENDED", "FINAL", "HIDING", "ORDERED", "EXTERNAL"])?;
        let (ordered, external) = (properties.iter().any(|p| p == "ORDERED"), properties.iter().any(|p| p == "EXTERNAL"));
        let composition = self.is_sym("-<#>");
        if !(self.eat_sym("--") || self.eat_sym("-<>") || self.eat_sym("-<#>")) {
            return self.fail("expected a role (`--`, `-<>` or `-<#>`)");
        }
        // Manual 2.7.3: `{*}` is `{0..*}`; without cardinality `{0..*}`, and `{0..1}` for a
        // composition.
        let mut max = if composition { Some(1) } else { None };
        let mut min = 0;
        let stated = self.is_sym("{");
        if self.eat_sym("{") {
            if self.eat_sym("*") {
                max = None;
            } else {
                let low = self.count()?;
                min = low;
                max = Some(low);
                if self.eat_sym("..") {
                    max = if self.eat_sym("*") { None } else { Some(self.count()?) };
                }
            }
            self.expect_sym("}")?;
        }
        let mut targets = Vec::new();
        loop {
            let mut target = if self.eat_kw("ANYCLASS") { None } else { Some(self.qname()?) };
            // `RESTRICTION (A; B)` narrows the alternative to those classes.
            if self.eat_kw("RESTRICTION") {
                self.expect_sym("(")?;
                let mut restricted = Vec::new();
                loop {
                    restricted.push(self.qname()?);
                    if !self.eat_sym(";") {
                        break;
                    }
                }
                self.expect_sym(")")?;
                targets.extend(restricted);
                target = None;
            }
            targets.extend(target);
            if !self.eat_kw("OR") {
                break;
            }
        }
        if self.eat_sym(":=") {
            self.skip_statement()?;
        } else {
            self.expect_sym(";")?;
        }
        Ok(Role { name, targets, max, min, ordered, external, stated })
    }

    fn count(&mut self) -> Res<u32> {
        match self.peek() {
            Some(Tok::Num(n)) if n.bytes().all(|b| b.is_ascii_digit()) => {
                let value = n.parse().or_else(|_| self.fail("a cardinality is too large"))?;
                self.i += 1;
                Ok(value)
            }
            _ => self.fail("expected a whole number"),
        }
    }

    /// The type of an attribute (`attribute`) or a domain, up to the `;` or `:=` that ends it.
    fn ty(&mut self, attribute: bool) -> Res<Type> {
        let line = self.line();
        let Some(tok) = self.peek().cloned() else { return self.fail("expected a type") };
        match tok {
            Tok::Id(k) => match k.as_str() {
                "TEXT" | "MTEXT" => {
                    self.i += 1;
                    let max = if self.eat_sym("*") { Some(self.count()?) } else { None };
                    Ok(Type::String { max, multiline: k == "MTEXT" })
                }
                "NAME" | "URI" | "HALIGNMENT" | "VALIGNMENT" => {
                    self.i += 1;
                    Ok(Type::Text)
                }
                "BOOLEAN" => {
                    self.i += 1;
                    Ok(Type::Boolean)
                }
                "NUMERIC" => {
                    let (_, unit) = self.numeric()?;
                    Ok(Type::Numeric { integer: false, unit })
                }
                "COORD" => {
                    self.i += 1;
                    let mut axes = vec![self.numeric_bounds()?.2];
                    while self.eat_sym(",") {
                        if self.eat_kw("ROTATION") {
                            self.number_token()?;
                            self.expect_sym("->")?;
                            self.number_token()?;
                        } else {
                            axes.push(self.numeric_bounds()?.2);
                        }
                    }
                    Ok(Type::Geometry(Geometry { kind: GeometryKind::Coord, axes, vertex: None }))
                }
                "DIRECTED" | "POLYLINE" | "SURFACE" | "AREA" => {
                    let (kind, vertex) = self.line_type()?;
                    Ok(Type::Geometry(Geometry { kind, axes: Vec::new(), vertex }))
                }
                "PI" | "LNBASE" => {
                    let (integer, unit) = self.numeric()?;
                    Ok(Type::Numeric { integer, unit })
                }
                "BAG" | "LIST" => {
                    if !attribute {
                        return self.fail("a domain cannot be a BAG or a LIST");
                    }
                    self.i += 1;
                    if self.eat_sym("{") {
                        if !self.eat_sym("*") {
                            self.count()?;
                            if self.eat_sym("..") && !self.eat_sym("*") {
                                self.count()?;
                            }
                        }
                        self.expect_sym("}")?;
                    }
                    self.expect_kw("OF")?;
                    // Only structures go in a BAG or LIST (manual 2.6): `BAG OF BAG` is not one.
                    if matches!(self.peek(), Some(Tok::Id(k)) if reserved(k) && k != "ANYSTRUCTURE") {
                        return self.fail("a BAG or LIST holds a structure");
                    }
                    let of = self.structure_ref()?;
                    Ok(Type::Collection(Box::new(of)))
                }
                "ANYSTRUCTURE" => {
                    self.structure_ref()?;
                    Ok(Type::AnyStructure)
                }
                "REFERENCE" => {
                    self.i += 1;
                    self.expect_kw("TO")?;
                    if self.eat_sym("(") {
                        self.expect_kw("EXTERNAL")?;
                        self.expect_sym(")")?;
                    }
                    if !self.eat_kw("ANYCLASS") {
                        self.qname()?;
                    }
                    self.restriction()?;
                    Ok(Type::Text)
                }
                "ALL" => {
                    self.i += 1;
                    self.expect_kw("OF")?;
                    Ok(Type::AllOf(self.qname()?))
                }
                "OID" => {
                    self.i += 1;
                    if !self.eat_kw("ANY") {
                        // An identifier type is a domain or a plain type, not another `OID`: no recursion to bound.
                        if self.is_kw("OID") {
                            return self.fail("an OID type does not hold another OID type");
                        }
                        self.ty(false)?;
                    }
                    Ok(Type::Text)
                }
                "BLACKBOX" => {
                    self.i += 1;
                    if !(self.eat_kw("XML") || self.eat_kw("BINARY")) {
                        return self.fail("expected XML or BINARY");
                    }
                    Ok(Type::Text)
                }
                "CLASS" | "STRUCTURE" => {
                    self.i += 1;
                    self.restriction()?;
                    Ok(Type::Text)
                }
                "ATTRIBUTE" => {
                    self.i += 1;
                    // What it is `OF` (a path, `@argument` or nothing) is not data; `syntax` reads it.
                    if self.eat_kw("OF") {
                        while self.peek().is_some() && !(self.is_sym(";") || self.is_sym(":=") || self.is_kw("RESTRICTION")) {
                            self.i += 1;
                        }
                    }
                    // What it restricts to are types, not names; `syntax` reads them.
                    if self.eat_kw("RESTRICTION") {
                        self.expect_sym("(")?;
                        let mut depth = 1;
                        while depth > 0 {
                            match self.peek() {
                                None => return self.fail("RESTRICTION does not end"),
                                Some(Tok::Sym("(")) => depth += 1,
                                Some(Tok::Sym(")")) => depth -= 1,
                                _ => {}
                            }
                            self.i += 1;
                        }
                    }
                    Ok(Type::Text)
                }
                // `FORMAT domain "min" .. "max"` is a value of that formatted domain (manual 2.8.6); one built on a structure is text.
                "FORMAT" => self.format_type(),
                // `INTERLIS.XMLDate`: the predefined model is named like any other.
                "INTERLIS" if matches!(self.peek_at(1), Some(Tok::Sym("."))) => Ok(Type::Named(self.qname()?)),
                k if reserved(k) => Err(format!("line {line}: `{k}` does not start a type")),
                _ => Ok(Type::Named(self.qname()?)),
            },
            Tok::Sym("(") => {
                let (elements, is_final) = self.enumeration(0)?;
                let ordered = self.eat_kw("ORDERED") || self.eat_kw("CIRCULAR");
                Ok(Type::Enumeration(Enumeration { elements, is_final, ordered }))
            }
            Tok::Num(_) | Tok::Sym("-" | "+") => {
                let (integer, unit) = self.numeric()?;
                Ok(Type::Numeric { integer, unit })
            }
            Tok::Str(_) => {
                // `"min" .. "max"`: a formatted domain by its limits.
                self.string()?;
                self.expect_sym("..")?;
                self.string()?;
                Ok(Type::Text)
            }
            Tok::Sym(_) => self.fail("expected a type"),
        }
    }

    /// `[ RESTRICTION ( ref { ; ref } ) ]`.
    fn restriction(&mut self) -> Res<()> {
        if self.eat_kw("RESTRICTION") {
            self.expect_sym("(")?;
            loop {
                self.qname()?;
                if !self.eat_sym(";") {
                    break;
                }
            }
            self.expect_sym(")")?;
        }
        Ok(())
    }

    /// `StructureRef | ANYSTRUCTURE`, then `[ RESTRICTION (...) ]`.
    fn structure_ref(&mut self) -> Res<Type> {
        let ty = if self.eat_kw("ANYSTRUCTURE") { Type::AnyStructure } else { Type::Named(self.qname()?) };
        self.restriction()?;
        Ok(ty)
    }

    /// `FORMAT BASED ON struct ( ... ) [ "min" .. "max" ]` and `FORMAT domain "min" .. "max"`.
    fn format_type(&mut self) -> Res<Type> {
        self.expect_kw("FORMAT")?;
        let mut ty = Type::Text;
        if self.eat_kw("BASED") {
            self.expect_kw("ON")?;
            self.qname()?;
            self.expect_sym("(")?;
            let start = self.line();
            while !self.eat_sym(")") {
                if self.peek().is_none() {
                    return Err(format!("line {start}: the format does not end with `)`"));
                }
                self.i += 1;
            }
        } else {
            ty = Type::Named(self.qname()?);
        }
        if matches!(self.peek(), Some(Tok::Str(_))) {
            self.string()?;
            self.expect_sym("..")?;
            self.string()?;
        }
        Ok(ty)
    }

    /// `[DIRECTED] POLYLINE|SURFACE|AREA [WITH (forms)] [VERTEX domain] [WITHOUT OVERLAPS > dec]
    /// [LINE ATTRIBUTES structure]` (manual 2.8.12.2).
    fn line_type(&mut self) -> Res<(GeometryKind, Option<String>)> {
        self.eat_kw("DIRECTED");
        let kind = if self.eat_kw("POLYLINE") {
            GeometryKind::Polyline
        } else if self.eat_kw("SURFACE") {
            GeometryKind::Surface
        } else if self.eat_kw("AREA") {
            GeometryKind::Area
        } else {
            return self.fail("expected POLYLINE, SURFACE or AREA");
        };
        if self.eat_kw("WITH") {
            self.expect_sym("(")?;
            loop {
                self.qname()?;
                if !self.eat_sym(",") {
                    break;
                }
            }
            self.expect_sym(")")?;
        }
        let vertex = if self.eat_kw("VERTEX") { Some(self.qname()?) } else { None };
        if self.eat_kw("WITHOUT") {
            self.expect_kw("OVERLAPS")?;
            self.expect_sym(">")?;
            self.bound()?;
        }
        if self.is_kw("LINE") && matches!(self.peek_at(1), Some(Tok::Id(k)) if k == "ATTRIBUTES") {
            self.i += 2;
            self.qname()?;
        }
        Ok((kind, vertex))
    }

    /// A numeric type: `min .. max`, or `NUMERIC`, and what may follow (`CIRCULAR`, a unit, an
    /// orientation or a reference system). Whether its bounds are whole numbers, and its unit.
    fn numeric(&mut self) -> Res<(bool, Option<String>)> {
        self.numeric_bounds().map(|(integer, unit, _)| (integer, unit))
    }

    /// [`Self::numeric`], and the bounds as written (none for `NUMERIC`).
    fn numeric_bounds(&mut self) -> Res<(bool, Option<String>, Option<Bounds>)> {
        let mut bounds = None;
        let integer = if self.eat_kw("NUMERIC") {
            false
        } else {
            let (low, low_text) = self.bound_text()?;
            self.expect_sym("..")?;
            let (high, high_text) = self.bound_text()?;
            bounds = Some((low_text, high_text));
            low && high
        };
        self.eat_kw("CIRCULAR");
        let mut unit = None;
        if self.eat_sym("[") {
            let start = self.line();
            while !self.eat_sym("]") {
                match self.peek() {
                    None => return Err(format!("line {start}: the unit does not end with `]`")),
                    // The last name is the short name of the unit, whatever qualifies it.
                    Some(Tok::Id(name)) => unit = Some(name.clone()),
                    Some(_) => {}
                }
                self.i += 1;
            }
        }
        if !(self.eat_kw("CLOCKWISE") || self.eat_kw("COUNTERCLOCKWISE")) {
            // `{ metaobject [axis] }` or `< coordinate domain [axis] >`.
            let close = if self.is_sym("{") {
                "}"
            } else if self.is_sym("<") {
                ">"
            } else {
                return Ok((integer, unit, bounds));
            };
            self.i += 1;
            let start = self.line();
            while !self.eat_sym(close) {
                if self.peek().is_none() {
                    return Err(format!("line {start}: the reference system does not end with `{close}`"));
                }
                self.i += 1;
            }
        }
        Ok((integer, unit, bounds))
    }

    /// The token of a whole number (`ROTATION 2 -> 1`).
    fn number_token(&mut self) -> Res<()> {
        match self.peek() {
            Some(Tok::Num(_)) => {
                self.i += 1;
                Ok(())
            }
            _ => self.fail("expected a number"),
        }
    }

    /// A signed number, `PI` or `LNBASE`: whether it is a whole number written without scaling.
    fn bound(&mut self) -> Res<bool> {
        self.bound_text().map(|(whole, _)| whole)
    }

    /// [`Self::bound`], and the bound as written, with its sign if it is `-`.
    fn bound_text(&mut self) -> Res<(bool, String)> {
        let negative = self.eat_sym("-");
        if !negative {
            self.eat_sym("+");
        }
        let sign = if negative { "-" } else { "" };
        match self.peek() {
            Some(Tok::Num(n)) => {
                let whole = n.bytes().all(|b| b.is_ascii_digit());
                let text = format!("{sign}{n}");
                self.i += 1;
                Ok((whole, text))
            }
            Some(Tok::Id(k)) if k == "PI" || k == "LNBASE" => {
                let text = format!("{sign}{k}");
                self.i += 1;
                Ok((false, text))
            }
            _ => self.fail("expected a number"),
        }
    }

    /// `( element { , element } [ : FINAL ] )` or `( FINAL )`, at nesting `depth`, and
    /// whether it is `FINAL`.
    fn enumeration(&mut self, depth: usize) -> Res<(Vec<Element>, bool)> {
        if depth >= MAX_NESTING {
            return self.fail(format!("enumerations nest deeper than {MAX_NESTING} levels"));
        }
        self.expect_sym("(")?;
        let mut elements = Vec::new();
        let mut is_final = false;
        if self.is_kw("FINAL") && matches!(self.peek_at(1), Some(Tok::Sym(")"))) {
            self.i += 1;
            is_final = true;
        } else {
            loop {
                if matches!(self.peek(), Some(Tok::Id(k)) if reserved(k)) {
                    return self.fail("an enumeration element is a name");
                }
                self.reads();
                let (description, display_name) = (self.documentation_here(), self.display_name_here());
                // `a.b` names an element of the base enumeration (manual 2.8.2).
                let mut name = self.name()?;
                while self.eat_sym(".") {
                    name.push('.');
                    name.push_str(&self.name()?);
                }
                let (children, is_final) = if self.is_sym("(") { self.enumeration(depth + 1)? } else { Default::default() };
                elements.push(Element { name, description, display_name, children, is_final });
                if !self.eat_sym(",") {
                    break;
                }
            }
            if self.eat_sym(":") {
                self.expect_kw("FINAL")?;
                is_final = true;
            }
        }
        self.expect_sym(")")?;
        Ok((elements, is_final))
    }
}

/// The largest model file read: the models of the cadastral exchange are under 1 MiB.
pub(crate) const MAX_MODEL_BYTES: u64 = 16 << 20;

/// The largest size of all the model files read together, which are held in memory before they are parsed.
pub(crate) const MAX_MODELS_BYTES: u64 = 128 << 20;

/// Whether a path is a regular file; an error when it cannot be told.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
fn read_model_is_file(path: &std::path::Path) -> Result<bool> {
    std::fs::metadata(path).map(|m| m.is_file()).map_err(|e| Error::InvalidData(format!("{}: {e}", path.display())))
}

/// A model file whole, refused when it is not a regular file or is over `MAX_MODEL_BYTES`.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
fn read_model(path: &std::path::Path) -> Result<Vec<u8>> {
    use std::io::Read;
    let fail = |why: String| Error::InvalidData(format!("{}: {why}", path.display()));
    // Before opening it: a FIFO with no writer would block the open.
    if !std::fs::metadata(path).map_err(|e| fail(e.to_string()))?.is_file() {
        return Err(fail("not a regular file".into()));
    }
    let file = std::fs::File::open(path).map_err(|e| fail(e.to_string()))?;
    let mut bytes = Vec::new();
    file.take(MAX_MODEL_BYTES + 1).read_to_end(&mut bytes).map_err(|e| fail(e.to_string()))?;
    if bytes.len() as u64 > MAX_MODEL_BYTES {
        return Err(fail(format!("larger than {} MiB", MAX_MODEL_BYTES >> 20)));
    }
    Ok(bytes)
}

/// Reads the models of the text of an `.ili` file, which holds one or several.
pub(crate) fn parse(bytes: &[u8]) -> Result<Vec<Model>> {
    let text = xml::decode(bytes);
    let fail = |e: String| Error::InvalidData(format!("INTERLIS model: {e}"));
    let lexed = lex(&text).map_err(fail)?;
    let marks = lexed.marks;
    let mut parser =
        Parser { t: lexed.tokens, end: lexed.end, i: 0, notes: lexed.notes, unmapped: None, malformed: lexed.malformed, refused: None };
    let models = parser.models().map_err(fail)?;
    // What the typing skips is still the language: ili2c refuses a model that is not.
    syntax::check(&parser.t, &marks, parser.end).map_err(fail)?;
    Ok(models)
}

// ---------------------------------------------------------------------------------------------
// Catalog: the models of a transfer, with their names resolved

/// How the values of an attribute are stored in a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Text,
    Integer,
    Float,
    Boolean,
    Date,
    DateTime,
    /// A structure or a list: JSON text.
    Json,
    /// A geometry: the geometry of the objects, when it is the first of its class.
    Geometry,
}

/// A class with the model and topic that define it.
#[derive(Clone, Copy)]
pub(crate) struct ClassRef<'a> {
    pub model: &'a Model,
    pub topic: Option<&'a Topic>,
    pub class: &'a Class,
}

impl ClassRef<'_> {
    fn same(&self, other: &ClassRef<'_>) -> bool {
        self.model.name == other.model.name
            && self.topic.map(|t| &t.name) == other.topic.map(|t| &t.name)
            && self.class.name == other.class.name
    }
}

/// An attribute of a class (its own or inherited) with the scope its type is named in.
pub(crate) struct Resolved<'a> {
    pub attribute: &'a Attribute,
    /// Whether the value is demanded: by the attribute or by one it extends (an extension cannot lift it).
    pub mandatory: bool,
    pub model: &'a Model,
    pub topic: Option<&'a Topic>,
}

/// The roles and attributes of an association, with the scope each role's targets are named in.
pub(crate) struct AssociationParts<'a> {
    pub roles: Vec<(Scope<'a>, Role)>,
    pub attributes: Vec<Resolved<'a>>,
    pub has_oid: bool,
}

/// The place names are read from: a model and, inside it, a topic.
#[derive(Clone, Copy)]
pub(crate) struct Scope<'a> {
    pub model: &'a Model,
    pub topic: Option<&'a Topic>,
}

/// A name that cannot be resolved to a type, and why.
#[derive(Debug)]
pub(crate) struct Unresolved {
    pub name: String,
    pub why: Why,
}

/// Why a name cannot be resolved.
#[derive(Debug)]
pub(crate) enum Why {
    /// No model given defines it. `missing` lists the models it may come from that were not given:
    /// the type then cannot be read, and the column is text.
    Undefined { missing: Vec<String> },
    /// A limit or a cycle, not that nothing defines it.
    Limit,
    /// A structure the name leads to is not valid (an attribute twice, a base class no model defines):
    /// the error itself.
    Invalid(Error),
}

impl Unresolved {
    fn limit(name: String) -> Self {
        Self { name, why: Why::Limit }
    }

    /// The error of a structure that is not valid.
    #[cfg(test)]
    fn message(&self) -> String {
        match &self.why {
            Why::Invalid(e) => e.to_string(),
            _ => String::new(),
        }
    }

    /// The models that the name may come from and that were not given.
    pub(crate) fn missing(&self) -> &[String] {
        match &self.why {
            Why::Undefined { missing } => missing,
            _ => &[],
        }
    }
}

/// The values of an enumeration, in the order of the model.
pub(crate) struct EnumValues {
    pub values: Vec<EnumValue>,
    /// `ORDERED` or `CIRCULAR`.
    pub ordered: bool,
    /// `ALL OF` a domain: the inner elements are values too.
    pub tree: bool,
}

/// A value of an enumeration.
pub(crate) struct EnumValue {
    /// The names from the top of the hierarchy, joined by `.`.
    pub path: String,
    pub description: Option<String>,
    pub display_name: Option<String>,
}

impl EnumValues {
    /// The leaves of the elements, or all of them (`ALL OF`).
    pub(crate) fn of(elements: &[Element], all: bool, ordered: bool) -> Self {
        fn walk(elements: &[Element], prefix: &str, all: bool, out: &mut Vec<EnumValue>) {
            for e in elements {
                let path = if prefix.is_empty() { e.name.clone() } else { format!("{prefix}.{}", e.name) };
                if all || e.children.is_empty() {
                    out.push(EnumValue { path: path.clone(), description: e.description.clone(), display_name: e.display_name.clone() });
                }
                walk(&e.children, &path, all, out);
            }
        }
        let mut values = Vec::new();
        walk(elements, "", all, &mut values);
        Self { values, ordered, tree: all }
    }
}

/// Checks elements that extend nothing: each name once in its level, and no path (manual 2.8.2).
pub(crate) fn check_elements(elements: &[Element]) -> std::result::Result<(), String> {
    let mut names = HashSet::new();
    for e in elements {
        if e.name.contains('.') {
            return Err(format!("the element {} is a path, which only names an element of a base enumeration", e.name));
        }
        if !names.insert(e.name.as_str()) {
            return Err(format!("the element {} is defined twice", e.name));
        }
        check_elements(&e.children)?;
    }
    Ok(())
}

/// Extends the elements of `level`, where `is_final` admits no new ones, with those of an extension:
/// new elements are added, and what an element of the base had under it is kept (manual 2.8.2).
fn extend_elements(level: &mut Vec<Element>, is_final: bool, extension: &[Element]) -> std::result::Result<(), String> {
    let mut names = HashSet::new();
    for e in extension {
        if !names.insert(e.name.as_str()) {
            return Err(format!("the element {} is extended twice", e.name));
        }
        let (parents, name) = e.name.rsplit_once('.').map_or((None, e.name.as_str()), |(p, n)| (Some(p), n));
        let (mut siblings, mut closed) = (&mut *level, is_final);
        for parent in parents.into_iter().flat_map(|p| p.split('.')) {
            let found = siblings.iter_mut().find(|x| x.name == parent);
            let node = found.ok_or_else(|| format!("the element {} is not in the base enumeration", e.name))?;
            (siblings, closed) = (&mut node.children, node.is_final);
        }
        let Some(at) = siblings.iter().position(|x| x.name == name) else {
            // ili2c admits a path to a new element only when it has elements of its own.
            if parents.is_some() && e.children.is_empty() {
                return Err(format!("the element {} is not in the base enumeration", e.name));
            }
            if closed {
                return Err(format!("the element {} is added to a FINAL enumeration", e.name));
            }
            check_elements(&e.children)?;
            siblings.push(Element { name: name.into(), ..e.clone() });
            continue;
        };
        let node = &mut siblings[at];
        if e.children.is_empty() {
            return Err(format!("the element {} of the base enumeration is defined again", e.name));
        }
        extend_elements(&mut node.children, node.is_final, &e.children)?;
        node.is_final |= e.is_final;
    }
    Ok(())
}

/// The name of a domain with its model and topic.
fn qualified(at: Scope<'_>, name: &str) -> String {
    match at.topic {
        Some(t) => format!("{}.{}.{name}", at.model.name, t.name),
        None => format!("{}.{name}", at.model.name),
    }
}

enum Defined<'a> {
    Domain(Scope<'a>, &'a Domain),
    Structure(ClassRef<'a>),
}

/// The models a transfer file is described by.
#[derive(Default)]
pub(crate) struct Catalog {
    pub models: Vec<Model>,
}

/// Whether `from` may refer to definitions in `target` (same model or declared in `IMPORTS`).
fn imports_model(from: &Model, target: &Model) -> bool {
    target.name == from.name || from.imports.iter().any(|i| i.model == target.name)
}

/// The file a model was read from, and how many models that file holds.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Origin {
    pub file: usize,
    pub models_in_file: usize,
    /// Another file defines the same model with identical tokens (e.g. different comments)
    /// but different bytes.
    pub different_copy: bool,
}

impl Catalog {
    /// Reads the `.ili` files of the paths, a directory standing for its `.ili` files (in name
    /// order, so that the result does not depend on the order the system lists them in). A model
    /// that two files hold is an error unless both say the same.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn load(paths: &[String]) -> Result<Self> {
        Self::load_within(paths, MAX_MODELS_BYTES)
    }

    /// [`Catalog::load`] with a cap on the size of all the files together.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    fn load_within(paths: &[String], limit: u64) -> Result<Self> {
        Self::from_files(&Self::read_files(paths, limit)?)
    }

    /// The files of [`Catalog::load`] as (name, bytes), for what needs the text of a model.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn read_files(paths: &[String], limit: u64) -> Result<Vec<(String, Vec<u8>)>> {
        let mut files = Vec::new();
        for path in paths {
            let path = std::path::Path::new(path);
            if path.is_dir() {
                // An entry that cannot be read is an error, not a model missing from the catalog.
                let mut found = Vec::new();
                for entry in std::fs::read_dir(path)? {
                    let entry = entry.map_err(|e| Error::InvalidData(format!("{}: {e}", path.display())))?;
                    let p = entry.path();
                    if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("ili")) && read_model_is_file(&p)? {
                        found.push(p);
                    }
                }
                found.sort();
                if found.is_empty() {
                    return Err(Error::InvalidData(format!("{}: no .ili files in the directory", path.display())));
                }
                files.extend(found);
            } else {
                files.push(path.to_path_buf());
            }
        }
        let mut named = Vec::new();
        let mut total = 0u64;
        for f in &files {
            let bytes = read_model(f)?;
            total += bytes.len() as u64;
            if total > limit {
                return Err(Error::InvalidData(format!("{}: the model files are over {} MiB in all", f.display(), limit >> 20)));
            }
            named.push((f.display().to_string(), bytes));
        }
        Ok(named)
    }

    /// The models of `.ili` files given as (name, bytes), which `IMPORTS` are resolved among.
    pub(crate) fn from_files(files: &[(String, Vec<u8>)]) -> Result<Self> {
        Self::from_files_within(files, MAX_MODELS_BYTES)
    }

    /// [`Catalog::from_files`] with a cap on the size of all the files together.
    fn from_files_within(files: &[(String, Vec<u8>)], limit: u64) -> Result<Self> {
        if let Some((name, _)) = files.iter().find(|(_, b)| b.len() as u64 > MAX_MODEL_BYTES) {
            return Err(Error::InvalidData(format!("{name}: larger than {} MiB", MAX_MODEL_BYTES >> 20)));
        }
        if files.iter().map(|(_, b)| b.len() as u64).sum::<u64>() > limit {
            return Err(Error::InvalidData(format!("the model files are over {} MiB in all", limit >> 20)));
        }
        let mut catalog = Self::default();
        let mut sources: Vec<&str> = Vec::new();
        for (file, (name, bytes)) in files.iter().enumerate() {
            let parsed = parse(bytes).map_err(|e| Error::InvalidData(format!("{name}: {e}")))?;
            let count = parsed.len();
            for mut model in parsed {
                match catalog.models.iter().position(|m| m.name == model.name) {
                    // The same model twice (copies of one file) is kept once.
                    Some(at) if catalog.models[at].digest == model.digest => {
                        if files[catalog.models[at].origin.file].1 != *bytes {
                            catalog.models[at].origin.different_copy = true;
                        }
                    }
                    Some(at) if sources[at] == name => {
                        return Err(Error::InvalidData(format!("the model {} is twice in {name}, with different contents", model.name)));
                    }
                    Some(at) => {
                        return Err(Error::InvalidData(format!(
                            "the model {} is in both {} and {name}, which differ",
                            model.name, sources[at]
                        )));
                    }
                    None => {
                        sources.push(name);
                        model.origin = Origin { file, models_in_file: count, different_copy: false };
                        catalog.models.push(model);
                    }
                }
            }
        }
        Ok(catalog)
    }

    pub(crate) fn model(&self, name: &str) -> Option<&Model> {
        self.models.iter().find(|m| m.name == name)
    }

    /// The topic `name` as `from` names it (`Topic` or `Model.Topic`).
    fn topic<'a>(&'a self, from: &'a Model, name: &str) -> Option<(&'a Model, &'a Topic)> {
        match name.split('.').collect::<Vec<_>>().as_slice() {
            [t] => from.topics.iter().find(|x| x.name == *t).map(|x| (from, x)),
            [m, t] => self.model(m).and_then(|m| m.topics.iter().find(|x| x.name == *t).map(|x| (m, x))),
            _ => None,
        }
    }

    /// The topic and the topics it extends, base last. A cycle ends the walk.
    fn topic_chain<'a>(&'a self, model: &'a Model, topic: &'a Topic) -> Vec<(&'a Model, &'a Topic)> {
        let mut chain = vec![(model, topic)];
        while chain.len() <= MAX_NESTING {
            let (m, t) = chain[chain.len() - 1];
            let Some(base) = t.extends.as_deref().and_then(|b| self.topic(m, b)) else { break };
            if chain.iter().any(|(m2, t2)| m2.name == base.0.name && t2.name == base.1.name) {
                break;
            }
            chain.push(base);
        }
        chain
    }

    /// The class `Model.Topic.Class` of a transfer file: in the topic or, as the topics extend
    /// one another (manual 2.5.3), in one it extends.
    pub(crate) fn class(&self, qualified: &str) -> Option<ClassRef<'_>> {
        let [m, t, c] = qualified.split('.').collect::<Vec<_>>()[..] else { return None };
        let model = self.model(m)?;
        let topic = model.topics.iter().find(|x| x.name == t)?;
        self.topic_chain(model, topic).into_iter().find_map(|(m, t)| {
            t.classes.iter().find(|x| x.name == c && !x.is_structure).map(|class| ClassRef { model: m, topic: Some(t), class })
        })
    }

    /// The association `Model.Topic.Association` of a transfer file.
    pub(crate) fn association(&self, qualified: &str) -> Option<(&Model, &Topic, &Association)> {
        let [m, t, a] = qualified.split('.').collect::<Vec<_>>()[..] else { return None };
        let model = self.model(m)?;
        let topic = model.topics.iter().find(|x| x.name == t)?;
        self.topic_chain(model, topic).into_iter().find_map(|(m, t)| t.associations.iter().find(|x| x.name == a).map(|x| (m, t, x)))
    }

    /// The concrete classes of a topic, those of the topics it extends included, each with the topic
    /// that defines it.
    pub(crate) fn concrete_classes<'a>(&'a self, model: &'a Model, topic: &'a Topic) -> Vec<ClassRef<'a>> {
        let mut out: Vec<ClassRef<'a>> = Vec::new();
        for (m, t) in self.topic_chain(model, topic).into_iter().rev() {
            for class in t.classes.iter().filter(|c| !c.is_structure) {
                let c = ClassRef { model: m, topic: Some(t), class };
                match out.iter().position(|o| o.class.name == class.name) {
                    Some(at) => out[at] = c,
                    None => out.push(c),
                }
            }
        }
        out.into_iter().filter(|c| !c.class.is_abstract).collect()
    }

    /// What `name`, written in `scope`, is: a domain, or a class or structure. The elements of a
    /// topic, of the topics it extends, of the model and of the models imported `UNQUALIFIED`
    /// are in scope unqualified; `Topic.X`, `Model.X` and `Model.Topic.X` name the rest.
    fn lookup<'a>(&'a self, scope: Scope<'a>, name: &str) -> std::result::Result<Defined<'a>, Unresolved> {
        self.lookup_with_topic(scope, name).map(|(defined, _)| defined)
    }

    /// [`Self::lookup`], also returning the entry topic named by `name` (before `topic_chain`
    /// walks any `TOPIC ... EXTENDS`) when the match came from a topic.
    fn lookup_with_topic<'a>(&'a self, scope: Scope<'a>, name: &str) -> std::result::Result<(Defined<'a>, Option<&'a Topic>), Unresolved> {
        let in_topic = |m: &'a Model, t: &'a Topic, x: &str| -> Option<(Defined<'a>, Option<&'a Topic>)> {
            self.topic_chain(m, t)
                .into_iter()
                .find_map(|(m, tt)| {
                    tt.domains.iter().find(|d| d.name == x).map(|d| Defined::Domain(Scope { model: m, topic: Some(tt) }, d)).or_else(|| {
                        tt.classes
                            .iter()
                            .find(|c| c.name == x)
                            .map(|class| Defined::Structure(ClassRef { model: m, topic: Some(tt), class }))
                    })
                })
                .map(|defined| (defined, Some(t)))
        };
        let in_model = |m: &'a Model, x: &str| -> Option<(Defined<'a>, Option<&'a Topic>)> {
            m.domains
                .iter()
                .find(|d| d.name == x)
                .map(|d| Defined::Domain(Scope { model: m, topic: None }, d))
                .or_else(|| {
                    m.classes.iter().find(|c| c.name == x).map(|class| Defined::Structure(ClassRef { model: m, topic: None, class }))
                })
                .map(|defined| (defined, None))
        };
        let parts: Vec<&str> = name.split('.').collect();
        let found = match parts.as_slice() {
            [x] => scope.topic.and_then(|t| in_topic(scope.model, t, x)).or_else(|| in_model(scope.model, x)).or_else(|| {
                scope.model.imports.iter().filter(|i| i.unqualified).find_map(|i| self.model(&i.model).and_then(|m| in_model(m, x)))
            }),
            [a, x] => scope
                .model
                .topics
                .iter()
                .find(|t| t.name == *a)
                .and_then(|t| in_topic(scope.model, t, x))
                .or_else(|| self.model(a).and_then(|m| in_model(m, x)))
                .or_else(|| {
                    scope.model.imports.iter().filter(|i| i.unqualified).find_map(|i| {
                        let m = self.model(&i.model)?;
                        in_topic(m, m.topics.iter().find(|t| t.name == *a)?, x)
                    })
                }),
            [m, t, x] => self.model(m).and_then(|m| in_topic(m, m.topics.iter().find(|tt| tt.name == *t)?, x)),
            _ => None,
        };
        found.ok_or_else(|| {
            // What a model that was not given might have defined.
            let mut missing = match parts.as_slice() {
                [m, ..] if parts.len() > 1 && self.model(m).is_none() && scope.model.imports.iter().any(|i| i.model == *m) => {
                    vec![(*m).to_string()]
                }
                [_] => scope
                    .model
                    .imports
                    .iter()
                    .filter(|i| i.unqualified && i.model != "INTERLIS" && self.model(&i.model).is_none())
                    .map(|i| i.model.clone())
                    .collect(),
                _ => Vec::new(),
            };
            missing.sort();
            Unresolved { name: name.to_string(), why: Why::Undefined { missing } }
        })
    }

    /// The class and its base classes, the class first. `EXTENDED` takes the class of the same
    /// name in the base topic as its base. An inheritance cycle is an error.
    pub(crate) fn chain<'a>(&'a self, class: ClassRef<'a>) -> Result<Vec<ClassRef<'a>>> {
        let mut chain = vec![class];
        loop {
            let last = chain[chain.len() - 1];
            let scope = Scope { model: last.model, topic: last.topic };
            let base = match (&last.class.extends, last.class.extended, last.topic) {
                (Some(base), _, _) => match self.lookup(scope, base) {
                    Ok(Defined::Structure(c)) => Some(c),
                    Ok(Defined::Domain(..)) => None,
                    // A base class in a model that was not given: its attributes are not known.
                    Err(e) if !e.missing().is_empty() || predefined(base, scope.model) => None,
                    Err(_) => {
                        return Err(Error::InvalidData(format!(
                            "INTERLIS model: the base {base} of the class {} is not defined by the models given",
                            last.class.name
                        )));
                    }
                },
                (None, true, Some(topic)) => {
                    let base = self.topic_chain(last.model, topic).into_iter().skip(1).find_map(|(m, t)| {
                        t.classes.iter().find(|c| c.name == last.class.name).map(|class| ClassRef { model: m, topic: Some(t), class })
                    });
                    // A topic that extends one whose base is not given may have the class.
                    if base.is_none() && !self.topics_cut(last.model, topic) {
                        return Err(Error::InvalidData(format!(
                            "INTERLIS model: the class {} is EXTENDED but no topic that {} extends has it (manual 2.5.3)",
                            last.class.name, topic.name
                        )));
                    }
                    base
                }
                _ => None,
            };
            // A name defined in the topic may not be that of a class it inherits, unless EXTENDED (manual 2.5.4).
            if !last.class.extended
                && let Some(topic) = last.topic
                && self.topic_chain(last.model, topic).into_iter().skip(1).any(|(_, t)| t.classes.iter().any(|c| c.name == last.class.name))
            {
                return Err(Error::InvalidData(format!(
                    "INTERLIS model: the class {} of the topic {} has the name of a class it inherits, and must say (EXTENDED) (manual 2.5.4)",
                    last.class.name, topic.name
                )));
            }
            let Some(base) = base else { return Ok(chain) };
            if chain.iter().any(|c| c.same(&base)) {
                return Err(Error::InvalidData(format!("INTERLIS model: the class {} extends itself", class.class.name)));
            }
            if chain.len() > MAX_NESTING {
                return Err(Error::InvalidData(format!(
                    "INTERLIS model: the class {} has more than {MAX_NESTING} base classes",
                    class.class.name
                )));
            }
            chain.push(base);
        }
    }

    /// Whether the base class of `class` is in a model that was not given, which models.
    pub(crate) fn missing_bases(&self, class: ClassRef<'_>) -> Vec<String> {
        let mut out = Vec::new();
        let mut last = class;
        for _ in 0..=MAX_NESTING {
            let scope = Scope { model: last.model, topic: last.topic };
            match last.class.extends.as_deref().map(|b| self.lookup(scope, b)) {
                Some(Ok(Defined::Structure(c))) => last = c,
                Some(Err(e)) => {
                    out.extend(e.missing().iter().cloned());
                    break;
                }
                _ => break,
            }
        }
        out
    }

    /// The attributes of a class, those of its base classes first. An attribute written again
    /// takes the place of the one it redefines, which must say `(EXTENDED)` (manual 2.6.1, 2.5.4).
    pub(crate) fn attributes<'a>(&'a self, class: ClassRef<'a>) -> Result<Vec<Resolved<'a>>> {
        let mut out: Vec<Resolved<'a>> = Vec::new();
        let chain = self.chain(class)?;
        // A base class, or a topic with the base class, in a model that was not given may have defined what an extension extends.
        let unknown_base = !self.missing_bases(class).is_empty()
            || chain.iter().any(|c| c.class.extended && c.topic.is_some_and(|t| self.topics_cut(c.model, t)));
        for c in chain.iter().rev() {
            unique(&c.class.name, &c.class.attributes)?;
            for attribute in &c.class.attributes {
                let resolved = Resolved { attribute, mandatory: attribute.mandatory, model: c.model, topic: c.topic };
                merge_attribute(&mut out, resolved, &c.class.name, unknown_base)?;
            }
        }
        Ok(out)
    }

    /// Whether the topics a topic extends end in one that is not given: what they define is unknown.
    fn topics_cut(&self, model: &Model, topic: &Topic) -> bool {
        let chain = self.topic_chain(model, topic);
        chain.last().is_some_and(|(m, t)| t.extends.as_deref().is_some_and(|b| self.topic(m, b).is_none()))
    }

    /// The association `name`, written in `scope`: in the topic, in one it extends, or qualified.
    fn association_named<'a>(&'a self, scope: Scope<'a>, name: &str) -> Option<(&'a Model, &'a Topic, &'a Association)> {
        let find = |m: &'a Model, t: &'a Topic, x: &str| {
            self.topic_chain(m, t).into_iter().find_map(|(m, t)| t.associations.iter().find(|a| a.name == x).map(|a| (m, t, a)))
        };
        match name.split('.').collect::<Vec<_>>().as_slice() {
            [x] => scope.topic.and_then(|t| find(scope.model, t, x)),
            [t, x] => scope.model.topics.iter().find(|y| y.name == *t).and_then(|t| find(scope.model, t, x)),
            [m, t, x] => {
                let m = self.model(m)?;
                find(m, m.topics.iter().find(|y| y.name == *t)?, x)
            }
            _ => None,
        }
    }

    /// The roles and attributes of an association and of the associations it extends, the base
    /// first (manual 2.7.1: an extension writes only what it changes). A role written again
    /// keeps the cardinality it does not state (2.7.3).
    pub(crate) fn association_parts<'a>(
        &'a self,
        model: &'a Model,
        topic: &'a Topic,
        association: &'a Association,
    ) -> Result<AssociationParts<'a>> {
        let mut chain = vec![(model, topic, association)];
        while let Some(&(m, t, a)) = chain.last() {
            let base = match a.extends.as_deref() {
                Some(b) => self.association_named(Scope { model: m, topic: Some(t) }, b),
                // `(EXTENDED)`: the association of that name in a topic the topic extends.
                None if a.extended => self
                    .topic_chain(m, t)
                    .into_iter()
                    .skip(1)
                    .find_map(|(m, t)| t.associations.iter().find(|x| x.name == a.name).map(|x| (m, t, x))),
                None => None,
            };
            let Some(base) = base else { break };
            if chain.len() > MAX_NESTING || chain.iter().any(|(_, _, c)| std::ptr::eq(*c, base.2)) {
                return Err(Error::InvalidData(format!("INTERLIS model: the association {} extends itself", association.name)));
            }
            chain.push(base);
        }
        let mut parts = AssociationParts { roles: Vec::new(), attributes: Vec::new(), has_oid: false };
        // The base of the last association is not given (or does not exist): what it defines is not known.
        let unknown_base = chain.last().is_some_and(|(_, _, a)| a.extends.is_some() || a.extended);
        for &(m, t, a) in chain.iter().rev() {
            let scope = Scope { model: m, topic: Some(t) };
            parts.has_oid |= a.has_oid;
            for role in &a.roles {
                match parts.roles.iter().position(|(_, r)| r.name == role.name) {
                    Some(at) => {
                        let (base_scope, base) = &parts.roles[at];
                        let restated = Role {
                            targets: if role.targets.is_empty() { base.targets.clone() } else { role.targets.clone() },
                            max: if role.stated { role.max } else { base.max },
                            min: if role.stated { role.min } else { base.min },
                            ordered: role.ordered || base.ordered,
                            external: role.external || base.external,
                            ..role.clone()
                        };
                        let at_scope = if role.targets.is_empty() { *base_scope } else { scope };
                        parts.roles[at] = (at_scope, restated);
                    }
                    None => parts.roles.push((scope, role.clone())),
                }
            }
            unique(&a.name, &a.attributes)?;
            for attribute in &a.attributes {
                let resolved = Resolved { attribute, mandatory: attribute.mandatory, model: m, topic: Some(t) };
                merge_attribute(&mut parts.attributes, resolved, &a.name, unknown_base)?;
            }
        }
        Ok(parts)
    }

    /// The references a class holds for the associations embedded in it (manual 3.3.9): the
    /// association has two roles and no identifiers of its own, and not both admit several
    /// objects. With one that admits several, the target class of that role holds a reference
    /// named by the other role; with none, the target of the second role holds one named by the
    /// first, unless that class is in another topic than the association (then the first role's
    /// target holds it, if it is not).
    pub(crate) fn embedded_roles<'a>(&'a self, class: ClassRef<'a>) -> Result<Vec<String>> {
        let chain = self.chain(class)?;
        // The associations of the topics of the class and of its base classes.
        let mut topics: Vec<(&Model, &Topic)> = Vec::new();
        for c in &chain {
            if let Some(t) = c.topic {
                for scoped in self.topic_chain(c.model, t) {
                    if !topics.iter().any(|(m, t)| m.name == scoped.0.name && t.name == scoped.1.name) {
                        topics.push(scoped);
                    }
                }
            }
        }
        let mut out: Vec<String> = Vec::new();
        for (model, topic) in topics {
            // The classes a role points to, resolved where the role is defined.
            let classes = |scope: Scope<'a>, role: &Role| -> Vec<ClassRef<'a>> {
                role.targets
                    .iter()
                    .filter_map(|t| match self.lookup(scope, t) {
                        Ok(Defined::Structure(c)) => Some(c),
                        _ => None,
                    })
                    .collect()
            };
            let same_topic = |c: &ClassRef<'_>| c.model.name == model.name && c.topic.is_some_and(|t| t.name == topic.name);
            for association in &topic.associations {
                // Manual 3.3.9 decides on the (basic) roles and the (basic) association: an extension is coded as the one it extends.
                if association.extends.is_some() || association.extended {
                    continue;
                }
                let [first, second] = association.roles.as_slice() else { continue };
                if association.has_oid {
                    continue;
                }
                let scope = Scope { model, topic: Some(topic) };
                let (a, b) = (classes(scope, first), classes(scope, second));
                let (many_first, many_second) = (first.max.is_none_or(|m| m > 1), second.max.is_none_or(|m| m > 1));
                // The role whose target holds the reference, and the role that names it.
                let embedding = match (many_first, many_second) {
                    (true, true) => None,
                    (true, false) => Some((&a, second)),
                    (false, true) => Some((&b, first)),
                    (false, false) if b.iter().all(same_topic) || !a.iter().all(same_topic) => Some((&b, first)),
                    (false, false) => Some((&a, second)),
                };
                if let Some((targets, name)) = embedding
                    && targets.iter().all(same_topic)
                    && targets.iter().any(|t| chain.iter().any(|c| c.same(t)))
                    && !out.contains(&name.name)
                {
                    out.push(name.name.clone());
                }
            }
        }
        Ok(out)
    }

    /// How the values of an attribute of type `ty`, named in `scope`, are stored. A name that no
    /// model given defines is [`Unresolved`].
    pub(crate) fn kind(&self, scope: Scope<'_>, ty: &Type) -> std::result::Result<Kind, Unresolved> {
        if self.is_geometry(scope, ty, 0, &mut HashMap::new())? {
            return Ok(Kind::Geometry);
        }
        self.kind_at(scope, ty, 0)
    }

    /// The geometry `domain` ends in, following `EXTENDS` when it has no type of its own (`= MANDATORY;`).
    pub(crate) fn geometry_domain<'a>(&'a self, scope: Scope<'a>, domain: &'a Domain) -> Result<Option<GeometryShape>> {
        self.resolve_domain(scope, domain, &domain.name, scope.model)
            .and_then(|resolved| match resolved {
                Named::Domain(at, Some(ty), foreign) => Ok(self.geometry_at(at, ty, 1)?.map(|mut shape| {
                    shape.foreign |= foreign;
                    shape
                })),
                _ => Ok(None),
            })
            .map_err(|u| match u.why {
                Why::Invalid(e) => e,
                _ => Error::InvalidData(format!("INTERLIS model: '{}' cannot be resolved to a type", u.name)),
            })
    }

    /// The geometry the type ends in, through its domains: its kind and the axes of its coordinate, the
    /// one a line type names after `VERTEX` (none if it names none). `None` when it is not a geometry.
    pub(crate) fn geometry(&self, scope: Scope<'_>, ty: &Type) -> Result<Option<GeometryShape>> {
        self.geometry_at(scope, ty, 0).map_err(|u| match u.why {
            Why::Invalid(e) => e,
            _ => Error::InvalidData(format!("INTERLIS model: '{}' cannot be resolved to a type", u.name)),
        })
    }

    fn geometry_at<'a>(&'a self, scope: Scope<'a>, ty: &'a Type, depth: usize) -> std::result::Result<Option<GeometryShape>, Unresolved> {
        if depth > MAX_NESTING {
            return Err(Unresolved::limit(format!("a domain (nested deeper than {MAX_NESTING})")));
        }
        match ty {
            Type::Geometry(g) if g.kind == GeometryKind::Coord => {
                Ok(Some(GeometryShape { kind: g.kind, axes: g.axes.clone(), foreign: false }))
            }
            Type::Geometry(g) => {
                let (axes, foreign) = match &g.vertex {
                    Some(vertex) => match self.geometry_through(scope, vertex, depth)? {
                        Some(shape) => (if shape.kind == GeometryKind::Coord { shape.axes } else { Vec::new() }, shape.foreign),
                        None => (Vec::new(), false),
                    },
                    None => (Vec::new(), false),
                };
                Ok(Some(GeometryShape { kind: g.kind, axes, foreign }))
            }
            Type::Named(name) => self.geometry_through(scope, name, depth),
            _ => Ok(None),
        }
    }

    fn geometry_through<'a>(
        &'a self,
        scope: Scope<'a>,
        name: &str,
        depth: usize,
    ) -> std::result::Result<Option<GeometryShape>, Unresolved> {
        match self.named(scope, name)? {
            Named::Domain(at, Some(ty), foreign) => Ok(self.geometry_at(at, ty, depth + 1)?.map(|mut shape| {
                shape.foreign |= foreign;
                shape
            })),
            Named::Structure => self.wrapped_surfaces(scope, name, depth),
            _ => Ok(None),
        }
    }

    /// A structure that is a list of structures that each hold one surface or one line, as the models of the cadastre wrap a
    /// multisurface or a multiline: the geometry the items hold.
    fn wrapped_surfaces<'a>(
        &'a self,
        scope: Scope<'a>,
        name: &str,
        depth: usize,
    ) -> std::result::Result<Option<GeometryShape>, Unresolved> {
        let Ok(Defined::Structure(outer)) = self.lookup(scope, name) else { return Ok(None) };
        // `ili2gpkg` writes a geometry only for the structures it is told to (`!!@ ili2db.mapping=MultiSurface`).
        if !matches!(outer.class.mapping.as_deref(), Some("MultiSurface" | "MultiLine")) {
            return Ok(None);
        }
        let [list] = outer.class.attributes.as_slice() else { return Ok(None) };
        let Type::Collection(of) = &list.ty else { return Ok(None) };
        let Type::Named(inner) = &**of else { return Ok(None) };
        let at = Scope { model: outer.model, topic: outer.topic };
        let Ok(Defined::Structure(item)) = self.lookup(at, inner) else { return Ok(None) };
        let [value] = item.class.attributes.as_slice() else { return Ok(None) };
        let held = Scope { model: item.model, topic: item.topic };
        Ok(self.geometry_at(held, &value.ty, depth + 1)?.and_then(|g| {
            // The mapping says what the structure is: one that holds the other kind of item is not written as a geometry.
            let kind = match (g.kind, outer.class.mapping.as_deref()) {
                (GeometryKind::Surface, Some("MultiSurface")) => GeometryKind::MultiSurface,
                (GeometryKind::Polyline, Some("MultiLine")) => GeometryKind::MultiPolyline,
                _ => return None,
            };
            Some(GeometryShape { kind, ..g })
        }))
    }

    fn extends_foreign<'a>(&'a self, mut at: Scope<'a>, mut domain: &'a Domain, root: &Model) -> bool {
        for _ in 0..=MAX_NESTING {
            let Some(base) = &domain.extends else { return false };
            match self.lookup(at, base) {
                Ok(Defined::Domain(s, d)) => {
                    if !imports_model(root, s.model) {
                        return true;
                    }
                    (at, domain) = (s, d);
                }
                _ => return false,
            }
        }
        false
    }

    /// Whether the type is a domain that is `MANDATORY`, or extends one (manual 2.8: an attribute
    /// of such a domain must always be defined).
    pub(crate) fn mandatory_domain(&self, scope: Scope<'_>, ty: &Type) -> bool {
        let Type::Named(name) = ty else { return false };
        let Ok(Defined::Domain(mut at, mut domain)) = self.lookup(scope, name) else { return false };
        for _ in 0..=MAX_NESTING {
            if domain.mandatory {
                return true;
            }
            let Some(base) = &domain.extends else { return false };
            match self.lookup(at, base) {
                Ok(Defined::Domain(s, d)) => (at, domain) = (s, d),
                _ => return false,
            }
        }
        false
    }

    /// The structure outside a topic that `name` stands for in `scope`, in its model or one it imports.
    pub(crate) fn model_structure<'a>(&'a self, scope: Scope<'a>, name: &str) -> Option<ClassRef<'a>> {
        match self.lookup(scope, name) {
            Ok(Defined::Structure(c)) if c.topic.is_none() && c.class.is_structure && imports_model(scope.model, c.model) => Some(c),
            _ => None,
        }
    }

    /// The structure an attribute of type `ty` has as its type, alone or in a `BAG` or a `LIST`, in its model or one it imports.
    pub(crate) fn structure_of<'a>(&'a self, scope: Scope<'a>, ty: &Type) -> Option<ClassRef<'a>> {
        let name = match ty {
            Type::Named(name) => name,
            Type::Collection(of) => match &**of {
                Type::Named(name) => name,
                _ => return None,
            },
            _ => return None,
        };
        match self.lookup(scope, name) {
            Ok(Defined::Structure(c)) if c.class.is_structure && imports_model(scope.model, c.model) => Some(c),
            _ => None,
        }
    }

    /// The class of a topic that `name` stands for in `scope`, together with the entry topic named by
    /// `name` (before walking `TOPIC ... EXTENDS`), when it is in another topic or in another model that
    /// the model of `scope` imports.
    pub(crate) fn topic_class<'a>(&'a self, scope: Scope<'a>, name: &str) -> Option<(ClassRef<'a>, &'a Topic)> {
        match self.lookup_with_topic(scope, name) {
            Ok((Defined::Structure(c), Some(entry)))
                if c.topic.is_some()
                    && imports_model(scope.model, c.model)
                    && (c.model.name != scope.model.name || c.topic.map(|t| &t.name) != scope.topic.map(|t| &t.name)) =>
            {
                Some((c, entry))
            }
            _ => None,
        }
    }

    /// Whether any class in `models` directly extends `target`.
    pub(crate) fn has_subclass(&self, models: &[usize], target: ClassRef<'_>) -> bool {
        models.iter().any(|&mi| {
            let m = &self.models[mi];
            imports_model(m, target.model)
                && m.topics.iter().any(|t| {
                    let scope = Scope { model: m, topic: Some(t) };
                    t.classes.iter().any(|c| {
                        c.extends
                            .as_deref()
                            .is_some_and(|base| matches!(self.lookup(scope, base), Ok(Defined::Structure(parent)) if parent.same(&target)))
                    })
                })
        })
    }

    /// Whether the model of `scope` itself, not one it imports, defines `name`.
    pub(crate) fn defines(&self, scope: Scope<'_>, name: &str) -> bool {
        match self.lookup(scope, name) {
            Ok(Defined::Domain(at, _)) => at.model.name == scope.model.name,
            Ok(Defined::Structure(class)) => class.model.name == scope.model.name,
            Err(_) => false,
        }
    }

    /// The enumeration domain `name` names in `scope`: its name qualified by model and topic, its
    /// values, and every topic touched while resolving it (including entry topics of `TOPIC ... EXTENDS`
    /// and any `EXTENDS` / `ALL OF` dependencies). `None` when `name` is not a domain that ends in an enumeration.
    pub(crate) fn enumeration_domain<'a>(&'a self, scope: Scope<'a>, name: &str) -> Result<Option<(String, EnumValues, Vec<&'a Topic>)>> {
        match self.lookup_with_topic(scope, name) {
            Ok((Defined::Domain(at, domain), entry_topic)) => Ok(self.enum_values(at, domain)?.map(|(values, mut topics)| {
                if let Some(topic) = entry_topic {
                    topics.push(topic);
                }
                if let Some(topic) = at.topic {
                    topics.push(topic);
                }
                (qualified(at, &domain.name), values, topics)
            })),
            _ => Ok(None),
        }
    }

    /// The type that the domain `name` has, with the place that defines it (the names inside the type are read there) and its
    /// qualified name.
    pub(crate) fn domain_type<'a>(&'a self, scope: Scope<'a>, name: &str) -> Option<(Scope<'a>, &'a Type, String)> {
        let Ok(Named::Domain(at, Some(ty), _)) = self.named(scope, name) else { return None };
        let Ok((Defined::Domain(own, domain), _)) = self.lookup_with_topic(scope, name) else { return None };
        Some((at, ty, qualified(own, &domain.name)))
    }

    /// The values of a domain: those of the enumeration it is, with its extensions applied,
    /// together with every topic touched across its `EXTENDS` and `ALL OF` dependencies.
    pub(crate) fn enum_values<'a>(&'a self, at: Scope<'a>, domain: &'a Domain) -> Result<Option<(EnumValues, Vec<&'a Topic>)>> {
        let mut topics = Vec::new();
        if let Some(Type::AllOf(name)) = &domain.ty {
            let Ok((Defined::Domain(base_at, base), entry_topic)) = self.lookup_with_topic(at, name) else { return Ok(None) };
            if !imports_model(at.model, base_at.model) {
                return Err(Error::InvalidData(format!(
                    "INTERLIS model: the domain {} refers to model {}, which {} does not import",
                    domain.name, base_at.model.name, at.model.name
                )));
            }
            if let Some(topic) = entry_topic {
                topics.push(topic);
            }
            if let Some(topic) = base_at.topic {
                topics.push(topic);
            }
            return Ok(self.enum_tree(base_at, base, 0, &mut topics)?.map(|e| (EnumValues::of(&e.elements, true, false), topics)));
        }
        Ok(self.enum_tree(at, domain, 0, &mut topics)?.map(|e| (EnumValues::of(&e.elements, false, e.ordered), topics)))
    }

    /// The enumeration a domain is, with the elements it adds to those of its base.
    fn enum_tree<'a>(
        &'a self,
        at: Scope<'a>,
        domain: &'a Domain,
        depth: usize,
        topics: &mut Vec<&'a Topic>,
    ) -> Result<Option<Enumeration>> {
        if depth > MAX_NESTING {
            return Err(Error::InvalidData(format!("INTERLIS model: the domain {} extends itself or nests too deep", domain.name)));
        }
        // `ili2gpkg` cannot map the domain that is `= MANDATORY;` alone: it is not read as an enumeration.
        let Some(Type::Enumeration(own)) = &domain.ty else { return Ok(None) };
        let base = match &domain.extends {
            Some(name) => match self.lookup_with_topic(at, name) {
                Ok((Defined::Domain(base_at, _), _)) if !imports_model(at.model, base_at.model) => {
                    return Err(Error::InvalidData(format!(
                        "INTERLIS model: the domain {} extends {name}, which {} does not import",
                        domain.name, at.model.name
                    )));
                }
                Ok((Defined::Domain(_, base), _)) if base.is_final => {
                    return Err(Error::InvalidData(format!("INTERLIS model: the domain {} extends {name}, which is FINAL", domain.name)));
                }
                Ok((Defined::Domain(base_at, base), entry_topic)) => {
                    if let Some(topic) = entry_topic {
                        topics.push(topic);
                    }
                    if let Some(topic) = base_at.topic {
                        topics.push(topic);
                    }
                    self.enum_tree(base_at, base, depth + 1, topics)?
                }
                _ => return Ok(None),
            },
            None => None,
        };
        let invalid = |m: String| Error::InvalidData(format!("INTERLIS model: the domain {}: {m}", domain.name));
        if domain.extends.is_none() {
            check_elements(&own.elements).map_err(invalid)?;
            return Ok(Some(own.clone()));
        }
        let Some(mut tree) = base else { return Ok(None) };
        extend_elements(&mut tree.elements, tree.is_final, &own.elements).map_err(invalid)?;
        tree.is_final |= own.is_final;
        // `ORDERED` is not inherited.
        tree.ordered = own.ordered;
        Ok(Some(tree))
    }

    fn kind_at(&self, scope: Scope<'_>, ty: &Type, depth: usize) -> std::result::Result<Kind, Unresolved> {
        if depth > MAX_NESTING {
            return Err(Unresolved::limit(format!("a domain (nested deeper than {MAX_NESTING})")));
        }
        Ok(match ty {
            Type::Boolean => Kind::Boolean,
            Type::Numeric { integer: true, .. } => Kind::Integer,
            Type::Numeric { integer: false, .. } => Kind::Float,
            Type::Geometry(_) => Kind::Geometry,
            Type::Collection(_) | Type::AnyStructure => Kind::Json,
            Type::Text | Type::String { .. } | Type::Enumeration(_) | Type::AllOf(_) => Kind::Text,
            Type::Named(name) => match self.named(scope, name)? {
                Named::Domain(scope, ty, _) => match ty {
                    Some(ty) => self.kind_at(scope, ty, depth + 1)?,
                    None => Kind::Text,
                },
                Named::Structure => Kind::Json,
                Named::Builtin(kind) => kind,
            },
        })
    }

    /// What a name in a type is, with a domain taken to the type it ends in.
    fn named<'a>(&'a self, scope: Scope<'a>, name: &str) -> std::result::Result<Named<'a>, Unresolved> {
        if (name.starts_with("INTERLIS.") || !self.defines(scope, name))
            && let Some(kind) = builtin(name, scope.model)
        {
            return Ok(Named::Builtin(kind));
        }
        let defined = match self.lookup(scope, name) {
            Ok(defined) => defined,
            // The predefined model has more types than the data holds (`GregorianYear`, `AXIS`...): text, or JSON if the file says so.
            Err(_) if predefined(name, scope.model) => return Ok(Named::Builtin(Kind::Text)),
            Err(e) => return Err(e),
        };
        match defined {
            Defined::Structure(_) => Ok(Named::Structure),
            Defined::Domain(at, domain) => self.resolve_domain(at, domain, name, scope.model),
        }
    }

    fn resolve_domain<'a>(
        &'a self,
        mut at: Scope<'a>,
        mut domain: &'a Domain,
        name: &str,
        root: &Model,
    ) -> std::result::Result<Named<'a>, Unresolved> {
        // A domain of a model the root does not import (or reaches through one it does not import) is another model's.
        let mut foreign = !imports_model(root, at.model);
        // A domain without a type of its own (`= MANDATORY;`) has that of its base.
        for _ in 0..=MAX_NESTING {
            if let Some(ty) = &domain.ty {
                foreign |= self.extends_foreign(at, domain, root);
                return Ok(Named::Domain(at, Some(ty), foreign));
            }
            let Some(base) = &domain.extends else { return Ok(Named::Domain(at, None, foreign)) };
            // A domain may extend one of the predefined model, as `INTERLIS.XMLDate` (manual 2.8.7).
            if (base.starts_with("INTERLIS.") || !self.defines(at, base))
                && let Some(kind) = builtin(base, at.model)
            {
                return Ok(Named::Builtin(kind));
            }
            if predefined(base, at.model) && self.lookup(at, base).is_err() {
                return Ok(Named::Builtin(Kind::Text));
            }
            match self.lookup(at, base)? {
                Defined::Domain(s, d) => {
                    foreign |= !imports_model(root, s.model);
                    (at, domain) = (s, d);
                }
                Defined::Structure(_) => return Ok(Named::Structure),
            }
        }
        Err(Unresolved::limit(format!("{name} (it extends itself)")))
    }

    /// Whether a type holds geometry: a geometry type, a domain of one, or a structure whose
    /// attributes all are (and a list of them), as the models of the cadastre wrap them.
    fn is_geometry(
        &self,
        scope: Scope<'_>,
        ty: &Type,
        depth: usize,
        memo: &mut HashMap<*const Class, bool>,
    ) -> std::result::Result<bool, Unresolved> {
        if depth > MAX_NESTING {
            return Err(Unresolved::limit(format!("a structure (nested deeper than {MAX_NESTING})")));
        }
        match ty {
            Type::Geometry(_) => Ok(true),
            Type::Collection(of) => self.is_geometry(scope, of, depth + 1, memo),
            Type::Named(name) => {
                if (name.starts_with("INTERLIS.") || !self.defines(scope, name)) && builtin(name, scope.model).is_some() {
                    return Ok(false);
                }
                let defined = match self.lookup(scope, name) {
                    Ok(defined) => defined,
                    Err(_) if predefined(name, scope.model) => return Ok(false),
                    Err(e) => return Err(e),
                };
                match defined {
                    Defined::Domain(..) => match self.named(scope, name)? {
                        Named::Domain(at, Some(ty), _) => self.is_geometry(at, ty, depth + 1, memo),
                        _ => Ok(false),
                    },
                    Defined::Structure(class) => {
                        // Structures that hold structures that hold... are visited once, not once per path.
                        let key: *const Class = class.class;
                        if let Some(&known) = memo.get(&key) {
                            return Ok(known);
                        }
                        // A structure that is not valid is an error, not a type that is not geometry.
                        let attributes =
                            self.attributes(class).map_err(|e| Unresolved { name: class.class.name.clone(), why: Why::Invalid(e) })?;
                        if attributes.is_empty() {
                            return Ok(false);
                        }
                        // A structure that holds itself is not geometry; and every attribute is looked at, so that a type
                        // that no model defines is found wherever it is.
                        memo.insert(key, false);
                        let mut all = true;
                        for r in attributes {
                            let at = Scope { model: r.model, topic: r.topic };
                            all &= self.is_geometry(at, &r.attribute.ty, depth + 1, memo)?;
                        }
                        memo.insert(key, all);
                        Ok(all)
                    }
                }
            }
            _ => Ok(false),
        }
    }
}

enum Named<'a> {
    Domain(Scope<'a>, Option<&'a Type>, bool),
    Structure,
    Builtin(Kind),
}

/// The domains of the predefined model `INTERLIS` (manual appendix A) that data uses, by their
/// qualified name, or unqualified when the model imports `INTERLIS` unqualified.
fn builtin(name: &str, model: &Model) -> Option<Kind> {
    let (qualified, short) = match name.strip_prefix("INTERLIS.") {
        Some(short) => (true, short),
        None => (false, name),
    };
    if !qualified && !model.imports.iter().any(|i| i.unqualified && i.model == "INTERLIS") {
        return None;
    }
    Some(match short {
        "XMLDate" => Kind::Date,
        "XMLDateTime" => Kind::DateTime,
        "BOOLEAN" => Kind::Boolean,
        // 2.8.7: `GregorianYear = 1582 .. 2999`.
        "GregorianYear" => Kind::Integer,
        "XMLTime" | "UUIDOID" | "ANYOID" | "STANDARDOID" | "I32OID" | "HALIGNMENT" | "VALIGNMENT" | "URI" | "NAME" => Kind::Text,
        _ => return None,
    })
}

/// The types of the predefined model `INTERLIS` (manual appendix, `TYPE MODEL INTERLIS`) that an
/// attribute can name. The data may use them without the model being among those given.
const PREDEFINED: &str = "URI NAME INTERLIS_1_DATE BOOLEAN HALIGNMENT VALIGNMENT ANYOID I32OID STANDARDOID UUIDOID LineCoord \
    GregorianYear XMLTime XMLDate XMLDateTime METAOBJECT METAOBJECT_TRANSLATION AXIS REFSYSTEM COORDSYSTEM SCALSYSTEM SIGN \
    TimeOfDay UTC GregorianDate GregorianDateTime LineSegment StartSegment StraightSegment ArcSegment SurfaceEdge SurfaceBoundary \
    LineGeometry TIMESYSTEMS.CALENDAR TIMESYSTEMS.TIMEOFDAYSYS";

/// Whether `name` is a type of the predefined model `INTERLIS`: qualified, or unqualified when the
/// model imports it so.
fn predefined(name: &str, model: &Model) -> bool {
    let known = |short: &str| PREDEFINED.split_whitespace().any(|n| n == short);
    match name.strip_prefix("INTERLIS.") {
        Some(short) => known(short),
        None => model.imports.iter().any(|i| i.unqualified && i.model == "INTERLIS") && known(name),
    }
}

/// An attribute written twice in a class or association is an error (manual 2.5.4).
fn unique(owner: &str, attributes: &[Attribute]) -> Result<()> {
    match attributes.iter().enumerate().find(|(i, a)| attributes[..*i].iter().any(|b| b.name == a.name)) {
        Some((_, a)) => Err(Error::InvalidData(format!("INTERLIS model: {owner} defines the attribute {} twice (manual 2.5.4)", a.name))),
        None => Ok(()),
    }
}

/// Puts an attribute of a class (or association) in the list of those it has, in the place of the
/// one it extends. An extension that does not say `(EXTENDED)` and `MANDATORY` alone with nothing
/// to extend are errors (manual 2.6.1), unless the base is in a model that was not given.
fn merge_attribute<'a>(out: &mut Vec<Resolved<'a>>, mut resolved: Resolved<'a>, owner: &str, unknown_base: bool) -> Result<()> {
    let attribute = resolved.attribute;
    match out.iter().position(|r| r.attribute.name == attribute.name) {
        Some(_) if !attribute.extended => {
            return Err(Error::InvalidData(format!(
                "INTERLIS model: {owner}.{} redefines an attribute of a base class and must say (EXTENDED) (manual 2.6.1)",
                attribute.name
            )));
        }
        // `MANDATORY` alone keeps the type of the attribute extended.
        Some(at) if attribute.only_mandatory => out[at].mandatory = true,
        Some(at) => {
            resolved.mandatory |= out[at].mandatory;
            out[at] = resolved;
        }
        None if attribute.only_mandatory && !unknown_base => {
            return Err(Error::InvalidData(format!(
                "INTERLIS model: {owner}.{} is MANDATORY alone, which only extends an attribute of a base class (manual 2.6.1)",
                attribute.name
            )));
        }
        None => out.push(resolved),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A model `M` with `body`.
    fn model(body: &str) -> String {
        format!("INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION \"1\" =\n{body}\nEND M.\n")
    }

    fn one(body: &str) -> Model {
        let mut models = parse(model(body).as_bytes()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(models.len(), 1);
        models.remove(0)
    }

    fn catalog(body: &str) -> Catalog {
        Catalog { models: vec![one(body)] }
    }

    fn error(text: &str) -> String {
        parse(text.as_bytes()).unwrap_err().to_string()
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[test]
    fn ili_the_model_files_together_are_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let model = |name: &str| {
            let text = format!("INTERLIS 2.3; MODEL {name} (en) AT \"u\" VERSION \"1\" = END {name}.");
            std::fs::write(dir.path().join(format!("{name}.ili")), text).unwrap();
        };
        model("A");
        model("B");
        let path = dir.path().to_str().unwrap().to_string();
        assert!(Catalog::load_within(std::slice::from_ref(&path), 1 << 20).is_ok());
        let e = Catalog::load_within(&[path], 100).err().unwrap().to_string();
        assert!(e.contains("in all"), "{e}");
    }

    #[test]
    fn ili_the_model_files_given_as_bytes_are_bounded_together() {
        let file =
            |name: &str| (name.to_string(), format!("INTERLIS 2.3; MODEL {name} (en) AT \"u\" VERSION \"1\" = END {name}.").into_bytes());
        assert!(Catalog::from_files_within(&[file("A"), file("B")], 1 << 20).is_ok());
        let e = Catalog::from_files_within(&[file("A"), file("B")], 100).err().unwrap().to_string();
        assert!(e.contains("in all"), "{e}");
    }

    #[test]
    fn ili_a_structure_that_is_not_valid_is_an_error_where_it_is_used() {
        let used = |body: &str| {
            let c = catalog(&format!("TOPIC T = {body} CLASS C = s : S; END C; END T;"));
            let r = &c.attributes(c.class("M.T.C").unwrap()).unwrap()[0];
            c.kind(Scope { model: r.model, topic: r.topic }, &r.attribute.ty)
        };
        // 2.5.4: an attribute twice; a base no model defines (2.5.3).
        assert!(used("STRUCTURE S = X : TEXT; X : TEXT; END S;").unwrap_err().message().contains("twice"));
        assert!(used("STRUCTURE S EXTENDS Nothing = END S;").unwrap_err().message().contains("Nothing"));
        assert_eq!(used("STRUCTURE S = X : TEXT; END S;").unwrap(), Kind::Json);
    }

    #[test]
    fn ili_a_model_file_must_be_a_regular_file_of_at_most_16_mib() {
        let big = vec![b' '; (MAX_MODEL_BYTES + 1) as usize];
        let e = Catalog::from_files(&[("big.ili".into(), big)]).err().unwrap().to_string();
        assert!(e.contains("big.ili") && e.contains("16 MiB"), "{e}");
        #[cfg(unix)]
        {
            let e = Catalog::load(&["/dev/zero".to_string()]).err().unwrap().to_string();
            assert!(e.contains("/dev/zero") && e.contains("not a regular file"), "{e}");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.ili");
        std::fs::write(&path, vec![b' '; (MAX_MODEL_BYTES + 1) as usize]).unwrap();
        let e = Catalog::load(&[path.display().to_string()]).err().unwrap().to_string();
        assert!(e.contains("larger than 16 MiB"), "{e}");
    }

    #[test]
    fn ili_a_parse_error_does_not_echo_the_text_it_found() {
        let e = error("INTERLIS 2.3; MODEL secret_token_value");
        assert!(e.contains("line 1") && !e.contains("secret_token_value"), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn ili_a_fifo_given_as_a_model_is_refused_and_does_not_block() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("m.ili");
        if !std::process::Command::new("mkfifo").arg(&fifo).status().is_ok_and(|s| s.success()) {
            return;
        }
        let e = Catalog::load(&[fifo.display().to_string()]).err().unwrap().to_string();
        assert!(e.contains("not a regular file"), "{e}");
        // Within a directory it is not a model either, and the other files still are.
        std::fs::write(dir.path().join("a.ili"), "INTERLIS 2.3; MODEL A (en) AT \"u\" VERSION \"1\" = END A.").unwrap();
        assert_eq!(Catalog::load(&[dir.path().display().to_string()]).unwrap().models.len(), 1);
    }

    #[test]
    fn ili_a_mandatory_domain_is_mandatory_for_its_attributes_and_those_of_the_domains_that_extend_it() {
        let c = catalog(
            "DOMAIN Nm = MANDATORY TEXT*20; DOMAIN Nn EXTENDS Nm = MANDATORY; DOMAIN P = TEXT; TOPIC T = CLASS C = A : Nm; END C; END T;",
        );
        let named = |n: &str| c.mandatory_domain(scope(&c), &Type::Named(n.into()));
        assert!(named("Nm") && named("Nn") && !named("P") && !named("Typo"));
    }

    #[test]
    fn ili_a_base_class_that_no_model_defines_is_an_error_unless_a_model_not_given_may_hold_it() {
        let c = catalog("TOPIC T = CLASS C EXTENDS Typo = X : TEXT; END C; END T;");
        let e = c.chain(c.class("M.T.C").unwrap()).err().unwrap().to_string();
        assert!(e.contains("Typo") && e.contains("not defined"), "{e}");
        let c = catalog("IMPORTS Far; TOPIC T = CLASS C EXTENDS Far.Base = X : TEXT; END C; END T;");
        assert_eq!(c.chain(c.class("M.T.C").unwrap()).unwrap().len(), 1);
    }

    #[test]
    fn ili_structures_nested_too_deep_or_with_an_undefined_type_are_an_error_wherever_the_type_is() {
        let chain = |n: usize| {
            let mut body = String::new();
            for i in 0..n {
                body += &format!("STRUCTURE S{i} = a : S{}; END S{i}; ", i + 1);
            }
            body += &format!("STRUCTURE S{n} = p : COORD 0.0 .. 9.0, 0.0 .. 9.0; END S{n}; TOPIC T = CLASS C = g : S0; END C; END T;");
            catalog(&body)
        };
        let short = chain(3);
        assert_eq!(kind_of(&short, "T", "C", "g"), Kind::Geometry);
        let deep = chain(40);
        let model = &deep.models[0];
        let class = deep.class("M.T.C").unwrap();
        let r = deep.attributes(class).unwrap().remove(0);
        let e = deep.kind(Scope { model, topic: r.topic }, &r.attribute.ty).unwrap_err();
        assert!(matches!(e.why, Why::Limit) && e.name.contains("nested deeper than 32"), "{}", e.name);
        // The undefined type is found after an attribute that is not geometry, as before it.
        for attributes in ["Label : TEXT; Broken : Typo;", "Broken : Typo; Label : TEXT;"] {
            let c = catalog(&format!("STRUCTURE S = {attributes} END S; TOPIC T = CLASS C = g : S; END C; END T;"));
            let class = c.class("M.T.C").unwrap();
            let r = c.attributes(class).unwrap().remove(0);
            let e = c.kind(Scope { model: r.model, topic: r.topic }, &r.attribute.ty).unwrap_err();
            assert_eq!(e.name, "Typo", "{attributes}");
        }
    }

    fn scope(catalog: &Catalog) -> Scope<'_> {
        Scope { model: &catalog.models[0], topic: None }
    }

    fn kind_of(c: &Catalog, topic: &str, class: &str, attribute: &str) -> Kind {
        let model = &c.models[0];
        let topic = model.topics.iter().find(|t| t.name == topic).unwrap();
        let class = c.class(&format!("M.{}.{class}", topic.name)).unwrap();
        let r = c.attributes(class).unwrap().into_iter().find(|r| r.attribute.name == attribute).unwrap();
        c.kind(Scope { model: r.model, topic: r.topic }, &r.attribute.ty).unwrap()
    }

    fn domain_kind(body: &str) -> Kind {
        let c = catalog(&format!("{body}\nTOPIC T = CLASS C = A : D; END C; END T;"));
        kind_of(&c, "T", "C", "A")
    }

    const SMALL: &str = "TOPIC T = CLASS C = N : TEXT*10; END C; END T;";

    // --- the file and the lexer ------------------------------------------------------------

    #[test]
    fn ili_models_from_the_manual_give_their_topics_classes_and_attributes() {
        let m = one(r#"IMPORTS A, UNQUALIFIED B;
            DOMAIN Tipo = (a, b (b1, b2), c);
            STRUCTURE S = X : TEXT; END S;
            TOPIC T (ABSTRACT) =
              OID AS INTERLIS.UUIDOID;
              CLASS Base (ABSTRACT) = Id : MANDATORY TEXT*10; END Base;
              CLASS Predio EXTENDS Base = Numero : 1 .. 9999; Id (EXTENDED) : MANDATORY TEXT*20; END Predio;
            END T;"#);
        assert_eq!(m.imports.iter().map(|i| (i.model.as_str(), i.unqualified)).collect::<Vec<_>>(), [("A", false), ("B", true)]);
        assert_eq!((m.domains.len(), m.classes.len(), m.topics.len()), (1, 1, 1));
        assert!(m.topics[0].is_abstract && m.topics[0].classes[0].is_abstract);
        let c = Catalog { models: vec![m] };
        let class = c.class("M.T.Predio").unwrap();
        let attributes: Vec<_> = c.attributes(class).unwrap().iter().map(|r| (r.attribute.name.clone(), r.attribute.mandatory)).collect();
        assert_eq!(attributes, [("Id".to_string(), true), ("Numero".to_string(), false)], "the base first, a redefinition in place");
    }

    #[test]
    fn ili_strings_decode_the_escapes_of_the_manual() {
        let lexed = lex(r#""aé\"\\" "😀""#).unwrap();
        let strings: Vec<_> = lexed.tokens.iter().map(|t| t.0.clone()).collect();
        assert_eq!(strings, [Tok::Str("a\u{e9}\"\\".into()), Tok::Str("\u{1f600}".into())]);
        for bad in [r#""\x""#, r#""\u12""#, r#""\ud83d""#, r#""\udc00""#] {
            assert!(lex(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn ili_a_string_a_comment_or_an_explanation_that_does_not_end_is_an_error_with_its_line() {
        assert!(lex("a\n\"abc\nd\"").unwrap_err().starts_with("line 2:"), "a string ends on its line");
        assert!(lex("a\nb\n/* never closed").unwrap_err().starts_with("line 3:"));
        assert!(lex("a\n// never closed").unwrap_err().starts_with("line 2:"));
        assert!(lex("a /* closed */ b // closed // c !! line\n d").is_ok());
        // A block comment nests, as ili2c reads it: the inner `*/` does not end it.
        assert_eq!(lex("/* a /* b */ c */ x").unwrap().tokens.len(), 1);
        assert!(lex("/* a /* b */ c").unwrap_err().starts_with("line 1:"));
    }

    #[test]
    fn ili_the_lexer_reads_comments_explanations_and_signs_as_ili2c_does() {
        let tokens = |s: &str| lex(s).unwrap().tokens.len();
        // A line break right after `!!` belongs to the comment, which goes on to the end of the next line;
        // after `!!x`, `!! ` and `!!` CR LF the comment ends at the first break.
        assert_eq!(tokens("a !!\n b\n c"), 2);
        assert_eq!(tokens("a !!\r b\n c"), 2);
        for text in ["a !!x\n b\n c", "a !! \n b\n c", "a !!\r\n b\n c"] {
            assert_eq!(tokens(text), 3, "{text:?}");
        }
        assert_eq!(lex("a !!\n b\n c").unwrap().end, 3);
        // The explanations and the signs that touch their digits are kept apart from the tokens.
        let marks = lex("a // e //\n b -5 - 5 +7").unwrap().marks;
        assert_eq!(marks.explanations, [(1, 1)]);
        assert_eq!(marks.glued_signs, [2, 6]);
    }

    #[test]
    fn ili_a_lone_cr_ends_a_line() {
        // In blanks, after a comment, right after `!!`, and inside comments, explanations and strings.
        for (text, line) in [
            ("\r\r\ry", 4),
            ("\r\n\r\ny", 3),
            ("!!x\ry", 2),
            ("!!\rjunk\ry", 3),
            ("!!\r\ny", 2),
            ("/* \r */ // \r // \"\r\" y", 4),
            ("/* \r\n */ // \r\n // y", 3),
        ] {
            assert_eq!(lex(text).unwrap().tokens.last().unwrap().1, line, "{text:?}");
        }
        let text = "INTERLIS 2.3;\rMODEL M (en) AT \"u\" VERSION \"1\" =\r!!x\rDOMAIN E = ;\rEND M.\r";
        assert!(error(text).contains("line 4:"), "{}", error(text));
    }

    #[test]
    fn ili_format_of_a_structure_and_line_form_names_are_read_as_ili2c_does() {
        let file = |body: &str| format!("INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION \"1\" =\n{body}\nEND M.\n");
        for args in ["", "INHERITANCE", "\"a\""] {
            let text = file(&format!("STRUCTURE S = n : 0 .. 9; END S;\nDOMAIN D = FORMAT BASED ON S ({args});"));
            assert!(parse(text.as_bytes()).is_ok(), "{text}");
        }
        let line = |form: &str| parse(file(&format!("DOMAIN D = POLYLINE WITH ({form}) VERTEX C;")).as_bytes());
        assert!(line("L2").is_ok() && line("STRAIGHTS").is_ok());
        assert!(line("A.L2").is_err());
    }

    #[test]
    fn ili_explanations_are_comments_and_what_is_not_the_language_is_an_error() {
        let ok = model("TOPIC T = CLASS C = N : TEXT*10; END C; END T;").replace("VERSION \"1\"", "VERSION \"1\" // an explanation //");
        assert!(parse(ok.as_bytes()).is_ok());
        for text in [
            "INTERLIS 2.3;\nMODEL M AT \"u\" VERSION \"1\" =\n`\nEND M.",
            "INTERLIS 2.3;\nMODEL M AT \"u\" VERSION \"1\" =\n\u{f1}\nEND M.",
        ] {
            let e = error(text);
            assert!(e.contains("line 3") && e.contains("not part of the language"), "{e}");
        }
        // The header is checked: 2.3 only.
        assert!(error("INTERLIS 2.4;\nMODEL M AT \"u\" VERSION \"1\" = END M.").contains("only INTERLIS 2.3"));
        assert!(error("MODEL M AT \"u\" VERSION \"1\" = END M.").contains("expected `INTERLIS`"));
        assert!(error("INTERLIS 2.3;\nMODEL M AT \"u\" VERSION \"1\" = END N.").contains("expected `END M.`"));
    }

    #[test]
    fn ili_names_are_ascii_start_with_a_letter_and_have_at_most_256_characters() {
        assert!(parse(model("TOPIC T = CLASS C = N : TEXT; END C; END T;").as_bytes()).is_ok());
        for bad in ["_Initial", "\u{d1}and\u{fa}"] {
            let text = model(&format!("TOPIC T = CLASS C = {bad} : TEXT; END C; END T;"));
            assert!(parse(text.as_bytes()).is_err(), "{bad}");
        }
        let long = "a".repeat(257);
        assert!(error(&model(&format!("TOPIC T = CLASS {long} = END {long}; END T;"))).contains("longer than 256"));
        let ok = "a".repeat(256);
        assert!(parse(model(&format!("TOPIC T = CLASS {ok} = END {ok}; END T;")).as_bytes()).is_ok());
    }

    #[test]
    fn ili_a_file_that_is_not_utf8_is_read_as_latin_1_and_a_cut_model_is_an_error_with_its_line() {
        let mut text = model(SMALL).replace("TOPIC", "/* l\u{ed}mites */ TOPIC").into_bytes();
        let at = text.windows(2).position(|w| w == [0xc3, 0xad]).unwrap();
        text.splice(at..at + 2, [0xed]);
        assert!(parse(&text).is_ok(), "an accent in a comment, in Latin-1");
        let whole = model(SMALL);
        for cut in [whole.len() - 8, whole.find("CLASS").unwrap() + 12, whole.find("TOPIC").unwrap()] {
            assert!(parse(&whole.as_bytes()[..cut]).is_err(), "cut at {cut}");
        }
        assert!(error(&whole[..whole.len() - 8]).contains("line"), "{}", error(&whole[..whole.len() - 8]));
    }

    #[test]
    fn ili_an_enumeration_that_extends_another_is_a_text_column_and_reads_whole() {
        // The values are text in the file and are not checked against the model, so what
        // matters is that an extension, a refined leaf and a dotted element read and are text.
        assert_eq!(domain_kind("DOMAIN Base = (X, Y, a (a1, a2)); DOMAIN D EXTENDS Base = (Secuencial, a (a3), X (X1, X2));"), Kind::Text);
    }

    fn roles(body: &str) -> Vec<Role> {
        one(&format!("TOPIC T = CLASS A = END A; CLASS B = END B; ASSOCIATION {body} END X; END T;")).topics[0].associations[0]
            .roles
            .clone()
    }

    #[test]
    fn ili_a_star_cardinality_is_zero_to_many() {
        let r = roles("X = a -- {*} A; b -- {0..*} B; c -- {1..*} A; d -- {2} B; e -- {0..1} A; f -- {3..5} B;");
        assert_eq!(r.iter().map(|r| r.max).collect::<Vec<_>>(), [None, None, None, Some(2), Some(1), Some(5)]);
    }

    #[test]
    fn ili_a_role_without_cardinality_is_zero_to_many_and_a_composition_zero_to_one() {
        let r = roles("X = a -- A; b -<> B; c -<#> A; d -<#> {1} B;");
        assert_eq!(r.iter().map(|r| r.max).collect::<Vec<_>>(), [None, None, Some(1), Some(1)]);
    }

    #[test]
    fn ili_a_role_with_alternatives_or_restriction_keeps_every_class() {
        let r = roles("X = a -- A OR B; b -- ANYCLASS RESTRICTION (A; B); c (EXTENDED) -- B RESTRICTION (A) OR B;");
        assert_eq!(r[0].targets, ["A", "B"]);
        assert_eq!(r[1].targets, ["A", "B"]);
        assert_eq!(r[2].targets, ["A", "B"]);
    }

    #[test]
    fn ili_a_numeric_type_keeps_the_short_name_of_its_unit() {
        let m = one(
            "UNIT Me [mt] = (INTERLIS.m); TOPIC T = CLASS C = a : 0.0 .. 9.0 [INTERLIS.m]; b : 0 .. 9; c : 0 .. 9 CIRCULAR [mt]; END C; END T;",
        );
        let types: Vec<_> = m.topics[0].classes[0].attributes.iter().map(|a| a.ty.clone()).collect();
        let numeric = |integer, unit: Option<&str>| Type::Numeric { integer, unit: unit.map(String::from) };
        let want = [numeric(false, Some("m")), numeric(true, None), numeric(true, Some("mt"))];
        assert_eq!(types, want);
    }

    #[test]
    fn ili_the_last_display_name_of_an_annotation_wins() {
        let body: Vec<char> = " ili2db.dispName=Uno; a=1; ili2db.dispName=Dos".chars().collect();
        assert_eq!(metavalue(&body), Ok(Some("Dos".to_string())));
        let body: Vec<char> = "ili2db.dispName=\"\tBox \"".chars().collect();
        assert_eq!(metavalue(&body), Ok(Some("Box".to_string())), "the white space at its ends goes");
    }

    #[test]
    fn ili_the_syntax_is_the_one_of_ili2c_even_where_the_typing_does_not_look() {
        // Each case was given to ili2c 5.6.3 (the compiler of ili2gpkg): it refuses the first list in its
        // parser and does not refuse the second there.
        let text = |body: &str| format!("INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION \"1\" =\n{body}\nEND M.\n");
        for (what, body) in [
            ("palabra_reservada_nombre", "TOPIC T = CLASS UNIQUE = END UNIQUE; END T;"),
            ("xml_nombre", "TOPIC T = CLASS XML = END XML; END T;"),
            ("data_nombre", "TOPIC T = CLASS C = DATA : TEXT*5; END C; END T;"),
            ("dominio_alias", "DOMAIN A = TEXT; DOMAIN B = A;"),
            ("join_uno", "TOPIC T = CLASS A = END A; VIEW V JOIN OF A; = END V; END T;"),
            ("union_uno", "TOPIC T = CLASS A = END A; VIEW V UNION OF A; = END V; END T;"),
            (
                "base_con_puntoycoma",
                "TOPIC T = CLASS A = END A; CLASS B = END B; VIEW V JOIN OF a ~ A, b ~ B; BASE c EXTENDED BY x ~ A; = END V; END T;",
            ),
            ("restriccion_entre_atributos", "TOPIC T = CLASS C = a : 0 .. 9; MANDATORY CONSTRAINT a < 5; b : 0 .. 9; END C; END T;"),
            ("igual_simple", "TOPIC T = CLASS C = a : 0 .. 9; MANDATORY CONSTRAINT a = 5; END C; END T;"),
            ("rango_lnbase", "DOMAIN X = 0 .. LNBASE;"),
            ("rango_pi_negativo", "DOMAIN X = -PI .. PI;"),
            ("no_cardinality", "TOPIC T = CLASS C = NO CARDINALITY; END C; END T;"),
            ("continuous_solo", "TOPIC T = CLASS C = CONTINUOUS x : TEXT*5; END C; END T;"),
            ("texto_sobra", "TOPIC T = CLASS C = x : TEXT*5 5; END C; END T;"),
            ("oid_sin_dominio", "TOPIC T = CLASS C = OID AS ; END C; END T;"),
            ("forma_interlis_sola", "DOMAIN X = POLYLINE WITH (INTERLIS);"),
            ("set_vacio", "TOPIC T = CLASS C = x : 0 .. 9; SET CONSTRAINT ; END C; END T;"),
            ("unidad_sin_cierre", "UNIT U [u] = 1 [INTERLIS.m]"),
            ("existence_vacio", "TOPIC T = CLASS C = x : 0 .. 9; EXISTENCE CONSTRAINT x REQUIRED IN ; END C; END T;"),
            ("enum_abierto", "TOPIC T = CLASS C = x : (a, b; END C; END T;"),
            ("formato_sin_limites", "TOPIC T = CLASS C = x : FORMAT INTERLIS.XMLDate \"a\"; END C; END T;"),
        ] {
            assert!(parse(text(body).as_bytes()).is_err(), "{what} is refused");
        }
        for (what, body) in [
            (
                "asociacion_end_sin_nombre",
                "TOPIC T = CLASS A = END A; CLASS B = END B; ASSOCIATION R = a -- {0..1} A; b -- {0..*} B; END ; END T;",
            ),
            ("enum_final", "DOMAIN X = (FINAL);"),
            ("nombres_no_reservados", "TOPIC T = CLASS C = DATE : TEXT*5; CODE : TEXT*5; TID : TEXT*5; TABLE : TEXT*5; END C; END T;"),
            ("importa_interlis", "IMPORTS UNQUALIFIED INTERLIS;"),
            ("unidad", "UNIT U [u] = 1 [INTERLIS.m];"),
            ("restriccion", "TOPIC T = CLASS C = x : 0 .. 9; MANDATORY CONSTRAINT x == 5 AND NOT (x > 7); END C; END T;"),
            ("union_dos", "TOPIC T = CLASS A = END A; CLASS B = END B; VIEW V UNION OF A, B; = END V; END T;"),
            (
                "base_sin_puntoycoma",
                "TOPIC T = CLASS A = END A; CLASS B = END B; VIEW V JOIN OF a ~ A, b ~ B; BASE c EXTENDED BY x ~ A = END V; END T;",
            ),
            ("atributo_restriccion", "TOPIC T = CLASS C = x : ATTRIBUTE RESTRICTION (TEXT*5; 0 .. 9); END C; END T;"),
            (
                "atributo_de_ruta_o_de_nada",
                "TOPIC T = CLASS C = r : CLASS; a : ATTRIBUTE OF; b : ATTRIBUTE OF THIS->r; c : ATTRIBUTE OF THIS RESTRICTION (TEXT); END C; END T;",
            ),
            // Reserved words that name a definition of the predefined model, as in most published models.
            (
                "interlis_predefinidos",
                "TOPIC T = CLASS C = u : INTERLIS.URI; n : INTERLIS.NAME; b : INTERLIS.BOOLEAN; h : INTERLIS.HALIGNMENT; \
                 v : INTERLIS.VALIGNMENT; END C; CLASS S EXTENDS INTERLIS.SIGN = END S; END T;",
            ),
            // The range of a formatted domain alone, as in the `CoordSys` and `Time` models of the manual.
            (
                "rango_formateado",
                "STRUCTURE S = a : 0 .. 99; b : 0 .. 59; END S; DOMAIN F = FORMAT BASED ON S (a \":\" b); \
                 G EXTENDS F = \"1:00\" .. \"2:00\"; H EXTENDS F = MANDATORY \"1:00\" .. \"2:00\";",
            ),
        ] {
            assert!(parse(text(body).as_bytes()).is_ok(), "{what} is read");
        }
    }

    #[test]
    fn ili_models_that_use_every_kind_of_definition_are_not_refused() {
        // Two models written for the tests with units, functions, line forms, domains of every kind,
        // constraints of every form, views, graphics and signs: ili2c 5.6.3 accepts the first and refuses the
        // second only for its meaning (a view alias).
        for (name, text) in [("ancho.ili", include_str!("ili/models/ancho.ili")), ("ancho2.ili", include_str!("ili/models/ancho2.ili"))] {
            assert!(parse(text.as_bytes()).is_ok(), "{name}: {:?}", parse(text.as_bytes()).err());
        }
    }

    #[test]
    fn ili_no_is_followed_by_oid_as_in_ili2c() {
        // Checked against ili2gpkg 5.3.1: `NO CARDINALITY` is refused (`expecting "OID"`).
        let parses = |body: &str| {
            let text = format!(
                "INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION \"1\" =\nTOPIC T = CLASS A = END A; CLASS B = END B; {body} END T;\nEND M.\n"
            );
            parse(text.as_bytes()).is_ok()
        };
        assert!(parses("CLASS C = NO OID; END C;"));
        assert!(!parses("CLASS C = NO CARDINALITY; END C;"));
        assert!(parses("ASSOCIATION X = NO OID; a -- {0..*} A; b -- {0..1} B; END X;"));
        assert!(parses("ASSOCIATION X = a -- {0..*} A; b -- {0..1} B; CARDINALITY = {0..*}; END X;"));
        assert!(!parses("ASSOCIATION X = NO CARDINALITY; a -- {0..*} A; b -- {0..1} B; END X;"));
    }

    #[test]
    fn ili_the_prefix_of_an_attribute_is_continuous_subdivision_as_in_ili2c() {
        let parses = |body: &str| {
            let text = format!(
                "INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION \"1\" =\nTOPIC T = CLASS A = END A; CLASS B = END B; {body} END T;\nEND M.\n"
            );
            parse(text.as_bytes()).is_ok()
        };
        let assoc = |first: &str, last: &str| format!("ASSOCIATION X = {first}a -- {{0..*}} A; b -- {{0..1}} B; {last} END X;");
        // Each case was checked against ili2gpkg 5.3.1 (ili2c 5.6.3).
        assert!(parses("CLASS C = CONTINUOUS SUBDIVISION x : TEXT*5; END C;"));
        assert!(parses("CLASS C = SUBDIVISION x : TEXT*5; END C;"));
        assert!(parses("STRUCTURE E = CONTINUOUS SUBDIVISION x : TEXT*5; END E;"));
        assert!(!parses("CLASS C = CONTINUOUS x : TEXT*5; END C;"), "CONTINUOUS alone");
        assert!(!parses("CLASS C = SUBDIVISION SUBDIVISION x : TEXT*5; END C;"), "twice");
        assert!(!parses("CLASS C = CONTINUOUS CONTINUOUS SUBDIVISION x : TEXT*5; END C;"), "CONTINUOUS twice");
        // In an association the attributes follow the roles, and a role takes no prefix.
        assert!(parses(&assoc("", "CONTINUOUS SUBDIVISION n : TEXT*5;")));
        assert!(parses(&assoc("", "SUBDIVISION n : TEXT*5;")));
        assert!(!parses(&assoc("CONTINUOUS ", "")), "CONTINUOUS before a role");
        assert!(!parses(&assoc("SUBDIVISION ", "")), "SUBDIVISION before a role");
    }

    #[test]
    fn ili_an_annotation_that_ili2gpkg_cannot_parse_is_recorded_where_it_reads_it() {
        for bad in [
            "ili2db.dispName=\"Caja",
            "ili2db.dispName=\"Uno\"; ili2db.dispName=\"Dos",
            "flag; ili2db.dispName=Caja",
            "ili2db.dispName=Caja; flag",
            "ili2db.dispName=",
            "ili2db.dispName=Caja grande",
            "ili2db.dispName=ab\"c",
            "a b=1",
            "hola mundo",
            "ili2db.dispName=A=B",
            "ili2db.dispName=A,B",
            "a,b=1",
            "; ili2db.dispName=Caja",
            "ili2db.dispName=\"a\\qb\"",
            "ili2db.dispName=\"a\\u41b\"",
            "ili2db.dispName=\"A\"x=1",
        ] {
            let ili = format!(
                "INTERLIS 2.3;\nMODEL M (en) AT \"http://u\" VERSION \"1\" =\n TOPIC T =\n  CLASS C =\n!!@ {bad}\n   x : TEXT*5;\n  END C;\n END T;\nEND M.\n"
            );
            let err = parse(ili.as_bytes()).unwrap()[0].malformed.clone().unwrap_or_default();
            assert!(err.contains("failed to parse Metavalue"), "{bad}: {err}");
        }
        for fine in [
            "ili2db.dispName=A\u{a0}B",
            "ili2db.dispName=\"A=B,C\"",
            "ili2db.dispName=\"a\\u0041b\"",
            "ili2db.dispName=\"\"; otro=1",
            "ili2db.dispName=\"A\";",
            "a=1;; b=2",
            "ili2db.dispName = \"con espacios\" ",
            "",
        ] {
            let body: Vec<char> = fine.chars().collect();
            assert!(metavalue(&body).is_ok(), "{fine}");
        }
        // Before `END`, `DOMAIN`, `UNIT`, `OID`, `BASKET`, a symbol and at the end it is not read.
        let loose = "INTERLIS 2.3;\nMODEL M (en) AT \"http://u\" VERSION \"1\" =\n!!@ flag\n DOMAIN D = TEXT*3;\n!!@ flag\n UNIT Cm [cm] = 0.01 [INTERLIS.m];\n TOPIC T =\n!!@ flag\n  OID AS INTERLIS.UUIDOID;\n  CLASS C =\n   x : TEXT*5;\n!!@ flag\n  END C;\n END T;\nEND M.\n!!@ flag\n";
        assert_eq!(parse(loose.as_bytes()).unwrap()[0].malformed, None);
        // Not before a name after `CLASS`, which `ili2c` does not read.
        let after_keyword = "INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION \"1\" =\n TOPIC T =\n  CLASS\n!!@ flag\n  C = x : TEXT*5; END C;\n END T;\nEND M.\n";
        assert_eq!(parse(after_keyword.as_bytes()).unwrap()[0].malformed, None);
        let named = |lines: &str| {
            let ili = format!(
                "INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION \"1\" =\n TOPIC T =\n  CLASS C =\n{lines}   x : TEXT*5;\n  END C;\n END T;\nEND M.\n"
            );
            parse(ili.as_bytes()).unwrap()[0].topics[0].classes[0].attributes[0].display_name.clone()
        };
        assert_eq!(named("!!@ ili2db.dispName=Caja\n   CONTINUOUS SUBDIVISION\n").as_deref(), Some("Caja"));
        assert_eq!(named("!!@ ili2db.dispName=Caja\n   SUBDIVISION\n").as_deref(), Some("Caja"));
        assert_eq!(named("   SUBDIVISION\n!!@ ili2db.dispName=Caja\n"), None, "ili2c does not read it there");
        assert_eq!(named("   CONTINUOUS\n!!@ ili2db.dispName=Caja\n   SUBDIVISION\n"), None, "ili2c does not read it there");
        let after_continuous = "INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION \"1\" =\n TOPIC T =\n  CLASS C =\n   CONTINUOUS\n!!@ flag\n   SUBDIVISION x : TEXT*5;\n  END C;\n END T;\nEND M.\n";
        assert_eq!(parse(after_continuous.as_bytes()).unwrap()[0].malformed, None);
    }

    #[test]
    fn ili_an_annotation_is_read_at_the_first_token_of_each_definition() {
        let head = "INTERLIS 2.3;\n";
        let model = "MODEL M (en) AT \"u\" VERSION \"1\" =\n";
        let class = "  CLASS C =\n   x : TEXT*5;\n  END C;\n";
        // `@@` is where `!!@ nonsense` goes; the token after it is on the next line.
        let read = [
            "@@MODEL",
            " UNIT\n@@ Cm [cm] = 0.01 [INTERLIS.m];\nEND M.\n",
            " UNIT\n Cm [cm] = 0.01 [INTERLIS.m];\n@@ Dm [dm] = 0.1 [INTERLIS.m];\nEND M.\n",
            " PARAMETER\n@@ pp : TEXT*3;\nEND M.\n",
            " DOMAIN\n@@ D = TEXT*3;\nEND M.\n",
            " DOMAIN\n D = (a,\n@@ b);\nEND M.\n",
            "@@ FUNCTION Foo (a: TEXT) : TEXT;\nEND M.\n",
            "@@ STRUCTURE S =\n y : TEXT*5;\n END S;\nEND M.\n",
            " TOPIC T =\n  CLASS C =\n@@   x : TEXT*5;\n  END C;\n END T;\nEND M.\n",
            " TOPIC T =\n  CLASS C =\n   ATTRIBUTE\n@@   x : TEXT*5;\n  END C;\n END T;\nEND M.\n",
            " TOPIC T =\n  CLASS C =\n@@   CONTINUOUS SUBDIVISION x : TEXT*5;\n  END C;\n END T;\nEND M.\n",
            " TOPIC T =\n  CLASS C =\n@@   SUBDIVISION x : TEXT*5;\n  END C;\n END T;\nEND M.\n",
            " TOPIC T =\n  CLASS C =\n   PARAMETER\n@@   pr : TEXT*5;\n   pm : TEXT*5;\n  END C;\n END T;\nEND M.\n",
            " TOPIC T =\n  CLASS C =\n   PARAMETER\n   pr : TEXT*5;\n@@   pm : TEXT*5;\n  END C;\n END T;\nEND M.\n",
            " TOPIC T =\n  CLASS C =\n   x : TEXT*5;\n@@   MANDATORY CONSTRAINT x == \"a\";\n  END C;\n END T;\nEND M.\n",
            " TOPIC T =\n  CLASS C =\n   x : TEXT*5;\n  END C;\n CONSTRAINTS OF C =\n@@  MANDATORY CONSTRAINT x == \"a\";\n END;\n END T;\nEND M.\n",
            " TOPIC T =\n  CLASS C =\n   x : TEXT*5;\n  END C;\n CONSTRAINTS OF C =\n  MANDATORY CONSTRAINT x == \"a\";\n@@  MANDATORY CONSTRAINT x == \"b\";\n END;\n END T;\nEND M.\n",
            " TOPIC T =\n  CLASS C =\n   x : TEXT*5;\n  END C;\n  CLASS D =\n  END D;\n@@  ASSOCIATION =\n   r1 -- C;\n   r2 -- D;\n  END;\n END T;\nEND M.\n",
            " TOPIC T =\n  CLASS C =\n  END C;\n  CLASS D =\n  END D;\n  ASSOCIATION =\n@@   r1 -- C;\n   r2 -- D;\n  END;\n END T;\nEND M.\n",
        ];
        for body in read {
            let text = if body == "@@MODEL" { format!("{head}@@{model}END M.\n") } else { format!("{head}{model}{body}") };
            let line = text[..text.find("@@").unwrap()].matches('\n').count() + 2;
            let models = parse(text.replace("@@", "!!@ nonsense\n").as_bytes()).unwrap();
            assert_eq!(models[0].malformed, Some(format!("line {line}: failed to parse Metavalue")), "{body}");
            assert_eq!(parse(text.replace("@@", "").as_bytes()).unwrap()[0].malformed, None, "{body}");
        }
        // Not at these tokens, where the annotation is dropped without an error.
        let ignored = [
            format!(
                " TOPIC T =\n{class} CONSTRAINTS OF C =\n  MANDATORY CONSTRAINT INTERLIS.objectCount(ALL(ANYCLASS RESTRICTION (C;\n@@ D))) > 0;\n END;\n END T;\n"
            ),
            "@@ UNIT\n Cm [cm] = 0.01 [INTERLIS.m];\n".to_string(),
            " DOMAIN D = TEXT*3;\n@@ PARAMETER\n pp : TEXT*3;\n".to_string(),
            format!(" TOPIC\n@@ T =\n{class} END T;\n"),
            format!(" TOPIC T =\n@@ OID AS INTERLIS.UUIDOID;\n{class} END T;\n"),
            " TOPIC T =\n  CLASS\n@@ C =\n   x : TEXT*5;\n  END C;\n END T;\n".to_string(),
            " TOPIC T =\n  CLASS C =\n   x : TEXT*5;\n@@  END C;\n END T;\n".to_string(),
            " TOPIC T =\n  CLASS C =\n   CONTINUOUS\n@@   SUBDIVISION x : TEXT*5;\n  END C;\n END T;\n".to_string(),
            " TOPIC T =\n  CLASS C =\n   CONTINUOUS SUBDIVISION\n@@   x : TEXT*5;\n  END C;\n END T;\n".to_string(),
            " TOPIC T =\n  CLASS C =\n   SUBDIVISION\n@@   x : TEXT*5;\n  END C;\n END T;\n".to_string(),
            format!(" TOPIC T =\n{class} CONSTRAINTS\n@@ OF C =\n  MANDATORY CONSTRAINT x == \"a\";\n END;\n END T;\n"),
        ];
        for text in ignored {
            let marked = format!("{head}{model}{}END M.\n", text.replace("@@", "!!@ nonsense\n"));
            assert_eq!(parse(marked.as_bytes()).unwrap()[0].malformed, None, "{text}");
        }
    }

    #[test]
    fn ili_the_annotations_before_a_token_are_one_joined_with_a_semicolon() {
        let model = |lines: &str| {
            format!(
                "INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION \"1\" =\n TOPIC T =\n{lines}  CLASS C =\n   x : TEXT*5;\n  END C;\n END T;\nEND M.\n"
            )
        };
        let name = |lines: &str| {
            let lexed = lex(&model(lines)).unwrap();
            assert!(lexed.malformed.is_empty(), "{lines}");
            lexed.notes.iter().find_map(|n| if let Note::DisplayName(d) = &n.1 { Some(d.clone()) } else { None })
        };
        // Joined: `a=1;ili2db.dispName=A`, which is fine, and `"A;B"`, a quote that closes on the next line.
        assert_eq!(name("!!@ a=1\n!!@ ili2db.dispName=A\n").as_deref(), Some("A"));
        assert_eq!(name("!!@ ili2db.dispName=\"A \n!!@  B\"\n").as_deref(), Some("A;B"));
        assert_eq!(name("!!@ a=1;\n!!@ ;ili2db.dispName=A\n").as_deref(), Some("A"));
        // A later empty name clears the earlier one: there is none.
        assert_eq!(name("!!@ ili2db.dispName=A\n/** d */\n\n!!@ ili2db.dispName=\"\"\n"), None);
        // Each line is trimmed of the characters up to U+0020 and ends at a CR, alone or before the LF.
        assert_eq!(name("!!@ \x01ili2db.dispName=A\x1f\n").as_deref(), Some("A"));
        assert_eq!(name("!!@ ili2db.dispName=A\r!!@ b=1\r\n").as_deref(), Some("A"));
        assert!(lex(&model("!!@ a=b\r!!@ nonsense\n")).unwrap().malformed.len() == 1, "a lone CR ends the line");
        // Joined they are not pairs: `a=;1`, `;ili2db.dispName=A` and `ili2db.dispName=A;flag`.
        for lines in ["!!@ a=\n!!@ 1\n", "!!@\n!!@ ili2db.dispName=A\n", "!!@ ili2db.dispName=A\n!!@ flag\n"] {
            assert!(parse(model(lines).as_bytes()).unwrap()[0].malformed.is_some(), "{lines}");
        }
    }

    #[test]
    fn ili_a_mandatory_text_domain_is_text() {
        let m = one("DOMAIN X = MANDATORY TEXT*10; DOMAIN Y EXTENDS X = MANDATORY;");
        assert_eq!(m.domains[0].ty, Some(Type::String { max: Some(10), multiline: false }));
        assert_eq!(m.domains[1].ty, None, "the type of its base");
        assert_eq!(domain_kind("DOMAIN D = MANDATORY TEXT*10;"), Kind::Text);
        assert_eq!(domain_kind("DOMAIN B = 1 .. 9; DOMAIN D EXTENDS B = MANDATORY;"), Kind::Integer);
    }

    #[test]
    fn ili_final_in_an_enumeration_is_not_an_element() {
        for ok in ["(a, b : FINAL)", "(a (FINAL), b)", "(a (x, y : FINAL), b)", "(FINAL)"] {
            assert_eq!(domain_kind(&format!("DOMAIN D = {ok};")), Kind::Text, "{ok}");
        }
        assert!(error(&model("DOMAIN A = (a, OTHERS);")).contains("an enumeration element is a name"));
    }

    #[test]
    fn ili_numbers_with_scaling_are_one_token() {
        let tokens = |s: &str| lex(s).unwrap().tokens.into_iter().map(|t| t.0).collect::<Vec<_>>();
        assert_eq!(
            tokens("0.1e7 -0.123e-2 0.987E+10"),
            [Tok::Num("0.1e7".into()), Tok::Sym("-"), Tok::Num("0.123e-2".into()), Tok::Num("0.987E+10".into())]
        );
        assert_eq!(tokens("1..2"), [Tok::Num("1".into()), Tok::Sym(".."), Tok::Num("2".into())]);
        assert_eq!(domain_kind("DOMAIN D = 0 .. 0.1e3;"), Kind::Float, "written with scaling");
        assert_eq!(domain_kind("DOMAIN D = 0.1e1 .. 0.9e1;"), Kind::Float);
        assert_eq!(domain_kind("DOMAIN D = 0 .. 100;"), Kind::Integer);
    }

    // ili2c 5.6.3 takes `END ab;` and `END;` after an association without a name, and no other name.
    #[test]
    fn ili_an_association_without_a_name_is_closed_by_the_names_of_its_roles() {
        let text = |end: &str| format!("TOPIC T = CLASS C = END C; CLASS D = END D; ASSOCIATION = a -- C; b -- D; END{end}; END T;");
        for end in [" ab", ""] {
            assert_eq!(one(&text(end)).topics[0].associations[0].name, "ab");
        }
        assert!(parse(model(&text(" ba")).as_bytes()).is_err());
    }

    #[test]
    fn ili_constraints_with_enumeration_constants_are_skipped_whole() {
        let m = one("TOPIC T = CLASS C = A : (a, b); N : TEXT; MANDATORY CONSTRAINT A == #a OR A == #b; END C; END T;");
        assert_eq!(m.topics[0].classes[0].attributes.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["A", "N"]);
    }

    #[test]
    fn ili_uniqueness_constraints_of_every_form_are_skipped_whole() {
        let m = one(
            "TOPIC T = STRUCTURE S = Z : TEXT; END S; CLASS C = A : TEXT; B : BAG OF S; N : TEXT; UNIQUE A, B; UNIQUE WHERE A > 1 : A; \
             UNIQUE (LOCAL) B : Z; UNIQUE a->b; EXISTENCE CONSTRAINT A REQUIRED IN C : A OR C : B; SET CONSTRAINT WHERE A == 1 : A < 2; \
             CONSTRAINT <= 95 % A == 1; END C; END T;",
        );
        assert_eq!(m.topics[0].classes[1].attributes.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["A", "B", "N"]);
    }

    #[test]
    fn ili_oid_and_parameters_of_a_class_are_not_attributes() {
        let m = one("TOPIC T = CLASS C = OID AS INTERLIS.UUIDOID; A : TEXT; PARAMETER P : TEXT; Q : 1 .. 2; END C; \
             CLASS D = NO OID; B : TEXT; END D; END T;");
        assert_eq!(m.topics[0].classes[0].attributes.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["A"]);
        assert_eq!(m.topics[0].classes[1].attributes.len(), 1);
    }

    #[test]
    fn ili_a_numeric_type_is_whole_only_when_both_bounds_are() {
        assert_eq!(domain_kind("DOMAIN D = 0 .. 99.99;"), Kind::Float);
        assert_eq!(domain_kind("DOMAIN D = 0.00 .. 99;"), Kind::Float);
        assert_eq!(domain_kind("DOMAIN D = -5 .. 99;"), Kind::Integer);
        assert_eq!(domain_kind("DOMAIN D = 0 .. 99 CIRCULAR [m];"), Kind::Integer);
        assert_eq!(domain_kind("DOMAIN D = 0.0 .. 9.9 [INTERLIS.m] {RS};"), Kind::Float);
    }

    #[test]
    fn ili_numeric_alignments_enumval_and_pi_are_read_as_what_they_are() {
        assert_eq!(domain_kind("DOMAIN D = NUMERIC;"), Kind::Float);
        assert_eq!(domain_kind("DOMAIN D = HALIGNMENT;"), Kind::Text);
        assert_eq!(domain_kind("DOMAIN D = VALIGNMENT;"), Kind::Text);
        assert!(parse(model("FUNCTION F (E : ENUMVAL; T : ENUMTREEVAL) : TEXT;").as_bytes()).is_ok());
    }

    #[test]
    fn ili_nesting_is_bounded_with_an_error_that_names_the_line() {
        let deep = format!("{}a{}", "a(".repeat(10_000), ")".repeat(10_000));
        let e = error(&model(&format!("DOMAIN D = ({deep});")));
        assert!(e.contains("line 3") && e.contains("deeper than 32"), "{e}");
        assert!(parse(model(&format!("DOMAIN D = ({}a{});", "a(".repeat(30), ")".repeat(30))).as_bytes()).is_ok());
        let bag = model(&format!("TOPIC T = CLASS C = A : {}S; END C; END T;", "BAG OF ".repeat(10_000)));
        assert!(error(&bag).contains("a BAG or LIST holds a structure"));
        // Inheritance and domains that refer to themselves are errors, not loops.
        let c = catalog(
            "DOMAIN A EXTENDS B = MANDATORY; DOMAIN B EXTENDS A = MANDATORY; TOPIC T = CLASS C EXTENDS C = END C; CLASS D = X : A; END D; END T;",
        );
        assert!(c.chain(c.class("M.T.C").unwrap()).is_err());
        assert!(c.kind(Scope { model: &c.models[0], topic: c.models[0].topics.first() }, &Type::Named("A".into())).is_err());
    }

    #[test]
    fn ili_valid_models_are_not_refused() {
        let m = one("IMPORTS A, UNQUALIFIED B;\n\
             UNIT Meter [m] = 1 [INTERLIS.m]; Foot [ft] = 0.3048 [m];\n\
             FUNCTION F (X : TEXT) : TEXT;\n\
             LINE FORM Spiral : S;\n\
             PARAMETER Scale : 1 .. 9;\n\
             SIGN BASKET Signs ~ A.Topic OBJECTS OF Sign : s1, s2;\n\
             DOMAIN D = 1 .. 9;\n\
             TOPIC T =\n\
               BASKET OID AS INTERLIS.UUIDOID; OID AS INTERLIS.UUIDOID; DEPENDS ON A.U, V;\n\
               UNIT Inch [in] = 0.0254 [m];\n\
               CLASS K = N : TEXT; END K;\n\
               CLASS L = END L;\n\
               ASSOCIATION = k -- {0..1} K; l -- {0..*} L; END;\n\
               CONSTRAINTS OF K = MANDATORY CONSTRAINT N == \"a;b\"; END;\n\
               VIEW V PROJECTION OF K; = ALL OF K; N2 : TEXT; MANDATORY CONSTRAINT N == \"x\"; END V;\n\
               GRAPHIC G BASED ON V = Rule OF Sign : (x := 1); END G;\n\
             END T;");
        assert_eq!(m.topics[0].associations[0].name, "kl", "named by its roles (manual 2.7.1)");
        assert_eq!(m.topics[0].classes.len(), 2);
        let multiple = format!(
            "{}\nMODEL N AT \"u\" VERSION \"2\" = END N.\n",
            model("").trim_end().trim_end_matches("END M.").to_string() + "END M."
        );
        assert_eq!(parse(multiple.as_bytes()).unwrap().len(), 2, "several models in a file");
        assert!(error(&model("UNIT A [a] = 1")).contains("does not end"), "a unit that does not end");
    }

    #[test]
    fn ili_text_types_are_text() {
        let c = catalog(
            "TOPIC T = CLASS C = A : NAME; B : URI; C : MTEXT*100; D : TEXT; E : OID ANY; F : BLACKBOX XML; G : CLASS RESTRICTION (C); END C; END T;",
        );
        for a in ["A", "B", "C", "D", "E", "F", "G"] {
            assert_eq!(kind_of(&c, "T", "C", a), Kind::Text, "{a}");
        }
    }

    #[test]
    fn ili_types_follow_the_manual_and_not_the_names_or_annotations() {
        let c = catalog(
            "DOMAIN Pt = COORD 0.0 .. 9.0 [INTERLIS.m], 0.0 .. 9.0 [INTERLIS.m], ROTATION 2 -> 1;\n\
             DOMAIN Ln = DIRECTED POLYLINE WITH (ARCS, STRAIGHTS) VERTEX Pt WITHOUT OVERLAPS > 0.001;\n\
             DOMAIN Su = SURFACE WITH (STRAIGHTS) VERTEX Pt WITHOUT OVERLAPS > 0.001 LINE ATTRIBUTES La;\n\
             STRUCTURE La = Q : TEXT; END La;\n\
             !!@ ili2db.mapping=MultiSurface\n\
             STRUCTURE Mapped = N : TEXT; END Mapped;\n\
             STRUCTURE GM_Fake = N : TEXT; END GM_Fake;\n\
             STRUCTURE SurfaceValue = Value : MANDATORY Su; END SurfaceValue;\n\
             STRUCTURE MultiSurface = Geometry : LIST {1..*} OF SurfaceValue; END MultiSurface;\n\
             STRUCTURE Empty = END Empty;\n\
             STRUCTURE Mixed = Value : Su; Other : TEXT; END Mixed;\n\
             TOPIC T =\n\
               CLASS C = P : Pt; L : Ln; S : Su; M : MultiSurface; X : Mapped; Y : GM_Fake; Z : Empty; W : Mixed; B : BAG {0..*} OF Mapped; \
                         R : REFERENCE TO (EXTERNAL) C; Any : ANYSTRUCTURE; D : INTERLIS.XMLDate; END C;\n\
             END T;",
        );
        let kinds: Vec<_> = ["P", "L", "S", "M", "X", "Y", "Z", "W", "B", "R", "Any"].iter().map(|a| kind_of(&c, "T", "C", a)).collect();
        use Kind::{Geometry as G, Json as J, Text as T};
        assert_eq!(kinds, [G, G, G, G, J, J, J, J, J, T, J]);
        assert_eq!(kind_of(&c, "T", "C", "D"), Kind::Date);
    }

    #[test]
    fn ili_a_name_no_model_defines_is_unresolved_and_names_the_models_that_may_hold_it() {
        let c = catalog("IMPORTS Other, UNQUALIFIED More; TOPIC T = CLASS C = A : Missing; B : Other.Dom; E : Typo.Dom; END C; END T;");
        let m = &c.models[0];
        let at = Scope { model: m, topic: m.topics.first() };
        let unresolved = |name: &str| c.kind(at, &Type::Named(name.into())).unwrap_err();
        let shown = |name: &str| (unresolved(name).name.clone(), unresolved(name).missing().to_vec());
        assert_eq!(shown("Missing"), ("Missing".to_string(), vec!["More".to_string()]));
        assert_eq!(shown("Other.Dom"), ("Other.Dom".to_string(), vec!["Other".to_string()]));
        // No import brings it: an error.
        assert_eq!(shown("Typo.Dom"), ("Typo.Dom".to_string(), vec![]));
        assert!(matches!(unresolved("Typo.Dom").why, Why::Undefined { .. }));
        let plain = catalog(SMALL);
        assert!(
            matches!(plain.kind(scope(&plain), &Type::Named("Gone".into())).unwrap_err().why, Why::Undefined { missing } if missing.is_empty())
        );
    }

    #[test]
    fn ili_names_are_resolved_through_topics_models_and_unqualified_imports() {
        let files = vec![
            ("a.ili".to_string(), model("DOMAIN Num = 1 .. 9; TOPIC T = DOMAIN InTopic = 0.5 .. 9.5; END T;").replace("MODEL M", "MODEL A").replace("END M.", "END A.").into_bytes()),
            (
                "m.ili".to_string(),
                model("IMPORTS UNQUALIFIED A; TOPIC U = DOMAIN Own = TEXT; CLASS C = P : Num; Q : A.Num; R : A.T.InTopic; S : Own; O : U.Own; END C; END U; TOPIC V EXTENDS U = END V;")
                    .into_bytes(),
            ),
        ];
        let c = Catalog::from_files(&files).unwrap();
        let class = c.class("M.U.C").unwrap();
        let kinds: Vec<_> = c
            .attributes(class)
            .unwrap()
            .iter()
            .map(|r| c.kind(Scope { model: r.model, topic: r.topic }, &r.attribute.ty).unwrap())
            .collect();
        assert_eq!(kinds, [Kind::Integer, Kind::Integer, Kind::Float, Kind::Text, Kind::Text]);
        // A class of the topic a topic extends is also its class (manual 2.5.3).
        assert_eq!(c.class("M.V.C").unwrap().topic.unwrap().name, "U");
        assert!(c.class("M.U.Nope").is_none() && c.class("Nope.U.C").is_none() && c.class("U.C").is_none());
        assert_eq!(
            c.concrete_classes(&c.models[1], &c.models[1].topics[1]).iter().map(|c| c.class.name.as_str()).collect::<Vec<_>>(),
            ["C"]
        );
    }

    #[test]
    fn ili_a_class_extended_in_an_extending_topic_keeps_the_attributes_of_its_base() {
        let c = catalog(
            "TOPIC T = CLASS C = A : TEXT; B : 1 .. 9; END C; END T;\n\
             TOPIC U EXTENDS T = CLASS C (EXTENDED) = B (EXTENDED) : MANDATORY 1 .. 5; D : TEXT; END C; END U;",
        );
        let class = c.class("M.U.C").unwrap();
        assert_eq!(class.topic.unwrap().name, "U");
        let names: Vec<_> = c.attributes(class).unwrap().iter().map(|r| (r.attribute.name.clone(), r.attribute.mandatory)).collect();
        assert_eq!(names, [("A".to_string(), false), ("B".to_string(), true), ("D".to_string(), false)]);
    }

    fn embedded(body: &str, class: &str) -> Vec<String> {
        let c = catalog(&format!("TOPIC T = CLASS A = END A; CLASS B = END B; CLASS E EXTENDS B = END E; {body} END T;"));
        c.embedded_roles(c.class(&format!("M.T.{class}")).unwrap()).unwrap()
    }

    #[test]
    fn ili_associations_are_embedded_as_the_manual_says() {
        // One role admits several: the class of that role holds the reference, named by the other.
        assert_eq!(embedded("ASSOCIATION R = a -- {1} A; b -- {0..*} B; END R;", "B"), ["a"]);
        assert!(embedded("ASSOCIATION R = a -- {1} A; b -- {0..*} B; END R;", "A").is_empty());
        // The subclasses of that class hold it too.
        assert_eq!(embedded("ASSOCIATION R = a -- {1} A; b -- {0..*} B; END R;", "E"), ["a"]);
        // Both admit one: the second role's class holds the reference, named by the first.
        assert_eq!(embedded("ASSOCIATION R = a -- {0..1} A; b -- {0..1} B; END R;", "B"), ["a"]);
        // Both admit several, more than two roles, or identifiers of their own: a class of the objects.
        assert!(embedded("ASSOCIATION R = a -- {*} A; b -- {*} B; END R;", "B").is_empty());
        assert!(embedded("ASSOCIATION R = a -- A; b -- {0..1} B; c -- {0..1} A; END R;", "B").is_empty());
        assert!(embedded("ASSOCIATION R (OID) = a -- {1} A; b -- {0..*} B; END R;", "B").is_empty());
        assert!(embedded("ASSOCIATION R = OID AS INTERLIS.UUIDOID; a -- {1} A; b -- {0..*} B; END R;", "B").is_empty());
        // A composition is {0..1} at its whole.
        assert_eq!(embedded("ASSOCIATION R = a -<#> A; b -- B; END R;", "B"), ["a"]);
        // A target in another topic cannot hold it.
        let c = catalog(
            "TOPIC T = CLASS A = END A; END T; TOPIC U = CLASS B = END B; ASSOCIATION R = a -- {1} T.A; b -- {0..*} B; END R; END U;",
        );
        assert_eq!(c.embedded_roles(c.class("M.U.B").unwrap()).unwrap(), ["a"]);
        let c = catalog(
            "TOPIC T = CLASS A = END A; END T; TOPIC U = CLASS B = END B; ASSOCIATION R = a -- {1} B; b -- {0..*} T.A; END R; END U;",
        );
        assert!(c.embedded_roles(c.class("M.T.A").unwrap()).unwrap().is_empty());
    }

    #[test]
    fn ili_models_in_two_files_are_one_catalog_whatever_the_order() {
        let a = model(SMALL).into_bytes();
        let b = model("TOPIC T = CLASS C = N : 1 .. 9; END C; END T;").into_bytes();
        let ab = Catalog::from_files(&[("a.ili".into(), a.clone()), ("copy.ili".into(), a.clone())]).unwrap();
        assert_eq!(ab.models.len(), 1, "a copy of one file");
        let e = Catalog::from_files(&[("a.ili".into(), a), ("b.ili".into(), b)]).err().unwrap().to_string();
        assert!(e.contains("the model M is in both a.ili and b.ili"), "{e}");
        let e = Catalog::from_files(&[("bad.ili".into(), b"INTERLIS 2.3; MODEL".to_vec())]).err().unwrap().to_string();
        assert!(e.contains("bad.ili") && e.contains("line 1"), "{e}");
    }

    #[test]
    fn ili_the_same_model_is_judged_by_what_it_says_not_by_its_file() {
        let m = model(SMALL);
        let other = model("TOPIC T = CLASS C = N : 1 .. 9; END C; END T;");
        // A model with a comment and other layout is the same model; one more model in its file does not matter.
        let spaced = m.replace('\n', "\n\n  ").replace("MODEL M", "!! a comment\nMODEL M");
        let with_other = format!("{m}MODEL N (en) AT \"u\" VERSION \"1\" =\nEND N.\n");
        let c = Catalog::from_files(&[("a.ili".into(), with_other.into_bytes()), ("b.ili".into(), spaced.into_bytes())]).unwrap();
        assert_eq!(c.models.len(), 2);
        // Two different models of one name in one file are an error, not the first one winning.
        let twice = format!("{m}{}", other.replace("INTERLIS 2.3;", ""));
        let e = Catalog::from_files(&[("t.ili".into(), twice.into_bytes())]).err().unwrap().to_string();
        assert!(e.contains("the model M is twice in t.ili"), "{e}");
    }

    /// The models of the cadastral exchange: `LADMCOL_MODELS=<directory with the .ili files>`.
    #[test]
    #[ignore = "needs the models of the cadastral exchange"]
    fn ili_the_cadastral_models_are_read_whatever_the_order_of_the_files() {
        let dir = std::env::var("LADMCOL_MODELS").expect("set LADMCOL_MODELS");
        let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("ili")))
            .map(|p| (p.display().to_string(), std::fs::read(&p).unwrap()))
            .collect();
        files.sort();
        let describe = |c: &Catalog| {
            let mut out: Vec<String> = Vec::new();
            for m in &c.models {
                for t in &m.topics {
                    for class in c.concrete_classes(m, t) {
                        let attributes = c.attributes(class).unwrap();
                        let kinds: Vec<_> = attributes
                            .iter()
                            .map(|r| {
                                format!(
                                    "{}:{:?}",
                                    r.attribute.name,
                                    c.kind(Scope { model: r.model, topic: r.topic }, &r.attribute.ty).map_err(|e| e.name)
                                )
                            })
                            .collect();
                        out.push(format!("{}.{}.{} {}", m.name, t.name, class.class.name, kinds.join(",")));
                    }
                }
            }
            out.sort();
            out
        };
        let forward = Catalog::from_files(&files).unwrap();
        let mut reversed = files.clone();
        reversed.reverse();
        let backward = Catalog::from_files(&reversed).unwrap();
        assert_eq!(describe(&forward), describe(&backward));
        assert_eq!(forward.models.len(), 6, "six models in nine files");
        let unresolved: Vec<_> = describe(&forward).into_iter().filter(|l| l.contains("Err(")).collect();
        assert!(unresolved.is_empty(), "{unresolved:#?}");
        // The classes of the model of application.
        assert!(
            forward
                .class("Modelo_Aplicacion_Transferencia_Gestion_Catastral_LADMCOL_V2_0.Transferencia_Gestion_Catastral.TGC_Predio")
                .is_some()
        );
    }

    #[test]
    fn ili_domains_that_refer_to_themselves_are_an_error_and_not_a_crash() {
        for domains in ["DOMAIN A = A;", "DOMAIN A = B; DOMAIN B = A;"] {
            // INTERLIS has no domain that is another domain (ili2c refuses it), so the cycle is not read.
            let text = model(&format!("{domains} TOPIC T = CLASS C = a : A; END C; END T;"));
            assert!(parse(text.as_bytes()).is_err(), "{domains}");
        }
    }

    #[test]
    fn ili_an_oid_type_does_not_recurse() {
        let deep = "OID ".repeat(10_000);
        assert!(error(&model(&format!("TOPIC T = CLASS C = a : {deep}TEXT; END C; END T;"))).contains("does not hold another OID"));
        assert!(parse(model("TOPIC T = CLASS C = a : OID TEXT; b : OID ANY; END C; END T;").as_bytes()).is_ok());
    }

    #[test]
    fn ili_structures_that_hold_structures_are_visited_once() {
        // 2^28 paths if each is walked; one visit per structure with the memo.
        let mut body = String::new();
        for k in 0..28 {
            body.push_str(&format!("STRUCTURE S{k} = a : S{}; b : S{}; END S{k};\n", k + 1, k + 1));
        }
        body.push_str("STRUCTURE S28 = a : COORD 0.0 .. 1.0, 0.0 .. 1.0; END S28; TOPIC T = CLASS C = g : S0; END C; END T;");
        let c = catalog(&body);
        let started = std::time::Instant::now();
        assert_eq!(kind_of(&c, "T", "C", "g"), Kind::Geometry);
        assert!(started.elapsed().as_millis() < 500, "{:?}", started.elapsed());
    }

    #[test]
    fn ili_the_predefined_types_the_data_does_not_use_are_text_and_not_an_error() {
        let c = catalog("TOPIC T = CLASS C = a : INTERLIS.GregorianYear; b : INTERLIS.AXIS; c : INTERLIS.XMLDate; END C; END T;");
        // `GregorianYear = 1582 .. 2999` (manual 2.8.7).
        assert_eq!(kind_of(&c, "T", "C", "a"), Kind::Integer);
        assert_eq!(kind_of(&c, "T", "C", "b"), Kind::Text);
        assert_eq!(kind_of(&c, "T", "C", "c"), Kind::Date);
    }

    #[test]
    fn ili_the_predefined_model_is_used_unqualified_extended_and_formatted() {
        // 2.5.1: `IMPORTS UNQUALIFIED INTERLIS` makes its names unqualified; 2.8.7: XMLDate is not FINAL; 2.8.6: a formatted domain with limits.
        let c = catalog(
            "IMPORTS UNQUALIFIED INTERLIS; DOMAIN D EXTENDS INTERLIS.XMLDate = MANDATORY; \
             TOPIC T = CLASS C = a : GregorianYear; b : XMLDate; c : D; d : FORMAT INTERLIS.XMLDate \"1900-01-01\" .. \"2100-12-31\"; \
             e : FORMAT INTERLIS.XMLDateTime \"1900-01-01T00:00:00.000\" .. \"2100-12-31T23:59:59.999\"; END C; END T;",
        );
        for (name, kind) in [("a", Kind::Integer), ("b", Kind::Date), ("c", Kind::Date), ("d", Kind::Date), ("e", Kind::DateTime)] {
            assert_eq!(kind_of(&c, "T", "C", name), kind, "{name}");
        }
    }

    #[test]
    fn ili_an_extended_association_has_the_roles_and_attributes_it_extends() {
        // 2.7.1: an extension writes only what it changes; a role written again keeps the cardinality it does not state (2.7.3).
        let c = catalog(
            "TOPIC T = CLASS K = END K; CLASS L = END L; ASSOCIATION A = k -- {0..*} K; l -- {1} L; n : 0 .. 9; END A; \
             ASSOCIATION B EXTENDS A = k (EXTENDED) -- K; m : TEXT*5; END B; END T;",
        );
        let (model, topic, association) = c.association("M.T.B").unwrap();
        let parts = c.association_parts(model, topic, association).unwrap();
        let roles: Vec<_> = parts.roles.iter().map(|(_, r)| (r.name.as_str(), r.max)).collect();
        assert_eq!(roles, [("k", None), ("l", Some(1))]);
        let attributes: Vec<_> = parts.attributes.iter().map(|r| r.attribute.name.as_str()).collect();
        assert_eq!(attributes, ["n", "m"]);
    }

    #[test]
    fn ili_what_the_manual_forbids_in_a_name_or_an_extension_is_an_error() {
        let class = |attributes: &str| format!("TOPIC T = CLASS A = x : TEXT*5; END A; CLASS B EXTENDS A = {attributes} END B; END T;");
        let attributes = |text: &str| {
            let c = catalog(text);
            let class = c.class("M.T.B").unwrap();
            c.attributes(class).err().map(|e| e.to_string())
        };
        // 2.6.1: an extension of an inherited attribute says EXTENDED; 2.5.4: a name is defined once; MANDATORY alone extends.
        assert!(attributes(&class("x : 1 .. 9;")).unwrap().contains("(EXTENDED)"));
        assert!(attributes(&class("x (EXTENDED) : 1 .. 9;")).is_none());
        assert!(attributes(&class("y : TEXT*5; y : TEXT*5;")).unwrap().contains("twice"));
        assert!(attributes(&class("y : MANDATORY;")).unwrap().contains("MANDATORY alone"));
        assert!(attributes(&class("x (EXTENDED) : MANDATORY;")).is_none());
        // 2.5.3: EXTENDED and EXTENDS exclude one another; 2.2.5: a property that is not one of the construct's is an error.
        assert!(error("INTERLIS 2.3; MODEL M AT \"u\" VERSION \"1\" = TOPIC T = CLASS A = END A; CLASS B (EXTENDED) EXTENDS A = END B; END T; END M.").contains("exclude"));
        let e = error("INTERLIS 2.3; MODEL M AT \"u\" VERSION \"1\" = TOPIC T = CLASS A (ABSTRAKT) = END A; END T; END M.");
        assert!(e.contains("not admitted here") && !e.contains("ABSTRAKT"), "{e}");
        assert!(error("INTERLIS 2.3; MODEL M AT \"u\" VERSION \"1\" = TOPIC T (EXTENDED) = END T; END M.").contains("not admitted here"));
        // 2.8: `MANDATORY` alone is only for an extension of a domain.
        assert!(error("INTERLIS 2.3; MODEL M AT \"u\" VERSION \"1\" = DOMAIN D = MANDATORY; END M.").contains("MANDATORY"));
        // 2.5.4: a class of the topic with the name of one it inherits says EXTENDED, which needs a class to extend.
        let topics = |second: &str| {
            let c = catalog(&format!("TOPIC T = CLASS C = END C; END T; TOPIC U EXTENDS T = {second} END U;"));
            c.chain(c.class("M.U.C").unwrap()).err().map(|e| e.to_string())
        };
        assert!(topics("CLASS C = END C;").unwrap().contains("(EXTENDED)"));
        assert!(topics("CLASS C (EXTENDED) = END C;").is_none());
        let c = catalog("TOPIC T = CLASS A = END A; END T; TOPIC U EXTENDS T = CLASS C (EXTENDED) = END C; END U;");
        assert!(c.chain(c.class("M.U.C").unwrap()).err().unwrap().to_string().contains("no topic"));
    }

    #[test]
    fn ili_what_a_model_that_was_not_given_may_define_is_not_refused_and_the_basic_association_decides_the_embedding() {
        // A class (EXTENDED) whose base topic is in a model that was not given: what it extends is unknown (manual 2.5.3, 2.6.1).
        let c = catalog("TOPIC U EXTENDS Other.T = CLASS C (EXTENDED) = x : MANDATORY; END C; END U;");
        let class = c.class("M.U.C").unwrap();
        assert!(c.chain(class).is_ok() && c.attributes(class).is_ok());
        let c = catalog("TOPIC T2 EXTENDS Other.T = END T2; TOPIC T3 EXTENDS T2 = CLASS C (EXTENDED) = x : MANDATORY; END C; END T3;");
        assert!(c.attributes(c.class("M.T3.C").unwrap()).is_ok());
        // An association (EXTENDED) in a topic that extends the topic of the basic one: `MANDATORY` alone extends the basic attribute.
        let c = catalog(
            "TOPIC T = CLASS P = END P; CLASS A = END A; ASSOCIATION L = x -- {0..1} P; y -- {*} A; n : 0 .. 9; END L; END T; \
             TOPIC U EXTENDS T = ASSOCIATION L (EXTENDED) = n (EXTENDED) : MANDATORY; END L; END U;",
        );
        let (model, topic, association) = c.association("M.U.L").unwrap();
        let parts = c.association_parts(model, topic, association).unwrap();
        assert_eq!(parts.roles.len(), 2);
        assert!(parts.attributes[0].mandatory);
        // 3.3.9: the (basic) roles decide; an extension that narrows `y` to one does not make a reference of `x`'s class.
        let c = catalog(
            "TOPIC T = CLASS P = END P; CLASS A = END A; CLASS A1 EXTENDS A = END A1; \
             ASSOCIATION L = x -- {*} P; y -- {*} A; END L; ASSOCIATION L2 EXTENDS L = y (EXTENDED) -- {0..1} A1; END L2; END T;",
        );
        assert!(c.embedded_roles(c.class("M.T.P").unwrap()).unwrap().is_empty());
        // The predefined model has the names it has: one it does not is an error, and a model not given is still reported.
        let c = catalog("IMPORTS UNQUALIFIED INTERLIS; TOPIC T = CLASS C = a : GregorianYear; b : Txet; END C; END T;");
        let class = c.class("M.T.C").unwrap();
        let attributes = c.attributes(class).unwrap();
        let kind = |n: &str| {
            let r = attributes.iter().find(|r| r.attribute.name == n).unwrap();
            c.kind(Scope { model: r.model, topic: r.topic }, &r.attribute.ty)
        };
        assert_eq!(kind("a").unwrap(), Kind::Integer);
        assert!(kind("b").is_err());
        let c = catalog("IMPORTS UNQUALIFIED INTERLIS, UNQUALIFIED Other; TOPIC T = CLASS C = a : OtherDomain; END C; END T;");
        let r = &c.attributes(c.class("M.T.C").unwrap()).unwrap()[0];
        assert_eq!(c.kind(Scope { model: r.model, topic: r.topic }, &r.attribute.ty).unwrap_err().missing(), ["Other"]);
        // An attribute written twice is found even after an `(EXTENDED)` one.
        let c = catalog(
            "TOPIC T = CLASS A = x : TEXT*5; END A; CLASS B EXTENDS A = x (EXTENDED) : TEXT*9; x (EXTENDED) : TEXT*9; END B; END T;",
        );
        assert!(c.attributes(c.class("M.T.B").unwrap()).err().unwrap().to_string().contains("twice"));
    }

    #[test]
    fn ili_a_long_chain_of_base_classes_is_said_to_be_long_and_not_to_extend_itself() {
        let mut body = String::from("TOPIC T = CLASS C0 = END C0;");
        for k in 1..40 {
            body.push_str(&format!(" CLASS C{k} EXTENDS C{} = END C{k};", k - 1));
        }
        body.push_str(" END T;");
        let c = catalog(&body);
        let e = c.chain(c.class("M.T.C39").unwrap()).err().unwrap().to_string();
        assert!(e.contains("more than 32 base classes"), "{e}");
        assert!(c.chain(c.class("M.T.C20").unwrap()).is_ok());
    }

    #[test]
    fn ili_a_directory_without_models_or_a_path_that_is_not_there_is_an_error_that_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let e = Catalog::load(&[dir.path().display().to_string()]).err().unwrap().to_string();
        assert!(e.contains("no .ili files"), "{e}");
        let missing = dir.path().join("nothing.ili").display().to_string();
        assert!(Catalog::load(std::slice::from_ref(&missing)).err().unwrap().to_string().contains(&missing));
    }
}
