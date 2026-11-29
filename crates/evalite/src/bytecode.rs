//! The stored form of a program's code: one byte string, each instruction
//! an opcode byte, then its operands, little-endian, as many bytes as the
//! opcode says (section 8 of the design). It decodes in one pass over the
//! bytes rather than a value at a time. Every byte string either decodes
//! to code, or is refused, naming the instruction it fails at; the
//! verifier then checks the code as before.

use std::fmt;

use musli::de::UnsizedVisitor;
use musli::{Context, Decoder, Encoder};

use crate::program::Instr;
use crate::types::TypeId;

const NEG: u8 = 0;
const NOT: u8 = 1;
const ADD: u8 = 2;
const SUB: u8 = 3;
const MUL: u8 = 4;
const DIV: u8 = 5;
const REM: u8 = 6;
const EQ: u8 = 7;
const NE: u8 = 8;
const LT: u8 = 9;
const LE: u8 = 10;
const GT: u8 = 11;
const GE: u8 = 12;
const ABS: u8 = 13;
const CLAMP: u8 = 14;
const LEN: u8 = 15;
const BOOL: u8 = 16;
const INT: u8 = 17;
const CONST: u8 = 18;
const AND: u8 = 19;
const OR: u8 = 20;
const MIN: u8 = 21;
const MAX: u8 = 22;
const CALL: u8 = 23;
const INDEX: u8 = 24;
const GET: u8 = 25;
const UNWRAP_OR: u8 = 26;
const UNWRAP: u8 = 27;
const IS_SOME: u8 = 28;
const IS_NONE: u8 = 29;
const MAP_INDEX: u8 = 30;
const MAP_GET: u8 = 31;
const SOME: u8 = 32;
const NONE: u8 = 33;
const EMPTY: u8 = 34;
const RECORD: u8 = 35;
const OPTION_EQ: u8 = 36;
const OPTION_NE: u8 = 37;
const MAP_INDEX_HEX: u8 = 38;
const GLOBAL: u8 = 39;
const FIELD: u8 = 40;
const LIST: u8 = 41;
const MAP: u8 = 42;

/// The bytes an instruction of opcode `op` takes, its opcode's included, or
/// `None` for no opcode.
const fn width(op: u8) -> Option<usize> {
    match op {
        NEG..=LEN => Some(1),
        BOOL => Some(2),
        INT => Some(9),
        CONST..=MAP_INDEX_HEX => Some(5),
        GLOBAL..=MAP => Some(9),
        _ => None,
    }
}

/// Why stored code does not decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Bad {
    /// The instruction it fails at.
    pub(crate) at: usize,
    pub(crate) kind: BadKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BadKind {
    Opcode(u8),
    Truncated,
    Operand,
}

impl fmt::Display for Bad {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let at = self.at;

        match self.kind {
            BadKind::Opcode(op) => write!(f, "instruction {at} has no opcode {op}"),
            BadKind::Truncated => write!(f, "the code ends inside instruction {at}"),
            BadKind::Operand => write!(f, "instruction {at} has a malformed operand"),
        }
    }
}

