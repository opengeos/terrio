// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! The syntax of an INTERLIS 2.3 model file, checked on the tokens of the lexer.
//!
//! Written from the reference manual (edition 2006-04-13, chapter 2) and from the observed behaviour of
//! the compiler `ili2c` 5.6.3 (what it accepts and refuses, found by giving it models); no code is
//! translated. The typing reads only what describes data, and skips the rest by its end; this reads
//! everything again, so that a model that the compiler refuses is refused here too. It reads the syntax, and
//! which properties each construct admits; whether a name is defined is not asked.
//!
//! The lexer keeps out of the tokens what the parser must not walk, and says it in [`Marks`]: the
//! explanations `// ... //`, which the grammar requires in one place and allows in two and refuses
//! anywhere else, and the signs that touch their digits, because `-5` is a number and `- 5` is not.
//! The checker puts both back into the tokens it reads.

use super::{Marks, Res, Tok, reserved};

/// The deepest nesting of expressions, enumerations and types read: a file must not exhaust the stack.
const MAX_DEPTH: usize = 100;

/// The properties of a topic, a domain and a graphic.
const ABSTRACT_FINAL: &[&str] = &["ABSTRACT", "FINAL"];
/// The properties of a class, a structure, a parameter and a drawing rule.
const INHERITANCE: &[&str] = &["ABSTRACT", "EXTENDED", "FINAL"];
/// The properties of an attribute and a view.
const COMPUTED: &[&str] = &["ABSTRACT", "EXTENDED", "FINAL", "TRANSIENT"];
/// The reserved words that are elements of a path.
const PATH_WORDS: [&str; 5] = ["THIS", "THISAREA", "THATAREA", "PARENT", "AGGREGATES"];

/// What the checker reads: a token of the lexer, an explanation, or a number with its sign.
#[derive(Clone, Copy)]
enum T<'a> {
    Id(&'a str),
    Num {
        text: &'a str,
        signed: bool,
    },
    Str,
    Sym(&'a str),
    /// An explanation, `// ... //`.
    Expl,
}

/// Checks the tokens of a whole file, `end` being the line where it ends.
pub(super) fn check(tokens: &[(Tok, u32)], marks: &Marks, end: u32) -> Res<()> {
    let mut read = Vec::with_capacity(tokens.len() + marks.explanations.len());
    let mut explanations = marks.explanations.iter().peekable();
    let mut k = 0;
    loop {
        while let Some(&(_, line)) = explanations.next_if(|e| e.0 == k) {
            read.push((T::Expl, line));
        }
        let Some(&(ref tok, line)) = tokens.get(k) else { break };
        let t = match tok {
            Tok::Id(s) => T::Id(s),
            Tok::Str(_) => T::Str,
            Tok::Num(s) => T::Num { text: s, signed: false },
            Tok::Sym(sign @ ("+" | "-")) if marks.glued_signs.binary_search(&k).is_ok() => match tokens.get(k + 1) {
                Some((Tok::Num(s), _)) => {
                    k += 1;
                    T::Num { text: s, signed: true }
                }
                _ => T::Sym(sign),
            },
            Tok::Sym(s) => T::Sym(s),
        };
        read.push((t, line));
        k += 1;
    }
    Checker { t: &read, end, i: 0, ctx: Ctx::Model, depth: 0 }.file()
}

/// Where a name may be read: it decides what `ATTRIBUTE OF` takes after it.
#[derive(Clone, Copy, PartialEq)]
enum Ctx {
    /// A model or a topic.
    Model,
    /// The arguments of a `FUNCTION`.
    Function,
    /// The body of a class, structure, association or view.
    Body,
}

struct Checker<'a> {
    t: &'a [(T<'a>, u32)],
    end: u32,
    i: usize,
    ctx: Ctx,
    depth: usize,
}

/// Whether a number is one the compiler reads as a single token: scaling (`E`) only after `0.` and the
/// digits of a fraction that start with 1-9 or are all 0 (`0.1e3`, `0.0e1`); `1e3`, `1.5e3`, `0.05e1`
/// and `00.1e3` are a number and a name.
fn number_ok(s: &str) -> bool {
    let Some(p) = s.find(['e', 'E']) else { return true };
    let Some(fraction) = s[..p].strip_prefix("0.") else { return false };
    let exponent = s[p + 1..].strip_prefix(['+', '-']).unwrap_or(&s[p + 1..]);
    let leading = fraction.starts_with(|d: char| ('1'..='9').contains(&d)) || fraction.chars().all(|d| d == '0');
    leading && !fraction.is_empty() && !exponent.is_empty()
}

