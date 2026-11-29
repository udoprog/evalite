//! The form a program's code runs in: each instruction with what its types
//! say about it worked out, so running it looks up no types, and the
//! common short runs of instructions fused into one, made the first time
//! the program runs.
//!
//! It is not stored: [`Program::to_bytes`](crate::Program::to_bytes) writes
//! the instructions and the verifier checks them, and this is made from
//! them after. There is one op per instruction, at the same index, so a
//! jump lands on an op as it would on an instruction. A fused op runs the
//! instructions from its own index and moves past them all; those after
//! its first keep their own ops, for jumps that land between them. Only a
//! fused op's last instruction may jump.

use std::sync::OnceLock;

use crate::message::Fault;
use crate::program::Instr;
use crate::types::{TypeId, TypeNode, Types};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    Int(i64),
    Bool(bool),
    Const(u32),
    /// `Global` of a one-word value.
    Global(u32),
    /// `Global` of a value of `width` words.
    GlobalWide {
        at: u32,
        width: usize,
    },
    Neg,
    Abs,
    Not,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
    OptionEq(TypeId),
    OptionNe(TypeId),
    And(u32),
    Or(u32),
    Field {
        at: u32,
        width: usize,
    },
    /// `Index` of a list whose entries are `width` words.
    Index(usize),
    Get {
        width: usize,
        tagged: bool,
    },
    List {
        len: u32,
        width: usize,
    },
    /// `Map` whose values are `width` words.
    Map {
        keys: u32,
        width: usize,
    },
    Record {
        fields: u32,
        words: usize,
    },
    Min(u32),
    Max(u32),
    Clamp,
    /// `UnwrapOr` and the rest of an option with a niche, one word.
    UnwrapOr,
    /// `UnwrapOr` and the rest of a tagged option whose value is this many
    /// words.
    UnwrapOrTagged(usize),
    Unwrap,
    UnwrapTagged(usize),
    IsSome,
    IsNone,
    IsSomeTagged(usize),
    IsNoneTagged(usize),
    /// `Some` of an option with a niche, which leaves its value as it is.
    Some,
    SomeTagged(usize),
    None,
    NoneTagged(usize),
    Empty,
    Len,
    Call(u32),
    /// `MapIndex` or `MapIndexHex` of a map whose values are `width` words.
    MapIndex {
        width: usize,
        strings: bool,
        hex: bool,
    },
    MapGet {
        width: usize,
        strings: bool,
        tagged: bool,
    },
    /// An instruction whose types are not what it needs, which fails.
    Fault(Fault),
    /// `Global { at }` of an `Option<Int>`, `Int(default)`, `UnwrapOr`.
    GlobalUnwrapOr {
        at: u32,
        default: i64,
    },
    /// `Global` of a one-word value, `Add`.
    AddGlobal(u32),
    /// `Field { at }` of an `Option<Int>`, `Int(default)`, `UnwrapOr`.
    FieldUnwrapOr {
        at: u32,
        default: i64,
    },
    /// `Int(default)`, `UnwrapOr` of an `Option<Int>`.
    UnwrapOrInt(i64),
    /// `Global` of an option of `width` words, `IsSome` or `IsNone`.
    GlobalIsSome {
        at: u32,
        width: u32,
        tagged: bool,
    },
    GlobalIsNone {
        at: u32,
        width: u32,
        tagged: bool,
    },
    /// `Global` of a record, `Field { at: field }` of `width` words.
    GlobalField {
        at: u32,
        field: u32,
        width: u32,
    },
    /// `Int(n)`, then `Add` and the rest.
    AddInt(i64),
    SubInt(i64),
    MulInt(i64),
    DivInt(i64),
    RemInt(i64),
    /// `Int(n)`, then a comparison.
    CmpInt(Cmp, i64),
    /// A comparison, then `And(skip)` or, with `or`, `Or(skip)`.
    Branch {
        cmp: Cmp,
        or: bool,
        skip: u32,
    },
    /// `Int(n)`, a comparison, then `And(skip)` or `Or(skip)`.
    BranchInt {
        cmp: Cmp,
        or: bool,
        skip: u32,
        n: i64,
    },
}

