// Written to match the behavior of:
//   GDAL v3.13.3:
//     swig/python/gdal-utils/osgeo_utils/gdal_calc.py
//   Python n/a:
//     expression grammar
// No code is translated from these sources.

//! The expression language of [`calc`](super::calc): a parser for the subset of Python syntax
//! `gdal_calc.py` expressions use.
//!
//! Operators, by increasing precedence: `or`; `and`; `not`; comparisons (`<`, `<=`, `>`, `>=`,
//! `==`, `!=`, chainable); `|`; `^`; `&`; `+`, `-`; `*`, `/`, `//`, `%`; unary `+`, `-`, `~`;
//! `**` (right-associative). Operands are numbers, names (inputs and constants), calls of
//! functions (`where(c, a, b)`, `sqrt(x)`... also written `numpy.sqrt` or `np.sqrt`) and the
//! `.astype(type)` method.

use crate::{Error, Result};

/// A parsed expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// An integer literal.
    Int(i128),
    /// A floating-point literal.
    Float(f64),
    /// `True` or `False`.
    Bool(bool),
    /// A name: an input or a constant.
    Name(String),
    /// A unary operator.
    Unary(UnaryOp, Box<Expr>),
    /// A binary operator.
    Binary(BinOp, Box<Expr>, Box<Expr>),
    /// A chain of comparisons `a < b <= c`.
    Compare(Box<Expr>, Vec<(CmpOp, Expr)>),
    /// `a and b and ...`.
    And(Vec<Expr>),
    /// `a or b or ...`.
    Or(Vec<Expr>),
    /// `not a`.
    Not(Box<Expr>),
    /// A function call, with positional and keyword arguments.
    Call(String, Vec<Expr>, Vec<(String, Expr)>),
}

/// Unary operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    /// `-x`.
    Neg,
    /// `+x`.
    Pos,
    /// `~x`.
    Invert,
}

/// Binary operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    /// `+`.
    Add,
    /// `-`.
    Sub,
    /// `*`.
    Mul,
    /// `/`.
    Div,
    /// `//`.
    FloorDiv,
    /// `%`.
    Mod,
    /// `**`.
    Pow,
    /// `&`.
    BitAnd,
    /// `|`.
    BitOr,
    /// `^`.
    BitXor,
}

/// Comparison operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CmpOp {
    /// `<`.
    Lt,
    /// `<=`.
    Le,
    /// `>`.
    Gt,
    /// `>=`.
    Ge,
    /// `==`.
    Eq,
    /// `!=`.
    Ne,
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Int(i128),
    Float(f64),
    Ident(String),
    Op(&'static str),
    LParen,
    RParen,
    Comma,
    Dot,
    End,
}

fn tokenize(s: &str) -> Result<Vec<Tok>> {
    let b = s.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    let err = |msg: String| Error::InvalidArgument(format!("invalid expression '{s}': {msg}"));
    while i < b.len() {
        let c = b[i] as char;
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c.is_ascii_digit() || (c == '.' && i + 1 < b.len() && b[i + 1].is_ascii_digit()) {
            let start = i;
            let mut float = false;
            if c == '0' && i + 1 < b.len() && matches!(b[i + 1], b'x' | b'X' | b'o' | b'O' | b'b' | b'B') {
                let radix = match b[i + 1] {
                    b'x' | b'X' => 16,
                    b'o' | b'O' => 8,
                    _ => 2,
                };
                i += 2;
                let ds = i;
                while i < b.len() && (b[i] as char).is_ascii_alphanumeric() || i < b.len() && b[i] == b'_' {
                    i += 1;
                }
                let digits: String = s[ds..i].chars().filter(|c| *c != '_').collect();
                let v = i128::from_str_radix(&digits, radix).map_err(|_| err(format!("bad number '{}'", &s[start..i])))?;
                out.push(Tok::Int(v));
                continue;
            }
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'_') {
                i += 1;
            }
            if i < b.len() && b[i] == b'.' {
                float = true;
                i += 1;
                while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'_') {
                    i += 1;
                }
            }
            if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
                let mut k = i + 1;
                if k < b.len() && (b[k] == b'+' || b[k] == b'-') {
                    k += 1;
                }
                if k < b.len() && b[k].is_ascii_digit() {
                    float = true;
                    i = k;
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            let text: String = s[start..i].chars().filter(|c| *c != '_').collect();
            if float {
                out.push(Tok::Float(text.parse().map_err(|_| err(format!("bad number '{text}'")))?));
            } else {
                match text.parse::<i128>() {
                    Ok(v) => out.push(Tok::Int(v)),
                    Err(_) => out.push(Tok::Float(text.parse().map_err(|_| err(format!("bad number '{text}'")))?)),
                }
            }
            continue;
        }
        if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < b.len() && ((b[i] as char).is_alphanumeric() || b[i] == b'_' || b[i] >= 0x80) {
                i += 1;
            }
            out.push(Tok::Ident(s[start..i].to_string()));
            continue;
        }
        let rest = &s[i..];
        let op = ["**", "//", "<=", ">=", "==", "!=", "+", "-", "*", "/", "%", "<", ">", "&", "|", "^", "~", "="]
            .into_iter()
            .find(|o| rest.starts_with(o));
        match (c, op) {
            ('(', _) => out.push(Tok::LParen),
            (')', _) => out.push(Tok::RParen),
            (',', _) => out.push(Tok::Comma),
            ('.', _) => out.push(Tok::Dot),
            (_, Some(o)) => {
                out.push(Tok::Op(o));
                i += o.len();
                continue;
            }
            _ => return Err(err(format!("unexpected character '{c}'"))),
        }
        i += 1;
    }
    out.push(Tok::End);
    Ok(out)
}