impl<'a> Checker<'a> {
    // ---- basic access -----------------------------------------------------------------------
    fn tok_at(&self, k: usize) -> Option<T<'a>> {
        self.t.get(self.i + k).map(|t| t.0)
    }
    fn cur(&self) -> Option<T<'a>> {
        self.tok_at(0)
    }
    fn at_end(&self) -> bool {
        self.i >= self.t.len()
    }
    fn line(&self) -> u32 {
        self.t.get(self.i).map_or(self.end, |t| t.1)
    }
    fn id_at(&self, k: usize) -> Option<&'a str> {
        match self.tok_at(k) {
            Some(T::Id(s)) => Some(s),
            _ => None,
        }
    }
    fn kw_at(&self, k: usize, s: &str) -> bool {
        self.id_at(k) == Some(s)
    }
    fn kw(&self, s: &str) -> bool {
        self.kw_at(0, s)
    }
    fn sym_at(&self, k: usize, s: &str) -> bool {
        matches!(self.tok_at(k), Some(T::Sym(x)) if x == s)
    }
    fn sym(&self, s: &str) -> bool {
        self.sym_at(0, s)
    }
    fn is_name_at(&self, k: usize) -> bool {
        self.id_at(k).is_some_and(|s| !reserved(s))
    }
    fn is_name(&self) -> bool {
        self.is_name_at(0)
    }
    fn is_str(&self) -> bool {
        matches!(self.cur(), Some(T::Str))
    }
    /// A number the compiler reads as one token, with its sign if it touches the digits.
    fn is_num(&self) -> bool {
        matches!(self.cur(), Some(T::Num { text, .. }) if number_ok(text))
    }
    fn eat_expl(&mut self) -> bool {
        let found = matches!(self.cur(), Some(T::Expl));
        if found {
            self.bump();
        }
        found
    }
    fn bump(&mut self) {
        if !self.at_end() {
            self.i += 1;
        }
    }
    /// An error that says the line and what was expected; the token found is not echoed.
    fn err<T>(&self, what: &str) -> Res<T> {
        let at = if self.at_end() { " (at the end of the file)" } else { "" };
        Err(format!("line {}: expecting {what}{at}", self.line()))
    }
    fn eat_kw(&mut self, s: &str) -> bool {
        let found = self.kw(s);
        if found {
            self.bump();
        }
        found
    }
    fn eat_sym(&mut self, s: &str) -> bool {
        let found = self.sym(s);
        if found {
            self.bump();
        }
        found
    }
    fn want_kw(&mut self, s: &str) -> Res<()> {
        if self.eat_kw(s) { Ok(()) } else { self.err(&format!("`{s}`")) }
    }
    fn want_sym(&mut self, s: &str) -> Res<()> {
        if self.eat_sym(s) { Ok(()) } else { self.err(&format!("`{s}`")) }
    }
    fn name(&mut self) -> Res<()> {
        if self.is_name() {
            self.bump();
            Ok(())
        } else {
            self.err("a name")
        }
    }
    /// An unsigned whole number.
    fn pos_number(&mut self) -> Res<()> {
        if matches!(self.cur(), Some(T::Num { text, signed: false }) if text.bytes().all(|b| b.is_ascii_digit())) {
            self.bump();
            Ok(())
        } else {
            self.err("an unsigned integer")
        }
    }
    /// A number, with its sign if it has one.
    fn dec(&mut self) -> Res<()> {
        if self.is_num() {
            self.bump();
            Ok(())
        } else {
            self.err("a number")
        }
    }
    fn string(&mut self) -> Res<()> {
        if self.is_str() {
            self.bump();
            Ok(())
        } else {
            self.err("a string")
        }
    }
    /// Runs `read` one level deeper, and refuses a nesting beyond [`MAX_DEPTH`].
    fn nested(&mut self, read: impl FnOnce(&mut Self) -> Res<()>) -> Res<()> {
        if self.depth >= MAX_DEPTH {
            return Err(format!("line {}: nests deeper than {MAX_DEPTH} levels", self.line()));
        }
        self.depth += 1;
        let done = read(self);
        self.depth -= 1;
        done
    }

    // ---- references -------------------------------------------------------------------------
    /// A dotted reference: `[INTERLIS | Name | METAOBJECT | REFSYSTEM | SIGN] { . Name }`. After
    /// `INTERLIS.` the compiler also takes `URI NAME HALIGNMENT VALIGNMENT BOOLEAN SIGN METAOBJECT
    /// REFSYSTEM`; `METAOBJECT`, `REFSYSTEM` and `SIGN` alone are references, but not before a `.`.
    fn reference(&mut self) -> Res<()> {
        if self.kw("INTERLIS") {
            self.bump();
            self.want_sym(".")?;
            let predefined = ["URI", "NAME", "HALIGNMENT", "VALIGNMENT", "BOOLEAN", "SIGN", "METAOBJECT", "REFSYSTEM"];
            if predefined.iter().any(|x| self.kw(x)) {
                self.bump();
            } else {
                self.name()?;
            }
        } else if self.kw("METAOBJECT") || self.kw("REFSYSTEM") || self.kw("SIGN") {
            if self.sym_at(1, ".") {
                return self.err("a name");
            }
            self.bump();
        } else {
            self.name()?;
        }
        while self.eat_sym(".") {
            self.name()?;
        }
        Ok(())
    }
    /// Whether the current token starts a reference.
    fn ref_start(&self) -> bool {
        self.is_name() || self.kw("INTERLIS") || self.kw("METAOBJECT") || self.kw("REFSYSTEM") || self.kw("SIGN")
    }

    /// `( word { , word } )`, of the words the construct admits: `ili2c` refuses any other ("This construct
    /// can't be declared as X"), which was observed for each construct with each of the eight words.
    fn props(&mut self, admitted: &[&str]) -> Res<()> {
        if !self.eat_sym("(") {
            return Ok(());
        }
        loop {
            if self.id_at(0).is_some_and(|s| admitted.contains(&s)) {
                self.bump();
            } else {
                return self.err(&format!("one of {}", admitted.join(", ")));
            }
            if !self.eat_sym(",") {
                break;
            }
        }
        self.want_sym(")")
    }

    // ---- models -----------------------------------------------------------------------------
    fn file(&mut self) -> Res<()> {
        self.want_kw("INTERLIS")?;
        if !matches!(self.cur(), Some(T::Num { text, signed: false }) if text == "2.3") {
            return self.err("the language version 2.3");
        }
        self.bump();
        self.want_sym(";")?;
        while self.kw("CONTRACTED") || self.kw("TYPE") || self.kw("REFSYSTEM") || self.kw("SYMBOLOGY") || self.kw("MODEL") {
            self.model()?;
        }
        if self.at_end() { Ok(()) } else { self.err("the end of the file") }
    }

    fn model(&mut self) -> Res<()> {
        self.eat_kw("CONTRACTED");
        if self.kw("TYPE") || self.kw("REFSYSTEM") || self.kw("SYMBOLOGY") {
            self.bump();
        }
        self.want_kw("MODEL")?;
        let name = self.id_at(0).unwrap_or("");
        self.name()?;
        if self.eat_sym("(") {
            self.name()?;
            self.want_sym(")")?;
        }
        self.want_kw("AT")?;
        self.string()?;
        self.want_kw("VERSION")?;
        self.string()?;
        self.eat_expl();
        if self.eat_kw("TRANSLATION") {
            self.want_kw("OF")?;
            self.name()?;
            self.want_sym("[")?;
            self.string()?;
            self.want_sym("]")?;
        }
        self.want_sym("=")?;
        while self.eat_kw("IMPORTS") {
            loop {
                self.eat_kw("UNQUALIFIED");
                self.import_name()?;
                if !self.eat_sym(",") {
                    break;
                }
            }
            self.want_sym(";")?;
        }
        loop {
            if self.kw("SIGN") || self.kw("REFSYSTEM") {
                self.basket_def()?;
            } else if self.kw("UNIT") {
                self.unit_def()?;
            } else if self.kw("FUNCTION") {
                self.function_def()?;
            } else if self.kw("LINE") {
                self.lineform_def()?;
            } else if self.kw("DOMAIN") {
                self.domain_def()?;
            } else if self.kw("PARAMETER") {
                self.runtime_param_def()?;
            } else if self.kw("CLASS") || self.kw("STRUCTURE") {
                self.class_def()?;
            } else if self.kw("TOPIC") || (self.kw("VIEW") && self.kw_at(1, "TOPIC")) {
                self.topic_def()?;
            } else {
                break;
            }
        }
        self.want_kw("END")?;
        self.end_name(name)?;
        self.want_sym(".")
    }

    /// `END name`: the name is the one that opened the block.
    fn end_name(&mut self, expected: &str) -> Res<()> {
        if self.is_name() {
            if self.id_at(0) != Some(expected) {
                return self.err(&format!("`END {expected}`"));
            }
            self.bump();
            Ok(())
        } else {
            self.err("a name")
        }
    }

    /// The compiler takes as the name of an import every word but these five.
    fn import_name(&mut self) -> Res<()> {
        if self.id_at(0).is_some_and(|s| !["IMPORTS", "MODEL", "OF", "TRANSLATION", "UNQUALIFIED"].contains(&s)) {
            self.bump();
            Ok(())
        } else {
            self.err("a model name")
        }
    }

    // ---- topics -----------------------------------------------------------------------------
    fn topic_def(&mut self) -> Res<()> {
        self.eat_kw("VIEW");
        self.want_kw("TOPIC")?;
        let name = self.id_at(0).unwrap_or("");
        self.name()?;
        self.props(ABSTRACT_FINAL)?;
        if self.eat_kw("EXTENDS") {
            self.reference()?;
        }
        self.want_sym("=")?;
        if self.eat_kw("BASKET") {
            self.want_kw("OID")?;
            self.want_kw("AS")?;
            self.reference()?;
            self.want_sym(";")?;
        }
        if self.eat_kw("OID") {
            self.want_kw("AS")?;
            self.reference()?;
            self.want_sym(";")?;
        }
        while self.eat_kw("DEPENDS") {
            self.want_kw("ON")?;
            loop {
                self.reference()?;
                if !self.eat_sym(",") {
                    break;
                }
            }
            self.want_sym(";")?;
        }
        loop {
            if self.kw("SIGN") || self.kw("REFSYSTEM") {
                self.basket_def()?;
            } else if self.kw("UNIT") {
                self.unit_def()?;
            } else if self.kw("FUNCTION") {
                self.function_def()?;
            } else if self.kw("DOMAIN") {
                self.domain_def()?;
            } else if self.kw("CLASS") || self.kw("STRUCTURE") {
                self.class_def()?;
            } else if self.kw("ASSOCIATION") {
                self.association_def()?;
            } else if self.kw("CONSTRAINTS") {
                self.constraints_def()?;
            } else if self.kw("VIEW") {
                self.view_def()?;
            } else if self.kw("GRAPHIC") {
                self.graphic_def()?;
            } else {
                break;
            }
        }
        self.want_kw("END")?;
        self.end_name(name)?;
        self.want_sym(";")
    }

    // ---- meta data baskets ------------------------------------------------------------------
    fn basket_def(&mut self) -> Res<()> {
        self.bump(); // SIGN | REFSYSTEM
        self.want_kw("BASKET")?;
        self.name()?;
        self.props(&["FINAL"])?;
        if self.eat_kw("EXTENDS") {
            self.reference()?;
        }
        self.want_sym("~")?;
        self.reference()?;
        while self.eat_kw("OBJECTS") {
            self.want_kw("OF")?;
            self.name()?;
            self.want_sym(":")?;
            loop {
                self.name()?;
                if !self.eat_sym(",") {
                    break;
                }
            }
        }
        self.want_sym(";")
    }

    // ---- units ------------------------------------------------------------------------------
    fn unit_def(&mut self) -> Res<()> {
        self.bump(); // UNIT
        while self.is_name() {
            self.bump();
            if self.eat_sym("(") {
                self.want_kw("ABSTRACT")?;
                self.want_sym(")")?;
            } else if self.eat_sym("[") {
                self.name()?;
                self.want_sym("]")?;
            }
            if self.eat_kw("EXTENDS") {
                self.reference()?;
            }
            if self.eat_sym("=") {
                if self.eat_sym("(") {
                    // A composed unit.
                    self.reference()?;
                    while self.eat_sym("*") || self.eat_sym("/") {
                        self.reference()?;
                    }
                    self.want_sym(")")?;
                } else {
                    if self.eat_kw("FUNCTION") {
                        if !self.eat_expl() {
                            return self.err("an explanation");
                        }
                    } else if !self.sym("[") {
                        // The factor is optional: `ili2c` takes `= [u]`, though the manual's rule has one.
                        self.dec_const()?;
                        while self.eat_sym("*") || self.eat_sym("/") {
                            self.dec_const()?;
                        }
                    }
                    self.want_sym("[")?;
                    self.reference()?;
                    self.want_sym("]")?;
                }
            }
            self.want_sym(";")?;
        }
        Ok(())
    }
    fn dec_const(&mut self) -> Res<()> {
        if self.kw("PI") || self.kw("LNBASE") {
            self.bump();
            Ok(())
        } else {
            self.dec()
        }
    }

    fn lineform_def(&mut self) -> Res<()> {
        self.bump(); // LINE
        self.want_kw("FORM")?;
        while self.is_name() {
            self.bump();
            self.want_sym(":")?;
            self.name()?;
            self.want_sym(";")?;
        }
        Ok(())
    }

    fn runtime_param_def(&mut self) -> Res<()> {
        self.bump(); // PARAMETER
        while self.is_name() {
            self.bump();
            self.want_sym(":")?;
            self.attr_type_def(false)?;
            self.want_sym(";")?;
        }
        Ok(())
    }

    // ---- functions --------------------------------------------------------------------------
    /// `FUNCTION name ( arg : type { ; arg : type } ) : type [ // explanation // ] ;`
    fn function_def(&mut self) -> Res<()> {
        self.bump(); // FUNCTION
        self.name()?;
        self.ctx = Ctx::Function;
        self.want_sym("(")?;
        loop {
            self.name()?;
            self.want_sym(":")?;
            self.argument_type()?;
            if !self.eat_sym(";") {
                break;
            }
        }
        self.want_sym(")")?;
        self.want_sym(":")?;
        // The result cannot name an argument with `@`.
        self.ctx = Ctx::Model;
        self.argument_type()?;
        self.eat_expl();
        self.want_sym(";")
    }
    fn argument_type(&mut self) -> Res<()> {
        if self.kw("OBJECT") || self.kw("OBJECTS") {
            self.bump();
            self.want_kw("OF")?;
            self.restricted_class_or_ass()
        } else if self.kw("ENUMVAL") || self.kw("ENUMTREEVAL") {
            self.bump();
            Ok(())
        } else {
            self.attr_type_def(false)
        }
    }

    // ---- domains ----------------------------------------------------------------------------
    fn domain_def(&mut self) -> Res<()> {
        self.bump(); // DOMAIN
        while self.is_name() {
            self.bump();
            self.props(ABSTRACT_FINAL)?;
            if self.eat_kw("EXTENDS") {
                self.reference()?;
            }
            self.want_sym("=")?;
            if !self.eat_kw("MANDATORY") || !self.sym(";") {
                self.type_()?;
            }
            self.want_sym(";")?;
        }
        Ok(())
    }

    fn type_(&mut self) -> Res<()> {
        if self.is_str() {
            self.bump();
            self.want_sym("..")?;
            return self.string();
        }
        if self.is_num() {
            return self.numeric_type();
        }
        if self.sym("(") {
            self.enumeration()?;
            if self.kw("ORDERED") || self.kw("CIRCULAR") {
                self.bump();
            }
            return Ok(());
        }
        match self.id_at(0) {
            Some("TEXT" | "MTEXT") => {
                self.bump();
                if self.eat_sym("*") {
                    self.pos_number()?;
                }
                Ok(())
            }
            Some("NAME" | "URI" | "BOOLEAN" | "HALIGNMENT" | "VALIGNMENT") => {
                self.bump();
                Ok(())
            }
            Some("ALL") => {
                self.bump();
                self.want_kw("OF")?;
                self.reference()
            }
            Some("NUMERIC") => self.numeric_type(),
            Some("FORMAT") => self.formatted_type(),
            Some("COORD") => self.coord_type(),
            Some("OID") => {
                self.bump();
                if self.eat_kw("ANY") {
                    Ok(())
                } else if self.kw("TEXT") || self.kw("MTEXT") || self.kw("NAME") || self.kw("URI") {
                    self.type_()
                } else {
                    self.numeric_type()
                }
            }
            Some("BLACKBOX") => {
                self.bump();
                if self.eat_kw("XML") || self.eat_kw("BINARY") { Ok(()) } else { self.err("`XML` or `BINARY`") }
            }
            Some("CLASS" | "STRUCTURE") => {
                self.bump();
                if self.eat_kw("RESTRICTION") {
                    self.restriction_refs()?;
                }
                Ok(())
            }
            Some("ATTRIBUTE") => {
                self.bump();
                if self.eat_kw("OF") {
                    if self.ctx == Ctx::Function && self.eat_sym("@") {
                        self.name()?;
                    } else if self.ctx == Ctx::Body && self.path_start() {
                        self.object_or_attribute_path()?;
                    }
                }
                if self.eat_kw("RESTRICTION") {
                    self.want_sym("(")?;
                    // Nor can a restriction, in the arguments too.
                    let outer = self.ctx;
                    if outer == Ctx::Function {
                        self.ctx = Ctx::Model;
                    }
                    loop {
                        self.attr_type_def(false)?;
                        if !self.eat_sym(";") {
                            break;
                        }
                    }
                    self.ctx = outer;
                    self.want_sym(")")?;
                }
                Ok(())
            }
            Some("DIRECTED" | "POLYLINE" | "SURFACE" | "AREA") => self.line_type(),
            _ => self.err("a type"),
        }
    }

    /// `( ref { ; ref } )`
    fn restriction_refs(&mut self) -> Res<()> {
        self.want_sym("(")?;
        loop {
            self.reference()?;
            if !self.eat_sym(";") {
                break;
            }
        }
        self.want_sym(")")
    }

    fn enumeration(&mut self) -> Res<()> {
        self.nested(|c| {
            c.want_sym("(")?;
            if c.kw("FINAL") && c.sym_at(1, ")") {
                c.i += 2;
                return Ok(());
            }
            loop {
                c.name()?;
                while c.eat_sym(".") {
                    c.name()?;
                }
                if c.sym("(") {
                    c.enumeration()?;
                }
                if !c.eat_sym(",") {
                    break;
                }
            }
            if c.eat_sym(":") {
                c.want_kw("FINAL")?;
            }
            c.want_sym(")")
        })
    }

    fn numeric_type(&mut self) -> Res<()> {
        self.numeric_type_in(false)
    }
    /// Inside `COORD` the axis a `{ref}` names needs its index, `{Ref[n]}`; elsewhere it has none.
    fn numeric_type_in(&mut self, coord: bool) -> Res<()> {
        if !self.eat_kw("NUMERIC") {
            self.dec()?;
            self.want_sym("..")?;
            self.dec()?;
        }
        self.eat_kw("CIRCULAR");
        if self.eat_sym("[") {
            self.reference()?;
            self.want_sym("]")?;
        }
        if self.kw("CLOCKWISE") || self.kw("COUNTERCLOCKWISE") {
            self.bump();
        } else if self.eat_sym("{") {
            self.reference()?;
            if coord {
                self.want_sym("[")?;
                self.pos_number()?;
                self.want_sym("]")?;
            }
            self.want_sym("}")?;
        } else if self.eat_sym("<") {
            self.reference()?;
            if self.eat_sym("[") {
                self.pos_number()?;
                self.want_sym("]")?;
            }
            self.want_sym(">")?;
        }
        Ok(())
    }

    fn coord_type(&mut self) -> Res<()> {
        self.bump(); // COORD
        self.numeric_type_in(true)?;
        if self.eat_sym(",") {
            self.numeric_type_in(true)?;
            if self.eat_sym(",") {
                if self.kw("ROTATION") {
                    return self.rotation();
                }
                self.numeric_type_in(true)?;
                if self.eat_sym(",") {
                    return self.rotation();
                }
            }
        }
        Ok(())
    }
    /// `ROTATION n -> m`, which only follows two or three axes.
    fn rotation(&mut self) -> Res<()> {
        self.want_kw("ROTATION")?;
        self.pos_number()?;
        self.want_sym("->")?;
        self.pos_number()
    }

    fn formatted_type(&mut self) -> Res<()> {
        self.bump(); // FORMAT
        if self.eat_kw("BASED") {
            self.want_kw("ON")?;
            self.reference()?;
            self.format_def()?;
            if self.is_str() {
                self.string()?;
                self.want_sym("..")?;
                self.string()?;
            }
            Ok(())
        } else {
            self.reference()?;
            self.string()?;
            self.want_sym("..")?;
            self.string()
        }
    }
    /// `( [INHERITANCE] { [string] name[/n | /ref] } )`: two strings in a row are refused.
    fn format_def(&mut self) -> Res<()> {
        self.want_sym("(")?;
        self.eat_kw("INHERITANCE");
        let mut after_string = false;
        loop {
            if self.is_str() {
                if after_string {
                    return self.err("an attribute name");
                }
                self.bump();
                after_string = true;
            } else if self.is_name() {
                self.bump();
                if self.eat_sym("/") {
                    if self.is_num() { self.pos_number()? } else { self.reference()? }
                }
                after_string = false;
            } else {
                break;
            }
        }
        self.want_sym(")")
    }

    fn line_type(&mut self) -> Res<()> {
        if self.eat_kw("DIRECTED") {
            self.want_kw("POLYLINE")?;
        } else {
            self.bump();
        }
        if self.eat_kw("WITH") {
            self.want_sym("(")?;
            loop {
                if self.kw("STRAIGHTS") || self.kw("ARCS") {
                    self.bump()
                } else {
                    self.name()?
                }
                if !self.eat_sym(",") {
                    break;
                }
            }
            self.want_sym(")")?;
        }
        if self.eat_kw("VERTEX") {
            self.reference()?;
        }
        if self.eat_kw("WITHOUT") {
            self.want_kw("OVERLAPS")?;
            self.want_sym(">")?;
            self.dec()?;
        }
        if self.eat_kw("LINE") {
            self.want_kw("ATTRIBUTES")?;
            self.reference()?;
        }
        Ok(())
    }

    // ---- classes, structures, attributes ----------------------------------------------------
    fn oid_clause(&mut self) -> Res<()> {
        if self.kw("OID") && self.kw_at(1, "AS") {
            self.i += 2;
            self.reference()?;
            self.want_sym(";")?;
        } else if self.eat_kw("NO") {
            self.want_kw("OID")?;
            self.want_sym(";")?;
        }
        Ok(())
    }

    /// `CLASS` and `STRUCTURE`, which have the same form.
    fn class_def(&mut self) -> Res<()> {
        self.bump();
        let name = self.id_at(0).unwrap_or("");
        self.name()?;
        self.props(INHERITANCE)?;
        if self.eat_kw("EXTENDS") {
            self.reference()?;
        }
        self.want_sym("=")?;
        self.oid_clause()?;
        self.ctx = Ctx::Body;
        let body = self.class_body();
        self.ctx = Ctx::Model;
        body?;
        self.want_kw("END")?;
        self.end_name(name)?;
        self.want_sym(";")
    }
    fn class_body(&mut self) -> Res<()> {
        self.eat_kw("ATTRIBUTE");
        while self.attr_start() {
            self.attribute_def()?;
        }
        while self.constraint_start() {
            self.constraint_def()?;
        }
        if self.eat_kw("PARAMETER") {
            while self.is_name() {
                self.parameter_def()?;
            }
        }
        Ok(())
    }
    fn attr_start(&self) -> bool {
        self.is_name() || self.kw("CONTINUOUS") || self.kw("SUBDIVISION")
    }

    /// `[CONTINUOUS] [SUBDIVISION] name [(props)] : type [:= factor {, factor}] ;`, `CONTINUOUS` only
    /// before `SUBDIVISION`.
    fn attribute_def(&mut self) -> Res<()> {
        if self.eat_kw("CONTINUOUS") {
            self.want_kw("SUBDIVISION")?;
        } else {
            self.eat_kw("SUBDIVISION");
        }
        self.name()?;
        self.props(COMPUTED)?;
        self.want_sym(":")?;
        // Whether a type is being extended here is for the typing to say.
        self.attr_type_def(true)?;
        if self.eat_sym(":=") {
            loop {
                self.factor()?;
                if !self.eat_sym(",") {
                    break;
                }
            }
        }
        self.want_sym(";")
    }

    fn parameter_def(&mut self) -> Res<()> {
        self.name()?;
        let from = self.i;
        self.props(INHERITANCE)?;
        // Only an extended parameter can leave out its type: without the word, its name is taken.
        let extended = self.t[from..self.i].iter().any(|t| matches!(t.0, T::Id("EXTENDED")));
        self.want_sym(":")?;
        if self.eat_kw("METAOBJECT") {
            if self.eat_kw("OF") {
                self.reference()?;
            }
        } else {
            self.attr_type_def(extended)?;
        }
        self.want_sym(";")
    }

    /// `{*}`, `{n}`, `{n..m}`, `{n..*}`.
    fn cardinality(&mut self) -> Res<()> {
        self.want_sym("{")?;
        if !self.eat_sym("*") {
            self.pos_number()?;
            if self.eat_sym("..") && !self.eat_sym("*") {
                self.pos_number()?;
            }
        }
        self.want_sym("}")
    }

    /// `extends`: `MANDATORY` may stand alone, which `ili2c` takes only where a type is extended.
    fn attr_type_def(&mut self, extends: bool) -> Res<()> {
        self.nested(|c| {
            if c.eat_kw("MANDATORY") {
                if extends && (c.sym(";") || c.sym(":=")) {
                    return Ok(());
                }
                return c.attr_type();
            }
            if c.kw("BAG") || c.kw("LIST") {
                c.bump();
                if c.sym("{") {
                    c.cardinality()?;
                }
                c.want_kw("OF")?;
                return c.restricted_structure_ref();
            }
            c.attr_type()
        })
    }

    fn attr_type(&mut self) -> Res<()> {
        if self.eat_kw("REFERENCE") {
            self.want_kw("TO")?;
            self.props(&["EXTERNAL"])?;
            return self.restricted_class_or_ass();
        }
        if self.kw("ANYSTRUCTURE") || self.ref_start() {
            return self.restricted_structure_ref();
        }
        self.type_()
    }

    /// `( ref | ANYSTRUCTURE ) [ RESTRICTION ( ref { ; ref } ) ]`
    fn restricted_structure_ref(&mut self) -> Res<()> {
        if !self.eat_kw("ANYSTRUCTURE") {
            self.reference()?;
        }
        if self.eat_kw("RESTRICTION") {
            self.restriction_refs()?;
        }
        Ok(())
    }
    /// `( ref | ANYCLASS ) [ RESTRICTION ( ref { ; ref } ) ]`
    fn restricted_class_or_ass(&mut self) -> Res<()> {
        if !self.eat_kw("ANYCLASS") {
            self.reference()?;
        }
        if self.eat_kw("RESTRICTION") {
            self.restriction_refs()?;
        }
        Ok(())
    }

    // ---- associations -----------------------------------------------------------------------
    fn association_def(&mut self) -> Res<()> {
        self.bump(); // ASSOCIATION
        self.ctx = Ctx::Body;
        let body = self.association_body();
        self.ctx = Ctx::Model;
        body
    }
    fn association_body(&mut self) -> Res<()> {
        let name = if self.is_name() { self.id_at(0) } else { None };
        if name.is_some() {
            self.bump();
        }
        self.props(&["ABSTRACT", "EXTENDED", "FINAL", "OID"])?;
        if self.eat_kw("EXTENDS") {
            self.reference()?;
        }
        if self.eat_kw("DERIVED") {
            self.want_kw("FROM")?;
            self.renamed_viewable_ref()?;
        }
        self.want_sym("=")?;
        self.oid_clause()?;
        let mut roles = String::new();
        while self.role_start() {
            roles.push_str(self.id_at(0).unwrap_or(""));
            self.role_def()?;
        }
        self.eat_kw("ATTRIBUTE");
        while self.attr_start() {
            self.attribute_def()?;
        }
        if self.eat_kw("CARDINALITY") {
            self.want_sym("=")?;
            self.cardinality()?;
            self.want_sym(";")?;
        }
        while self.constraint_start() {
            self.constraint_def()?;
        }
        self.want_kw("END")?;
        // The name after `END` is optional even when the association has one; an association without one
        // is named by its roles, one after another.
        if self.is_name() {
            self.end_name(name.unwrap_or(&roles))?;
        }
        self.want_sym(";")
    }
    /// A role starts with `name [(props)]` and a `--`, `-<>` or `-<#>`.
    fn role_start(&self) -> bool {
        if !self.is_name() {
            return false;
        }
        let mut k = 1;
        if self.sym_at(1, "(") {
            while !self.sym_at(k, ")") && self.tok_at(k).is_some() {
                k += 1;
            }
            k += 1;
        }
        self.sym_at(k, "--") || self.sym_at(k, "-<>") || self.sym_at(k, "-<#>")
    }
    fn role_def(&mut self) -> Res<()> {
        self.name()?;
        self.props(&["ABSTRACT", "EXTENDED", "FINAL", "HIDING", "ORDERED", "EXTERNAL"])?;
        if !(self.eat_sym("--") || self.eat_sym("-<>") || self.eat_sym("-<#>")) {
            return self.err("`--`, `-<>` or `-<#>`");
        }
        if self.sym("{") {
            self.cardinality()?;
        }
        self.restricted_class_or_ass()?;
        while self.eat_kw("OR") {
            self.restricted_class_or_ass()?;
        }
        if self.eat_sym(":=") {
            self.factor()?;
        }
        self.want_sym(";")
    }

    // ---- constraints ------------------------------------------------------------------------
    fn constraint_start(&self) -> bool {
        (self.kw("MANDATORY") && self.kw_at(1, "CONSTRAINT"))
            || self.kw("CONSTRAINT")
            || self.kw("EXISTENCE")
            || self.kw("UNIQUE")
            || (self.kw("SET") && self.kw_at(1, "CONSTRAINT"))
    }
    fn constraint_def(&mut self) -> Res<()> {
        if self.kw("MANDATORY") {
            self.i += 2;
            self.expression()?;
        } else if self.eat_kw("CONSTRAINT") {
            if !(self.eat_sym("<=") || self.eat_sym(">=")) {
                return self.err("`<=` or `>=`");
            }
            self.dec()?;
            self.want_sym("%")?;
            self.expression()?;
        } else if self.eat_kw("EXISTENCE") {
            self.want_kw("CONSTRAINT")?;
            self.object_or_attribute_path()?;
            self.want_kw("REQUIRED")?;
            self.want_kw("IN")?;
            loop {
                self.reference()?;
                self.want_sym(":")?;
                self.object_or_attribute_path()?;
                if !self.eat_kw("OR") {
                    break;
                }
            }
        } else if self.eat_kw("UNIQUE") {
            if self.eat_kw("WHERE") {
                self.expression()?;
                self.want_sym(":")?;
            }
            if self.sym("(") && self.kw_at(1, "LOCAL") {
                self.i += 2;
                self.want_sym(")")?;
                self.name()?;
                while self.eat_sym("->") {
                    self.name()?;
                }
                self.want_sym(":")?;
                loop {
                    self.name()?;
                    if !self.eat_sym(",") {
                        break;
                    }
                }
            } else {
                loop {
                    self.object_or_attribute_path()?;
                    if !self.eat_sym(",") {
                        break;
                    }
                }
            }
        } else if self.eat_kw("SET") {
            self.want_kw("CONSTRAINT")?;
            if self.eat_kw("WHERE") {
                self.expression()?;
                self.want_sym(":")?;
            }
            self.expression()?;
        } else {
            return self.err("a constraint");
        }
        self.want_sym(";")
    }
    fn constraints_def(&mut self) -> Res<()> {
        self.bump(); // CONSTRAINTS
        self.want_kw("OF")?;
        self.reference()?;
        self.want_sym("=")?;
        while self.constraint_start() {
            self.constraint_def()?;
        }
        self.want_kw("END")?;
        self.want_sym(";")
    }

    // ---- expressions ------------------------------------------------------------------------
    /// `term { OR term }`, with `AND` binding tighter, and one relation at most in a term: there is no
    /// arithmetic, and `a > b > c` is refused.
    fn expression(&mut self) -> Res<()> {
        self.nested(|c| {
            c.and_term()?;
            while c.eat_kw("OR") {
                c.and_term()?;
            }
            Ok(())
        })
    }
    fn and_term(&mut self) -> Res<()> {
        self.relation_term()?;
        while self.eat_kw("AND") {
            self.relation_term()?;
        }
        Ok(())
    }
    fn relation_term(&mut self) -> Res<()> {
        self.predicate()?;
        if ["==", "!=", "<>", "<=", ">=", "<", ">"].iter().any(|s| self.sym(s)) {
            self.bump();
            self.predicate()?;
        }
        Ok(())
    }
    /// `NOT` needs its parentheses.
    fn predicate(&mut self) -> Res<()> {
        if self.eat_kw("NOT") {
            self.want_sym("(")?;
            self.expression()?;
            return self.want_sym(")");
        }
        if self.eat_kw("DEFINED") {
            self.want_sym("(")?;
            self.factor()?;
            return self.want_sym(")");
        }
        if self.eat_sym("(") {
            self.expression()?;
            return self.want_sym(")");
        }
        self.factor()
    }

    fn factor(&mut self) -> Res<()> {
        if self.is_num() {
            self.dec()?;
            return self.opt_unit();
        }
        match self.cur() {
            Some(T::Str) => {
                self.bump();
                Ok(())
            }
            Some(T::Sym(s)) => match s {
                "#" => self.enum_const(),
                ">" => {
                    self.bump();
                    self.reference()
                }
                ">>" => {
                    self.bump();
                    self.name()?;
                    let mut dotted = false;
                    while self.eat_sym(".") {
                        self.name()?;
                        dotted = true;
                    }
                    if self.eat_sym("->") {
                        self.name()
                    } else if dotted {
                        self.err("`->`")
                    } else {
                        Ok(())
                    }
                }
                "\\" => self.object_or_attribute_path(),
                _ => self.err("an expression"),
            },
            Some(T::Id(s)) => match s {
                "UNDEFINED" => {
                    self.bump();
                    Ok(())
                }
                "PI" | "LNBASE" => {
                    self.bump();
                    self.opt_unit()
                }
                "PARAMETER" => {
                    self.bump();
                    self.param_ref_el()?;
                    while self.eat_sym(".") {
                        self.param_ref_el()?;
                    }
                    Ok(())
                }
                "INSPECTION" => {
                    self.bump();
                    if self.eat_kw("OF") {
                        self.inspection_rest()?
                    } else {
                        self.reference()?
                    }
                    if self.eat_kw("OF") {
                        self.object_or_attribute_path()?;
                    }
                    Ok(())
                }
                "AREA" => {
                    self.bump();
                    self.want_kw("INSPECTION")?;
                    self.want_kw("OF")?;
                    self.inspection_rest()?;
                    if self.eat_kw("OF") {
                        self.object_or_attribute_path()?;
                    }
                    Ok(())
                }
                _ => {
                    if self.is_function_call() {
                        self.function_call()
                    } else {
                        self.object_or_attribute_path()
                    }
                }
            },
            _ => self.err("an expression"),
        }
    }
    /// After `INSPECTION OF`: `[name ~] ref -> name { -> name }`.
    fn inspection_rest(&mut self) -> Res<()> {
        self.renamed_viewable_ref()?;
        self.want_sym("->")?;
        self.name()?;
        while self.eat_sym("->") {
            self.name()?;
        }
        Ok(())
    }
    fn opt_unit(&mut self) -> Res<()> {
        if self.eat_sym("[") {
            self.reference()?;
            self.want_sym("]")?;
        }
        Ok(())
    }
    /// `#name{.name}`, `#OTHERS`, `#name.OTHERS`.
    fn enum_const(&mut self) -> Res<()> {
        self.want_sym("#")?;
        if self.eat_kw("OTHERS") {
            return Ok(());
        }
        self.name()?;
        while self.eat_sym(".") {
            if self.eat_kw("OTHERS") {
                break;
            }
            self.name()?;
        }
        Ok(())
    }
    /// `[INTERLIS .] name { . name } (`
    fn is_function_call(&self) -> bool {
        let mut k = 0;
        if self.kw("INTERLIS") {
            if !self.sym_at(1, ".") {
                return false;
            }
            k = 2;
        }
        loop {
            if !self.is_name_at(k) {
                return false;
            }
            k += 1;
            if self.sym_at(k, "(") {
                return true;
            }
            if !self.sym_at(k, ".") {
                return false;
            }
            k += 1;
        }
    }
    /// A call has at least one argument.
    fn function_call(&mut self) -> Res<()> {
        if self.eat_kw("INTERLIS") {
            self.bump();
        }
        self.name()?;
        while self.eat_sym(".") {
            self.name()?;
        }
        self.want_sym("(")?;
        loop {
            self.argument()?;
            if !self.eat_sym(",") {
                break;
            }
        }
        self.want_sym(")")
    }
    /// An expression, or `ALL [( ref | ANYCLASS RESTRICTION (...) )]`.
    fn argument(&mut self) -> Res<()> {
        if self.eat_kw("ALL") {
            if self.eat_sym("(") {
                self.restricted_class_or_ass()?;
                self.want_sym(")")?;
            }
            Ok(())
        } else {
            self.expression()
        }
    }

    /// `element { -> element }`: after an arrow no reserved word is a name, but `THIS`, `THISAREA`,
    /// `THATAREA`, `PARENT` and `AGGREGATES` are elements.
    fn object_or_attribute_path(&mut self) -> Res<()> {
        self.path_el()?;
        while self.eat_sym("->") {
            self.path_el()?;
        }
        Ok(())
    }
    fn path_start(&self) -> bool {
        self.is_name() || self.sym("\\") || PATH_WORDS.iter().any(|w| self.kw(w))
    }
    fn path_el(&mut self) -> Res<()> {
        if PATH_WORDS.iter().any(|w| self.kw(w)) {
            self.bump();
            return Ok(());
        }
        if self.eat_sym("\\") {
            return self.name();
        }
        self.name()?;
        self.opt_index()
    }
    fn param_ref_el(&mut self) -> Res<()> {
        if self.id_at(0).is_some_and(|s| s == "INTERLIS" || !reserved(s)) {
            self.bump();
            Ok(())
        } else {
            self.err("a name")
        }
    }
    /// `[n]`, `[FIRST]`, `[LAST]`.
    fn opt_index(&mut self) -> Res<()> {
        if self.eat_sym("[") {
            if !(self.eat_kw("FIRST") || self.eat_kw("LAST")) {
                self.pos_number()?;
            }
            self.want_sym("]")?;
        }
        Ok(())
    }

    // ---- views ------------------------------------------------------------------------------
    fn renamed_viewable_ref(&mut self) -> Res<()> {
        if self.is_name() && self.sym_at(1, "~") {
            self.i += 2;
        }
        self.reference()
    }
    fn view_def(&mut self) -> Res<()> {
        self.bump(); // VIEW
        self.ctx = Ctx::Body;
        let body = self.view_body();
        self.ctx = Ctx::Model;
        body
    }
    fn view_body(&mut self) -> Res<()> {
        let name = self.id_at(0).unwrap_or("");
        self.name()?;
        self.props(COMPUTED)?;
        if self.eat_kw("PROJECTION") {
            self.want_kw("OF")?;
            self.renamed_viewable_ref()?;
            self.want_sym(";")?;
        } else if self.eat_kw("JOIN") {
            self.want_kw("OF")?;
            self.renamed_viewable_ref()?;
            let mut more = 0;
            while self.eat_sym(",") {
                self.renamed_viewable_ref()?;
                more += 1;
                if self.eat_sym("(") {
                    self.want_kw("OR")?;
                    self.want_kw("NULL")?;
                    self.want_sym(")")?;
                }
            }
            if more == 0 {
                return self.err("`,`");
            }
            self.want_sym(";")?;
        } else if self.eat_kw("UNION") {
            self.want_kw("OF")?;
            self.renamed_viewable_ref()?;
            let mut more = 0;
            while self.eat_sym(",") {
                self.renamed_viewable_ref()?;
                more += 1;
            }
            if more == 0 {
                return self.err("`,`");
            }
            self.want_sym(";")?;
        } else if self.eat_kw("AGGREGATION") {
            self.want_kw("OF")?;
            self.renamed_viewable_ref()?;
            if self.eat_kw("EQUAL") {
                self.want_sym("(")?;
                loop {
                    self.object_or_attribute_path()?;
                    if !self.eat_sym(",") {
                        break;
                    }
                }
                self.want_sym(")")?;
            } else if !self.eat_kw("ALL") {
                return self.err("`ALL` or `EQUAL`");
            }
            self.want_sym(";")?;
        } else if self.kw("INSPECTION") || (self.kw("AREA") && self.kw_at(1, "INSPECTION")) {
            self.eat_kw("AREA");
            self.bump();
            self.want_kw("OF")?;
            self.inspection_rest()?;
            self.want_sym(";")?;
        } else if self.eat_kw("EXTENDS") {
            self.reference()?;
        }
        // `BASE b EXTENDED BY ref {, ref}` has no `;`.
        while self.eat_kw("BASE") {
            self.name()?;
            self.want_kw("EXTENDED")?;
            self.want_kw("BY")?;
            loop {
                self.renamed_viewable_ref()?;
                if !self.eat_sym(",") {
                    break;
                }
            }
        }
        while self.eat_kw("WHERE") {
            self.expression()?;
            self.want_sym(";")?;
        }
        self.want_sym("=")?;
        self.eat_kw("ATTRIBUTE");
        loop {
            if self.eat_kw("ALL") {
                self.want_kw("OF")?;
                self.name()?;
                self.want_sym(";")?;
            } else if self.attr_start() {
                self.view_attribute()?;
            } else {
                break;
            }
        }
        while self.constraint_start() {
            self.constraint_def()?;
        }
        self.want_kw("END")?;
        self.end_name(name)?;
        self.want_sym(";")
    }
    /// `name [(props)] := factor ;` or an attribute.
    fn view_attribute(&mut self) -> Res<()> {
        if self.is_name() {
            let start = self.i;
            self.bump();
            self.props(COMPUTED)?;
            if self.eat_sym(":=") {
                self.factor()?;
                return self.want_sym(";");
            }
            self.i = start;
        }
        self.attribute_def()
    }

    // ---- graphics ---------------------------------------------------------------------------
    fn graphic_def(&mut self) -> Res<()> {
        self.bump(); // GRAPHIC
        let name = self.id_at(0).unwrap_or("");
        self.name()?;
        self.props(ABSTRACT_FINAL)?;
        if self.eat_kw("EXTENDS") {
            self.reference()?;
        }
        if self.eat_kw("BASED") {
            self.want_kw("ON")?;
            self.reference()?;
        }
        self.want_sym("=")?;
        while self.eat_kw("WHERE") {
            self.expression()?;
            self.want_sym(";")?;
        }
        while self.is_name() {
            self.drawing_rule()?;
        }
        self.want_kw("END")?;
        self.end_name(name)?;
        self.want_sym(";")
    }
    fn drawing_rule(&mut self) -> Res<()> {
        self.name()?;
        self.props(INHERITANCE)?;
        if self.eat_kw("OF") {
            self.reference()?;
        }
        self.want_sym(":")?;
        loop {
            self.cond_sign_param_assignment()?;
            if !self.eat_sym(",") {
                break;
            }
        }
        self.want_sym(";")
    }
    fn cond_sign_param_assignment(&mut self) -> Res<()> {
        if self.eat_kw("WHERE") {
            self.expression()?;
        }
        self.want_sym("(")?;
        loop {
            self.sign_param_assignment()?;
            if !self.eat_sym(";") {
                break;
            }
        }
        self.want_sym(")")
    }
    fn sign_param_assignment(&mut self) -> Res<()> {
        self.name()?;
        self.want_sym(":=")?;
        if self.sym("{") {
            return self.metaobject_ref();
        }
        if self.eat_kw("ACCORDING") {
            self.object_or_attribute_path()?;
            self.want_sym("(")?;
            loop {
                if self.sym("{") {
                    self.metaobject_ref()?;
                } else {
                    // A constant: not a path (`\name` included), a call or a parameter.
                    if self.sym("\\") || self.id_at(0).is_some_and(|s| !["UNDEFINED", "PI", "LNBASE"].contains(&s)) {
                        return self.err("a constant");
                    }
                    self.factor()?;
                }
                self.want_kw("WHEN")?;
                self.want_kw("IN")?;
                self.enum_const()?;
                if self.eat_sym("..") {
                    self.enum_const()?;
                }
                if !self.eat_sym(",") {
                    break;
                }
            }
            return self.want_sym(")");
        }
        self.factor()
    }
    /// `{ [INTERLIS | name] { . name } }`
    fn metaobject_ref(&mut self) -> Res<()> {
        self.want_sym("{")?;
        if !self.eat_kw("INTERLIS") {
            self.name()?;
        }
        while self.eat_sym(".") {
            self.name()?;
        }
        self.want_sym("}")
    }
}

