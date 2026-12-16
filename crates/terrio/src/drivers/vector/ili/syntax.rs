// SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
// SPDX-License-Identifier: MIT

//! Whether the text of an `.ili` file is INTERLIS 2.3, rule by rule of the syntax of the reference
//! manual (edition 2006-04-13, chapter 2), including what the typing of a transfer does not need:
//! units, functions, views, graphics, constraints and expressions. It reads no meaning (not whether a
//! name is defined), only whether the tokens form the language, as the compiler of the language does
//! before it looks at the meaning.
//!
//! Written from the manual; no code is translated.

use super::{Tok, reserved};

type Res<T> = std::result::Result<T, String>;

/// `Ok` when the tokens of a file (with the line of each) are an INTERLIS 2.3 description.
pub(super) fn check(tokens: &[(Tok, u32)], end: u32) -> Res<()> {
    let mut s = Syntax { t: tokens, i: 0, end, depth: 0 };
    s.description()
}

/// The reserved words that ili2c 5.6.3 reads as names after `INTERLIS.`: the definitions of the
/// predefined model that are spelled as a reserved word.
const PREDEFINED: [&str; 8] = ["BOOLEAN", "HALIGNMENT", "METAOBJECT", "NAME", "REFSYSTEM", "SIGN", "URI", "VALIGNMENT"];

/// The deepest expression, enumeration or type read; deeper is an error and not a stack overflow.
const MAX_DEPTH: usize = 64;

struct Syntax<'a> {
    t: &'a [(Tok, u32)],
    i: usize,
    end: u32,
    depth: usize,
}

