// Written to match the behavior of:
//   GDAL v3.13.3:
//     swig/python/gdal-utils/osgeo_utils/gdal_calc.py
//   NumPy n/a:
//     type promotion rules, NEP 50 weak scalars
// No code is translated from these sources.

//! A compiler of [`Expr`]essions to typed programs over blocks of pixels, with the results of
//! the [`eval`](super::eval) interpreter: the same bits, except that which sign and payload a NaN
//! has after arithmetic on NaNs is not specified by Rust, in either engine.
//!
//! The interpreter evaluates an expression node by node over whole chunks of `i128` or `f64`
//! values. A compiled [`Program`] instead holds one instruction per distinct node (common
//! subexpressions are computed once), each working on a block of [`BLOCK`] values in the node's
//! own data type (`u8`, `i16`, `f32`...; `float16` values are kept in `f32`, rounded to
//! `float16` after each operation, as the interpreter rounds them). A block of every input flows
//! through all the instructions and the conversion to the output type while it is in cache, so
//! no intermediate raster is made, and the loops over a block are simple enough for the compiler
//! to vectorize them.
//!
//! The compiler follows the interpreter's typing step by step, with its own functions (NumPy's
//! promotion, NEP 50's weak Python numbers, the conversions of [`Arr::cast`] and [`Val::to`]),
//! and folds the parts of an expression that use no input with the interpreter itself. Each
//! operation computes what the interpreter computes, in the same order and precision: integer
//! arithmetic wraps, integer division and modulo by zero give 0, floating-point operations are
//! never fused (Rust does not contract `a * b + c`).
//!
//! It declines (and [`calc`](super::calc) runs the interpreter) when the interpreter would fail or
//! would depend on the data: an expression that is an error (an unknown name or function, a Python
//! integer out of range, a boolean `-`...), an integer power with a signed array exponent (negative
//! exponents are an error), `round` with negative decimals of integers (which can overflow), a
//! Python integer outside `int64` converted to `int64` (which the interpreter keeps out of range).
//! It does not compile the unary operators on a constant, which never reach it (constants are
//! folded). It also declines expressions of more than [`MAX_NODES`] nodes, and programs of more
//! than [`MAX_INSTRUCTIONS`] instructions (masks of many inputs with nodata included).

use super::eval::{self, Arr, DType, Data, Evaluator, Fbin, Fl, Val};
use super::expr::{BinOp, CmpOp, Expr, UnaryOp};
use half::f16;
use std::collections::HashMap;

/// Values in a block: each instruction makes one block of this many values (or fewer, at the end).
pub(crate) const BLOCK: usize = 4096;

/// The most nodes of an expression that is compiled. It bounds the recursion of the compiler, which
/// runs on the caller's stack, and the registers of a program (at most a block of values per
/// instruction and thread).
const MAX_NODES: usize = 256;

/// The most instructions of a compiled program, nodata masks included: each instruction writes a
/// register of up to [`BLOCK`] values per thread, so this bounds a program's memory (at most
/// 32 MiB a thread, as 64-bit values, were none to share its register) whatever the number of inputs.
const MAX_INSTRUCTIONS: usize = 4 * MAX_NODES;

/// A result: the index of the instruction that computes it. [`Program::slots`] gives its register.
type Reg = usize;

/// A value of a data type (`float16` in an `f32`).
#[derive(Debug, Clone, Copy)]
pub(crate) enum Scalar {
    B(bool),
    U8(u8),
    I8(i8),
    U16(u16),
    I16(i16),
    U32(u32),
    I32(i32),
    U64(u64),
    I64(i64),
    F16(f32),
    F32(f32),
    F64(f64),
}

impl Scalar {
    fn dt(self) -> DType {
        match self {
            Self::B(_) => DType::Bool,
            Self::U8(_) => DType::U8,
            Self::I8(_) => DType::I8,
            Self::U16(_) => DType::U16,
            Self::I16(_) => DType::I16,
            Self::U32(_) => DType::U32,
            Self::I32(_) => DType::I32,
            Self::U64(_) => DType::U64,
            Self::I64(_) => DType::I64,
            Self::F16(_) => DType::F16,
            Self::F32(_) => DType::F32,
            Self::F64(_) => DType::F64,
        }
    }

    /// The type and the bits of the value, which tell values apart (NaNs by their payload).
    fn key(self) -> (DType, u64) {
        let bits = match self {
            Self::B(v) => v as u64,
            Self::U8(v) => v as u64,
            Self::I8(v) => v as u64,
            Self::U16(v) => v as u64,
            Self::I16(v) => v as u64,
            Self::U32(v) => v as u64,
            Self::I32(v) => v as u64,
            Self::U64(v) => v,
            Self::I64(v) => v as u64,
            Self::F16(v) | Self::F32(v) => v.to_bits() as u64,
            Self::F64(v) => v.to_bits(),
        };
        (self.dt(), bits)
    }

    /// The value of an array of one value.
    fn of_arr(a: &Arr) -> Option<Self> {
        if a.len() != 1 {
            return None;
        }
        Some(match (&a.data, a.dt) {
            (Data::B(v), _) => Self::B(v[0]),
            (Data::I(v), dt) => {
                let i = v[0];
                // The interpreter converts a Python integer to `int64` without wrapping it around
                // (`Arr::cast` to the same type copies), and computes with the value out of range.
                let (lo, hi) = dt.range();
                if i < lo || i > hi {
                    return None;
                }
                match dt {
                    DType::Bool => Self::B(i != 0),
                    DType::U8 => Self::U8(i as u8),
                    DType::I8 => Self::I8(i as i8),
                    DType::U16 => Self::U16(i as u16),
                    DType::I16 => Self::I16(i as i16),
                    DType::U32 => Self::U32(i as u32),
                    DType::I32 => Self::I32(i as i32),
                    DType::U64 => Self::U64(i as u64),
                    DType::I64 => Self::I64(i as i64),
                    _ => return None,
                }
            }
            (Data::F(v), DType::F16) => Self::F16(v[0] as f32),
            (Data::F(v), DType::F32) => Self::F32(v[0] as f32),
            (Data::F(v), DType::F64) => Self::F64(v[0]),
            _ => return None,
        })
    }

    /// The value as an array of one value, as the interpreter holds it.
    fn to_arr(self) -> Arr {
        let data = match self {
            Self::B(v) => Data::B(vec![v]),
            Self::U8(v) => Data::I(vec![v as i128]),
            Self::I8(v) => Data::I(vec![v as i128]),
            Self::U16(v) => Data::I(vec![v as i128]),
            Self::I16(v) => Data::I(vec![v as i128]),
            Self::U32(v) => Data::I(vec![v as i128]),
            Self::I32(v) => Data::I(vec![v as i128]),
            Self::U64(v) => Data::I(vec![v as i128]),
            Self::I64(v) => Data::I(vec![v as i128]),
            Self::F16(v) | Self::F32(v) => Data::F(vec![v as f64]),
            Self::F64(v) => Data::F(vec![v]),
        };
        Arr { dt: self.dt(), data }
    }
}

impl PartialEq for Scalar {
    fn eq(&self, o: &Self) -> bool {
        self.key() == o.key()
    }
}

impl Eq for Scalar {}

impl std::hash::Hash for Scalar {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        self.key().hash(h);
    }
}

/// An operand: a register, or a value for every pixel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Opd {
    R(Reg),
    S(Scalar),
}

/// Binary operations on two operands of the result's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Op {
    Add,
    Sub,
    Mul,
    Div,
    FloorDiv,
    Mod,
    Pow,
    Fmod,
    And,
    Or,
    Xor,
    Min,
    Max,
    Fmin,
    Fmax,
    Atan2,
    Hypot,
    Copysign,
}

impl Op {
    fn fbin(self) -> Fbin {
        match self {
            Op::Add => Fbin::Add,
            Op::Sub => Fbin::Sub,
            Op::Mul => Fbin::Mul,
            Op::Div => Fbin::Div,
            Op::FloorDiv => Fbin::FloorDiv,
            Op::Mod => Fbin::Mod,
            Op::Pow => Fbin::Pow,
            Op::Fmod => Fbin::Fmod,
            Op::Min => Fbin::Min,
            Op::Max => Fbin::Max,
            Op::Fmin => Fbin::Fmin,
            Op::Fmax => Fbin::Fmax,
            Op::Atan2 => Fbin::Atan2,
            Op::Hypot => Fbin::Hypot,
            Op::Copysign => Fbin::Copysign,
            Op::And | Op::Or | Op::Xor => unreachable!("not a floating-point operation"),
        }
    }
}

/// Unary operations, giving the operand's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Un {
    Neg,
    Invert,
    Abs,
    Sign,
    Floor,
    Ceil,
    Trunc,
    Sqrt,
    /// A floating-point function of [`Fl::map_unary`], by name.
    Func(&'static str),
    /// `x ** 0.5`: the square root in `f64`, rounded to the type.
    PowHalf,
    /// `round(x, decimals)`.
    Round(i128),
}