#[cfg(test)]
mod tests {
    use super::super::lex;
    use super::check;

    fn verdict(text: &str) -> Result<(), String> {
        let lexed = lex(text)?;
        check(&lexed.tokens, &lexed.marks, lexed.end)
    }
    /// The body of a model.
    fn model(body: &str) -> Result<(), String> {
        verdict(&format!("INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION \"1\" =\n{body}\nEND M.\n"))
    }
    /// The body of a class in a topic.
    fn class(body: &str) -> Result<(), String> {
        model(&format!("TOPIC T =\n CLASS C =\n  {body}\n END C;\nEND T;"))
    }

    // Each case below was given to ili2c 5.6.3 and decided as written.
    #[test]
    fn syntax_accepts_what_the_compiler_accepts() {
        for body in [
            "UNIT U [u] = 1 [INTERLIS.m];",
            "UNIT A [a]; UNIT B (ABSTRACT); UNIT C [c] = (INTERLIS.m * INTERLIS.m);",
            "UNIT U [u] = FUNCTION // explanation // [INTERLIS.m];",
            "UNIT U = [INTERLIS.m]; V [v] = [INTERLIS.m];",
            "FUNCTION f (a: CLASS; b: MANDATORY ATTRIBUTE OF @a RESTRICTION (TEXT); c: ATTRIBUTE OF @a): ATTRIBUTE OF;",
            "TOPIC T = CLASS B = PARAMETER q: TEXT; END B; CLASS C EXTENDS B = PARAMETER q (FINAL, EXTENDED): MANDATORY; END C; END T;",
            "TOPIC T = CLASS B = x: TEXT; END B; CLASS C EXTENDS B = x (EXTENDED): MANDATORY; END C; END T;",
            "FUNCTION f (a: TEXT): TEXT // explanation //;",
            "/* a /* b */ c */ DOMAIN D = 0 .. 9; /* x /* y /* z */ */ */",
            "DOMAIN D = 0 .. 9; !!\n garbage\nDOMAIN E = 0 .. 9;",
            "DOMAIN D = 0 .. 9; !!\r garbage\nDOMAIN E = 0 .. 9;",
            "DOMAIN D = 0 .. 9; !!x\nDOMAIN E = 0 .. 9; !! \nDOMAIN F = 0 .. 9; !!\r\nDOMAIN G = 0 .. 9;",
            "DOMAIN D = 0 .. 9; E = (a, b (c, d), e) ORDERED;",
            "DOMAIN D = -5 .. 5; E = 0.0 .. 1.5;",
            "DOMAIN D = 0.1e3 .. 0.2E+3; E = 0.0e1 .. 0.1e1;",
            "DOMAIN D (ABSTRACT, FINAL) = TEXT; E EXTENDS D = MANDATORY; F = MANDATORY TEXT*5;",
            "DOMAIN P = COORD 0.0 .. 1.0 [INTERLIS.m], 0.0 .. 1.0 [INTERLIS.m], ROTATION 2 -> 1;",
            "DOMAIN L = POLYLINE WITH (STRAIGHTS, ARCS) VERTEX P WITHOUT OVERLAPS > 0.05;",
            "DOMAIN F = FORMAT INTERLIS.XMLDate \"1900\" .. \"2100\";",
            "FUNCTION f (a: TEXT; b: 0 .. 9): TEXT;",
            "TOPIC T = CLASS C = END C; END T;",
            "TOPIC T = CLASS A = END A; VIEW V PROJECTION OF A; = END V; END T;",
            "TOPIC T = CLASS A = END A; CLASS B = END B; ASSOCIATION R = a -- {0..1} A; b -- {0..*} B; END ; END T;",
            "TOPIC T = CLASS A = END A; CLASS B = END B; ASSOCIATION R = a -- {0..1} A; b -- {0..*} B; END R; END T;",
            "TOPIC T = CLASS A = END A; CLASS B = END B; ASSOCIATION = a -- A; b -- B; END ab; END T;",
        ] {
            assert_eq!(model(body), Ok(()), "{body}");
        }
        for body in [
            "x : TEXT*5; y : MANDATORY 0 .. 9; z : LIST {1..3} OF S; r : REFERENCE TO D;",
            "CONTINUOUS SUBDIVISION a : 0 .. 9; SUBDIVISION b : 0 .. 9;",
            "x : INTERLIS.URI; y : INTERLIS.NAME; z : INTERLIS.BOOLEAN;",
            "x : 0 .. 9; MANDATORY CONSTRAINT x == 1 AND NOT (x > 7);",
            "x : 0 .. 9; CONSTRAINT <= 50 % x == 1;",
            "x : 0 .. 9; y : 0 .. 9; UNIQUE x, y; UNIQUE WHERE x == 1 : y;",
            "x : 0 .. 9; SET CONSTRAINT WHERE x == 1 : INTERLIS.objectCount(ALL) > 0;",
            "x : 0 .. 9; EXISTENCE CONSTRAINT x REQUIRED IN C : x;",
            "x : (a, b : FINAL); y : ATTRIBUTE RESTRICTION (TEXT*5; 0 .. 9);",
            "x : 0 .. 9; MANDATORY CONSTRAINT x == #a.b; MANDATORY CONSTRAINT x == #OTHERS;",
            "x : 0 .. 9; PARAMETER p : TEXT*3; q : METAOBJECT;",
            "r : C; a : ATTRIBUTE OF THIS->r; b : ATTRIBUTE OF THIS; c : ATTRIBUTE OF r; d : ATTRIBUTE OF;",
            // Refused by `ili2c` for what the path means, not for its syntax.
            "a : ATTRIBUTE OF PARENT->y; b : ATTRIBUTE OF AGGREGATES; c : ATTRIBUTE OF \\y->z; d : ATTRIBUTE OF THATAREA;",
        ] {
            assert_eq!(class(body), Ok(()), "{body}");
        }
    }