/// Positional and keyword arguments of a call.
type Args = (Vec<Expr>, Vec<(String, Expr)>);

/// Maximum recursive nesting and operator-chain depth accepted by the expression parser (bounded
/// to stay well within 2 MiB debug/WASM stacks across all precedence tiers).
const MAX_DEPTH: usize = 64;

struct Parser<'a> {
    toks: Vec<Tok>,
    pos: usize,
    src: &'a str,
    depth: usize,
}

impl Parser<'_> {
    fn with_depth<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.depth >= MAX_DEPTH {
            return Err(self.err(format!("expression nesting depth exceeds {MAX_DEPTH}")));
        }
        self.depth += 1;
        let out = f(self);
        self.depth -= 1;
        out
    }

    fn with_chain<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let saved = self.depth;
        let out = f(self);
        self.depth = saved;
        out
    }

    fn step_depth(&mut self) -> Result<()> {
        if self.depth >= MAX_DEPTH {
            return Err(self.err(format!("expression nesting depth exceeds {MAX_DEPTH}")));
        }
        self.depth += 1;
        Ok(())
    }
    fn peek(&self) -> &Tok {
        &self.toks[self.pos]
    }

    fn next(&mut self) -> Tok {
        let t = self.toks[self.pos].clone();
        if self.pos + 1 < self.toks.len() {
            self.pos += 1;
        }
        t
    }

    fn err(&self, msg: impl std::fmt::Display) -> Error {
        Error::InvalidArgument(format!("invalid expression '{}': {msg}", self.src))
    }

    fn is_keyword(&self, k: &str) -> bool {
        matches!(self.peek(), Tok::Ident(s) if s == k)
    }

    fn expect(&mut self, t: Tok, what: &str) -> Result<()> {
        if *self.peek() == t {
            self.next();
            Ok(())
        } else {
            Err(self.err(format!("expected {what}")))
        }
    }

    fn or(&mut self) -> Result<Expr> {
        let first = self.and()?;
        if !self.is_keyword("or") {
            return Ok(first);
        }
        self.or_tail(first)
    }

    #[inline(never)]
    fn or_tail(&mut self, first: Expr) -> Result<Expr> {
        let mut items = vec![first];
        while self.is_keyword("or") {
            self.next();
            items.push(self.and()?);
        }
        Ok(Expr::Or(items))
    }

    fn and(&mut self) -> Result<Expr> {
        let first = self.not()?;
        if !self.is_keyword("and") {
            return Ok(first);
        }
        self.and_tail(first)
    }

    #[inline(never)]
    fn and_tail(&mut self, first: Expr) -> Result<Expr> {
        let mut items = vec![first];
        while self.is_keyword("and") {
            self.next();
            items.push(self.not()?);
        }
        Ok(Expr::And(items))
    }

    fn not(&mut self) -> Result<Expr> {
        if self.is_keyword("not") {
            self.next();
            return self.with_depth(|p| Ok(Expr::Not(Box::new(p.not()?))));
        }
        self.comparison()
    }

    fn cmp_op(tok: &Tok) -> Option<CmpOp> {
        Some(match tok {
            Tok::Op("<") => CmpOp::Lt,
            Tok::Op("<=") => CmpOp::Le,
            Tok::Op(">") => CmpOp::Gt,
            Tok::Op(">=") => CmpOp::Ge,
            Tok::Op("==") => CmpOp::Eq,
            Tok::Op("!=") => CmpOp::Ne,
            _ => return None,
        })
    }

    fn comparison(&mut self) -> Result<Expr> {
        let first = self.binary(1)?;
        if Self::cmp_op(self.peek()).is_none() {
            return Ok(first);
        }
        self.comparison_tail(first)
    }

    #[inline(never)]
    fn comparison_tail(&mut self, first: Expr) -> Result<Expr> {
        let mut rest = Vec::new();
        while let Some(op) = Self::cmp_op(self.peek()) {
            self.next();
            rest.push((op, self.binary(1)?));
        }
        Ok(Expr::Compare(Box::new(first), rest))
    }

    fn binary_op(tok: &Tok) -> Option<(u8, BinOp)> {
        Some(match tok {
            Tok::Op("|") => (1, BinOp::BitOr),
            Tok::Op("^") => (2, BinOp::BitXor),
            Tok::Op("&") => (3, BinOp::BitAnd),
            Tok::Op("+") => (4, BinOp::Add),
            Tok::Op("-") => (4, BinOp::Sub),
            Tok::Op("*") => (5, BinOp::Mul),
            Tok::Op("/") => (5, BinOp::Div),
            Tok::Op("//") => (5, BinOp::FloorDiv),
            Tok::Op("%") => (5, BinOp::Mod),
            _ => return None,
        })
    }

    fn binary(&mut self, min_prec: u8) -> Result<Expr> {
        let left = self.unary()?;
        if !Self::binary_op(self.peek()).is_some_and(|(p, _)| p >= min_prec) {
            return Ok(left);
        }
        self.binary_tail(left, min_prec)
    }

    #[inline(never)]
    fn binary_tail(&mut self, mut left: Expr, min_prec: u8) -> Result<Expr> {
        let saved = self.depth;
        let mut active_prec = u8::MAX;
        self.with_chain(|p| {
            while let Some((prec, op)) = Self::binary_op(p.peek()) {
                if prec < min_prec {
                    break;
                }
                // `binary(prec + 1)` consumes all higher-precedence operators, so `prec` is
                // non-increasing here; dropping to a lower tier restores `saved`, matching
                // per-tier `with_chain` scoping.
                if prec < active_prec {
                    p.depth = saved;
                    active_prec = prec;
                }
                p.step_depth()?;
                p.next();
                let right = if prec < 5 { p.binary(prec + 1)? } else { p.unary()? };
                left = Expr::Binary(op, Box::new(left), Box::new(right));
            }
            Ok(left)
        })
    }

    fn unary(&mut self) -> Result<Expr> {
        let op = match self.peek() {
            Tok::Op("-") => UnaryOp::Neg,
            Tok::Op("+") => UnaryOp::Pos,
            Tok::Op("~") => UnaryOp::Invert,
            _ => return self.power(),
        };
        self.next();
        self.with_depth(|p| Ok(Expr::Unary(op, Box::new(p.unary()?))))
    }

    fn power(&mut self) -> Result<Expr> {
        let base = self.postfix()?;
        if *self.peek() != Tok::Op("**") {
            return Ok(base);
        }
        self.power_tail(base)
    }

    #[inline(never)]
    fn power_tail(&mut self, base: Expr) -> Result<Expr> {
        self.next();
        let exp = self.with_depth(Self::unary)?;
        Ok(Expr::Binary(BinOp::Pow, Box::new(base), Box::new(exp)))
    }

    fn args(&mut self) -> Result<Args> {
        let mut args = Vec::new();
        let mut kwargs = Vec::new();
        if *self.peek() == Tok::RParen {
            self.next();
            return Ok((args, kwargs));
        }
        loop {
            if let (Tok::Ident(name), Some(Tok::Op("="))) = (self.peek().clone(), self.toks.get(self.pos + 1)) {
                self.next();
                self.next();
                kwargs.push((name, self.or()?));
            } else {
                if !kwargs.is_empty() {
                    return Err(self.err("positional argument after keyword argument"));
                }
                args.push(self.or()?);
            }
            match self.next() {
                Tok::Comma if *self.peek() == Tok::RParen => {
                    self.next();
                    break;
                }
                Tok::Comma => {}
                Tok::RParen => break,
                _ => return Err(self.err("expected ',' or ')'")),
            }
        }
        Ok((args, kwargs))
    }

    fn postfix(&mut self) -> Result<Expr> {
        let e = self.atom()?;
        if *self.peek() != Tok::Dot {
            return Ok(e);
        }
        self.postfix_tail(e)
    }

    #[inline(never)]
    fn postfix_tail(&mut self, mut e: Expr) -> Result<Expr> {
        self.with_chain(|p| {
            while *p.peek() == Tok::Dot {
                p.step_depth()?;
                p.next();
                let Tok::Ident(method) = p.next() else { return Err(p.err("expected a method name after '.'")) };
                p.expect(Tok::LParen, "'(' after a method name")?;
                let (mut args, kwargs) = p.args()?;
                args.insert(0, e);
                e = Expr::Call(method, args, kwargs);
            }
            Ok(e)
        })
    }

    fn atom(&mut self) -> Result<Expr> {
        match self.next() {
            Tok::Int(v) => Ok(Expr::Int(v)),
            Tok::Float(v) => Ok(Expr::Float(v)),
            Tok::LParen => {
                let e = self.with_depth(Self::or)?;
                self.expect(Tok::RParen, "')'")?;
                Ok(e)
            }
            Tok::Ident(name) => self.atom_ident(name),
            t => Err(self.atom_unexpected(t)),
        }
    }

    #[inline(never)]
    fn atom_ident(&mut self, mut name: String) -> Result<Expr> {
        // Module qualifiers: `numpy.where`, `np.sqrt`.
        while matches!(name.as_str(), "numpy" | "np" | "math") && *self.peek() == Tok::Dot {
            self.next();
            let Tok::Ident(n) = self.next() else { return Err(self.err("expected a name after '.'")) };
            name = n;
        }
        match name.as_str() {
            "True" => return Ok(Expr::Bool(true)),
            "False" => return Ok(Expr::Bool(false)),
            "and" | "or" | "not" | "if" | "else" | "lambda" | "import" => {
                return Err(self.err(format!("unexpected keyword '{name}'")));
            }
            _ => {}
        }
        if *self.peek() == Tok::LParen {
            self.next();
            let (args, kwargs) = self.with_depth(Self::args)?;
            return Ok(Expr::Call(name, args, kwargs));
        }
        Ok(Expr::Name(name))
    }

    #[cold]
    #[inline(never)]
    fn atom_unexpected(&self, tok: Tok) -> Error {
        match tok {
            Tok::End => self.err("unexpected end"),
            t => self.err(format!("unexpected {t:?}")),
        }
    }
}