/// Tests giving booleans.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Test {
    IsNan,
    IsInf,
    IsFinite,
    SignBit,
}

/// An instruction; its result has the type of its [`Node`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Instr {
    /// The pixels of an input.
    Load(usize),
    /// A value for every pixel.
    Fill(Scalar),
    /// A conversion ([`Arr::cast`]).
    Cast(Reg),
    Bin(Op, Opd, Opd),
    /// A comparison of two operands of the given type.
    Cmp(CmpOp, DType, Opd, Opd),
    /// `where(c, a, b)`.
    Select(Opd, Opd, Opd),
    Un(Un, Reg),
    Test(Test, Reg),
}

impl Instr {
    /// The results it takes.
    fn takes(&self) -> impl Iterator<Item = Reg> {
        let of = |o: Opd| match o {
            Opd::R(r) => Some(r),
            Opd::S(_) => None,
        };
        let taken = match *self {
            Instr::Load(_) | Instr::Fill(_) => [None; 3],
            Instr::Cast(r) | Instr::Un(_, r) | Instr::Test(_, r) => [Some(r), None, None],
            Instr::Bin(_, a, b) | Instr::Cmp(_, _, a, b) => [of(a), of(b), None],
            Instr::Select(c, a, b) => [of(c), of(a), of(b)],
        };
        taken.into_iter().flatten()
    }
}

#[derive(Debug, Clone, Copy)]
struct Node {
    instr: Instr,
    dt: DType,
}

/// A compiled expression, with the nodata masking and blending of [`calc`](super::calc) and the
/// conversion of its result to `float32` from `float16`.
#[derive(Debug)]
pub(crate) struct Program {
    nodes: Vec<Node>,
    out: Reg,
    /// The register of each node's result: one of its type that holds no result still to be read, so that a
    /// long expression needs a few of them, which stay in cache.
    slots: Vec<usize>,
    /// The type of each register.
    registers: Vec<DType>,
}

/// An input of [`compile`].
#[derive(Debug, Clone)]
pub(crate) struct Input {
    /// The name in the expression.
    pub(crate) name: String,
    /// The data type.
    pub(crate) dt: DType,
    /// The nodata value, when masked.
    pub(crate) nodata: Option<f64>,
}

/// A value while compiling: a Python number, a register, or a NumPy value of one element.
#[derive(Debug, Clone)]
enum V {
    W(Val),
    R(DType, Reg),
    S(Scalar),
}

impl V {
    /// A stand-in for the interpreter's value, for its typing functions (`result_type`,
    /// `function_type`), so that the compiler types each operation with the interpreter's own
    /// rules. A register's stand-in is an empty array of its type: those functions read the type
    /// of an array and never its values or length (`proxies_carry_only_types` checks it).
    fn proxy(&self) -> Val {
        match self {
            V::W(v) => v.clone(),
            V::R(dt, _) => Val::Arr(Arr { dt: *dt, data: Data::B(Vec::new()) }),
            V::S(s) => Val::Arr(s.to_arr()),
        }
    }

    fn dt(&self) -> Option<DType> {
        match self {
            V::W(_) => None,
            V::R(dt, _) => Some(*dt),
            V::S(s) => Some(s.dt()),
        }
    }

    fn opd(&self) -> Option<Opd> {
        match self {
            V::W(_) => None,
            V::R(_, r) => Some(Opd::R(*r)),
            V::S(s) => Some(Opd::S(*s)),
        }
    }
}

#[inline(never)]
fn eval_const(e: &Expr) -> Option<V> {
    let lookup = |_: &str| None;
    Some(match (Evaluator { lookup: &lookup }).eval(e).ok()? {
        Val::Arr(a) => V::S(Scalar::of_arr(&a)?),
        w => V::W(w),
    })
}

struct Builder<'a> {
    nodes: Vec<Node>,
    cse: HashMap<(Instr, DType), Reg>,
    inputs: &'a [Input],
}