    #[test]
    fn syntax_refuses_what_the_compiler_refuses() {
        for body in [
            "IMPORTS ;",
            "DOMAIN D1 = TEXT // x //;",
            "DOMAIN D1 = // x // TEXT;",
            "UNIT u [u] // x // ;",
            "UNIT u [u] = FUNCTION [INTERLIS.m];",
            "FUNCTION F (a: TEXT): TEXT; // x //",
            "// x //",
            "CLASS C1 // x // = END C1;",
            "DOMAIN D = - 5 .. 9;",
            "DOMAIN D = 0 .. 9; !!x\n garbage",
            "DOMAIN D = 0 .. 9; !! \n garbage",
            "DOMAIN D = 0 .. 9; !!\r\n garbage",
            "DOMAIN D = ;",
            "DOMAIN D = A;",
            "DOMAIN D (FOO) = TEXT;",
            "DOMAIN D = 0 .. 1e3;",
            "DOMAIN D = 0.0 .. 1.5e3;",
            "DOMAIN D = 0.0 .. 0.05e1;",
            "DOMAIN D = 0.0 .. 00.1e3;",
            "DOMAIN P = COORD NUMERIC, ROTATION 2 -> 1;",
            "FUNCTION f (a: TEXT, b: TEXT): TEXT;",
            "FUNCTION f (): TEXT;",
            "FUNCTION f (a: TEXT;): TEXT;",
            "UNIT U [u] = 1 [INTERLIS.m]",
            "UNIT U = [];",
            "FUNCTION f (a: CLASS): ATTRIBUTE OF @a;",
            "FUNCTION f (a: CLASS): ATTRIBUTE RESTRICTION (ATTRIBUTE OF @a);",
            "FUNCTION f (a: CLASS; b: ATTRIBUTE RESTRICTION (ATTRIBUTE OF @a)): TEXT;",
            "FUNCTION f (a: MANDATORY): TEXT;",
            "FUNCTION f (a: TEXT): MANDATORY;",
            "PARAMETER q : MANDATORY;",
            "DOMAIN D = ATTRIBUTE RESTRICTION (MANDATORY);",
            "TOPIC T = CLASS C (ABSTRACT,) = END C; END T;",
            "TOPIC T = CLASS C () = END C; END T;",
            "TOPIC T = CLASS C = END D; END T;",
            "TOPIC T = CLASS A = END A; CLASS B = END B; ASSOCIATION R = a -- {} A; b -- B; END R; END T;",
            "TOPIC T = CLASS A = END A; CLASS B = END B; ASSOCIATION R = a -- {1..} A; b -- B; END R; END T;",
            "TOPIC T = CLASS A = END A; CLASS B = END B; ASSOCIATION R = a -- {-1} A; b -- B; END R; END T;",
            "TOPIC T = CLASS A = END A; VIEW V UNION OF A; = END V; END T;",
            "TOPIC T = CLASS UNIQUE = END UNIQUE; END T;",
        ] {
            assert!(model(body).is_err(), "{body}");
        }
        for body in [
            "x : TEXT*5 5;",
            "x : INTERLIS.TEXT;",
            "x : M.SIGN;",
            "x : INTERLIS;",
            "x : LIST OF;",
            "PARAMETER q : MANDATORY;",
            "PARAMETER q (FINAL) : MANDATORY;",
            "x : ATTRIBUTE RESTRICTION (TEXT; MANDATORY);",
            "x : ATTRIBUTE OF INTERLIS.y;",
            "CONTINUOUS x : 0 .. 9;",
            "x : 0 .. 9; MANDATORY CONSTRAINT x > 1 > 2;",
            "x : 0 .. 9; CONSTRAINT < 5 % x == 1;",
            "x : 0 .. 9; MANDATORY CONSTRAINT NOT x > 1;",
            "x : 0 .. 9; MANDATORY CONSTRAINT x + 1 == 2;",
            "x : 0 .. 9; SET CONSTRAINT ;",
            "x : 0 .. 9; MANDATORY CONSTRAINT x == 1; y : 0 .. 9;",
            "x : 0 .. 9; EXISTENCE CONSTRAINT x REQUIRED IN ;",
            "x : (a, b;",
            "x : FORMAT INTERLIS.XMLDate \"a\";",
            "OID AS ;",
        ] {
            assert!(class(body).is_err(), "{body}");
        }
        for text in [
            "INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION \"1\" =\nEND N.\n",
            "INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION \"1\" =\nEND M\n",
            "INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION \"1\" =\nEND M.;\n",
            "INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION =\nEND M.\n",
            "INTERLIS 2.3;\nMODEL M () AT \"u\" VERSION \"1\" =\nEND M.\n",
            "INTERLIS 2.3;\nTYPE CONTRACTED MODEL M (en) AT \"u\" VERSION \"1\" =\nEND M.\n",
            "INTERLIS 2.4;\nMODEL M (en) AT \"u\" VERSION \"1\" =\nEND M.\n",
            "INTERLIS 2.2;\nMODEL M (en) AT \"u\" VERSION \"1\" =\nEND M.\n",
        ] {
            assert!(verdict(text).is_err(), "{text}");
        }
    }