/// `code` as stored.
pub(crate) fn write(code: &[Instr]) -> Vec<u8> {
    let mut out = Vec::with_capacity(code.len().saturating_mul(5));

    for instr in code {
        let (op, a, b) = match *instr {
            Instr::Int(n) => {
                out.push(INT);
                out.extend_from_slice(&n.to_le_bytes());
                continue;
            }
            Instr::Bool(value) => {
                out.extend_from_slice(&[BOOL, u8::from(value)]);
                continue;
            }
            Instr::Neg => (NEG, None, None),
            Instr::Not => (NOT, None, None),
            Instr::Add => (ADD, None, None),
            Instr::Sub => (SUB, None, None),
            Instr::Mul => (MUL, None, None),
            Instr::Div => (DIV, None, None),
            Instr::Rem => (REM, None, None),
            Instr::Eq => (EQ, None, None),
            Instr::Ne => (NE, None, None),
            Instr::Lt => (LT, None, None),
            Instr::Le => (LE, None, None),
            Instr::Gt => (GT, None, None),
            Instr::Ge => (GE, None, None),
            Instr::Abs => (ABS, None, None),
            Instr::Clamp => (CLAMP, None, None),
            Instr::Len => (LEN, None, None),
            Instr::Const(c) => (CONST, Some(c), None),
            Instr::And(skip) => (AND, Some(skip), None),
            Instr::Or(skip) => (OR, Some(skip), None),
            Instr::Min(n) => (MIN, Some(n), None),
            Instr::Max(n) => (MAX, Some(n), None),
            Instr::Call(f) => (CALL, Some(f), None),
            Instr::Index(ty) => (INDEX, Some(ty.0), None),
            Instr::Get(ty) => (GET, Some(ty.0), None),
            Instr::UnwrapOr(ty) => (UNWRAP_OR, Some(ty.0), None),
            Instr::Unwrap(ty) => (UNWRAP, Some(ty.0), None),
            Instr::IsSome(ty) => (IS_SOME, Some(ty.0), None),
            Instr::IsNone(ty) => (IS_NONE, Some(ty.0), None),
            Instr::MapIndex(ty) => (MAP_INDEX, Some(ty.0), None),
            Instr::MapGet(ty) => (MAP_GET, Some(ty.0), None),
            Instr::Some(ty) => (SOME, Some(ty.0), None),
            Instr::None(ty) => (NONE, Some(ty.0), None),
            Instr::Empty(ty) => (EMPTY, Some(ty.0), None),
            Instr::Record(ty) => (RECORD, Some(ty.0), None),
            Instr::OptionEq(ty) => (OPTION_EQ, Some(ty.0), None),
            Instr::OptionNe(ty) => (OPTION_NE, Some(ty.0), None),
            Instr::MapIndexHex(ty) => (MAP_INDEX_HEX, Some(ty.0), None),
            Instr::Global { at, ty } => (GLOBAL, Some(at), Some(ty.0)),
            Instr::Field { at, ty } => (FIELD, Some(at), Some(ty.0)),
            Instr::List { len, entry } => (LIST, Some(len), Some(entry.0)),
            Instr::Map { keys, map } => (MAP, Some(keys), Some(map.0)),
        };

        out.push(op);

        for operand in [a, b].into_iter().flatten() {
            out.extend_from_slice(&operand.to_le_bytes());
        }
    }

    out
}

/// The code `bytes` hold.
pub(crate) fn read(bytes: &[u8]) -> Result<Vec<Instr>, Bad> {
    let mut code = Vec::with_capacity(count(bytes)?);
    let mut reader = Reader { rest: bytes, at: 0 };

    while let Some((&op, rest)) = reader.rest.split_first() {
        reader.rest = rest;

        let instr = match op {
            NEG => Instr::Neg,
            NOT => Instr::Not,
            ADD => Instr::Add,
            SUB => Instr::Sub,
            MUL => Instr::Mul,
            DIV => Instr::Div,
            REM => Instr::Rem,
            EQ => Instr::Eq,
            NE => Instr::Ne,
            LT => Instr::Lt,
            LE => Instr::Le,
            GT => Instr::Gt,
            GE => Instr::Ge,
            ABS => Instr::Abs,
            CLAMP => Instr::Clamp,
            LEN => Instr::Len,
            BOOL => match reader.take::<1>()? {
                [0] => Instr::Bool(false),
                [1] => Instr::Bool(true),
                _ => return Err(reader.bad(BadKind::Operand)),
            },
            INT => Instr::Int(i64::from_le_bytes(reader.take()?)),
            CONST => Instr::Const(reader.u32()?),
            AND => Instr::And(reader.u32()?),
            OR => Instr::Or(reader.u32()?),
            MIN => Instr::Min(reader.u32()?),
            MAX => Instr::Max(reader.u32()?),
            CALL => Instr::Call(reader.u32()?),
            INDEX => Instr::Index(reader.ty()?),
            GET => Instr::Get(reader.ty()?),
            UNWRAP_OR => Instr::UnwrapOr(reader.ty()?),
            UNWRAP => Instr::Unwrap(reader.ty()?),
            IS_SOME => Instr::IsSome(reader.ty()?),
            IS_NONE => Instr::IsNone(reader.ty()?),
            MAP_INDEX => Instr::MapIndex(reader.ty()?),
            MAP_GET => Instr::MapGet(reader.ty()?),
            SOME => Instr::Some(reader.ty()?),
            NONE => Instr::None(reader.ty()?),
            EMPTY => Instr::Empty(reader.ty()?),
            RECORD => Instr::Record(reader.ty()?),
            OPTION_EQ => Instr::OptionEq(reader.ty()?),
            OPTION_NE => Instr::OptionNe(reader.ty()?),
            MAP_INDEX_HEX => Instr::MapIndexHex(reader.ty()?),
            GLOBAL => Instr::Global {
                at: reader.u32()?,
                ty: reader.ty()?,
            },
            FIELD => Instr::Field {
                at: reader.u32()?,
                ty: reader.ty()?,
            },
            LIST => Instr::List {
                len: reader.u32()?,
                entry: reader.ty()?,
            },
            MAP => Instr::Map {
                keys: reader.u32()?,
                map: reader.ty()?,
            },
            _ => return Err(reader.bad(BadKind::Opcode(op))),
        };

        code.push(instr);
        reader.at = code.len();
    }

    Ok(code)
}