/// A comparison of two one-word values, `Int`s for the orderings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cmp {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
}

impl Cmp {
    const fn of(instr: Instr) -> Option<Self> {
        Some(match instr {
            Instr::Lt => Self::Lt,
            Instr::Le => Self::Le,
            Instr::Gt => Self::Gt,
            Instr::Ge => Self::Ge,
            Instr::Eq => Self::Eq,
            Instr::Ne => Self::Ne,
            _ => return None,
        })
    }

    /// `a` compared with `b`; for `Eq` and `Ne`, their words.
    #[inline]
    pub(crate) const fn test(self, a: i64, b: i64) -> bool {
        match self {
            Self::Lt => a < b,
            Self::Le => a <= b,
            Self::Gt => a > b,
            Self::Ge => a >= b,
            Self::Eq => a == b,
            Self::Ne => a != b,
        }
    }
}

impl Op {
    /// The instructions it runs, each a step.
    pub(crate) const fn steps(self) -> usize {
        match self {
            Self::AddGlobal(_)
            | Self::UnwrapOrInt(_)
            | Self::GlobalIsSome { .. }
            | Self::GlobalIsNone { .. }
            | Self::GlobalField { .. }
            | Self::AddInt(_)
            | Self::SubInt(_)
            | Self::MulInt(_)
            | Self::DivInt(_)
            | Self::RemInt(_)
            | Self::CmpInt(..)
            | Self::Branch { .. } => 2,
            Self::GlobalUnwrapOr { .. } | Self::FieldUnwrapOr { .. } | Self::BranchInt { .. } => 3,
            _ => 1,
        }
    }

    /// Whether a run of ops paid for at once ends with it: it may jump, or
    /// takes more steps as it runs than its instructions.
    const fn ends_run(self) -> bool {
        matches!(
            self,
            Self::And(_)
                | Self::Or(_)
                | Self::Branch { .. }
                | Self::BranchInt { .. }
                | Self::List { .. }
                | Self::Map { .. }
                | Self::Record { .. }
                | Self::Min(_)
                | Self::Max(_)
                | Self::Call(_)
                | Self::MapIndex { .. }
                | Self::MapGet { .. }
                | Self::Fault(_)
        )
    }
}

/// A program's ops, one per instruction, and the steps of the run that
/// starts at each (section 6.3 of the design).
#[derive(Debug, Clone, Default)]
pub(crate) struct Ops {
    pub(crate) ops: Vec<Op>,
    /// The steps of the ops from each, one after another, through the next
    /// that ends a run. No op among them jumps, or takes steps of its own,
    /// before the last, so they can be paid for at once.
    pub(crate) runs: Vec<u32>,
    /// The instructions run one at a time, each paid for alone, made when
    /// a run first has too few steps left for its ops.
    plain: OnceLock<Box<Ops>>,
}

impl PartialEq for Ops {
    fn eq(&self, other: &Self) -> bool {
        self.ops == other.ops && self.runs == other.runs
    }
}

impl Eq for Ops {}

impl Ops {
    /// The ops of `code`, the code these are made from, each run alone.
    pub(crate) fn plain(&self, types: &Types, code: &[Instr]) -> &Ops {
        self.plain.get_or_init(|| Box::new(plain(types, code)))
    }

    fn new(ops: Vec<Op>) -> Self {
        let mut runs = vec![0u32; ops.len()];

        // From the end, so the run after each is known.
        for (at, op) in ops.iter().enumerate().rev() {
            let steps = u32::try_from(op.steps()).unwrap_or(u32::MAX);
            let after = match at.checked_add(op.steps()) {
                Some(next) if !op.ends_run() => runs.get(next).copied().unwrap_or(0),
                _ => 0,
            };

            // A run too long to count is cut: one may start at any op.
            if let Some(run) = runs.get_mut(at) {
                *run = steps.checked_add(after).unwrap_or(steps);
            }
        }

        Self {
            ops,
            runs,
            plain: OnceLock::new(),
        }
    }
}