    #[test]
    fn syntax_says_the_line_and_what_was_expected_and_not_what_was_found() {
        let err = model("DOMAIN D = ;").unwrap_err();
        assert_eq!(err, "line 3: expecting a type");
        let err = verdict("INTERLIS 2.3;\nMODEL M (en) AT \"secret\" VERSION \"1\" =\nEND M.\nCLASS").unwrap_err();
        assert_eq!(err, "line 4: expecting the end of the file");
        let err = verdict("INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION \"1\" =\n").unwrap_err();
        assert_eq!(err, "line 3: expecting `END` (at the end of the file)");
    }

    #[test]
    fn syntax_reads_several_models_and_the_numbers_as_the_compiler_does() {
        let two = "INTERLIS 2.3;\nMODEL A (en) AT \"u\" VERSION \"1\" =\nEND A.\nMODEL B (en) AT \"u\" VERSION \"1\" =\nEND B.\n";
        assert_eq!(verdict(two), Ok(()));
        // An explanation may follow the version of the model, once.
        let head = |between: &str| format!("INTERLIS 2.3;\nMODEL M (en) AT \"u\" VERSION \"1\" {between} =\nEND M.\n");
        assert_eq!(verdict(&head("// doc //")), Ok(()));
        assert!(verdict(&head("// doc //\n// doc2 //")).is_err());
        assert_eq!(verdict("INTERLIS 2.3;\n"), Ok(()));
        // A sign is part of a number, and `1..2` is `1`, `..`, `2`.
        assert_eq!(model("DOMAIN D = -1 .. +2;"), Ok(()));
        assert_eq!(class("x : LIST {1..2} OF S;"), Ok(()));
    }