impl Builder<'_> {
    fn emit(&mut self, instr: Instr, dt: DType) -> V {
        let r = *self.cse.entry((instr, dt)).or_insert_with(|| {
            self.nodes.push(Node { instr, dt });
            self.nodes.len() - 1
        });
        V::R(dt, r)
    }

    /// The value converted to `dt` ([`Val::to`]).
    fn to(&mut self, v: &V, dt: DType, strict: bool) -> Option<V> {
        Some(match v {
            V::W(w) => V::S(Scalar::of_arr(&*w.to(dt, strict).ok()?)?),
            V::S(s) if s.dt() == dt => v.clone(),
            V::S(s) => V::S(Scalar::of_arr(&s.to_arr().cast(dt))?),
            V::R(d, _) if *d == dt => v.clone(),
            V::R(_, r) => self.emit(Instr::Cast(*r), dt),
        })
    }

    /// The value as a NumPy value ([`Val::strong`]).
    fn strong(&self, v: &V) -> Option<V> {
        Some(match v {
            V::W(w) => V::S(Scalar::of_arr(&*w.strong().ok()?)?),
            v => v.clone(),
        })
    }

    /// The truth of each element.
    fn truth(&mut self, v: &V) -> Option<V> {
        let s = self.strong(v)?;
        self.to(&s, DType::Bool, false)
    }

    /// Whether `e` reads an input. The type of `astype` (its second argument or `dtype=`) is a type
    /// name even where an input has the same name, as the interpreter reads it.
    fn reads_input(&self, e: &Expr) -> bool {
        let mut stack = vec![e];
        while let Some(cur) = stack.pop() {
            match cur {
                Expr::Name(n) => {
                    if self.inputs.iter().any(|i| &i.name == n) {
                        return true;
                    }
                }
                Expr::Unary(_, x) | Expr::Not(x) => stack.push(x),
                Expr::Binary(_, a, b) => stack.extend([&**a, &**b]),
                Expr::Compare(a, rest) => {
                    stack.push(a);
                    stack.extend(rest.iter().map(|(_, x)| x));
                }
                Expr::And(v) | Expr::Or(v) => stack.extend(v),
                Expr::Call(name, args, kwargs) => {
                    let astype = name == "astype";
                    stack.extend(args.iter().enumerate().filter(|(i, _)| !(astype && *i == 1)).map(|(_, x)| x));
                    stack.extend(kwargs.iter().filter(|(k, _)| !(astype && k == "dtype")).map(|(_, x)| x));
                }
                Expr::Int(_) | Expr::Float(_) | Expr::Bool(_) => {}
            }
        }
        false
    }

    fn eval(&mut self, e: &Expr) -> Option<V> {
        // Parts reading no input are evaluated by the interpreter.
        if !self.reads_input(e) {
            return eval_const(e);
        }
        match e {
            Expr::Name(n) => {
                let i = self.inputs.iter().position(|i| &i.name == n)?;
                Some(self.emit(Instr::Load(i), self.inputs[i].dt))
            }
            Expr::Unary(op, x) => {
                let x = self.eval(x)?;
                self.unary_op(*op, &x)
            }
            Expr::Binary(op, a, b) => self.eval_binary(*op, a, b),
            Expr::Compare(first, rest) => self.eval_compare(first, rest),
            Expr::And(items) => self.eval_logical(items, Op::And),
            Expr::Or(items) => self.eval_logical(items, Op::Or),
            Expr::Not(x) => {
                let x = self.eval(x)?;
                self.not(&x)
            }
            Expr::Call(name, args, kwargs) => self.call(name, args, kwargs),
            Expr::Int(_) | Expr::Float(_) | Expr::Bool(_) => unreachable!("folded"),
        }
    }

    /// Unwinds left-associative binary chains iteratively while the prefix still reads an input,
    /// preserving constant folding of input-free subtrees without O(N) call-stack depth.
    #[inline(never)]
    fn eval_binary(&mut self, op: BinOp, a: &Expr, b: &Expr) -> Option<V> {
        let mut chain = vec![(op, b)];
        let mut cur = a;
        while let Expr::Binary(op2, a2, b2) = cur
            && self.reads_input(cur)
        {
            chain.push((*op2, b2));
            cur = a2;
        }
        let mut acc = self.eval(cur)?;
        for (op, rhs) in chain.into_iter().rev() {
            let r = self.eval(rhs)?;
            acc = self.binary(op, &acc, &r)?;
        }
        Some(acc)
    }

    #[inline(never)]
    fn eval_compare(&mut self, first: &Expr, rest: &[(CmpOp, Expr)]) -> Option<V> {
        let mut left = self.eval(first)?;
        let mut acc: Option<V> = None;
        for (op, r) in rest {
            let right = self.eval(r)?;
            let c = self.compare(*op, &left, &right)?;
            acc = Some(match acc {
                None => c,
                Some(prev) => self.logical(&[prev, c], Op::And)?,
            });
            left = right;
        }
        acc
    }

    #[inline(never)]
    fn eval_logical(&mut self, items: &[Expr], op: Op) -> Option<V> {
        let vals = items.iter().map(|x| self.eval(x)).collect::<Option<Vec<_>>>()?;
        self.logical(&vals, op)
    }

    fn unary_op(&mut self, op: UnaryOp, v: &V) -> Option<V> {
        match (op, v) {
            (UnaryOp::Pos, v) => Some(v.clone()),
            (_, V::W(_) | V::S(_)) => None,
            (UnaryOp::Neg, V::R(DType::Bool, _)) => None,
            (UnaryOp::Neg, V::R(dt, r)) => Some(self.emit(Instr::Un(Un::Neg, *r), *dt)),
            (UnaryOp::Invert, V::R(dt, _)) if dt.is_float() => None,
            (UnaryOp::Invert, V::R(dt, r)) => Some(self.emit(Instr::Un(Un::Invert, *r), *dt)),
        }
    }

    /// `logical_not`.
    fn not(&mut self, v: &V) -> Option<V> {
        match self.truth(v)? {
            V::R(_, r) => Some(self.emit(Instr::Un(Un::Invert, r), DType::Bool)),
            _ => None,
        }
    }

    /// `and`, `or` and the `logical_` functions of two or more values.
    fn logical(&mut self, vals: &[V], op: Op) -> Option<V> {
        let truths = vals.iter().map(|v| self.truth(v)).collect::<Option<Vec<_>>>()?;
        let mut acc = truths[0].clone();
        for t in &truths[1..] {
            acc = self.emit(Instr::Bin(op, acc.opd()?, t.opd()?), DType::Bool);
        }
        if matches!(acc, V::R(..)) { Some(acc) } else { None }
    }

    fn binary(&mut self, op: BinOp, a: &V, b: &V) -> Option<V> {
        if matches!(a, V::W(_)) && matches!(b, V::W(_)) {
            return None;
        }
        let dt = eval::result_type(&[&a.proxy(), &b.proxy()]).ok()?;
        let strict = !dt.is_float();
        let (x, y) = (self.to(a, dt, strict)?, self.to(b, dt, strict)?);
        let op = match op {
            BinOp::Add => Op::Add,
            BinOp::Sub => Op::Sub,
            BinOp::Mul => Op::Mul,
            BinOp::FloorDiv => Op::FloorDiv,
            BinOp::Mod => Op::Mod,
            BinOp::Pow => Op::Pow,
            BinOp::BitAnd => Op::And,
            BinOp::BitOr => Op::Or,
            BinOp::BitXor => Op::Xor,
            BinOp::Div => return self.float_binary(Op::Div, &x, &y, if dt.is_float() { dt } else { DType::F64 }),
        };
        self.arith(op, &x, &y, dt)
    }

    /// The interpreter's `arith`.
    fn arith(&mut self, op: Op, x: &V, y: &V, dt: DType) -> Option<V> {
        if dt == DType::Bool {
            return match op {
                Op::Sub => None,
                Op::FloorDiv | Op::Mod | Op::Pow | Op::Fmod => self.int_binary(op, x, y, DType::I8),
                Op::Add | Op::Or | Op::Max => self.bin(Op::Or, x, y, DType::Bool),
                Op::Mul | Op::And | Op::Min => self.bin(Op::And, x, y, DType::Bool),
                Op::Xor => self.bin(Op::Xor, x, y, DType::Bool),
                // Not reached today (the interpreter promotes booleans first); left to it.
                Op::Div | Op::Fmin | Op::Fmax | Op::Atan2 | Op::Hypot | Op::Copysign => None,
            };
        }
        if dt.is_float() {
            return match op {
                Op::And | Op::Or | Op::Xor => None,
                op => self.float_binary(op, x, y, dt),
            };
        }
        self.int_binary(op, x, y, dt)
    }

    /// An operation on two values converted to `dt`.
    fn bin(&mut self, op: Op, x: &V, y: &V, dt: DType) -> Option<V> {
        let (x, y) = (self.to(x, dt, false)?, self.to(y, dt, false)?);
        Some(self.emit(Instr::Bin(op, x.opd()?, y.opd()?), dt))
    }

    fn int_binary(&mut self, op: Op, x: &V, y: &V, dt: DType) -> Option<V> {
        if op == Op::Pow {
            // Negative exponents are an error: only exponents known not to be negative compile.
            match self.to(y, dt, false)? {
                V::S(s) if matches!(&s.to_arr().data, Data::I(v) if v[0] < 0) => return None,
                V::R(_, r) if !self.not_negative(r) => return None,
                V::W(_) => return None,
                _ => {}
            }
        }
        self.bin(op, x, y, dt)
    }

    /// Whether no value of a register can be negative: one of an unsigned or boolean type, or
    /// one converted from such a type to a wider one.
    fn not_negative(&self, r: Reg) -> bool {
        let node = self.nodes[r];
        if node.dt == DType::Bool || node.dt.is_int() && !node.dt.is_signed() {
            return true;
        }
        match node.instr {
            Instr::Cast(s) => {
                let sdt = self.nodes[s].dt;
                node.dt.is_int() && (sdt == DType::Bool || sdt.is_int() && sdt.bits() < node.dt.bits() && self.not_negative(s))
            }
            _ => false,
        }
    }

    /// The interpreter's `float_binary`, with its powers by 2, 0.5, -1 and 1.
    fn float_binary(&mut self, op: Op, x: &V, y: &V, dt: DType) -> Option<V> {
        let (x, y) = (self.to(x, dt, false)?, self.to(y, dt, false)?);
        if op == Op::Pow
            && let V::S(s) = &y
        {
            let e = match s.to_arr().data {
                Data::F(v) => v[0],
                _ => return None,
            };
            if e == 2.0 {
                return self.bin(Op::Mul, &x, &x, dt);
            } else if e == -1.0 {
                let one = self.to(&V::W(Val::Float(1.0)), dt, false)?;
                return self.bin(Op::Div, &one, &x, dt);
            } else if e == 0.5 {
                return match x {
                    V::R(_, r) => Some(self.emit(Instr::Un(Un::PowHalf, r), dt)),
                    _ => None,
                };
            } else if e == 1.0 {
                return Some(x);
            }
        }
        self.bin(op, &x, &y, dt)
    }

    fn compare(&mut self, op: CmpOp, a: &V, b: &V) -> Option<V> {
        if matches!(a, V::W(_)) && matches!(b, V::W(_)) {
            return None;
        }
        let dt = eval::result_type(&[&a.proxy(), &b.proxy()]).ok()?;
        if dt.is_float() {
            let (x, y) = (self.to(a, dt, false)?, self.to(b, dt, false)?);
            return Some(self.emit(Instr::Cmp(op, dt, x.opd()?, y.opd()?), DType::Bool));
        }
        // Integers compare exactly, Python integers outside the type's range included.
        let (lo, hi) = dt.range();
        let side = |s: &mut Self, v: &V| -> Option<Result<V, i128>> {
            Some(match v {
                V::W(Val::Int(i)) if *i < lo || *i > hi => Err(*i),
                v => Ok(s.to(v, dt, false)?),
            })
        };
        let (x, y) = (side(self, a)?, side(self, b)?);
        let ordering = match (&x, &y) {
            (Ok(_), Ok(_)) => None,
            // Any value of the type is below (or above) the Python integer.
            (Ok(_), Err(i)) => Some(if *i > hi { std::cmp::Ordering::Less } else { std::cmp::Ordering::Greater }),
            (Err(i), Ok(_)) => Some(if *i > hi { std::cmp::Ordering::Greater } else { std::cmp::Ordering::Less }),
            (Err(_), Err(_)) => return None,
        };
        if let Some(o) = ordering {
            let r = match op {
                CmpOp::Lt => o.is_lt(),
                CmpOp::Le => o.is_le(),
                CmpOp::Gt => o.is_gt(),
                CmpOp::Ge => o.is_ge(),
                CmpOp::Eq => o.is_eq(),
                CmpOp::Ne => o.is_ne(),
            };
            return Some(self.emit(Instr::Fill(Scalar::B(r)), DType::Bool));
        }
        let (x, y) = (x.ok()?, y.ok()?);
        Some(self.emit(Instr::Cmp(op, dt, x.opd()?, y.opd()?), DType::Bool))
    }

    /// Whether the sign of a NaN in `v` is the stored one: `v` is an input as loaded, a constant,
    /// or not floating-point (no NaN). Rust does not specify the sign of a NaN that arithmetic
    /// makes, and the engines may make it in different precisions: `signbit` and `copysign`, which
    /// turn that sign into a finite value, are left to the interpreter over other values.
    fn nan_sign_is_stored(&self, v: &V) -> bool {
        match v {
            V::R(dt, r) => !dt.is_float() || matches!(self.nodes[*r].instr, Instr::Load(_)),
            V::W(_) | V::S(_) => true,
        }
    }

    fn reg_of(v: &V) -> Option<(DType, Reg)> {
        match v {
            V::R(dt, r) => Some((*dt, *r)),
            _ => None,
        }
    }

    fn call(&mut self, name: &str, args: &[Expr], kwargs: &[(String, Expr)]) -> Option<V> {
        let nargs = |n: std::ops::RangeInclusive<usize>| if n.contains(&args.len()) { Some(()) } else { None };
        let kw = |key: &str| kwargs.iter().find(|(k, _)| k == key).map(|(_, e)| e);
        if kwargs.iter().any(|(k, _)| !matches!((name, k.as_str()), ("round" | "around", "decimals") | ("astype", "dtype"))) {
            return None;
        }
        if name == "astype" || DType::parse(name).is_some() && !matches!(name, "float" | "int" | "bool") {
            let (value, ty) = if name == "astype" {
                let ty = kw("dtype").or(args.get(1))?;
                nargs(1..=2)?;
                (&args[0], eval::type_name(ty).ok()?)
            } else {
                nargs(1..=1)?;
                (&args[0], DType::parse(name)?)
            };
            let v = self.eval(value)?;
            let v = self.strong(&v)?;
            return self.to(&v, ty, false);
        }
        let vals = args.iter().map(|a| self.eval(a)).collect::<Option<Vec<_>>>()?;
        let canonical = match name {
            "asin" => "arcsin",
            "acos" => "arccos",
            "atan" => "arctan",
            "asinh" => "arcsinh",
            "acosh" => "arccosh",
            "atanh" => "arctanh",
            "ln" => "log",
            "deg2rad" => "radians",
            "rad2deg" => "degrees",
            "atan2" => "arctan2",
            "absolute" => "abs",
            "clamp" => "clip",
            "amin" => "min",
            "amax" => "max",
            "around" => "round",
            "true_divide" => "divide",
            "pow" => "power",
            n => n,
        };
        match canonical {
            "sqrt" | "exp" | "exp2" | "expm1" | "log" | "log10" | "log2" | "log1p" | "sin" | "cos" | "tan" | "arcsin" | "arccos"
            | "arctan" | "sinh" | "cosh" | "tanh" | "arcsinh" | "arccosh" | "arctanh" | "cbrt" | "degrees" | "radians" | "rint"
            | "fabs" | "reciprocal" => {
                nargs(1..=1)?;
                let a = self.strong(&vals[0])?;
                let dt = a.dt()?.float_of();
                let (_, r) = Self::reg_of(&self.to(&a, dt, false)?)?;
                // A name the interpreter's functions lack (were the lists to drift) is declined
                // here rather than failing when the program runs.
                let known = |name: &str| {
                    <f32 as Fl>::map_unary(name, &[0f32], |x| x, |r| r, &mut Vec::new()).is_some()
                        && <f64 as Fl>::map_unary(name, &[0f64], |x| x, |r| r, &mut Vec::new()).is_some()
                };
                let un = match FUNCTIONS.iter().find(|f| **f == canonical)? {
                    &"sqrt" => Un::Sqrt,
                    f if known(f) => Un::Func(f),
                    _ => return None,
                };
                Some(self.emit(Instr::Un(un, r), dt))
            }
            "floor" | "ceil" | "trunc" | "fix" => {
                nargs(1..=1)?;
                let a = self.strong(&vals[0])?;
                match a {
                    V::R(dt, r) if dt.is_float() => {
                        let un = match canonical {
                            "floor" => Un::Floor,
                            "ceil" => Un::Ceil,
                            _ => Un::Trunc,
                        };
                        Some(self.emit(Instr::Un(un, r), dt))
                    }
                    V::R(..) => Some(a),
                    _ => None,
                }
            }
            "round" => {
                nargs(1..=2)?;
                let decimals = match kw("decimals").or(args.get(1)) {
                    None => 0,
                    Some(e) => match self.eval(e)? {
                        V::W(Val::Int(d)) => d,
                        _ => return None,
                    },
                };
                match self.strong(&vals[0])? {
                    V::R(dt, r) if dt.is_float() => Some(self.emit(Instr::Un(Un::Round(decimals), r), dt)),
                    a @ V::R(..) if decimals >= 0 => Some(a),
                    _ => None,
                }
            }
            "abs" => {
                nargs(1..=1)?;
                match self.strong(&vals[0])? {
                    a @ V::R(DType::Bool, _) => Some(a),
                    V::R(dt, r) => Some(self.emit(Instr::Un(Un::Abs, r), dt)),
                    _ => None,
                }
            }
            "sign" => {
                nargs(1..=1)?;
                match self.strong(&vals[0])? {
                    V::R(DType::Bool, _) => None,
                    V::R(dt, r) => Some(self.emit(Instr::Un(Un::Sign, r), dt)),
                    _ => None,
                }
            }
            "square" => {
                nargs(1..=1)?;
                let a = self.strong(&vals[0])?;
                let a = if a.dt()? == DType::Bool { self.to(&a, DType::I8, false)? } else { a };
                let dt = a.dt()?;
                self.arith(Op::Mul, &a, &a, dt)
            }
            "negative" => {
                nargs(1..=1)?;
                let a = self.strong(&vals[0])?;
                self.unary_op(UnaryOp::Neg, &a)
            }
            "positive" => {
                nargs(1..=1)?;
                self.strong(&vals[0])
            }
            "invert" | "bitwise_not" => {
                nargs(1..=1)?;
                let a = self.strong(&vals[0])?;
                self.unary_op(UnaryOp::Invert, &a)
            }
            "isnan" | "isinf" | "isfinite" | "signbit" => {
                nargs(1..=1)?;
                if canonical == "signbit" && !self.nan_sign_is_stored(&vals[0]) {
                    return None;
                }
                let (_, r) = Self::reg_of(&self.strong(&vals[0])?)?;
                let t = match canonical {
                    "isnan" => Test::IsNan,
                    "isinf" => Test::IsInf,
                    "isfinite" => Test::IsFinite,
                    _ => Test::SignBit,
                };
                Some(self.emit(Instr::Test(t, r), DType::Bool))
            }
            "logical_not" => {
                nargs(1..=1)?;
                self.not(&vals[0])
            }
            "logical_and" | "logical_or" | "logical_xor" => {
                nargs(2..=2)?;
                let op = match canonical {
                    "logical_and" => Op::And,
                    "logical_or" => Op::Or,
                    _ => Op::Xor,
                };
                self.logical(&vals, op)
            }
            "where" => {
                nargs(3..=3)?;
                let c = self.truth(&vals[0])?;
                let dt = eval::result_type(&[&vals[1].proxy(), &vals[2].proxy()]).ok()?;
                let (x, y) = (self.to(&vals[1], dt, false)?, self.to(&vals[2], dt, false)?);
                if !matches!((&c, &x, &y), (V::R(..), _, _) | (_, V::R(..), _) | (_, _, V::R(..))) {
                    return None;
                }
                Some(self.emit(Instr::Select(c.opd()?, x.opd()?, y.opd()?), dt))
            }
            "clip" => {
                nargs(3..=3)?;
                let dt = eval::result_type(&[&vals[0].proxy(), &vals[1].proxy(), &vals[2].proxy()]).ok()?;
                let bound = |v: &V| match v {
                    V::W(Val::Int(i)) if dt.is_int() => {
                        let (lo, hi) = dt.range();
                        V::W(Val::Int((*i).clamp(lo, hi)))
                    }
                    v => v.clone(),
                };
                let (lo, hi) = (bound(&vals[1]), bound(&vals[2]));
                let (a, lo, hi) = (self.to(&vals[0], dt, false)?, self.to(&lo, dt, false)?, self.to(&hi, dt, false)?);
                let m = self.arith(Op::Max, &a, &lo, dt)?;
                self.arith(Op::Min, &m, &hi, dt)
            }
            "minimum" | "maximum" | "fmin" | "fmax" | "min" | "max" => {
                if vals.len() < 2 {
                    return None;
                }
                if !matches!(canonical, "min" | "max") {
                    nargs(2..=2)?;
                }
                let mut acc = vals[0].clone();
                for v in &vals[1..] {
                    let dt = eval::result_type(&[&acc.proxy(), &v.proxy()]).ok()?;
                    let strict = !dt.is_float();
                    let (x, y) = (self.to(&acc, dt, strict)?, self.to(v, dt, strict)?);
                    acc = if dt.is_float() {
                        let op = match canonical {
                            "fmin" => Op::Fmin,
                            "fmax" => Op::Fmax,
                            "minimum" | "min" => Op::Min,
                            _ => Op::Max,
                        };
                        self.float_binary(op, &x, &y, dt)?
                    } else {
                        self.arith(if matches!(canonical, "minimum" | "min" | "fmin") { Op::Min } else { Op::Max }, &x, &y, dt)?
                    };
                }
                Some(acc)
            }
            "add" | "subtract" | "multiply" | "divide" | "floor_divide" | "remainder" | "mod" | "power" | "bitwise_and" | "bitwise_or"
            | "bitwise_xor" => {
                nargs(2..=2)?;
                let op = match canonical {
                    "add" => BinOp::Add,
                    "subtract" => BinOp::Sub,
                    "multiply" => BinOp::Mul,
                    "divide" => BinOp::Div,
                    "floor_divide" => BinOp::FloorDiv,
                    "remainder" | "mod" => BinOp::Mod,
                    "power" => BinOp::Pow,
                    "bitwise_and" => BinOp::BitAnd,
                    "bitwise_or" => BinOp::BitOr,
                    _ => BinOp::BitXor,
                };
                self.binary(op, &vals[0], &vals[1])
            }
            "fmod" => {
                nargs(2..=2)?;
                let dt = eval::function_type(&vals[0].proxy(), &vals[1].proxy()).ok()?;
                let strict = !dt.is_float();
                let (x, y) = (self.to(&vals[0], dt, strict)?, self.to(&vals[1], dt, strict)?);
                self.arith(Op::Fmod, &x, &y, dt)
            }
            "arctan2" | "hypot" | "copysign" => {
                nargs(2..=2)?;
                if canonical == "copysign" && !self.nan_sign_is_stored(&vals[1]) {
                    return None;
                }
                let dt = eval::function_type(&vals[0].proxy(), &vals[1].proxy()).ok()?.float_of();
                let (x, y) = (self.to(&vals[0], dt, false)?, self.to(&vals[1], dt, false)?);
                let op = match canonical {
                    "arctan2" => Op::Atan2,
                    "hypot" => Op::Hypot,
                    _ => Op::Copysign,
                };
                self.float_binary(op, &x, &y, dt)
            }
            _ => None,
        }
    }
}