/// How many instructions `bytes` hold, checking each has an opcode and
/// ends within them, so the code is allocated once, at the size it takes.
fn count(bytes: &[u8]) -> Result<usize, Bad> {
    let mut start = 0usize;
    let mut at = 0usize;

    while let Some(&op) = bytes.get(start) {
        let bad = |kind| Bad { at, kind };
        let width = width(op).ok_or(bad(BadKind::Opcode(op)))?;
        start = start
            .checked_add(width)
            .filter(|end| *end <= bytes.len())
            .ok_or(bad(BadKind::Truncated))?;
        at = at.saturating_add(1);
    }

    Ok(at)
}

struct Reader<'a> {
    rest: &'a [u8],
    /// The instruction being read.
    at: usize,
}

impl Reader<'_> {
    fn bad(&self, kind: BadKind) -> Bad {
        Bad { at: self.at, kind }
    }

    fn take<const N: usize>(&mut self) -> Result<[u8; N], Bad> {
        let (bytes, rest) = self
            .rest
            .split_first_chunk::<N>()
            .ok_or(self.bad(BadKind::Truncated))?;
        self.rest = rest;
        Ok(*bytes)
    }

    fn u32(&mut self) -> Result<u32, Bad> {
        self.take().map(u32::from_le_bytes)
    }

    fn ty(&mut self) -> Result<TypeId, Bad> {
        self.u32().map(TypeId)
    }
}

/// Write `code` with `musli`, as [`write`] gives it.
pub(crate) fn encode<E>(code: &[Instr], encoder: E) -> Result<(), E::Error>
where
    E: Encoder,
{
    encoder.encode_bytes(&write(code))
}

/// Read code with `musli`, as [`read`] takes it.
pub(crate) fn decode<'de, D>(decoder: D) -> Result<Vec<Instr>, D::Error>
where
    D: Decoder<'de>,
{
    struct Visitor;

    #[musli::trait_defaults]
    impl<C> UnsizedVisitor<'_, C, [u8]> for Visitor
    where
        C: Context,
    {
        type Ok = Vec<Instr>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("code")
        }

        fn visit_ref(self, cx: C, bytes: &[u8]) -> Result<Self::Ok, C::Error> {
            read(bytes).map_err(|bad| cx.message(bad))
        }
    }

    decoder.decode_bytes(Visitor)
}

#[cfg(test)]
mod tests {
    use super::{Bad, BadKind, read, width, write};
    use crate::program::Instr;
    use crate::types::TypeId;