    #[test]
    fn syntax_takes_a_constant_and_not_a_path_as_a_value_of_according() {
        let according =
            |value: &str| model(&format!("TOPIC T = GRAPHIC G BASED ON V = r : (p := ACCORDING y ({value} WHEN IN #a)); END G; END T;"));
        for value in ["1", "\"a\"", "#a", ">C", ">> y", "PI", "UNDEFINED", "{M.o}"] {
            assert_eq!(according(value), Ok(()), "{value}");
        }
        for value in ["y", "\\y", "THIS->y", "f(y)", "PARAMETER p"] {
            assert!(according(value).is_err(), "{value}");
        }
    }

    // The manual's `RefSys` rule shows the axis index of `{ref[n]}` as optional; ili2c 5.6.3 was observed to
    // require it on the axes of `COORD` and to refuse it elsewhere.
    #[test]
    fn syntax_takes_the_index_of_a_reference_system_in_coord_only() {
        let numeric = |index: &str| model(&format!("DOMAIN N = 0.0 .. 9.0 [INTERLIS.m] {{RS{index}}};"));
        assert_eq!(numeric(""), Ok(()));
        assert!(numeric("[1]").is_err());
        let coord = |first: &str, second: &str| {
            let axis = |index| format!("0.0 .. 9.0 [INTERLIS.m] {{RS{index}}}");
            model(&format!("DOMAIN C = COORD {}, {};", axis(first), axis(second)))
        };
        assert_eq!(coord("[1]", "[2]"), Ok(()));
        assert!(coord("", "").is_err());
    }