/// The floating-point functions of [`Fl::map_unary`].
const FUNCTIONS: &[&str] = &[
    "sqrt",
    "exp",
    "exp2",
    "expm1",
    "log",
    "log10",
    "log2",
    "log1p",
    "sin",
    "cos",
    "tan",
    "arcsin",
    "arccos",
    "arctan",
    "sinh",
    "cosh",
    "tanh",
    "arcsinh",
    "arccosh",
    "arctanh",
    "cbrt",
    "degrees",
    "radians",
    "rint",
    "fabs",
    "reciprocal",
];

/// Compiles an expression over inputs, with `calc`'s nodata masking (inputs with a `nodata`) and
/// blending with the output nodata value `out_nodata`, or returns `None` when the interpreter must
/// evaluate it (see the module's documentation).
pub(crate) fn compile(expr: &Expr, inputs: &[Input], out_nodata: Option<&Val>) -> Option<Program> {
    if expr.has_more_nodes_than(MAX_NODES) {
        return None;
    }
    // Inputs are loaded from the slices of [`Slice`]: an input of another type (`float16` or
    // `bool`, which `calc` does not read) is left to the interpreter.
    if inputs.iter().any(|i| matches!(i.dt, DType::F16 | DType::Bool)) {
        return None;
    }
    let mut b = Builder { nodes: Vec::new(), cse: HashMap::new(), inputs };
    // An output pixel is nodata when any input pixel is its band's nodata value. Without an output
    // nodata value the mask is not used.
    let mut mask: Option<V> = None;
    for (i, input) in inputs.iter().enumerate().filter(|_| out_nodata.is_some()) {
        if let Some(nd) = input.nodata {
            if b.nodes.len() > MAX_INSTRUCTIONS {
                return None;
            }
            let a = b.emit(Instr::Load(i), input.dt);
            let eq = b.compare(CmpOp::Eq, &a, &V::W(Val::Float(nd)))?;
            mask = Some(match mask {
                None => eq,
                Some(m) => b.bin(Op::Or, &m, &eq, DType::Bool)?,
            });
        }
    }
    let mut result = b.eval(expr)?;
    let is_array = matches!(result, V::R(..));
    let ones = |b: &mut Builder| b.emit(Instr::Fill(Scalar::F64(1.0)), DType::F64);
    match (&mask, out_nodata) {
        (Some(m), Some(nd)) => {
            let not = b.not(m)?;
            let keep = b.to(&not, DType::I64, false)?;
            let masked = b.to(m, DType::I64, false)?;
            let kept = b.binary(BinOp::Mul, &keep, &result)?;
            let filled = b.binary(BinOp::Mul, &V::W(nd.clone()), &masked)?;
            result = b.binary(BinOp::Add, &kept, &filled)?;
        }
        _ if !is_array => {
            let ones = ones(&mut b);
            result = b.binary(BinOp::Mul, &ones, &result)?;
        }
        _ => {}
    }
    if result.dt()? == DType::F16 {
        result = b.to(&result, DType::F32, false)?;
    }
    if b.nodes.len() > MAX_INSTRUCTIONS {
        return None;
    }
    let (_, out) = Builder::reg_of(&result)?;
    let (slots, registers) = share_registers(&b.nodes, out);
    Some(Program { nodes: b.nodes, out, slots, registers })
}