    /// One of each instruction, with operands that fill their bytes.
    fn every() -> Vec<Instr> {
        let ty = TypeId(0x0102_0304);
        let n = 0xa1b2_c3d4;

        vec![
            Instr::Int(i64::MIN),
            Instr::Int(-1),
            Instr::Bool(false),
            Instr::Bool(true),
            Instr::Const(n),
            Instr::Global { at: n, ty },
            Instr::Neg,
            Instr::Not,
            Instr::Add,
            Instr::Sub,
            Instr::Mul,
            Instr::Div,
            Instr::Rem,
            Instr::Eq,
            Instr::Ne,
            Instr::Lt,
            Instr::Le,
            Instr::Gt,
            Instr::Ge,
            Instr::And(n),
            Instr::Or(u32::MAX),
            Instr::Field { at: n, ty },
            Instr::Index(ty),
            Instr::List { len: n, entry: ty },
            Instr::Min(n),
            Instr::Max(n),
            Instr::Abs,
            Instr::Clamp,
            Instr::Get(ty),
            Instr::UnwrapOr(ty),
            Instr::Unwrap(ty),
            Instr::IsSome(ty),
            Instr::IsNone(ty),
            Instr::Len,
            Instr::Call(n),
            Instr::MapIndex(ty),
            Instr::MapGet(ty),
            Instr::Map { keys: n, map: ty },
            Instr::Some(ty),
            Instr::None(ty),
            Instr::Empty(ty),
            Instr::Record(ty),
            Instr::OptionEq(ty),
            Instr::OptionNe(ty),
            Instr::MapIndexHex(TypeId(u32::MAX)),
        ]
    }

    #[test]
    fn every_instruction_round_trips() {
        let code = every();
        let bytes = write(&code);
        assert_eq!(read(&bytes).unwrap(), code);

        for instr in &code {
            let one = write(std::slice::from_ref(instr));
            assert_eq!(width(one[0]), Some(one.len()), "{instr:?}");
            assert_eq!(read(&one).unwrap(), [*instr]);
        }

        assert_eq!(read(&[]).unwrap(), []);
    }

    /// Every opcode byte, followed by any operand bytes, decodes to the
    /// instruction that writes the same bytes, or is refused.
    #[test]
    fn every_opcode_is_one_instruction_or_refused() {
        let mut known = 0;

        for op in 0..=u8::MAX {
            for fill in [0x00, 0x01, 0x02, 0x7f, 0xff] {
                let bytes = [op, fill, fill, fill, fill, fill, fill, fill, fill];

                match width(op) {
                    Some(width) => {
                        let bytes = &bytes[..width];

                        match read(bytes) {
                            Ok(code) => assert_eq!(write(&code), bytes),
                            Err(bad) => assert_eq!(
                                bad,
                                Bad {
                                    at: 0,
                                    kind: BadKind::Operand
                                },
                                "{bytes:?}"
                            ),
                        }
                    }
                    None => assert_eq!(
                        read(&bytes),
                        Err(Bad {
                            at: 0,
                            kind: BadKind::Opcode(op)
                        })
                    ),
                }
            }

            known += usize::from(width(op).is_some());
        }

        assert_eq!(known, every().len() - 2);
    }

    #[test]
    fn truncated_code_is_refused_where_it_ends() {
        let code = every();
        let bytes = write(&code);
        let mut starts = vec![0];

        for instr in &code {
            let end = starts.last().unwrap() + write(std::slice::from_ref(instr)).len();
            starts.push(end);
        }

        for len in 0..bytes.len() {
            let at = starts.iter().rposition(|start| *start <= len).unwrap();

            match read(&bytes[..len]) {
                Ok(read) => {
                    assert_eq!(starts[at], len);
                    assert_eq!(read, code[..at]);
                }
                Err(bad) => assert_eq!(
                    bad,
                    Bad {
                        at,
                        kind: BadKind::Truncated
                    },
                    "{len}"
                ),
            }
        }
    }

    #[test]
    fn malformed_instructions_are_refused_at_their_index() {
        let refused = |bytes: &[u8]| read(bytes).unwrap_err();
        let at = |at, kind| Bad { at, kind };

        assert_eq!(refused(&[0xff]), at(0, BadKind::Opcode(0xff)));
        assert_eq!(refused(&[2, 2, 43]), at(2, BadKind::Opcode(43)));
        assert_eq!(refused(&[16, 2]), at(0, BadKind::Operand));
        assert_eq!(refused(&[2, 16, 0xff]), at(1, BadKind::Operand));
        assert_eq!(refused(&[2, 17, 0, 0]), at(1, BadKind::Truncated));
        assert_eq!(refused(&[39, 1, 0, 0, 0, 2]), at(0, BadKind::Truncated));

        assert_eq!(
            refused(&[2, 17, 0, 0]).to_string(),
            "the code ends inside instruction 1"
        );
    }
}