    // Each construct was given to ili2c 5.6.3 with each word, in a context where an admitted one is accepted.
    #[test]
    fn syntax_admits_in_each_construct_the_properties_the_compiler_admits() {
        const WORDS: [&str; 8] = ["ABSTRACT", "EXTENDED", "FINAL", "TRANSIENT", "OID", "EXTERNAL", "ORDERED", "HIDING"];
        let association = |name: &str, role: &str| format!("TOPIC T = ASSOCIATION A {name} = a {role} -- C; b -- D; END A; END T;");
        let view = |name: &str, attribute: &str| format!("TOPIC T = VIEW V {name} PROJECTION OF C; = {attribute} END V; END T;");
        let graphic = |name: &str, rule: &str| format!("TOPIC T = GRAPHIC G {name} BASED ON V = r {rule} : (p := 1); END G; END T;");
        type Body<'a> = &'a dyn Fn(&str) -> String;
        let constructs: [(Body, &[&str]); 17] = [
            (&|p| format!("TOPIC T {p} = END T;"), &["ABSTRACT", "FINAL"]),
            (&|p| format!("TOPIC T = CLASS C {p} = END C; END T;"), &["ABSTRACT", "EXTENDED", "FINAL"]),
            (&|p| format!("STRUCTURE S {p} = END S;"), &["ABSTRACT", "EXTENDED", "FINAL"]),
            (&|p| association(p, ""), &["ABSTRACT", "EXTENDED", "FINAL", "OID"]),
            (&|p| association("", p), &["ABSTRACT", "EXTENDED", "FINAL", "EXTERNAL", "ORDERED", "HIDING"]),
            (&|p| format!("STRUCTURE S = x {p} : TEXT*5; END S;"), &["ABSTRACT", "EXTENDED", "FINAL", "TRANSIENT"]),
            (&|p| format!("STRUCTURE S = r : REFERENCE TO {p} C; END S;"), &["EXTERNAL"]),
            (&|p| format!("DOMAIN D {p} = TEXT*5;"), &["ABSTRACT", "FINAL"]),
            (&|p| format!("UNIT u {p};"), &["ABSTRACT"]),
            (&|p| format!("SIGN BASKET B {p} ~ M.T OBJECTS OF S: o;"), &["FINAL"]),
            (&|p| format!("REFSYSTEM BASKET B {p} ~ M.T OBJECTS OF S: o;"), &["FINAL"]),
            (&|p| format!("STRUCTURE S = PARAMETER q {p} : TEXT*5; END S;"), &["ABSTRACT", "EXTENDED", "FINAL"]),
            (&|p| view(p, ""), &["ABSTRACT", "EXTENDED", "FINAL", "TRANSIENT"]),
            (&|p| view("", &format!("y {p} := C->x;")), &["ABSTRACT", "EXTENDED", "FINAL", "TRANSIENT"]),
            (&|p| view("", &format!("y {p} : TEXT*5 := C->x;")), &["ABSTRACT", "EXTENDED", "FINAL", "TRANSIENT"]),
            (&|p| graphic(p, ""), &["ABSTRACT", "FINAL"]),
            (&|p| graphic("", p), &["ABSTRACT", "EXTENDED", "FINAL"]),
        ];
        for (body, admitted) in constructs {
            assert_eq!(model(&body("")), Ok(()), "{}", body(""));
            for word in WORDS {
                let text = body(&format!("({word})"));
                assert_eq!(model(&text).is_ok(), admitted.contains(&word), "{text}");
            }
        }
        // A run time parameter has no properties.
        assert!(model("PARAMETER q (FINAL) : TEXT*5;").is_err());
    }