/// The ops of `code`.
pub(crate) fn ops(types: &Types, code: &[Instr]) -> Ops {
    let mut out = Vec::with_capacity(code.len());
    let mut rest = code;

    while let Some((first, after)) = rest.split_first() {
        out.push(fused(types, *first, after).unwrap_or_else(|| single(types, *first)));
        rest = after;
    }

    Ops::new(out)
}

/// The ops of `code`, each instruction run alone, paid for one by one.
pub(crate) fn plain(types: &Types, code: &[Instr]) -> Ops {
    let ops: Vec<Op> = code.iter().map(|i| single(types, *i)).collect();

    Ops {
        runs: vec![1; ops.len()],
        ops,
        plain: OnceLock::new(),
    }
}

/// The op of `first` and the instructions `after` it fused, if they are
/// a run that fuses.
fn fused(types: &Types, first: Instr, after: &[Instr]) -> Option<Op> {
    let option_int = |ty: TypeId| match types.get(ty) {
        Some(TypeNode::Option(inner)) => matches!(types.get(*inner), Some(TypeNode::Int)),
        _ => false,
    };
    let width32 = |ty: TypeId| u32::try_from(types.width(ty)).ok();
    let branch = |cmp: Cmp, next: Option<&Instr>| match next {
        Some(Instr::And(skip)) => Some((cmp, false, *skip)),
        Some(Instr::Or(skip)) => Some((cmp, true, *skip)),
        _ => None,
    };

    Some(match (first, after) {
        (Instr::Global { at, ty }, [Instr::Int(default), Instr::UnwrapOr(option), ..])
            if ty == *option && option_int(ty) =>
        {
            Op::GlobalUnwrapOr {
                at,
                default: *default,
            }
        }
        (Instr::Field { at, ty }, [Instr::Int(default), Instr::UnwrapOr(option), ..])
            if ty == *option && option_int(ty) =>
        {
            Op::FieldUnwrapOr {
                at,
                default: *default,
            }
        }
        (Instr::Global { at, ty }, [Instr::IsSome(option) | Instr::IsNone(option), ..])
            if ty == *option =>
        {
            let width = width32(ty)?;
            let tagged = types.tagged(ty).is_some();

            match after.first() {
                Some(Instr::IsSome(_)) => Op::GlobalIsSome { at, width, tagged },
                _ => Op::GlobalIsNone { at, width, tagged },
            }
        }
        // Not when the field is an option `FieldUnwrapOr` reads.
        (
            Instr::Global { at, ty },
            [
                Instr::Field {
                    at: field,
                    ty: inner,
                },
                rest @ ..,
            ],
        ) if matches!(types.get(ty), Some(TypeNode::Record(_)))
            && !(option_int(*inner)
                && matches!(rest, [Instr::Int(_), Instr::UnwrapOr(o), ..] if o == inner)) =>
        {
            Op::GlobalField {
                at,
                field: *field,
                width: width32(*inner)?,
            }
        }
        (Instr::Global { at, ty }, [Instr::Add, ..]) if types.width(ty) == 1 => Op::AddGlobal(at),
        (Instr::Int(default), [Instr::UnwrapOr(option), ..]) if option_int(*option) => {
            Op::UnwrapOrInt(default)
        }
        (Instr::Int(n), [compare, rest @ ..]) => {
            if let Some(cmp) = Cmp::of(*compare) {
                match branch(cmp, rest.first()) {
                    Some((cmp, or, skip)) => Op::BranchInt { cmp, or, skip, n },
                    None => Op::CmpInt(cmp, n),
                }
            } else {
                match compare {
                    Instr::Add => Op::AddInt(n),
                    Instr::Sub => Op::SubInt(n),
                    Instr::Mul => Op::MulInt(n),
                    Instr::Div => Op::DivInt(n),
                    Instr::Rem => Op::RemInt(n),
                    _ => return None,
                }
            }
        }
        (compare, [next, ..]) => {
            let (cmp, or, skip) = branch(Cmp::of(compare)?, Some(next))?;
            Op::Branch { cmp, or, skip }
        }
        _ => return None,
    })
}