impl Expr {
    /// Parses an expression.
    pub fn parse(s: &str) -> Result<Self> {
        let s = s.trim().trim_matches('"');
        let mut p = Parser { toks: tokenize(s)?, pos: 0, src: s, depth: 0 };
        let e = p.or()?;
        if *p.peek() != Tok::End {
            return Err(p.err(format!("unexpected {:?}", p.peek())));
        }
        Ok(e)
    }

    /// The names the expression refers to (inputs or constants), in order of appearance.
    pub fn names(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.collect_names(&mut out);
        out
    }

    /// Whether the expression has more than `most` nodes, counted without recursion. A node's
    /// children are counted before they are queued, so a node with very many children (a long
    /// `or` chain) is rejected without queuing them.
    pub(super) fn has_more_nodes_than(&self, most: usize) -> bool {
        // `found`: the nodes visited and queued so far.
        let (mut stack, mut found) = (vec![self], 1);
        while let Some(e) = stack.pop() {
            let children = match e {
                Expr::Unary(..) | Expr::Not(_) => 1,
                Expr::Binary(..) => 2,
                Expr::Compare(_, rest) => 1 + rest.len(),
                Expr::And(v) | Expr::Or(v) => v.len(),
                Expr::Call(_, args, kwargs) => args.len() + kwargs.len(),
                Expr::Int(_) | Expr::Float(_) | Expr::Bool(_) | Expr::Name(_) => 0,
            };
            found += children;
            if found > most {
                return true;
            }
            match e {
                Expr::Unary(_, e) | Expr::Not(e) => stack.push(e),
                Expr::Binary(_, a, b) => stack.extend([&**a, &**b]),
                Expr::Compare(a, rest) => {
                    stack.push(a);
                    stack.extend(rest.iter().map(|(_, e)| e));
                }
                Expr::And(v) | Expr::Or(v) => stack.extend(v),
                Expr::Call(_, args, kwargs) => {
                    stack.extend(args);
                    stack.extend(kwargs.iter().map(|(_, e)| e));
                }
                Expr::Int(_) | Expr::Float(_) | Expr::Bool(_) | Expr::Name(_) => {}
            }
        }
        false
    }

