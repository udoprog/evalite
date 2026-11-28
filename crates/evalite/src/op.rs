//! The form a program's code runs in: each instruction with the widths
//! its types give worked out, and the common short runs of instructions
//! fused into one, made once when the program is made.
//!
//! It is not stored: [`Program::to_bytes`](crate::Program::to_bytes) writes
//! the instructions and the verifier checks them, and this is made from
//! them after. There is one op per instruction, at the same index, so a
//! jump lands on an op as it would on an instruction. A fused op runs the
//! instructions from its own index and moves past them all; those after
//! its first keep their own ops, for jumps that land between them. No
//! fused run holds a jump.

use crate::program::Instr;
use crate::types::{TypeId, TypeNode, Types};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    /// The instruction, run as it is.
    Instr(Instr),
    /// `Global { at }` of an `Option<Int>`, `Int(default)`, `UnwrapOr`.
    GlobalUnwrapOr { at: u32, default: i64 },
    /// `Global` of a one-word value, `Add`.
    AddGlobal(u32),
    /// `Field { at }` of an `Option<Int>`, `Int(default)`, `UnwrapOr`.
    FieldUnwrapOr { at: u32, default: i64 },
    /// `Int(default)`, `UnwrapOr` of an `Option<Int>`.
    UnwrapOrInt(i64),
}

impl Op {
    /// The instructions it runs, each a step.
    pub(crate) const fn steps(self) -> usize {
        match self {
            Self::Instr(_) => 1,
            Self::AddGlobal(_) | Self::UnwrapOrInt(_) => 2,
            Self::GlobalUnwrapOr { .. } | Self::FieldUnwrapOr { .. } => 3,
        }
    }
}

/// The ops of `code`, one per instruction.
pub(crate) fn ops(types: &Types, code: &[Instr]) -> Vec<Op> {
    let option_int = |ty: TypeId| match types.get(ty) {
        Some(TypeNode::Option(inner)) => matches!(types.get(*inner), Some(TypeNode::Int)),
        _ => false,
    };
    let one_word = |ty: TypeId| types.width(ty) == 1;

    let mut out = Vec::with_capacity(code.len());
    let mut rest = code;

    while let Some((first, after)) = rest.split_first() {
        let op = match (*first, after) {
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
            (Instr::Global { at, ty }, [Instr::Add, ..]) if one_word(ty) => Op::AddGlobal(at),
            (Instr::Int(default), [Instr::UnwrapOr(option), ..]) if option_int(*option) => {
                Op::UnwrapOrInt(default)
            }
            (instr, _) => Op::Instr(instr),
        };

        out.push(op);
        rest = after;
    }

    out
}

#[cfg(test)]
mod tests {
    use super::Op;

    /// An op is an instruction and a tag (rustc does not fit the fused
    /// ops' fields beside the instruction's own tag).
    #[test]
    fn an_op_is_an_instruction_and_a_word() {
        assert_eq!(size_of::<Op>(), size_of::<crate::program::Instr>() + 8);
    }
}