/// The register of each node's result, and the type of each register. That of a result is free for others
/// after the last node that takes it, which itself writes another; that of `out` is never.
fn share_registers(nodes: &[Node], out: Reg) -> (Vec<usize>, Vec<DType>) {
    let mut last: Vec<usize> = (0..nodes.len()).collect();
    for (i, node) in nodes.iter().enumerate() {
        node.instr.takes().for_each(|r| last[r] = i);
    }
    last[out] = nodes.len();
    let (mut slots, mut registers) = (Vec::with_capacity(nodes.len()), Vec::new());
    let mut free: Vec<usize> = Vec::new();
    for (i, node) in nodes.iter().enumerate() {
        // The one freed last, whose values are the likeliest to be in cache.
        let slot = match free.iter().rposition(|s| registers[*s] == node.dt) {
            Some(k) => free.remove(k),
            None => {
                registers.push(node.dt);
                registers.len() - 1
            }
        };
        slots.push(slot);
        for r in node.instr.takes().chain([i]) {
            // An operand can be taken twice (`A * A`).
            if last[r] == i && !free.contains(&slots[r]) {
                free.push(slots[r]);
            }
        }
    }
    (slots, registers)
}

/// The pixels of an input band.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Slice<'a> {
    U8(&'a [u8]),
    I8(&'a [i8]),
    U16(&'a [u16]),
    I16(&'a [i16]),
    U32(&'a [u32]),
    I32(&'a [i32]),
    U64(&'a [u64]),
    I64(&'a [i64]),
    F32(&'a [f32]),
    F64(&'a [f64]),
}

/// A register's values.
#[derive(Debug)]
pub(crate) enum Buf {
    B(Vec<bool>),
    U8(Vec<u8>),
    I8(Vec<i8>),
    U16(Vec<u16>),
    I16(Vec<i16>),
    U32(Vec<u32>),
    I32(Vec<i32>),
    U64(Vec<u64>),
    I64(Vec<i64>),
    F16(Vec<f32>),
    F32(Vec<f32>),
    F64(Vec<f64>),
}

impl Default for Buf {
    fn default() -> Self {
        Buf::B(Vec::new())
    }
}

impl Buf {
    /// An empty register, which grows to the pixels of the blocks it computes (at most [`BLOCK`]):
    /// a raster of a few pixels needs no more.
    fn new(dt: DType) -> Self {
        match dt {
            DType::Bool => Buf::B(Vec::new()),
            DType::U8 => Buf::U8(Vec::new()),
            DType::I8 => Buf::I8(Vec::new()),
            DType::U16 => Buf::U16(Vec::new()),
            DType::I16 => Buf::I16(Vec::new()),
            DType::U32 => Buf::U32(Vec::new()),
            DType::I32 => Buf::I32(Vec::new()),
            DType::U64 => Buf::U64(Vec::new()),
            DType::I64 => Buf::I64(Vec::new()),
            DType::F16 => Buf::F16(Vec::new()),
            DType::F32 => Buf::F32(Vec::new()),
            DType::F64 => Buf::F64(Vec::new()),
        }
    }
}

/// Runs `$body` with `$t` the Rust type holding values of the data type `$dt`.
macro_rules! with_native {
    ($dt:expr, $t:ident => $body:expr) => {
        match $dt {
            DType::Bool => {
                type $t = bool;
                $body
            }
            DType::U8 => {
                type $t = u8;
                $body
            }
            DType::I8 => {
                type $t = i8;
                $body
            }
            DType::U16 => {
                type $t = u16;
                $body
            }
            DType::I16 => {
                type $t = i16;
                $body
            }
            DType::U32 => {
                type $t = u32;
                $body
            }
            DType::I32 => {
                type $t = i32;
                $body
            }
            DType::U64 => {
                type $t = u64;
                $body
            }
            DType::I64 => {
                type $t = i64;
                $body
            }
            DType::F16 | DType::F32 => {
                type $t = f32;
                $body
            }
            DType::F64 => {
                type $t = f64;
                $body
            }
        }
    };
}

/// The values of an operand: a slice, or one value for all.
#[derive(Clone, Copy)]
enum Src<'a, T> {
    S(&'a [T]),
    C(T),
}

impl<T: Copy> Src<'_, T> {
    #[inline(always)]
    fn at(&self, i: usize) -> T {
        match self {
            Src::S(s) => s[i],
            Src::C(c) => *c,
        }
    }
}

#[inline(always)]
fn zip2<T: Copy, U: Copy, R>(a: Src<T>, b: Src<U>, out: &mut [R], f: impl Fn(T, U) -> R) {
    match (a, b) {
        (Src::S(a), Src::S(b)) => {
            for ((o, x), y) in out.iter_mut().zip(a).zip(b) {
                *o = f(*x, *y);
            }
        }
        (Src::S(a), Src::C(y)) => {
            for (o, x) in out.iter_mut().zip(a) {
                *o = f(*x, y);
            }
        }
        (Src::C(x), Src::S(b)) => {
            for (o, y) in out.iter_mut().zip(b) {
                *o = f(x, *y);
            }
        }
        (Src::C(x), Src::C(y)) => {
            for o in out.iter_mut() {
                *o = f(x, y);
            }
        }
    }
}

/// Values written over a slice's, from its first.
struct Overwrite<'a, T>(&'a mut [T]);

impl<T> Extend<T> for Overwrite<'_, T> {
    #[inline(always)]
    fn extend<I: IntoIterator<Item = T>>(&mut self, values: I) {
        self.0.iter_mut().zip(values).for_each(|(o, v)| *o = v);
    }
}

/// Rounds an `f32` to `float16`.
#[inline(always)]
fn r16(x: f32) -> f32 {
    f16::from_f32(x).to_f32()
}

/// A Rust type holding values of a data type, with the interpreter's operations on them.
trait Native: Copy + Default + PartialOrd + Send + Sync + 'static {
    fn get(b: &Buf) -> &[Self];
    fn get_mut(b: &mut Buf) -> &mut Vec<Self>;
    fn of(s: Scalar) -> Self;
    /// The value as `f64` (booleans as 0 or 1).
    fn f64(self) -> f64;
    /// The value of an integer or boolean.
    fn i128(self) -> i128;
    fn truthy(self) -> bool;
    fn from_bool(b: bool) -> Self;
    /// An integer wrapped around to the type.
    fn from_i128(v: i128) -> Self;
    /// A value already rounded to a floating-point type.
    fn from_f64(v: f64) -> Self;
    const FLOAT: bool;
    fn bin(op: Op, dt: DType, a: Src<Self>, b: Src<Self>, out: &mut [Self]);
    fn un(op: Un, dt: DType, a: &[Self], out: &mut [Self]);
    fn test(t: Test, x: Self) -> bool;
}

fn wrong_register_type() -> ! {
    unreachable!("a register of another type")
}

/// Integer operations of the interpreter, for one type.
trait IntExt: Copy {
    fn is_negative(self) -> bool;
    fn wrapping_abs(self) -> Self;
    fn signum(self) -> Self;
}

macro_rules! int_ext {
    (signed $($t:ty)*) => {$(
        impl IntExt for $t {
            #[inline(always)]
            fn is_negative(self) -> bool {
                self < 0
            }
            #[inline(always)]
            fn wrapping_abs(self) -> Self {
                self.wrapping_abs()
            }
            #[inline(always)]
            fn signum(self) -> Self {
                self.signum()
            }
        }
    )*};
    (unsigned $($t:ty)*) => {$(
        impl IntExt for $t {
            #[inline(always)]
            fn is_negative(self) -> bool {
                false
            }
            #[inline(always)]
            fn wrapping_abs(self) -> Self {
                self
            }
            #[inline(always)]
            fn signum(self) -> Self {
                self.min(1)
            }
        }
    )*};
}
int_ext!(signed i8 i16 i32 i64);
int_ext!(unsigned u8 u16 u32 u64);

macro_rules! int_native {
    ($t:ty, $v:ident) => {
        impl Native for $t {
            const FLOAT: bool = false;
            fn get(b: &Buf) -> &[Self] {
                match b {
                    Buf::$v(v) => v,
                    _ => wrong_register_type(),
                }
            }
            fn get_mut(b: &mut Buf) -> &mut Vec<Self> {
                match b {
                    Buf::$v(v) => v,
                    _ => wrong_register_type(),
                }
            }
            fn of(s: Scalar) -> Self {
                match s {
                    Scalar::$v(v) => v,
                    _ => wrong_register_type(),
                }
            }
            #[inline(always)]
            fn f64(self) -> f64 {
                self as f64
            }
            #[inline(always)]
            fn i128(self) -> i128 {
                self as i128
            }
            #[inline(always)]
            fn truthy(self) -> bool {
                self != 0
            }
            #[inline(always)]
            fn from_bool(b: bool) -> Self {
                b as $t
            }
            #[inline(always)]
            fn from_i128(v: i128) -> Self {
                v as $t
            }
            #[inline(always)]
            fn from_f64(v: f64) -> Self {
                v as $t
            }
            fn bin(op: Op, _: DType, a: Src<Self>, b: Src<Self>, out: &mut [Self]) {
                match op {
                    Op::Add => zip2(a, b, out, |x: $t, y| x.wrapping_add(y)),
                    Op::Sub => zip2(a, b, out, |x: $t, y| x.wrapping_sub(y)),
                    Op::Mul => zip2(a, b, out, |x: $t, y| x.wrapping_mul(y)),
                    Op::FloorDiv => zip2(a, b, out, |x: $t, y: $t| {
                        if y == 0 {
                            0
                        } else {
                            let q = x.wrapping_div(y);
                            if x.wrapping_rem(y) != 0 && (x.is_negative() != y.is_negative()) { q.wrapping_sub(1) } else { q }
                        }
                    }),
                    Op::Mod => zip2(a, b, out, |x: $t, y: $t| {
                        if y == 0 {
                            0
                        } else {
                            let r = x.wrapping_rem(y);
                            if r != 0 && (r.is_negative() != y.is_negative()) { r.wrapping_add(y) } else { r }
                        }
                    }),
                    Op::Fmod => zip2(a, b, out, |x: $t, y: $t| if y == 0 { 0 } else { x.wrapping_rem(y) }),
                    Op::Pow => zip2(a, b, out, |x: $t, y: $t| {
                        // The exponent is not negative (see `int_binary`).
                        let (mut base, mut e, mut r) = (x, y as u128, 1 as $t);
                        while e > 0 {
                            if e & 1 == 1 {
                                r = r.wrapping_mul(base);
                            }
                            base = base.wrapping_mul(base);
                            e >>= 1;
                        }
                        r
                    }),
                    Op::And => zip2(a, b, out, |x: $t, y| x & y),
                    Op::Or => zip2(a, b, out, |x: $t, y| x | y),
                    Op::Xor => zip2(a, b, out, |x: $t, y| x ^ y),
                    Op::Min => zip2(a, b, out, |x: $t, y| x.min(y)),
                    Op::Max => zip2(a, b, out, |x: $t, y| x.max(y)),
                    _ => unreachable!("not an integer operation"),
                }
            }
            fn un(op: Un, _: DType, a: &[Self], out: &mut [Self]) {
                // One loop per operation, so each inlines and vectorizes (a function pointer chosen
                // once would be called per value).
                macro_rules! each {
                    ($f:expr) => {
                        for (o, x) in out.iter_mut().zip(a) {
                            *o = $f(*x);
                        }
                    };
                }
                match op {
                    Un::Neg => each!(|x: $t| x.wrapping_neg()),
                    Un::Invert => each!(|x: $t| !x),
                    Un::Abs => each!(|x: $t| x.wrapping_abs()),
                    Un::Sign => each!(|x: $t| x.signum()),
                    _ => unreachable!("not an integer operation"),
                }
            }
            fn test(t: Test, x: Self) -> bool {
                match t {
                    Test::SignBit => x.is_negative(),
                    Test::IsFinite => true,
                    Test::IsNan | Test::IsInf => false,
                }
            }
        }
    };
}
int_native!(u8, U8);
int_native!(i8, I8);
int_native!(u16, U16);
int_native!(i16, I16);
int_native!(u32, U32);
int_native!(i32, I32);
int_native!(u64, U64);
int_native!(i64, I64);

impl Native for bool {
    const FLOAT: bool = false;
    fn get(b: &Buf) -> &[Self] {
        match b {
            Buf::B(v) => v,
            _ => wrong_register_type(),
        }
    }
    fn get_mut(b: &mut Buf) -> &mut Vec<Self> {
        match b {
            Buf::B(v) => v,
            _ => wrong_register_type(),
        }
    }
    fn of(s: Scalar) -> Self {
        match s {
            Scalar::B(v) => v,
            _ => wrong_register_type(),
        }
    }
    fn f64(self) -> f64 {
        self as u8 as f64
    }
    fn i128(self) -> i128 {
        self as i128
    }
    fn truthy(self) -> bool {
        self
    }
    fn from_bool(b: bool) -> Self {
        b
    }
    fn from_i128(v: i128) -> Self {
        v != 0
    }
    fn from_f64(v: f64) -> Self {
        v != 0.0
    }
    fn bin(op: Op, _: DType, a: Src<Self>, b: Src<Self>, out: &mut [Self]) {
        match op {
            Op::And => zip2(a, b, out, |x, y| x & y),
            Op::Or => zip2(a, b, out, |x, y| x | y),
            Op::Xor => zip2(a, b, out, |x, y| x ^ y),
            _ => unreachable!("not a boolean operation"),
        }
    }
    fn un(op: Un, _: DType, a: &[Self], out: &mut [Self]) {
        match op {
            Un::Invert => {
                for (o, x) in out.iter_mut().zip(a) {
                    *o = !*x;
                }
            }
            _ => unreachable!("not a boolean operation"),
        }
    }
    fn test(t: Test, _: Self) -> bool {
        t == Test::IsFinite
    }
}

macro_rules! float_native {
    ($t:ty, $($v:ident)|+) => {
        impl Native for $t {
            const FLOAT: bool = true;
            fn get(b: &Buf) -> &[Self] {
                match b {
                    $(Buf::$v(v))|+ => v,
                    _ => wrong_register_type(),
                }
            }
            fn get_mut(b: &mut Buf) -> &mut Vec<Self> {
                match b {
                    $(Buf::$v(v))|+ => v,
                    _ => wrong_register_type(),
                }
            }
            fn of(s: Scalar) -> Self {
                match s {
                    $(Scalar::$v(v))|+ => v,
                    _ => wrong_register_type(),
                }
            }
            #[inline(always)]
            fn f64(self) -> f64 {
                self as f64
            }
            fn i128(self) -> i128 {
                self as i128
            }
            #[inline(always)]
            fn truthy(self) -> bool {
                self != 0.0
            }
            #[inline(always)]
            fn from_bool(b: bool) -> Self {
                b as u8 as $t
            }
            fn from_i128(v: i128) -> Self {
                v as $t
            }
            #[inline(always)]
            fn from_f64(v: f64) -> Self {
                v as $t
            }
            fn bin(op: Op, dt: DType, a: Src<Self>, b: Src<Self>, out: &mut [Self]) {
                // `float16` is computed in `f32`, and rounded.
                let half = dt == DType::F16;
                macro_rules! each {
                    ($f:expr) => {
                        if half { zip2(a, b, out, |x, y| r16($f(x, y) as f32) as $t) } else { zip2(a, b, out, $f) }
                    };
                }
                match op {
                    Op::Add => each!(|x: $t, y: $t| x + y),
                    Op::Sub => each!(|x: $t, y: $t| x - y),
                    Op::Mul => each!(|x: $t, y: $t| x * y),
                    Op::Div => each!(|x: $t, y: $t| x / y),
                    // `fbin_t`'s formulas, without its test of the operation for each value.
                    Op::Min => each!(|x: $t, y: $t| if x.is_nan() || x <= y { x } else { y }),
                    Op::Max => each!(|x: $t, y: $t| if x.is_nan() || x >= y { x } else { y }),
                    Op::Fmin => each!(|x: $t, y: $t| if y.is_nan() || x <= y { x } else { y }),
                    Op::Fmax => each!(|x: $t, y: $t| if y.is_nan() || x >= y { x } else { y }),
                    op => {
                        let f = op.fbin();
                        each!(|x: $t, y: $t| eval::fbin_t(f, x, y))
                    }
                }
            }
            fn un(op: Un, dt: DType, a: &[Self], out: &mut [Self]) {
                let half = dt == DType::F16;
                macro_rules! each {
                    ($f:expr) => {
                        if half {
                            for (o, x) in out.iter_mut().zip(a) {
                                *o = r16($f(*x) as f32) as $t;
                            }
                        } else {
                            for (o, x) in out.iter_mut().zip(a) {
                                *o = $f(*x);
                            }
                        }
                    };
                }
                match op {
                    Un::Neg => each!(|x: $t| -x),
                    Un::Abs => each!(|x: $t| x.abs()),
                    Un::Sign => each!(|x: $t| if x > 0.0 {
                        1.0
                    } else if x < 0.0 {
                        -1.0
                    } else if x == 0.0 {
                        0.0
                    } else {
                        x
                    }),
                    Un::Floor => each!(|x: $t| x.floor()),
                    Un::Ceil => each!(|x: $t| x.ceil()),
                    Un::Trunc => each!(|x: $t| x.trunc()),
                    Un::Sqrt => each!(|x: $t| x.sqrt()),
                    Un::Func(name) => {
                        let mut out = Overwrite(out);
                        if half {
                            <$t as Fl>::map_unary(name, a, |x| x, |r| r16(r as f32) as $t, &mut out)
                        } else {
                            <$t as Fl>::map_unary(name, a, |x| x, |r| r, &mut out)
                        }
                        .expect("a known function")
                    }
                    Un::PowHalf => {
                        for (o, x) in out.iter_mut().zip(a) {
                            *o = eval::round_float((*x as f64).sqrt(), dt) as $t;
                        }
                    }
                    Un::Round(0) => each!(|x: $t| x.round_ties_even()),
                    Un::Round(d) => {
                        let r = eval::Round::new(d, dt);
                        for (o, x) in out.iter_mut().zip(a) {
                            *o = r.apply(*x as f64) as $t;
                        }
                    }
                    Un::Invert => unreachable!("not a floating-point operation"),
                }
            }
            fn test(t: Test, x: Self) -> bool {
                match t {
                    Test::IsNan => x.is_nan(),
                    Test::IsInf => x.is_infinite(),
                    Test::IsFinite => x.is_finite(),
                    Test::SignBit => x.is_sign_negative(),
                }
            }
        }
    };
}
float_native!(f32, F16 | F32);
float_native!(f64, F64);

/// [`Arr::cast`] of each value, from type `sdt` to type `ddt`.
fn cast<S: Native, D: Native>(src: &[S], sdt: DType, ddt: DType, out: &mut [D]) {
    if ddt == DType::Bool {
        for (o, x) in out.iter_mut().zip(src) {
            *o = D::from_bool(x.truthy());
        }
    } else if ddt.is_float() {
        // Through `f64`, as the interpreter converts: a 64-bit integer is rounded once to `f64`,
        // then to the type.
        match ddt {
            DType::F64 => {
                for (o, x) in out.iter_mut().zip(src) {
                    *o = D::from_f64(x.f64());
                }
            }
            DType::F32 => {
                for (o, x) in out.iter_mut().zip(src) {
                    *o = D::from_f64(x.f64() as f32 as f64);
                }
            }
            _ => {
                for (o, x) in out.iter_mut().zip(src) {
                    *o = D::from_f64(f16::from_f64(x.f64()).to_f64());
                }
            }
        }
    } else if sdt.is_float() {
        for (o, x) in out.iter_mut().zip(src) {
            *o = D::from_i128(eval::float_to_int(x.f64(), ddt));
        }
    } else {
        for (o, x) in out.iter_mut().zip(src) {
            *o = D::from_i128(x.i128());
        }
    }
}

fn cmp<T: Native>(op: CmpOp, a: Src<T>, b: Src<T>, out: &mut [bool]) {
    match op {
        CmpOp::Lt => zip2(a, b, out, |x, y| x < y),
        CmpOp::Le => zip2(a, b, out, |x, y| x <= y),
        CmpOp::Gt => zip2(a, b, out, |x, y| x > y),
        CmpOp::Ge => zip2(a, b, out, |x, y| x >= y),
        CmpOp::Eq => zip2(a, b, out, |x, y| x == y),
        CmpOp::Ne => zip2(a, b, out, |x, y| x != y),
    }
}

fn select<T: Native>(c: Src<bool>, a: Src<T>, b: Src<T>, out: &mut [T]) {
    match (c, a, b) {
        (Src::S(c), Src::S(a), Src::S(b)) => {
            for (((o, c), x), y) in out.iter_mut().zip(c).zip(a).zip(b) {
                *o = if *c { *x } else { *y };
            }
        }
        (Src::S(c), Src::S(a), Src::C(y)) => {
            for ((o, c), x) in out.iter_mut().zip(c).zip(a) {
                *o = if *c { *x } else { y };
            }
        }
        (Src::S(c), Src::C(x), Src::S(b)) => {
            for ((o, c), y) in out.iter_mut().zip(c).zip(b) {
                *o = if *c { x } else { *y };
            }
        }
        (Src::S(c), Src::C(x), Src::C(y)) => {
            for (o, c) in out.iter_mut().zip(c) {
                *o = if *c { x } else { y };
            }
        }
        (c, a, b) => {
            for (i, o) in out.iter_mut().enumerate() {
                *o = if c.at(i) { a.at(i) } else { b.at(i) };
            }
        }
    }
}

/// An output type of `calc`.
pub(crate) trait OutNative: Copy + Send {
    fn from_f64(v: f64) -> Self;
    fn from_i64(v: i64) -> Self;
}

macro_rules! out_native {
    ($($t:ty)*) => {$(
        impl OutNative for $t {
            #[inline(always)]
            fn from_f64(v: f64) -> Self {
                v as $t
            }
            #[inline(always)]
            fn from_i64(v: i64) -> Self {
                v as $t
            }
        }
    )*};
}
out_native!(u8 i8 u16 i16 u32 i32 u64 i64 f32 f64);

/// Writes values of type `dt` to the output as [`to_output`](super::to_output) converts them.
fn write_out<T: Native, O: OutNative>(v: &[T], dt: DType, out: &mut [O], conv: &super::OutputConversion) {
    use crate::raster::DataType;
    if dt == DType::Bool {
        for (o, x) in out.iter_mut().zip(v) {
            *o = O::from_i64(x.truthy() as i64);
        }
    } else if T::FLOAT {
        let f32_src = dt == DType::F32;
        if !conv.int_out && conv.out == DataType::F32 {
            for (o, x) in out.iter_mut().zip(v) {
                *o = O::from_f64(x.f64() as f32 as f64);
            }
        } else if !conv.int_out {
            for (o, x) in out.iter_mut().zip(v) {
                *o = O::from_f64(x.f64());
            }
        } else {
            // `conv.float` with its choices made once, so that the loop vectorizes: the value
            // rounded half away from zero (half up to an unsigned type) in the source's float
            // type, then cast. The cast saturates at the output type's range and truncates
            // within it, and gives 0 for NaN, as `conv.float`'s clamp and truncation do.
            let away = |x: f64| if x > 0.0 { x + 0.5 } else { x - 0.5 };
            let away32 = |x: f32| if x > 0.0 { x + 0.5 } else { x - 0.5 };
            match (f32_src, conv.unsigned) {
                (true, true) => out.iter_mut().zip(v).for_each(|(o, x)| *o = O::from_f64((x.f64() as f32 + 0.5) as f64)),
                (true, false) => out.iter_mut().zip(v).for_each(|(o, x)| *o = O::from_f64(away32(x.f64() as f32) as f64)),
                (false, true) => out.iter_mut().zip(v).for_each(|(o, x)| *o = O::from_f64(x.f64() + 0.5)),
                (false, false) => out.iter_mut().zip(v).for_each(|(o, x)| *o = O::from_f64(away(x.f64()))),
            }
        }
    } else if dt.bits() <= 32 {
        // Exact in `f64`.
        let (lo, hi) = dt.range();
        if conv.int_out && lo >= conv.lo as i128 && hi <= conv.hi as i128 {
            for (o, x) in out.iter_mut().zip(v) {
                *o = O::from_i64(x.i128() as i64);
            }
        } else if !conv.int_out && conv.out == DataType::F32 {
            for (o, x) in out.iter_mut().zip(v) {
                *o = O::from_f64(x.f64() as f32 as f64);
            }
        } else if !conv.int_out {
            for (o, x) in out.iter_mut().zip(v) {
                *o = O::from_f64(x.f64());
            }
        } else {
            // Clamped in `i64`, which holds every value of a type of at most 32 bits and, unlike
            // `conv.int` (through `i128` and `f64`), vectorizes.
            let (lo, hi) = (conv.lo as i64, conv.hi as i64);
            for (o, x) in out.iter_mut().zip(v) {
                *o = O::from_i64((x.i128() as i64).clamp(lo, hi));
            }
        }
    } else if conv.int_out && dt == DType::I64 && conv.out != DataType::U64 {
        // The output range is within `i64`: clamping there is clamping in `i128`.
        let (lo, hi) = (conv.lo as i64, conv.hi as i64);
        for (o, x) in out.iter_mut().zip(v) {
            *o = O::from_f64((x.i128() as i64).clamp(lo, hi) as f64);
        }
    } else {
        for (o, x) in out.iter_mut().zip(v) {
            *o = O::from_f64(conv.int(x.i128()));
        }
    }
}

/// The results of a program's nodes, each in its register.
struct Results<'a> {
    registers: &'a [Buf],
    slots: &'a [usize],
}

impl std::ops::Index<Reg> for Results<'_> {
    type Output = Buf;

    fn index(&self, r: Reg) -> &Buf {
        &self.registers[self.slots[r]]
    }
}

fn src<'a, T: Native>(regs: &'a Results, o: Opd, n: usize) -> Src<'a, T> {
    match o {
        Opd::R(r) => Src::S(&T::get(&regs[r])[..n]),
        Opd::S(s) => Src::C(T::of(s)),
    }
}

/// A register's values, resized to `n`.
fn dst<T: Native>(b: &mut Buf, n: usize) -> &mut [T] {
    let v = T::get_mut(b);
    v.resize(n, T::default());
    &mut v[..n]
}

impl Program {
    /// The registers of a worker.
    pub(crate) fn registers(&self) -> Vec<Buf> {
        self.registers.iter().map(|dt| Buf::new(*dt)).collect()
    }

    /// Computes the `out.len()` pixels from `start` (at most [`BLOCK`]) and writes them, converted
    /// to the output type.
    pub(crate) fn run_block<O: OutNative>(
        &self,
        inputs: &[Slice],
        start: usize,
        regs: &mut [Buf],
        out: &mut [O],
        conv: &super::OutputConversion,
    ) {
        let n = out.len();
        for (i, node) in self.nodes.iter().enumerate() {
            let mut buf = std::mem::take(&mut regs[self.slots[i]]);
            self.exec(node, inputs, start, n, &Results { registers: regs, slots: &self.slots }, &mut buf);
            regs[self.slots[i]] = buf;
        }
        let dt = self.nodes[self.out].dt;
        with_native!(dt, T => write_out::<T, O>(&T::get(&regs[self.slots[self.out]])[..n], dt, out, conv))
    }

    fn exec(&self, node: &Node, inputs: &[Slice], start: usize, n: usize, regs: &Results, buf: &mut Buf) {
        let dt = node.dt;
        match node.instr {
            Instr::Load(i) => {
                macro_rules! load {
                    ($($v:ident)*) => {
                        match (inputs[i], &mut *buf) {
                            $((Slice::$v(s), Buf::$v(b)) => {
                                b.clear();
                                b.extend_from_slice(&s[start..start + n]);
                            })*
                            (Slice::F32(_), Buf::F32(_)) => {}
                            _ => wrong_register_type(),
                        }
                    };
                }
                load!(U8 I8 U16 I16 U32 I32 U64 I64 F64);
                if let (Slice::F32(s), Buf::F32(b)) = (inputs[i], buf) {
                    // The interpreter holds `float32` values in `f64`s: a signaling NaN is quieted,
                    // its payload kept, as by the conversion to `f64` and back.
                    b.clear();
                    b.extend(s[start..start + n].iter().map(|x| if x.is_nan() { f32::from_bits(x.to_bits() | 0x0040_0000) } else { *x }));
                }
            }
            Instr::Fill(s) => with_native!(dt, T => dst::<T>(buf, n).fill(T::of(s))),
            Instr::Cast(r) => {
                let sdt = self.nodes[r].dt;
                with_native!(sdt, S => with_native!(dt, D => cast::<S, D>(&S::get(&regs[r])[..n], sdt, dt, dst::<D>(buf, n))))
            }
            Instr::Bin(op, a, b) => with_native!(dt, T => T::bin(op, dt, src::<T>(regs, a, n), src::<T>(regs, b, n), dst::<T>(buf, n))),
            Instr::Cmp(op, odt, a, b) => {
                with_native!(odt, T => cmp::<T>(op, src::<T>(regs, a, n), src::<T>(regs, b, n), dst::<bool>(buf, n)))
            }
            Instr::Select(c, a, b) => {
                with_native!(dt, T => select::<T>(src::<bool>(regs, c, n), src::<T>(regs, a, n), src::<T>(regs, b, n), dst::<T>(buf, n)))
            }
            Instr::Un(op, r) => with_native!(dt, T => T::un(op, dt, &T::get(&regs[r])[..n], dst::<T>(buf, n))),
            Instr::Test(t, r) => {
                let sdt = self.nodes[r].dt;
                with_native!(sdt, T => {
                    let a = &T::get(&regs[r])[..n];
                    for (o, x) in dst::<bool>(buf, n).iter_mut().zip(a) {
                        *o = T::test(t, *x);
                    }
                })
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests;