impl Syntax<'_> {
    // -----------------------------------------------------------------------------------------
    // Tokens

    fn fail<T>(&self, what: &str) -> Res<T> {
        let line = self.t.get(self.i).map_or(self.end, |t| t.1);
        Err(format!("line {line}: {what}"))
    }

    fn peek(&self) -> Option<&Tok> {
        self.t.get(self.i).map(|t| &t.0)
    }

    fn at(&self, k: usize) -> Option<&Tok> {
        self.t.get(self.i + k).map(|t| &t.0)
    }

    fn is(&self, kw: &str) -> bool {
        matches!(self.peek(), Some(Tok::Id(k)) if k == kw)
    }

    fn is_at(&self, k: usize, kw: &str) -> bool {
        matches!(self.at(k), Some(Tok::Id(x)) if x == kw)
    }

    fn sym(&self, s: &str) -> bool {
        matches!(self.peek(), Some(Tok::Sym(x)) if *x == s)
    }

    fn sym_at(&self, k: usize, s: &str) -> bool {
        matches!(self.at(k), Some(Tok::Sym(x)) if *x == s)
    }

    fn eat(&mut self, kw: &str) -> bool {
        let found = self.is(kw);
        self.i += usize::from(found);
        found
    }

    fn eat_sym(&mut self, s: &str) -> bool {
        let found = self.sym(s);
        self.i += usize::from(found);
        found
    }

    fn want(&mut self, kw: &str) -> Res<()> {
        if self.eat(kw) { Ok(()) } else { self.fail(&format!("`{kw}` is expected")) }
    }

    fn want_sym(&mut self, s: &str) -> Res<()> {
        if self.eat_sym(s) { Ok(()) } else { self.fail(&format!("`{s}` is expected")) }
    }

    fn enter(&mut self) -> Res<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH { self.fail("nested too deep") } else { Ok(()) }
    }

    fn leave(&mut self) {
        self.depth -= 1;
    }

    /// A name: not a reserved word.
    fn name(&mut self) -> Res<()> {
        match self.peek() {
            Some(Tok::Id(k)) if !reserved(k) => {
                self.i += 1;
                Ok(())
            }
            _ => self.fail("a name is expected"),
        }
    }

    fn is_name(&self) -> bool {
        matches!(self.peek(), Some(Tok::Id(k)) if !reserved(k))
    }

    fn is_name_at(&self, k: usize) -> bool {
        matches!(self.at(k), Some(Tok::Id(x)) if !reserved(x))
    }

    fn string(&mut self) -> Res<()> {
        if matches!(self.peek(), Some(Tok::Str(_))) {
            self.i += 1;
            Ok(())
        } else {
            self.fail("a string is expected")
        }
    }

    /// `[Model.[Topic.]]Name`: the first part may be `INTERLIS`, the rest are names. After `INTERLIS.`
    /// the reserved words that name a definition of the predefined model are names too
    /// (`INTERLIS.URI`, `INTERLIS.BOOLEAN`, ...), as ili2c 5.6.3 reads them.
    fn reference(&mut self) -> Res<()> {
        if self.is("INTERLIS") {
            // The name of the model alone is not a reference to anything in it.
            self.i += 1;
            let predefined = matches!(self.at(1), Some(Tok::Id(k)) if PREDEFINED.contains(&k.as_str()));
            if !(self.sym(".") && (self.is_name_at(1) || predefined)) {
                return self.fail("`INTERLIS` is followed by `.` and a name");
            }
            self.i += 2;
        } else {
            self.name()?;
        }
        while self.sym(".") && self.is_name_at(1) {
            self.i += 2;
        }
        Ok(())
    }

    /// A whole number of digits.
    fn pos_number(&mut self) -> Res<()> {
        match self.peek() {
            Some(Tok::Num(n)) if n.bytes().all(|b| b.is_ascii_digit()) => {
                self.i += 1;
                Ok(())
            }
            _ => self.fail("a whole number is expected"),
        }
    }

    fn is_number(&self) -> bool {
        matches!(self.peek(), Some(Tok::Num(_)))
            || (matches!(self.peek(), Some(Tok::Sym("-" | "+"))) && matches!(self.at(1), Some(Tok::Num(_))))
    }

    /// `PI`, `LNBASE` or a number: a constant, which a range of values is not made of.
    fn dec_const(&mut self) -> Res<()> {
        if self.eat("PI") || self.eat("LNBASE") {
            return Ok(());
        }
        self.dec()
    }

    /// `[+|-]Number`.
    fn dec(&mut self) -> Res<()> {
        if self.sym("-") || self.sym("+") {
            self.i += 1;
        }
        match self.peek() {
            Some(Tok::Num(_)) => {
                self.i += 1;
                Ok(())
            }
            _ => self.fail("a number is expected"),
        }
    }

    /// `(A, B)` after a construct: each one of `allowed`.
    fn properties(&mut self, allowed: &[&str]) -> Res<()> {
        if !self.eat_sym("(") {
            return Ok(());
        }
        loop {
            match self.peek() {
                Some(Tok::Id(k)) if allowed.contains(&k.as_str()) => self.i += 1,
                _ => return self.fail("a property that this construct does not have"),
            }
            if !self.eat_sym(",") {
                break;
            }
        }
        self.want_sym(")")
    }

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

    // -----------------------------------------------------------------------------------------
    // Models

    fn description(&mut self) -> Res<()> {
        self.want("INTERLIS")?;
        match self.peek() {
            Some(Tok::Num(v)) if v == "2.3" => self.i += 1,
            _ => return self.fail("only INTERLIS 2.3 is read"),
        }
        self.want_sym(";")?;
        while self.peek().is_some() {
            self.model()?;
        }
        Ok(())
    }

    fn model(&mut self) -> Res<()> {
        self.eat("CONTRACTED");
        let _ = self.eat("TYPE") || self.eat("REFSYSTEM") || self.eat("SYMBOLOGY");
        self.want("MODEL")?;
        let name = self.i;
        self.name()?;
        if self.eat_sym("(") {
            self.name()?;
            self.want_sym(")")?;
        }
        self.want("AT")?;
        self.string()?;
        self.want("VERSION")?;
        self.string()?;
        if self.eat("TRANSLATION") {
            self.want("OF")?;
            self.name()?;
            self.want_sym("[")?;
            self.string()?;
            self.want_sym("]")?;
        }
        self.want_sym("=")?;
        while self.eat("IMPORTS") {
            loop {
                self.eat("UNQUALIFIED");
                // A model name: the predefined one is `INTERLIS`.
                if !self.eat("INTERLIS") {
                    self.name()?;
                }
                if !self.eat_sym(",") {
                    break;
                }
            }
            self.want_sym(";")?;
        }
        loop {
            if self.is("END") {
                break;
            }
            if self.peek().is_none() {
                return self.fail("the model does not end (`END` is missing)");
            }
            if self.is("TOPIC") || (self.is("VIEW") && self.is_at(1, "TOPIC")) {
                self.topic()?;
            } else if self.is("LINE") {
                self.line_forms()?;
            } else if self.is("PARAMETER") {
                self.run_time_parameters()?;
            } else {
                self.definition(false)?;
            }
        }
        self.want("END")?;
        self.same_name(name)?;
        self.want_sym(".")
    }

    /// The name after `END` is the one of the definition that starts at token `at`.
    fn same_name(&mut self, at: usize) -> Res<()> {
        if self.t.get(self.i).map(|t| &t.0) == self.t.get(at).map(|t| &t.0) && matches!(self.t.get(at), Some((Tok::Id(_), _))) {
            self.i += 1;
            Ok(())
        } else {
            self.fail("`END` is followed by the name of what it ends")
        }
    }

    fn topic(&mut self) -> Res<()> {
        self.eat("VIEW");
        self.want("TOPIC")?;
        let name = self.i;
        self.name()?;
        self.properties(&["ABSTRACT", "FINAL"])?;
        if self.eat("EXTENDS") {
            self.reference()?;
        }
        self.want_sym("=")?;
        if self.is("BASKET") {
            self.i += 1;
            self.want("OID")?;
            self.want("AS")?;
            self.reference()?;
            self.want_sym(";")?;
        }
        if self.is("OID") {
            self.i += 1;
            self.want("AS")?;
            self.reference()?;
            self.want_sym(";")?;
        }
        while self.eat("DEPENDS") {
            self.want("ON")?;
            loop {
                self.reference()?;
                if !self.eat_sym(",") {
                    break;
                }
            }
            self.want_sym(";")?;
        }
        while !self.is("END") {
            if self.peek().is_none() {
                return self.fail("the topic does not end (`END` is missing)");
            }
            self.definition(true)?;
        }
        self.want("END")?;
        self.same_name(name)?;
        self.want_sym(";")
    }

    /// A definition of a model or of a topic.
    fn definition(&mut self, in_topic: bool) -> Res<()> {
        match self.peek() {
            Some(Tok::Id(k)) => match k.as_str() {
                "SIGN" | "REFSYSTEM" => self.basket(),
                "UNIT" => self.units(),
                "FUNCTION" => self.function(),
                "DOMAIN" => self.domains(),
                "CLASS" | "STRUCTURE" => self.class(),
                "ASSOCIATION" if in_topic => self.association(),
                "CONSTRAINTS" if in_topic => self.constraints_of(),
                "VIEW" if in_topic => self.view(),
                "GRAPHIC" if in_topic => self.graphic(),
                _ => self.fail("a definition is expected"),
            },
            _ => self.fail("a definition is expected"),
        }
    }

    fn line_forms(&mut self) -> Res<()> {
        self.want("LINE")?;
        self.want("FORM")?;
        while self.is_name() {
            self.name()?;
            self.want_sym(":")?;
            self.reference()?;
            self.want_sym(";")?;
        }
        Ok(())
    }

    fn run_time_parameters(&mut self) -> Res<()> {
        self.want("PARAMETER")?;
        while self.is_name() {
            self.name()?;
            self.want_sym(":")?;
            self.attribute_type()?;
            self.want_sym(";")?;
        }
        Ok(())
    }

    fn basket(&mut self) -> Res<()> {
        self.i += 1;
        self.want("BASKET")?;
        self.name()?;
        self.properties(&["FINAL"])?;
        if self.eat("EXTENDS") {
            self.reference()?;
        }
        self.want_sym("~")?;
        self.reference()?;
        while self.eat("OBJECTS") {
            self.want("OF")?;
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

    // -----------------------------------------------------------------------------------------
    // Units, functions, domains

    fn units(&mut self) -> Res<()> {
        self.want("UNIT")?;
        while self.is_name() {
            self.name()?;
            if self.eat_sym("(") {
                self.want("ABSTRACT")?;
                self.want_sym(")")?;
            } else if self.eat_sym("[") {
                self.name()?;
                self.want_sym("]")?;
            }
            if self.eat("EXTENDS") {
                self.reference()?;
            }
            if self.eat_sym("=") {
                if self.eat_sym("(") {
                    self.reference()?;
                    while self.eat_sym("*") || self.eat_sym("/") {
                        self.reference()?;
                    }
                    self.want_sym(")")?;
                } else {
                    if self.eat("FUNCTION") {
                        // The explanation between `//` is a comment to the reader of the tokens.
                    } else if self.is_number() || self.is("PI") || self.is("LNBASE") {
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

    fn function(&mut self) -> Res<()> {
        self.want("FUNCTION")?;
        self.name()?;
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
        self.argument_type()?;
        self.want_sym(";")
    }

    fn argument_type(&mut self) -> Res<()> {
        if self.eat("OBJECT") || self.eat("OBJECTS") {
            self.want("OF")?;
            return self.restricted_class_or_association();
        }
        if self.eat("ENUMVAL") || self.eat("ENUMTREEVAL") {
            return Ok(());
        }
        self.attribute_type()
    }

    fn domains(&mut self) -> Res<()> {
        self.want("DOMAIN")?;
        while self.is_name() {
            self.name()?;
            self.properties(&["ABSTRACT", "FINAL"])?;
            if self.eat("EXTENDS") {
                self.reference()?;
            }
            self.want_sym("=")?;
            if self.eat("MANDATORY") {
                if !self.sym(";") {
                    self.ty()?;
                }
            } else {
                self.ty()?;
            }
            self.want_sym(";")?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Types

    fn starts_type(&self) -> bool {
        match self.peek() {
            Some(Tok::Id(k)) => matches!(
                k.as_str(),
                "TEXT"
                    | "MTEXT"
                    | "NAME"
                    | "URI"
                    | "ALL"
                    | "HALIGNMENT"
                    | "VALIGNMENT"
                    | "BOOLEAN"
                    | "NUMERIC"
                    | "FORMAT"
                    | "COORD"
                    | "OID"
                    | "BLACKBOX"
                    | "CLASS"
                    | "STRUCTURE"
                    | "ATTRIBUTE"
                    | "DIRECTED"
                    | "POLYLINE"
                    | "SURFACE"
                    | "AREA"
            ),
            Some(Tok::Sym("(") | Tok::Str(_)) => true,
            _ => self.is_number(),
        }
    }

    fn ty(&mut self) -> Res<()> {
        self.enter()?;
        let done = self.ty_inner();
        self.leave();
        done
    }

    fn ty_inner(&mut self) -> Res<()> {
        if self.sym("(") {
            self.enumeration()?;
            let _ = self.eat("ORDERED") || self.eat("CIRCULAR");
            return Ok(());
        }
        if self.is_number() || self.is("NUMERIC") {
            return self.numeric();
        }
        if matches!(self.peek(), Some(Tok::Str(_))) {
            // The range of a formatted type alone, as in `Angle_DMS_90 EXTENDS Angle_DMS = "-90:00:00.000" ..
            // "90:00:00.000";` of the reference manual's `CoordSys` model; ili2c 5.6.3 reads it as a type.
            self.string()?;
            self.want_sym("..")?;
            return self.string();
        }
        let Some(Tok::Id(k)) = self.peek() else {
            return self.fail("a type is expected");
        };
        match k.clone().as_str() {
            "TEXT" | "MTEXT" => {
                self.i += 1;
                if self.eat_sym("*") {
                    self.pos_number()?;
                }
                Ok(())
            }
            "NAME" | "URI" | "HALIGNMENT" | "VALIGNMENT" | "BOOLEAN" => {
                self.i += 1;
                Ok(())
            }
            "ALL" => {
                self.i += 1;
                self.want("OF")?;
                self.reference()
            }
            "FORMAT" => self.format(),
            "COORD" => self.coord(),
            "OID" => {
                self.i += 1;
                if self.eat("ANY") {
                    Ok(())
                } else if self.is("TEXT") || self.is("MTEXT") || self.is("NAME") || self.is("URI") {
                    self.ty_inner()
                } else {
                    self.numeric()
                }
            }
            "BLACKBOX" => {
                self.i += 1;
                if self.eat("XML") || self.eat("BINARY") { Ok(()) } else { self.fail("`XML` or `BINARY` is expected") }
            }
            "CLASS" | "STRUCTURE" => {
                self.i += 1;
                self.restriction()
            }
            "ATTRIBUTE" => self.attribute_path_type(),
            "DIRECTED" | "POLYLINE" | "SURFACE" | "AREA" => self.line_type(),
            _ => self.fail("a type is expected"),
        }
    }

    /// `RESTRICTION ( Ref { ; Ref } )`, if there is one.
    fn restriction(&mut self) -> Res<()> {
        if self.eat("RESTRICTION") {
            self.want_sym("(")?;
            loop {
                self.reference()?;
                if !self.eat_sym(";") {
                    break;
                }
            }
            self.want_sym(")")?;
        }
        Ok(())
    }

    fn enumeration(&mut self) -> Res<()> {
        self.enter()?;
        self.want_sym("(")?;
        if self.is("FINAL") && self.sym_at(1, ")") {
            self.i += 1;
            self.leave();
            return self.want_sym(")");
        }
        loop {
            self.name()?;
            while self.eat_sym(".") {
                self.name()?;
            }
            if self.sym("(") {
                self.enumeration()?;
            }
            if !self.eat_sym(",") {
                break;
            }
        }
        if self.eat_sym(":") {
            self.want("FINAL")?;
        }
        self.leave();
        self.want_sym(")")
    }

    fn numeric(&mut self) -> Res<()> {
        if !self.eat("NUMERIC") {
            self.dec()?;
            self.want_sym("..")?;
            self.dec()?;
        }
        self.eat("CIRCULAR");
        if self.eat_sym("[") {
            self.reference()?;
            self.want_sym("]")?;
        }
        if self.eat("CLOCKWISE") || self.eat("COUNTERCLOCKWISE") {
            return Ok(());
        }
        if self.eat_sym("{") {
            self.reference()?;
            if self.eat_sym("[") {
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

    fn format(&mut self) -> Res<()> {
        self.want("FORMAT")?;
        if self.eat("BASED") {
            self.want("ON")?;
            self.reference()?;
            self.want_sym("(")?;
            self.eat("INHERITANCE");
            if matches!(self.peek(), Some(Tok::Str(_))) {
                self.i += 1;
            }
            loop {
                self.name()?;
                if self.eat_sym("/") {
                    if matches!(self.peek(), Some(Tok::Num(_))) {
                        self.i += 1;
                    } else {
                        self.reference()?;
                    }
                }
                if matches!(self.peek(), Some(Tok::Str(_))) {
                    self.i += 1;
                    if !self.is_name() {
                        break;
                    }
                } else {
                    break;
                }
            }
            self.want_sym(")")?;
            if matches!(self.peek(), Some(Tok::Str(_))) {
                self.string()?;
                self.want_sym("..")?;
                self.string()?;
            }
            return Ok(());
        }
        self.reference()?;
        self.string()?;
        self.want_sym("..")?;
        self.string()
    }

    fn coord(&mut self) -> Res<()> {
        self.want("COORD")?;
        self.numeric()?;
        let mut axes = 1;
        while self.eat_sym(",") {
            if self.eat("ROTATION") {
                self.pos_number()?;
                self.want_sym("->")?;
                self.pos_number()?;
                break;
            }
            axes += 1;
            if axes > 3 {
                return self.fail("a coordinate has at most 3 axes");
            }
            self.numeric()?;
        }
        Ok(())
    }

    fn attribute_path_type(&mut self) -> Res<()> {
        self.want("ATTRIBUTE")?;
        if self.eat("OF") {
            if self.eat_sym("@") {
                self.name()?;
            } else {
                self.path()?;
            }
        }
        if self.eat("RESTRICTION") {
            self.want_sym("(")?;
            loop {
                self.attribute_type()?;
                if !self.eat_sym(";") {
                    break;
                }
            }
            self.want_sym(")")?;
        }
        Ok(())
    }

    fn line_type(&mut self) -> Res<()> {
        if self.eat("DIRECTED") {
            self.want("POLYLINE")?;
        } else {
            self.i += 1;
        }
        if self.eat("WITH") {
            self.want_sym("(")?;
            loop {
                if !(self.eat("STRAIGHTS") || self.eat("ARCS")) {
                    self.reference()?;
                }
                if !self.eat_sym(",") {
                    break;
                }
            }
            self.want_sym(")")?;
        }
        if self.eat("VERTEX") {
            self.reference()?;
        }
        if self.eat("WITHOUT") {
            self.want("OVERLAPS")?;
            self.want_sym(">")?;
            self.dec()?;
        }
        if self.eat("LINE") {
            self.want("ATTRIBUTES")?;
            self.reference()?;
        }
        Ok(())
    }

    /// `MANDATORY [Type]`, a type, a domain, a reference or a list of structures.
    fn attribute_type(&mut self) -> Res<()> {
        if self.eat("MANDATORY") {
            if self.sym(";") || self.sym(":=") || self.sym(")") {
                return Ok(());
            }
            return self.attribute_kind();
        }
        if self.is("BAG") || self.is("LIST") {
            self.i += 1;
            if self.sym("{") {
                self.cardinality()?;
            }
            self.want("OF")?;
            return self.restricted_structure();
        }
        self.attribute_kind()
    }

    fn attribute_kind(&mut self) -> Res<()> {
        if self.eat("REFERENCE") {
            self.want("TO")?;
            self.properties(&["EXTERNAL"])?;
            return self.restricted_class_or_association();
        }
        if self.starts_type() {
            return self.ty();
        }
        self.restricted_structure()
    }

    /// `(Structure | ANYSTRUCTURE) [RESTRICTION (...)]`; a domain has the same form.
    fn restricted_structure(&mut self) -> Res<()> {
        if !self.eat("ANYSTRUCTURE") {
            self.reference()?;
        }
        self.restriction()
    }

    fn restricted_class_or_association(&mut self) -> Res<()> {
        if !self.eat("ANYCLASS") {
            self.reference()?;
        }
        self.restriction()
    }

    // -----------------------------------------------------------------------------------------
    // Classes, structures and associations

    fn class(&mut self) -> Res<()> {
        let is_class = self.is("CLASS");
        self.i += 1;
        let name = self.i;
        self.name()?;
        self.properties(&["ABSTRACT", "EXTENDED", "FINAL"])?;
        if self.eat("EXTENDS") {
            self.reference()?;
        }
        self.want_sym("=")?;
        if is_class {
            self.object_identifier()?;
        }
        self.eat("ATTRIBUTE");
        while self.is_name() || self.is("CONTINUOUS") || self.is("SUBDIVISION") {
            self.attribute()?;
        }
        while self.is_constraint() {
            self.constraint()?;
        }
        if self.eat("PARAMETER") {
            while self.is_name() {
                self.parameter()?;
            }
        }
        self.want("END")?;
        self.same_name(name)?;
        self.want_sym(";")
    }

    /// `OID AS Domain ;` or `NO OID ;`.
    fn object_identifier(&mut self) -> Res<()> {
        if self.eat("OID") {
            self.want("AS")?;
            self.reference()?;
            self.want_sym(";")
        } else if self.eat("NO") {
            self.want("OID")?;
            self.want_sym(";")
        } else {
            Ok(())
        }
    }

    fn parameter(&mut self) -> Res<()> {
        self.name()?;
        self.properties(&["ABSTRACT", "EXTENDED", "FINAL"])?;
        self.want_sym(":")?;
        if self.eat("METAOBJECT") {
            if self.eat("OF") {
                self.reference()?;
            }
        } else {
            self.attribute_type()?;
        }
        self.want_sym(";")
    }

    fn attribute(&mut self) -> Res<()> {
        if self.eat("CONTINUOUS") {
            self.want("SUBDIVISION")?;
        } else {
            self.eat("SUBDIVISION");
        }
        self.name()?;
        self.properties(&["ABSTRACT", "EXTENDED", "FINAL", "TRANSIENT"])?;
        self.want_sym(":")?;
        self.attribute_type()?;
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

    fn association(&mut self) -> Res<()> {
        self.want("ASSOCIATION")?;
        let name = self.i;
        let named = self.is_name();
        if named {
            self.name()?;
        }
        self.properties(&["ABSTRACT", "EXTENDED", "FINAL", "OID"])?;
        if self.eat("EXTENDS") {
            self.reference()?;
        }
        if self.eat("DERIVED") {
            self.want("FROM")?;
            self.renamed_viewable()?;
        }
        self.want_sym("=")?;
        self.object_identifier()?;
        while self.role_ahead() {
            self.role()?;
        }
        self.eat("ATTRIBUTE");
        while self.is_name() || self.is("CONTINUOUS") || self.is("SUBDIVISION") {
            self.attribute()?;
        }
        if self.eat("CARDINALITY") {
            self.want_sym("=")?;
            self.cardinality()?;
            self.want_sym(";")?;
        }
        while self.is_constraint() {
            self.constraint()?;
        }
        self.want("END")?;
        // The name after `END` is optional, whether or not the association has one.
        if !self.sym(";") {
            if !named {
                return self.fail("an association without a name ends with `END ;`");
            }
            self.same_name(name)?;
        }
        self.want_sym(";")
    }

    /// Whether the next tokens are a role: a name, its properties and an arrow.
    fn role_ahead(&self) -> bool {
        if !self.is_name() {
            return false;
        }
        let mut k = 1;
        if self.sym_at(k, "(") {
            while !self.sym_at(k, ")") {
                if self.at(k).is_none() {
                    return false;
                }
                k += 1;
            }
            k += 1;
        }
        self.sym_at(k, "--") || self.sym_at(k, "-<>") || self.sym_at(k, "-<#>")
    }

    fn role(&mut self) -> Res<()> {
        self.name()?;
        self.properties(&["ABSTRACT", "EXTENDED", "FINAL", "HIDING", "ORDERED", "EXTERNAL"])?;
        if !(self.eat_sym("--") || self.eat_sym("-<>") || self.eat_sym("-<#>")) {
            return self.fail("an arrow `--`, `-<>` or `-<#>` is expected");
        }
        if self.sym("{") {
            self.cardinality()?;
        }
        loop {
            self.restricted_class_or_association()?;
            if !self.eat("OR") {
                break;
            }
        }
        if self.eat_sym(":=") {
            self.factor()?;
        }
        self.want_sym(";")
    }

    // -----------------------------------------------------------------------------------------
    // Constraints and expressions

    fn is_constraint(&self) -> bool {
        self.is("MANDATORY") || self.is("CONSTRAINT") || self.is("EXISTENCE") || self.is("UNIQUE") || self.is("SET")
    }

    fn constraints_of(&mut self) -> Res<()> {
        self.want("CONSTRAINTS")?;
        self.want("OF")?;
        self.reference()?;
        self.want_sym("=")?;
        while self.is_constraint() {
            self.constraint()?;
        }
        self.want("END")?;
        self.want_sym(";")
    }

    fn constraint(&mut self) -> Res<()> {
        if self.eat("MANDATORY") {
            self.want("CONSTRAINT")?;
            self.expression()?;
        } else if self.eat("CONSTRAINT") {
            if !(self.eat_sym("<=") || self.eat_sym(">=")) {
                return self.fail("`<=` or `>=` is expected");
            }
            self.dec()?;
            self.want_sym("%")?;
            self.expression()?;
        } else if self.eat("EXISTENCE") {
            self.want("CONSTRAINT")?;
            self.path()?;
            self.want("REQUIRED")?;
            self.want("IN")?;
            loop {
                self.reference()?;
                self.want_sym(":")?;
                self.path()?;
                if !self.eat("OR") {
                    break;
                }
            }
        } else if self.eat("UNIQUE") {
            if self.eat("WHERE") {
                self.expression()?;
                self.want_sym(":")?;
            }
            if self.eat_sym("(") {
                self.want("LOCAL")?;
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
                    self.path()?;
                    if !self.eat_sym(",") {
                        break;
                    }
                }
            }
        } else {
            self.want("SET")?;
            self.want("CONSTRAINT")?;
            if self.eat("WHERE") {
                self.expression()?;
                self.want_sym(":")?;
            }
            self.expression()?;
        }
        self.want_sym(";")
    }

    fn expression(&mut self) -> Res<()> {
        self.enter()?;
        let done = self.term();
        self.leave();
        done
    }

    fn term(&mut self) -> Res<()> {
        self.and_term()?;
        while self.eat("OR") {
            self.and_term()?;
        }
        Ok(())
    }

    fn and_term(&mut self) -> Res<()> {
        self.comparison()?;
        while self.eat("AND") {
            self.comparison()?;
        }
        Ok(())
    }

    fn comparison(&mut self) -> Res<()> {
        self.predicate()?;
        if ["==", "!=", "<>", "<=", ">=", "<", ">"].iter().any(|s| self.sym(s)) {
            self.i += 1;
            self.predicate()?;
        }
        Ok(())
    }

    fn predicate(&mut self) -> Res<()> {
        if self.is("DEFINED") {
            self.i += 1;
            self.want_sym("(")?;
            self.factor()?;
            return self.want_sym(")");
        }
        let not = self.eat("NOT");
        if self.sym("(") {
            self.i += 1;
            self.expression()?;
            return self.want_sym(")");
        }
        if not {
            return self.fail("`(` is expected after `NOT`");
        }
        self.factor()
    }

    fn factor(&mut self) -> Res<()> {
        self.enter()?;
        let done = self.factor_inner();
        self.leave();
        done
    }

    fn factor_inner(&mut self) -> Res<()> {
        match self.peek() {
            Some(Tok::Str(_)) => {
                self.i += 1;
                Ok(())
            }
            Some(Tok::Sym("#")) => {
                self.i += 1;
                if self.eat("OTHERS") {
                    return Ok(());
                }
                self.name()?;
                while self.eat_sym(".") {
                    if !self.eat("OTHERS") {
                        self.name()?;
                    }
                }
                Ok(())
            }
            Some(Tok::Sym(">")) => {
                self.i += 1;
                self.reference()
            }
            Some(Tok::Sym(">>")) => {
                self.i += 1;
                self.reference()?;
                if self.eat_sym("->") {
                    self.name()?;
                }
                Ok(())
            }
            Some(Tok::Sym("-" | "+")) | Some(Tok::Num(_)) => self.number_constant(),
            Some(Tok::Id(k)) => match k.as_str() {
                "UNDEFINED" => {
                    self.i += 1;
                    Ok(())
                }
                "PI" | "LNBASE" => self.number_constant(),
                "PARAMETER" => {
                    self.i += 1;
                    self.reference()
                }
                "INSPECTION" | "AREA" => {
                    self.eat("AREA");
                    self.want("INSPECTION")?;
                    if !self.is("OF") {
                        self.reference()?;
                    }
                    if self.eat("OF") {
                        self.path()?;
                    }
                    Ok(())
                }
                _ => {
                    // A function call is a reference followed by `(`; otherwise a path.
                    let before = self.i;
                    if self.is("INTERLIS") || self.is_name() {
                        self.reference()?;
                        if self.sym("(") {
                            return self.call();
                        }
                        self.i = before;
                    }
                    self.path()
                }
            },
            _ => self.fail("a value is expected"),
        }
    }

    fn number_constant(&mut self) -> Res<()> {
        self.dec_const()?;
        if self.eat_sym("[") {
            self.reference()?;
            self.want_sym("]")?;
        }
        Ok(())
    }

    fn call(&mut self) -> Res<()> {
        self.want_sym("(")?;
        loop {
            if self.eat("ALL") {
                if self.eat_sym("(") {
                    self.restricted_class_or_association()?;
                    self.want_sym(")")?;
                }
            } else {
                self.expression()?;
            }
            if !self.eat_sym(",") {
                break;
            }
        }
        self.want_sym(")")
    }

    /// `PathEl { -> PathEl }`.
    fn path(&mut self) -> Res<()> {
        loop {
            if self.eat("THIS") || self.eat("THISAREA") || self.eat("THATAREA") || self.eat("PARENT") || self.eat("AGGREGATES") {
            } else {
                self.eat_sym("\\");
                self.name()?;
                if self.eat_sym("[") {
                    if !(self.eat("FIRST") || self.eat("LAST")) {
                        if matches!(self.peek(), Some(Tok::Num(_))) {
                            self.pos_number()?;
                        } else {
                            self.name()?;
                        }
                    }
                    self.want_sym("]")?;
                }
            }
            if !self.eat_sym("->") {
                return Ok(());
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Views and graphics

    fn renamed_viewable(&mut self) -> Res<()> {
        if self.is_name() && self.sym_at(1, "~") {
            self.i += 2;
        }
        self.reference()
    }

    fn view(&mut self) -> Res<()> {
        self.want("VIEW")?;
        let name = self.i;
        self.name()?;
        self.properties(&["ABSTRACT", "EXTENDED", "FINAL", "TRANSIENT"])?;
        if self.eat("EXTENDS") {
            self.reference()?;
        } else if !self.sym("=") && !self.is("BASE") && !self.is("WHERE") {
            self.formation()?;
            self.want_sym(";")?;
        }
        while self.eat("BASE") {
            self.name()?;
            self.want("EXTENDED")?;
            self.want("BY")?;
            loop {
                self.renamed_viewable()?;
                if !self.eat_sym(",") {
                    break;
                }
            }
        }
        while self.eat("WHERE") {
            self.expression()?;
            self.want_sym(";")?;
        }
        self.want_sym("=")?;
        self.eat("ATTRIBUTE");
        loop {
            if self.eat("ALL") {
                self.want("OF")?;
                self.name()?;
                self.want_sym(";")?;
            } else if self.is_name() {
                self.view_attribute()?;
            } else {
                break;
            }
        }
        while self.is_constraint() {
            self.constraint()?;
        }
        self.want("END")?;
        self.same_name(name)?;
        self.want_sym(";")
    }

    /// An attribute of a view: `Name : Type ;` like a class, or `Name := Factor ;`.
    fn view_attribute(&mut self) -> Res<()> {
        let start = self.i;
        self.name()?;
        self.properties(&["ABSTRACT", "EXTENDED", "FINAL", "TRANSIENT"])?;
        if self.eat_sym(":=") {
            self.factor()?;
            return self.want_sym(";");
        }
        self.i = start;
        self.attribute()
    }

    fn formation(&mut self) -> Res<()> {
        if self.eat("PROJECTION") {
            self.want("OF")?;
            self.renamed_viewable()
        } else if self.eat("JOIN") {
            self.want("OF")?;
            self.renamed_viewable()?;
            // The manual's `(* , ... *)`: at least one more.
            self.want_sym(",")?;
            loop {
                self.renamed_viewable()?;
                if self.eat_sym("(") {
                    self.want("OR")?;
                    self.want("NULL")?;
                    self.want_sym(")")?;
                }
                if !self.eat_sym(",") {
                    break;
                }
            }
            Ok(())
        } else if self.eat("UNION") {
            self.want("OF")?;
            self.renamed_viewable()?;
            self.want_sym(",")?;
            loop {
                self.renamed_viewable()?;
                if !self.eat_sym(",") {
                    break;
                }
            }
            Ok(())
        } else if self.eat("AGGREGATION") {
            self.want("OF")?;
            self.renamed_viewable()?;
            if self.eat("EQUAL") {
                self.want_sym("(")?;
                loop {
                    self.path()?;
                    if !self.eat_sym(",") {
                        break;
                    }
                }
                self.want_sym(")")
            } else {
                self.want("ALL")
            }
        } else {
            self.eat("AREA");
            self.want("INSPECTION")?;
            self.want("OF")?;
            self.renamed_viewable()?;
            self.want_sym("->")?;
            self.name()?;
            while self.eat_sym("->") {
                self.name()?;
            }
            Ok(())
        }
    }

    fn graphic(&mut self) -> Res<()> {
        self.want("GRAPHIC")?;
        let name = self.i;
        self.name()?;
        self.properties(&["ABSTRACT", "FINAL"])?;
        if self.eat("EXTENDS") {
            self.reference()?;
        }
        if self.eat("BASED") {
            self.want("ON")?;
            self.reference()?;
        }
        self.want_sym("=")?;
        while self.eat("WHERE") {
            self.expression()?;
            self.want_sym(";")?;
        }
        while self.is_name() {
            self.drawing_rule()?;
        }
        self.want("END")?;
        self.same_name(name)?;
        self.want_sym(";")
    }

    fn drawing_rule(&mut self) -> Res<()> {
        self.name()?;
        self.properties(&["ABSTRACT", "EXTENDED", "FINAL"])?;
        if self.eat("OF") {
            self.reference()?;
        }
        self.want_sym(":")?;
        loop {
            if self.eat("WHERE") {
                self.expression()?;
            }
            self.want_sym("(")?;
            loop {
                self.name()?;
                self.want_sym(":=")?;
                if self.eat_sym("{") {
                    self.reference()?;
                    self.want_sym("}")?;
                } else if self.eat("ACCORDING") {
                    self.path()?;
                    self.want_sym("(")?;
                    loop {
                        if self.eat_sym("{") {
                            self.reference()?;
                            self.want_sym("}")?;
                        } else {
                            self.factor()?;
                        }
                        self.want("WHEN")?;
                        self.want("IN")?;
                        self.enumeration_constant()?;
                        if self.eat_sym("..") {
                            self.enumeration_constant()?;
                        }
                        if !self.eat_sym(",") {
                            break;
                        }
                    }
                    self.want_sym(")")?;
                } else {
                    self.factor()?;
                }
                if !self.eat_sym(";") {
                    break;
                }
            }
            self.want_sym(")")?;
            if !self.eat_sym(",") {
                break;
            }
        }
        self.want_sym(";")
    }

    fn enumeration_constant(&mut self) -> Res<()> {
        self.want_sym("#")?;
        if self.eat("OTHERS") {
            return Ok(());
        }
        self.name()?;
        while self.eat_sym(".") {
            if !self.eat("OTHERS") {
                self.name()?;
            }
        }
        Ok(())
    }
}