/// The op of `instr` run alone.
pub(crate) fn single(types: &Types, instr: Instr) -> Op {
    let width = |ty: TypeId| types.width(ty);

    match instr {
        Instr::Int(n) => Op::Int(n),
        Instr::Bool(b) => Op::Bool(b),
        Instr::Const(c) => Op::Const(c),
        Instr::Global { at, ty } => match width(ty) {
            1 => Op::Global(at),
            width => Op::GlobalWide { at, width },
        },
        Instr::Neg => Op::Neg,
        Instr::Abs => Op::Abs,
        Instr::Not => Op::Not,
        Instr::Add => Op::Add,
        Instr::Sub => Op::Sub,
        Instr::Mul => Op::Mul,
        Instr::Div => Op::Div,
        Instr::Rem => Op::Rem,
        Instr::Lt => Op::Lt,
        Instr::Le => Op::Le,
        Instr::Gt => Op::Gt,
        Instr::Ge => Op::Ge,
        Instr::Eq => Op::Eq,
        Instr::Ne => Op::Ne,
        Instr::OptionEq(option) => Op::OptionEq(option),
        Instr::OptionNe(option) => Op::OptionNe(option),
        Instr::And(skip) => Op::And(skip),
        Instr::Or(skip) => Op::Or(skip),
        Instr::Field { at, ty } => Op::Field {
            at,
            width: width(ty),
        },
        Instr::Index(entry) => Op::Index(width(entry)),
        // An option of the entry: tagged when the entry has no niche.
        Instr::Get(entry) => Op::Get {
            width: width(entry),
            tagged: !types.has_niche(entry),
        },
        Instr::List { len, entry } => Op::List {
            len,
            width: width(entry),
        },
        Instr::Map { keys, map } => match types.get(map) {
            Some(TypeNode::Map { value, .. }) => Op::Map {
                keys,
                width: width(*value),
            },
            _ => Op::Fault(Fault::NoSuchType),
        },
        Instr::Record(record) => match types.get(record) {
            Some(TypeNode::Record(fields)) => match u32::try_from(fields.len()) {
                Ok(fields) => Op::Record {
                    fields,
                    words: types.record_len(record),
                },
                Err(_) => Op::Fault(Fault::ListTooLarge),
            },
            _ => Op::Fault(Fault::NoSuchType),
        },
        Instr::Min(n) => Op::Min(n),
        Instr::Max(n) => Op::Max(n),
        Instr::Clamp => Op::Clamp,
        Instr::UnwrapOr(option) => match types.tagged(option) {
            Some(width) => Op::UnwrapOrTagged(width),
            None => Op::UnwrapOr,
        },
        Instr::Unwrap(option) => match types.tagged(option) {
            Some(width) => Op::UnwrapTagged(width),
            None => Op::Unwrap,
        },
        Instr::IsSome(option) => match types.tagged(option) {
            Some(width) => Op::IsSomeTagged(width),
            None => Op::IsSome,
        },
        Instr::IsNone(option) => match types.tagged(option) {
            Some(width) => Op::IsNoneTagged(width),
            None => Op::IsNone,
        },
        Instr::Some(option) => match types.tagged(option) {
            Some(width) => Op::SomeTagged(width),
            None => Op::Some,
        },
        Instr::None(option) => match types.tagged(option) {
            Some(width) => Op::NoneTagged(width),
            None => Op::None,
        },
        Instr::Empty(_) => Op::Empty,
        Instr::Len => Op::Len,
        Instr::Call(f) => Op::Call(f),
        Instr::MapIndex(map) | Instr::MapIndexHex(map) | Instr::MapGet(map) => {
            let Some(TypeNode::Map { key, value }) = types.get(map) else {
                return Op::Fault(Fault::NoSuchType);
            };

            let strings = matches!(types.get(*key), Some(TypeNode::String));
            let width = width(*value);

            match instr {
                Instr::MapGet(_) => Op::MapGet {
                    width,
                    strings,
                    tagged: !types.has_niche(*value),
                },
                _ => Op::MapIndex {
                    width,
                    strings,
                    hex: matches!(instr, Instr::MapIndexHex(_)),
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Op;

    /// An op is no larger than an instruction.
    #[test]
    fn an_op_is_an_instruction() {
        assert_eq!(size_of::<Op>(), size_of::<crate::program::Instr>());
    }
}