    #[test]
    fn syntax_reads_oid_clauses_paths_and_line_forms_as_the_compiler_does() {
        assert_eq!(model("STRUCTURE S = OID AS INTERLIS.UUIDOID; END S; STRUCTURE R = NO OID; END R;"), Ok(()));
        let constraint = |text: &str| class(&format!("MANDATORY CONSTRAINT {text};"));
        for text in ["l->n == \"a\"", "l[1]->n == \"a\"", "l[FIRST]->n == \"a\"", "DEFINED (\\n)", "DEFINED (l->\\n)"] {
            assert_eq!(constraint(text), Ok(()), "{text}");
        }
        // An index is a number, `FIRST` or `LAST`, and a step `\name` takes none.
        for text in ["l[n]->n == \"a\"", "DEFINED (\\n[1])", "DEFINED (\\n[FIRST])", "DEFINED (l->\\n[1])"] {
            assert!(constraint(text).is_err(), "{text}");
        }
        assert_eq!(model("LINE FORM ARC2 : S;"), Ok(()));
        assert!(model("LINE FORM ARC2 : M.S;").is_err());
    }

    #[test]
    fn syntax_names_an_association_without_a_name_by_its_own_roles() {
        let topic = |text: &str| model(&format!("TOPIC T = {text} END T;"));
        for text in [
            "ASSOCIATION = z -- C; bee -- D; c -- E; END zbeec;",
            "ASSOCIATION = a -- C; bee -- D; END;",
            "ASSOCIATION EXTENDS A = a (EXTENDED) -- C; END a;",
            "ASSOCIATION EXTENDS A = bee (EXTENDED) -- D; a (EXTENDED) -- C; END beea;",
            "ASSOCIATION EXTENDS A = END;",
        ] {
            assert_eq!(topic(text), Ok(()), "{text}");
        }
        for text in ["ASSOCIATION = a -- C; bee -- D; END beea;", "ASSOCIATION EXTENDS A = END A;"] {
            assert!(topic(text).is_err(), "{text}");
        }
    }

    #[test]
    fn syntax_does_not_overflow_the_stack_on_deep_nesting() {
        let deep = |open: &str, close: &str| {
            class(&format!("x : 0 .. 9; MANDATORY CONSTRAINT {}x == 1{};", open.repeat(5000), close.repeat(5000)))
        };
        assert!(deep("(", ")").unwrap_err().contains("nests deeper"));
        let enums = format!("DOMAIN D = {}a{};", "(a ".repeat(5000), ")".repeat(5000));
        assert!(model(&enums).unwrap_err().contains("nests deeper"));
        let types = format!("x : {}TEXT*5{};", "ATTRIBUTE RESTRICTION (".repeat(5000), ")".repeat(5000));
        assert!(class(&types).unwrap_err().contains("nests deeper"));
    }
}