    fn collect_names(&self, out: &mut Vec<String>) {
        // Traverse iteratively in left-to-right order so deep binary spines do not recurse O(N) deep.
        let mut stack = vec![self];
        while let Some(e) = stack.pop() {
            match e {
                Expr::Name(n) => {
                    if !out.contains(n) {
                        out.push(n.clone());
                    }
                }
                Expr::Unary(_, x) | Expr::Not(x) => stack.push(x),
                Expr::Binary(_, a, b) => {
                    stack.push(b);
                    stack.push(a);
                }
                Expr::Compare(a, rest) => {
                    for (_, x) in rest.iter().rev() {
                        stack.push(x);
                    }
                    stack.push(a);
                }
                Expr::And(v) | Expr::Or(v) => {
                    for x in v.iter().rev() {
                        stack.push(x);
                    }
                }
                Expr::Call(_, args, kwargs) => {
                    for (_, x) in kwargs.iter().rev() {
                        stack.push(x);
                    }
                    for x in args.iter().rev() {
                        stack.push(x);
                    }
                }
                Expr::Int(_) | Expr::Float(_) | Expr::Bool(_) => {}
            }
        }
    }
}

impl Drop for Expr {
    fn drop(&mut self) {
        // Drop nested subexpressions iteratively so deep operator chains cannot overflow small stacks.
        fn detach(e: &mut Expr, stack: &mut Vec<Expr>) {
            match e {
                Expr::Unary(_, x) | Expr::Not(x) => {
                    stack.push(std::mem::replace(x.as_mut(), Expr::Bool(false)));
                }
                Expr::Binary(_, a, b) => {
                    stack.push(std::mem::replace(a.as_mut(), Expr::Bool(false)));
                    stack.push(std::mem::replace(b.as_mut(), Expr::Bool(false)));
                }
                Expr::Compare(a, rest) => {
                    stack.push(std::mem::replace(a.as_mut(), Expr::Bool(false)));
                    stack.extend(std::mem::take(rest).into_iter().map(|(_, x)| x));
                }
                Expr::And(v) | Expr::Or(v) => stack.extend(std::mem::take(v)),
                Expr::Call(_, args, kwargs) => {
                    stack.extend(std::mem::take(args));
                    stack.extend(std::mem::take(kwargs).into_iter().map(|(_, x)| x));
                }
                Expr::Int(_) | Expr::Float(_) | Expr::Bool(_) | Expr::Name(_) => {}
            }
        }
        let mut stack = Vec::new();
        detach(self, &mut stack);
        while let Some(mut child) = stack.pop() {
            detach(&mut child, &mut stack);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(op: BinOp, l: Expr, r: Expr) -> Expr {
        Expr::Binary(op, Box::new(l), Box::new(r))
    }

    fn n(s: &str) -> Expr {
        Expr::Name(s.into())
    }

    #[test]
    fn precedence() {
        assert_eq!(Expr::parse("A + B * 2").unwrap(), b(BinOp::Add, n("A"), b(BinOp::Mul, n("B"), Expr::Int(2))));
        assert_eq!(Expr::parse("-2**2").unwrap(), Expr::Unary(UnaryOp::Neg, Box::new(b(BinOp::Pow, Expr::Int(2), Expr::Int(2)))));
        assert_eq!(Expr::parse("2**-1").unwrap(), b(BinOp::Pow, Expr::Int(2), Expr::Unary(UnaryOp::Neg, Box::new(Expr::Int(1)))));
        assert_eq!(Expr::parse("2**3**2").unwrap(), b(BinOp::Pow, Expr::Int(2), b(BinOp::Pow, Expr::Int(3), Expr::Int(2))));
        assert_eq!(
            Expr::parse("A & B > 1").unwrap(),
            Expr::Compare(Box::new(b(BinOp::BitAnd, n("A"), n("B"))), vec![(CmpOp::Gt, Expr::Int(1))])
        );
        assert!(matches!(Expr::parse("not A > 1 and B").unwrap(), Expr::And(_)));
        assert_eq!(Expr::parse("1e3").unwrap(), Expr::Float(1000.0));
        assert_eq!(Expr::parse(".5").unwrap(), Expr::Float(0.5));
        assert_eq!(
            Expr::parse("A | B ^ C & D + E * F").unwrap(),
            b(
                BinOp::BitOr,
                n("A"),
                b(BinOp::BitXor, n("B"), b(BinOp::BitAnd, n("C"), b(BinOp::Add, n("D"), b(BinOp::Mul, n("E"), n("F"))))),
            )
        );
        assert_eq!(Expr::parse("A - B - C").unwrap(), b(BinOp::Sub, b(BinOp::Sub, n("A"), n("B")), n("C")));
        assert_eq!(Expr::parse("A * B + C").unwrap(), b(BinOp::Add, b(BinOp::Mul, n("A"), n("B")), n("C")));
        assert_eq!(Expr::parse("A / B * C // D % E").unwrap().names(), vec!["A", "B", "C", "D", "E"]);
        // Depth accounting is scoped per precedence tier: 63 parens around `A*A` and `A*A+A` fit
        // within MAX_DEPTH (64), while two same-tier operators `A*A*A` at depth 63 exceed it.
        let wrap = |inner: &str| format!("{}{inner}{}", "(".repeat(63), ")".repeat(63));
        assert!(Expr::parse(&wrap("A*A")).is_ok());
        assert!(Expr::parse(&wrap("A*A+A")).is_ok());
        assert!(Expr::parse(&wrap("A*A*A")).unwrap_err().to_string().contains("depth"));
    }

    #[test]
    fn calls_and_methods() {
        assert_eq!(
            Expr::parse("numpy.where(A > 0, A, 0)").unwrap(),
            Expr::Call(
                "where".into(),
                vec![Expr::Compare(Box::new(n("A")), vec![(CmpOp::Gt, Expr::Int(0))]), n("A"), Expr::Int(0)],
                vec![]
            )
        );
        assert_eq!(Expr::parse("A.astype(np.float32)").unwrap(), Expr::Call("astype".into(), vec![n("A"), n("float32")], vec![]));
        assert_eq!(
            Expr::parse("round(A, decimals=2)").unwrap(),
            Expr::Call("round".into(), vec![n("A")], vec![("decimals".into(), Expr::Int(2))])
        );
        assert_eq!(Expr::parse("(B-A)/(B+A)").unwrap().names(), vec!["B".to_string(), "A".to_string()]);
        assert!(Expr::parse("A +").is_err());
        assert!(Expr::parse("A $ B").is_err());
        assert!(Expr::parse("f(A,").is_err());
    }

    #[test]
    fn deeply_nested_expressions_are_rejected_without_stack_overflow() {
        let parens = format!("{}A{}", "(".repeat(512), ")".repeat(512));
        assert!(Expr::parse(&parens).unwrap_err().to_string().contains("depth"));
        let nots = format!("{}A", "not ".repeat(512));
        assert!(Expr::parse(&nots).unwrap_err().to_string().contains("depth"));
        let unary = format!("{}A", "-".repeat(512));
        assert!(Expr::parse(&unary).unwrap_err().to_string().contains("depth"));
        let pows = format!("{}2", "2**".repeat(512));
        assert!(Expr::parse(&pows).unwrap_err().to_string().contains("depth"));
        let calls = format!("{}A{}", "abs(".repeat(512), ")".repeat(512));
        assert!(Expr::parse(&calls).unwrap_err().to_string().contains("depth"));
        let flat_add = format!("A{}", "+A".repeat(512));
        assert!(Expr::parse(&flat_add).unwrap_err().to_string().contains("depth"));
        let flat_mul = format!("A{}", "*A".repeat(512));
        assert!(Expr::parse(&flat_mul).unwrap_err().to_string().contains("depth"));
        let flat_methods = format!("A{}", ".abs()".repeat(512));
        assert!(Expr::parse(&flat_methods).unwrap_err().to_string().contains("depth"));
    }
}
