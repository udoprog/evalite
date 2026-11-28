//! The type checker and compiler: one iterative walk over a parse tree
//! that gives every expression its type and emits its code.

use std::collections::HashMap;
use std::sync::Arc;

use syntree::{Element, Span};

use crate::Type;
use crate::debug::DebugInfo;
use crate::env::{Environment, Overload};
use crate::error::{Arity, Callee, Diagnostic, Diagnostics, ErrorKind, Reporter};
use crate::lexer::parse_int;
use crate::literal::type_prefix;
use crate::message::Key;
use crate::methods::{self, Associated, MethodSig, PathError};
use crate::parser::{Options, Parsed, emptied, parse_in, parse_with};
use crate::program::{Constant, Global, HostFunction, Instr, Program, Scalar};
use crate::references::{Literal, Recorder, Reference, ReferenceKind};
use crate::sig::{Id, Mismatch, Shape, Unfit};
use crate::syntax::{Syntax, callee, unescape};
use crate::types::{
    FieldNode, FxBuildHasher, Held, TypeFault, TypeId, TypeNode, Types, check_type,
};

type N<'a> = Element<'a, Syntax, crate::parser::Flavor>;

/// Parse `source` and compile it against `env`, with the default
/// [`Options`].
///
/// # Errors
///
/// Returns [`Diagnostics`] when `source` does not parse, nests deeper than
/// `max_depth`, uses a name `env` does not declare, or does not type check:
/// every syntax, name and type error, in source order, each reported once.
/// A syntax error is recovered from, and what is around it still checked.
/// The [`labels`](crate::Diagnostic::labels) of each point into `source`.
///
/// # Examples
///
/// ```
/// use evalite::{Environment, Type};
///
/// let mut env = Environment::new();
/// env.value("wits", Type::int())?;
/// env.value("bonus", Type::option(Type::int()))?;
///
/// let program = evalite::compile("wits.min(3) + bonus.unwrap_or(0)", &env)?;
/// assert_eq!(program.result_type(), Type::int());
///
/// let errors = evalite::compile("wits + bonus", &env).unwrap_err();
/// assert_eq!(
///     errors.to_string(),
///     "`+` takes Int and Int, found Int and Option<Int>, unwrap the optional value first with `.unwrap_or(...)`"
/// );
///
/// let errors = evalite::compile("Int::min(wits, true) + nothing", &env).unwrap_err();
/// assert_eq!(
///     errors.to_string(),
///     "argument 2 of `Int::min` must be Int, found Bool\nunknown name `nothing`"
/// );
/// # Ok::<_, Box<dyn std::error::Error>>(())
/// ```
pub fn compile(source: &str, env: &Environment) -> Result<Program, Diagnostics> {
    compile_with(source, env, &Options::new())
}

/// Parse `source` with `options` and compile it against `env`.
///
/// # Errors
///
/// As [`compile`]: [`Diagnostics`] when `source` does not parse, nests
/// deeper than `options` allows, or does not type check against `env`.
pub fn compile_with(
    source: &str,
    env: &Environment,
    options: &Options,
) -> Result<Program, Diagnostics> {
    let parsed = parse_with(source, options)?;
    let (program, _) = compile_tree(source, parsed, env, None, &mut Scratch::default(), false)?;
    Ok(program)
}

/// Parse `source` with `options` and compile it against `env` as a value
/// of type `expected`, which it must have.
///
/// The expression is checked expecting `expected`, so what has no type of
/// its own takes it: `None`, `[]`, `{}` and record literals, at the root
/// or inside a list, map, record or `Some(...)` there. Its
/// [`result_type`](Program::result_type) is then `expected`.
///
/// # Errors
///
/// As [`compile_with`], and when the expression's type is not `expected`,
/// reported at the expression.
///
/// # Examples
///
/// ```
/// use evalite::{Environment, Options, Type};
///
/// let env = Environment::new();
/// let options = Options::new();
///
/// let ty = Type::option(Type::int());
/// let program = evalite::compile_as("None", &env, &options, &ty)?;
/// assert_eq!(program.result_type(), ty);
///
/// let ty = Type::record([("boxes", Type::option(Type::int()))]);
/// let program = evalite::compile_as("{boxes: None}", &env, &options, &ty)?;
/// assert_eq!(program.result_type(), ty);
///
/// let ty = Type::list(Type::string());
/// assert_eq!(evalite::compile_as("[]", &env, &options, &ty)?.result_type(), ty);
///
/// let errors = evalite::compile_as("1", &env, &options, &Type::option(Type::int())).unwrap_err();
/// assert_eq!(errors.to_string(), "expected Option<Int>, found Int");
/// # Ok::<_, Box<dyn std::error::Error>>(())
/// ```
pub fn compile_as(
    source: &str,
    env: &Environment,
    options: &Options,
    expected: &Type,
) -> Result<Program, Diagnostics> {
    let parsed = parse_with(source, options)?;
    let scratch = &mut Scratch::default();
    let (program, _) = compile_tree(source, parsed, env, Some(expected), scratch, false)?;
    Ok(program)
}

/// Parse `source` with `options` and compile it against `env`, also giving
/// the [`DebugInfo`] that says where each instruction came from, for a
/// [`RunError`](crate::RunError)'s labels.
///
/// # Examples
///
/// ```
/// use evalite::{Environment, Globals, Machine, Options, Type, Value};
///
/// let mut env = Environment::new();
/// env.value("bonus", Type::int())?;
/// let source = "1 + 9223372036854775807 + bonus";
/// let (program, debug) = evalite::compile_debug(source, &env, &Options::new())?;
///
/// let mut globals = Globals::new(&env);
/// globals.set("bonus", &Value::int(0))?;
/// let mut machine = Machine::default();
/// let error = machine.load(&program, &globals)?.run().unwrap_err();
///
/// let span = error.labels(&program, Some(&debug)).next().and_then(|l| l.span());
/// assert_eq!(span.map(|s| &source[s.range()]), Some("1 + 9223372036854775807"));
///
/// assert!(evalite::compile_debug("1 +", &env, &Options::new()).is_err());
/// # Ok::<_, Box<dyn std::error::Error>>(())
/// ```
///
/// # Errors
///
/// The same as [`compile_with`].
pub fn compile_debug(
    source: &str,
    env: &Environment,
    options: &Options,
) -> Result<(Program, DebugInfo), Diagnostics> {
    compile_parsed(source, parse_with(source, options)?, env, None)
}

/// Buffers kept from one compile to the next, so compiling many sources
/// in a row allocates less.
///
/// It compiles as [`compile_with`] and [`compile_as`] do, with the same
/// results.
///
/// # Examples
///
/// ```
/// use evalite::{Environment, Options, Session, Type};
///
/// let mut env = Environment::new();
/// env.value("wits", Type::int())?;
///
/// let mut session = Session::new();
///
/// for source in ["wits + 1", "wits.max(2)", "wits * wits"] {
///     let program = session.compile(source, &env)?;
///     assert_eq!(program.result_type(), Type::int());
/// }
///
/// let program = session.compile_as("None", &env, &Options::new(), &Type::option(Type::int()))?;
/// assert_eq!(program.result_type(), Type::option(Type::int()));
/// # Ok::<_, Box<dyn std::error::Error>>(())
/// ```
#[derive(Default)]
pub struct Session {
    parse: crate::parser::Scratch,
    check: Scratch,
}

impl Session {
    /// A session with no buffers yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// As [`compile`].
    ///
    /// # Errors
    ///
    /// As [`compile`].
    pub fn compile(&mut self, source: &str, env: &Environment) -> Result<Program, Diagnostics> {
        self.compile_with(source, env, &Options::new())
    }

    /// As [`compile_with`].
    ///
    /// # Errors
    ///
    /// As [`compile_with`].
    pub fn compile_with(
        &mut self,
        source: &str,
        env: &Environment,
        options: &Options,
    ) -> Result<Program, Diagnostics> {
        self.compile_in(source, env, options, None)
    }

    /// As [`compile_as`].
    ///
    /// # Errors
    ///
    /// As [`compile_as`].
    pub fn compile_as(
        &mut self,
        source: &str,
        env: &Environment,
        options: &Options,
        expected: &Type,
    ) -> Result<Program, Diagnostics> {
        self.compile_in(source, env, options, Some(expected))
    }

    fn compile_in(
        &mut self,
        source: &str,
        env: &Environment,
        options: &Options,
        expected: Option<&Type>,
    ) -> Result<Program, Diagnostics> {
        let parsed = parse_in(source, options, &mut self.parse)?;
        let (program, _) = compile_tree(source, parsed, env, expected, &mut self.check, false)?;
        Ok(program)
    }
}

/// Compile what [`parse_with`] made of `source`, with its debug
/// information. Its syntax errors are reported with the type errors, in
/// source order, and its `Error` nodes check as anything. With an
/// `expected` type, the expression must have it.
pub(crate) fn compile_parsed(
    source: &str,
    parsed: Parsed,
    env: &Environment,
    expected: Option<&Type>,
) -> Result<(Program, DebugInfo), Diagnostics> {
    compile_tree(source, parsed, env, expected, &mut Scratch::default(), true)
}

/// [`compile_parsed`] with the buffers of `scratch`, which it gives back,
/// and the spans of its debug information only when `debug`.
fn compile_tree(
    source: &str,
    parsed: Parsed,
    env: &Environment,
    expected: Option<&Type>,
    scratch: &mut Scratch,
    debug: bool,
) -> Result<(Program, DebugInfo), Diagnostics> {
    let Parsed { tree, reporter } = parsed;
    let mut compiler =
        Compiler::new(source, env, reporter, scratch, debug).map_err(Diagnostics::one)?;

    let root = tree
        .first()
        .and_then(|root| exprs(root).next())
        .ok_or_else(|| Diagnostics::one(internal("a tree without an expression")))?;

    if let Err(fatal) = compiler.run(root, expected) {
        compiler.reporter.report(fatal);
    }

    compiler.finish()
}

/// The references of what [`parse_with`] made of `source`, recorded as it
/// compiles, once it compiles.
pub(crate) fn references_parsed(
    source: &str,
    parsed: Parsed,
    env: &Environment,
) -> Result<Vec<Reference>, Diagnostics> {
    let Parsed { tree, reporter } = parsed;
    let mut scratch = Scratch::default();
    let mut compiler =
        Compiler::new(source, env, reporter, &mut scratch, false).map_err(Diagnostics::one)?;
    compiler.recorder = Some(Recorder::default());

    let root = tree
        .first()
        .and_then(|root| exprs(root).next())
        .ok_or_else(|| Diagnostics::one(internal("a tree without an expression")))?;

    if let Err(fatal) = compiler.run(root, None) {
        compiler.reporter.report(fatal);
    }

    let recorder = compiler.recorder.take();
    compiler.finish()?;
    Ok(recorder.map(Recorder::finish).unwrap_or_default())
}

/// The type the context of an expression expects of it, which gives
/// `None` its type and is passed on to what the expression holds. Only
/// `None` needs it: every other expression is still typed by its parts,
/// and checked against its context where the context takes it.
#[derive(Debug, Clone, Copy)]
enum Expect {
    Nothing,
    Type(TypeId),
    /// The type of the first sibling, of the slot of
    /// [`Compiler::siblings`], that has been found to have one, with
    /// `depth` option layers taken off: an expression inside that many
    /// `Some(...)` around a sibling, as `None` in `[Some(None), x]`.
    Sibling {
        slot: usize,
        depth: usize,
    },
}

enum Work<'a> {
    Enter(N<'a>, Expect),
    /// After a sibling of the slot `usize`, which gives the slot its type
    /// unless an earlier sibling has.
    Settle(N<'a>, usize),
    /// After the siblings of the slot `usize`: a `None` among them still
    /// waiting for a type has none.
    Finish(N<'a>, usize),
    /// After the argument of `Some(...)`.
    Some(N<'a>),
    /// After a unary operator's operand, whose code starts at `usize`.
    Unary(N<'a>, usize, Syntax),
    Binary(N<'a>, Syntax),
    /// After `&&` or `||`'s left operand.
    Logic(N<'a>, Syntax),
    /// After `&&` or `||`'s right operand.
    LogicExit(N<'a>, Syntax),
    Paren(N<'a>),
    /// After a call's arguments, with the reference it starts, if
    /// references are recorded.
    Call(N<'a>, &'a [Overload], String, Option<u32>),
    /// After the arguments of a call of a path, such as `Int::min(...)`.
    Path(N<'a>, Associated, String),
    /// After a method's receiver.
    Method(N<'a>),
    /// After a method's arguments.
    MethodExit(N<'a>, &'static MethodSig),
    Field(N<'a>),
    /// After an unwrap's operand.
    Unwrap(N<'a>),
    /// After an index's receiver.
    Index(N<'a>),
    /// After a list's index or a map's key.
    IndexExit(N<'a>),
    /// After a list's entries, whose code starts at `start`.
    List {
        node: N<'a>,
        start: usize,
    },
    /// After a map's values, in key order: `order[n]` is where the `n`th
    /// of them is written, counting from 0. Its keys are the constant list
    /// `keys` of type `key`.
    Map {
        node: N<'a>,
        order: Vec<usize>,
        keys: u32,
        key: TypeId,
    },
    /// After a record's values, in name order: `names` are its fields,
    /// sorted, and where each is named. `want` is the record type expected
    /// of it, which its fields are checked against.
    Record {
        node: N<'a>,
        names: Vec<(String, Span<u32>)>,
        want: Option<TypeId>,
    },
    /// After the parts of an expression already found to be in error: drop
    /// the `usize` values they left and give the expression the error
    /// type.
    Discard(N<'a>, usize),
}

impl<'a> Work<'a> {
    /// The node it is about.
    fn node(&self) -> N<'a> {
        match self {
            Work::Enter(node, _)
            | Work::Settle(node, _)
            | Work::Finish(node, _)
            | Work::Some(node)
            | Work::Unary(node, ..)
            | Work::Binary(node, _)
            | Work::Logic(node, _)
            | Work::LogicExit(node, _)
            | Work::Paren(node)
            | Work::Call(node, ..)
            | Work::Path(node, ..)
            | Work::Method(node)
            | Work::MethodExit(node, ..)
            | Work::Field(node)
            | Work::Index(node)
            | Work::IndexExit(node)
            | Work::Unwrap(node)
            | Work::List { node, .. }
            | Work::Map { node, .. }
            | Work::Record { node, .. }
            | Work::Discard(node, _) => *node,
        }
    }
}

/// A group of siblings, which each expect the type of the first of them
/// found to have one.
#[derive(Default)]
struct Sibling {
    ty: Option<TypeId>,
    /// Each `None`, `[]` or `{}` among them, or inside `Some(...)` around
    /// one, written before that type is known.
    pending: Vec<Pending>,
}

/// A literal waiting for its sibling slot's type.
#[derive(Clone, Copy)]
struct Pending {
    shape: Blank,
    /// Where its instruction is in the code. The `depth` instructions after
    /// it are the `Some`s around it, innermost first.
    code: usize,
    /// Where the sibling, the outermost `Some` around it or the literal
    /// itself, is on the stack.
    value: usize,
    /// How many `Some(...)` are around it, inside the sibling.
    depth: usize,
    /// The literal's own span.
    span: Span<u32>,
}

/// A literal typed only by its context: `None`, `[]` or `{}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Blank {
    None,
    List,
    Map,
}

impl Blank {
    /// Whether `node` is a type of this shape.
    fn fits(self, node: Option<&TypeNode>) -> bool {
        matches!(
            (self, node),
            (Blank::None, Some(TypeNode::Option(_)))
                | (Blank::List, Some(TypeNode::List(_)))
                | (Blank::Map, Some(TypeNode::Map { .. }))
        )
    }

    /// Its instruction, of type `ty`.
    fn instr(self, ty: TypeId) -> Instr {
        match self {
            Blank::None => Instr::None(ty),
            Blank::List | Blank::Map => Instr::Empty(ty),
        }
    }

    /// The error of it where `expected`, or no type, is expected.
    fn error(self, expected: Option<Type>) -> ErrorKind {
        match self {
            Blank::None => ErrorKind::NoneType(expected),
            Blank::List => ErrorKind::EmptyList(expected),
            Blank::Map => ErrorKind::EmptyMap(expected),
        }
    }
}

/// A value the code so far leaves on the stack.
#[derive(Debug, Clone, Copy)]
struct Value {
    ty: TypeId,
    span: Span<u32>,
    /// The reference of the [`Recorder`] it is a part of, which what
    /// reads it extends.
    path: Option<u32>,
}

/// The buffers of a [`Compiler`] that no [`Program`] keeps, emptied at
/// the start of each compile. The compiler works in them in place. Its Fx
/// maps are keyed by slots and addresses, which no source chooses, and
/// keep the seed of the first compile that allocated them.
#[derive(Default)]
pub(crate) struct Scratch {
    /// By text, which the source chooses, so hashed with SipHash.
    strings: HashMap<String, u32>,
    /// The type of each global used so far, by its slot, so each is
    /// interned once.
    global_types: HashMap<u32, TypeId, FxBuildHasher>,
    /// Mapping from `env.types` ids to `self.types` ids, so shared global
    /// types are copied once per compile.
    env_types: Vec<Option<TypeId>>,
    /// By name, which the environment chooses, so hashed with SipHash.
    function_ids: HashMap<(String, Vec<TypeId>), u32>,
    /// The id of each host function's parameter and result type met so
    /// far, by the address the environment holds it at, so each is
    /// interned once however many calls there are.
    declared: HashMap<usize, TypeId, FxBuildHasher>,
    values: Vec<Value>,
    /// The buffer of [`Compiler::popped`].
    popped: Vec<Value>,
    /// `&&` and `||` jumps waiting for their right operands.
    jumps: Vec<usize>,
    /// Each group of siblings: a list's entries, a map's values, the
    /// operands of `==`.
    siblings: Vec<Sibling>,
    /// The work list's buffer, between runs.
    work: Vec<WorkSlot>,
}

impl Scratch {
    /// Empty it for a compile whose type table hashes with `hasher`.
    fn reset(&mut self, hasher: FxBuildHasher) {
        self.strings.clear();
        self.env_types.clear();
        self.function_ids.clear();
        self.popped.clear();
        self.jumps.clear();
        self.siblings.clear();

        if self.values.capacity() == 0 {
            self.values = Vec::with_capacity(8);
        } else {
            self.values.clear();
        }

        // A map with no buffer to keep takes the table's seed.
        if self.global_types.capacity() == 0 {
            self.global_types = HashMap::with_hasher(hasher);
        } else {
            self.global_types.clear();
        }

        if self.declared.capacity() == 0 {
            self.declared = HashMap::with_hasher(hasher);
        } else {
            self.declared.clear();
        }
    }
}

/// Room for a [`Work`] in a kept buffer, which holds no tree, so a
/// [`Session`] is `Send` and `Sync`. Of the same layout, the buffer is
/// reused in place by [`recycle`].
#[derive(Clone, Copy)]
struct WorkSlot {
    _words: [u64; WORK_WORDS],
}

const WORK_WORDS: usize = size_of::<Work<'static>>().div_ceil(size_of::<u64>());

/// `vec` emptied, as a `Vec` of another type of the same layout, which
/// keeps its allocation.
fn recycle<T, U>(mut vec: Vec<T>) -> Vec<U> {
    vec.clear();
    vec.into_iter().filter_map(|_| None).collect()
}

struct Compiler<'a> {
    source: &'a str,
    env: &'a Environment,
    types: Types,
    int: TypeId,
    bool: TypeId,
    constants: Vec<Constant>,
    globals: Vec<Global>,
    functions: Vec<HostFunction>,
    code: Vec<Instr>,
    /// The span of each instruction of `code`, when `debug`.
    spans: Vec<Span<u32>>,
    debug: bool,
    /// The span of the expression whose code is being emitted.
    span: Span<u32>,
    /// What the globals and host functions so far hold.
    held: Held,
    s: &'a mut Scratch,
    /// The type of an expression in error, which fits everywhere and is
    /// never reported again. It is no type of `types`, so it never reaches
    /// a program.
    error: TypeId,
    reporter: Reporter,
    /// The references so far, when they are asked for.
    recorder: Option<Recorder>,
    /// The type of a `None` waiting for a sibling to give it its type.
    /// Like [`error`](Self::error), it is no type of `types`.
    pending: TypeId,
}

impl<'a> Compiler<'a> {
    fn new(
        source: &'a str,
        env: &'a Environment,
        reporter: Reporter,
        s: &'a mut Scratch,
        debug: bool,
    ) -> Result<Self, Diagnostic> {
        let mut types = Types::new();
        s.reset(types.hasher());
        let int = types.add(TypeNode::Int).ok_or_else(|| internal("no Int"))?;
        let bool = types
            .add(TypeNode::Bool)
            .ok_or_else(|| internal("no Bool"))?;

        let bounded = source.len().min(crate::DEFAULT_MAX_LEN);
        let est_ops = (bounded / 4).saturating_add(16);

        Ok(Self {
            source,
            env,
            types,
            int,
            bool,
            constants: Vec::new(),
            globals: Vec::new(),
            functions: Vec::new(),
            code: Vec::with_capacity(est_ops),
            spans: if debug {
                Vec::with_capacity(est_ops)
            } else {
                Vec::new()
            },
            debug,
            span: Span::point(0),
            held: Held::default(),
            s,
            error: TypeId(u32::MAX),
            reporter,
            recorder: None,
            pending: TypeId(u32::MAX - 1),
        })
    }

    fn text(&self, node: N<'_>) -> &'a str {
        self.source.get(node.range()).unwrap_or_default()
    }

    fn ty(&self, id: TypeId) -> Type {
        self.types.to_type(id).unwrap_or(Type::int())
    }

    /// The type `id` as a diagnostic at `at` shows it: built only when the
    /// reporter keeps that diagnostic, so reporting costs nothing per
    /// dropped diagnostic, however large the type.
    fn shown(&self, id: TypeId, at: Span<u32>) -> Type {
        if self.reporter.keeps(at.start) {
            self.ty(id)
        } else {
            Type::int()
        }
    }

    fn node(&mut self, node: TypeNode, at: Span<u32>) -> Result<TypeId, Diagnostic> {
        let large = self.types.is_large(&node);

        self.types.add(node).ok_or_else(|| {
            Diagnostic::new(
                at,
                if large {
                    ErrorKind::TypeTooLarge
                } else {
                    ErrorKind::TypeTooDeep
                },
            )
        })
    }

    /// The id of `ty`, a type the environment declares, interned on first
    /// use only: interning walks the whole type.
    fn declared(&mut self, ty: &'a Type) -> Option<TypeId> {
        let key = std::ptr::from_ref(ty).addr();

        if let Some(id) = self.s.declared.get(&key) {
            return Some(*id);
        }

        let id = self.types.intern(ty)?;
        self.s.declared.insert(key, id);
        Some(id)
    }

    /// [`declared`](Self::declared), or why `ty` is not in the table.
    fn declared_at(&mut self, ty: &'a Type, at: Span<u32>) -> Result<TypeId, Diagnostic> {
        match self.declared(ty) {
            Some(id) => Ok(id),
            None => self.intern(ty, at),
        }
    }

    fn intern(&mut self, ty: &Type, at: Span<u32>) -> Result<TypeId, Diagnostic> {
        self.types.intern(ty).ok_or_else(|| {
            let large = check_type(ty) == Err(TypeFault::TooLarge);
            Diagnostic::new(
                at,
                if large {
                    ErrorKind::TypeTooLarge
                } else {
                    ErrorKind::TypeTooDeep
                },
            )
        })
    }

    /// Hold `ty` in a global or a host function, reporting at `at` the
    /// type that takes what is held past what a program may hold.
    fn hold(&mut self, ty: TypeId, at: Span<u32>) -> Result<(), Diagnostic> {
        self.types
            .hold(&mut self.held, ty)
            .ok_or_else(|| internal("a held type outside the table"))?;

        if self.held.too_large() {
            return Err(Diagnostic::new(
                at,
                ErrorKind::TypesTooLarge {
                    max: crate::program::MAX_GLOBAL_TYPE_NODES,
                },
            ));
        }

        Ok(())
    }

    /// Emit `instr`. The memory the code uses is the verifier's to count
    /// when the program is finished.
    fn emit(&mut self, instr: Instr) {
        self.code.push(instr);

        if self.debug {
            self.spans.push(self.span);
        }
    }

    /// Drop the code from `start`.
    fn truncate(&mut self, start: usize) {
        self.code.truncate(start);
        self.spans.truncate(start);
    }

    fn push(&mut self, ty: TypeId, span: Span<u32>) {
        self.push_path(ty, span, None);
    }

    /// Push a value that is part of the reference `path`.
    fn push_path(&mut self, ty: TypeId, span: Span<u32>, path: Option<u32>) {
        self.s.values.push(Value { ty, span, path });
    }

    /// Start a reference at `name`, when references are recorded.
    fn root(
        &mut self,
        kind: ReferenceKind,
        name: &str,
        span: Span<u32>,
        at: Span<u32>,
    ) -> Option<u32> {
        self.recorder.as_mut()?.root(kind, name, span, at)
    }

    /// Extend the reference `path` of a receiver by indexing it with the
    /// expression `index`, a map's key when `map`.
    fn record_index(&mut self, path: Option<u32>, map: bool, index: N<'_>) {
        let (Some(path), Some(recorder)) = (path, self.recorder.as_mut()) else {
            return;
        };

        let (literal, span) = literal(index, self.source);
        recorder.index(path, map, literal, span);
    }

    fn pop(&mut self) -> Result<Value, Diagnostic> {
        self.s
            .values
            .pop()
            .ok_or_else(|| internal("no value where one was expected"))
    }

    /// Where the last `n` values start.
    fn last_n(&self, n: usize) -> Result<usize, Diagnostic> {
        self.s
            .values
            .len()
            .checked_sub(n)
            .ok_or_else(|| internal("fewer values than expected"))
    }

    /// Drop the last `n` values.
    fn drop_n(&mut self, n: usize) -> Result<(), Diagnostic> {
        let at = self.last_n(n)?;
        self.s.values.truncate(at);
        Ok(())
    }

    /// Pop the last `n` values and run `f` over them, in order, in a
    /// buffer kept for the next.
    fn popped(
        &mut self,
        n: usize,
        f: impl FnOnce(&mut Self, &[Value]) -> Result<(), Diagnostic>,
    ) -> Result<(), Diagnostic> {
        let at = self.last_n(n)?;
        let mut popped = std::mem::take(&mut self.s.popped);
        popped.clear();
        popped.extend(self.s.values.drain(at..));
        let result = f(self, &popped);
        self.s.popped = popped;
        result
    }

    /// Whether any of `values` is in error.
    fn any_error(&self, values: &[Value]) -> bool {
        values.iter().any(|v| v.ty == self.error)
    }

    /// Report `diagnostic` and continue past it.
    fn report(&mut self, diagnostic: Diagnostic) {
        self.reporter.report(diagnostic);
    }

    /// Check and compile the expression at `root`, reporting each error and
    /// continuing past it. Only an error in evalite itself, or in the size
    /// of the program, stops it. With an `expected` type, the expression is
    /// entered expecting it and must have it.
    fn run(&mut self, root: N<'a>, expected: Option<&Type>) -> Result<(), Diagnostic> {
        let expected = match expected {
            Some(ty) => Some(self.intern(ty, root.span())?),
            None => None,
        };

        let expect = expected.map_or(Expect::Nothing, Expect::Type);
        let mut work: Vec<Work<'a>> = emptied(recycle(std::mem::take(&mut self.s.work)), 16);
        work.push(Work::Enter(root, expect));

        while let Some(item) = work.pop() {
            self.span = item.node().span();

            // Every step that fails has taken the values of its parts and
            // left none of its own, so the expression it is about gets the
            // error type.
            if let Err(error) = self.step(item, &mut work) {
                if error.is_fatal() {
                    return Err(error);
                }

                self.report(error);
                self.push(self.error, self.span);
            }
        }

        self.s.work = recycle(work);

        // What is in error has been reported already.
        if let (Some(expected), [value]) = (expected, self.s.values.as_slice())
            && value.ty != expected
            && value.ty != self.error
        {
            let (span, found) = (value.span, self.ty(value.ty));
            let expected = self.ty(expected);
            self.report(Diagnostic::new(
                span,
                ErrorKind::ResultType { expected, found },
            ));
        }

        Ok(())
    }

    fn step(&mut self, item: Work<'a>, work: &mut Vec<Work<'a>>) -> Result<(), Diagnostic> {
        {
            match item {
                Work::Enter(node, expect) => self.enter(node, expect, work)?,
                Work::Settle(_, slot) => self.settle(slot),
                Work::Finish(_, slot) => self.finish_slot(slot),
                Work::Some(node) => self.some(node)?,
                Work::Unary(node, start, op) => self.unary(node, start, op)?,
                Work::Binary(node, op) => self.binary(node, op)?,
                Work::Logic(_, op) => {
                    let instr = match op {
                        Syntax::AndAnd => Instr::And(0),
                        _ => Instr::Or(0),
                    };

                    self.s.jumps.push(self.code.len());
                    self.emit(instr);
                }
                Work::LogicExit(node, op) => self.logic(node, op)?,
                Work::Paren(node) => {
                    let value = self
                        .s
                        .values
                        .last_mut()
                        .ok_or_else(|| internal("an empty parenthesis"))?;
                    value.span = node.span();
                }
                Work::Call(node, overloads, name, path) => {
                    self.popped(args(node).count(), |c, values| {
                        c.call(node, overloads, name, path, values)
                    })?;
                }
                Work::Path(node, associated, path) => {
                    self.popped(args(node).count(), |c, values| {
                        c.path(node, associated, path, values)
                    })?;
                }
                Work::Method(node) => self.method(node, work)?,
                Work::MethodExit(node, method) => {
                    self.popped(args(node).count(), |c, values| {
                        c.method_exit(node, method, values)
                    })?;
                }
                Work::Field(node) => self.field(node)?,
                Work::Index(node) => self.index(node, work)?,
                Work::IndexExit(node) => self.index_exit(node)?,
                Work::Unwrap(node) => self.unwrap(node)?,
                Work::List { node, start } => {
                    self.popped(exprs(node).count(), |c, values| c.list(node, start, values))?;
                }
                Work::Map {
                    node,
                    order,
                    keys,
                    key,
                } => self.popped(order.len(), |c, values| {
                    c.map_exit(node, &order, keys, key, values)
                })?,
                Work::Record { node, names, want } => {
                    self.popped(names.len(), |c, values| {
                        c.record_exit(node, names, want, values)
                    })?;
                }
                Work::Discard(node, n) => {
                    self.drop_n(n)?;
                    self.push(self.error, node.span());
                }
            }
        }

        Ok(())
    }

    fn enter(
        &mut self,
        node: N<'a>,
        expect: Expect,
        work: &mut Vec<Work<'a>>,
    ) -> Result<(), Diagnostic> {
        let span = node.span();
        let mut parts = exprs(node);
        let want = self.expected(expect);

        match node.value() {
            Syntax::Integer => {
                let (value, _) = parse_int(self.text(node), false)
                    .ok_or_else(|| Diagnostic::new(span, ErrorKind::IntegerTooLarge))?;
                self.emit(Instr::Int(value));
                self.push(self.int, span);
            }
            Syntax::Bool => {
                let value = self.text(node) == "true";
                self.emit(Instr::Bool(value));
                self.push(self.bool, span);
            }
            Syntax::String => {
                let text = unescape(self.text(node))
                    .ok_or_else(|| internal("a malformed string literal"))?;
                let c = self.string(text)?;
                let ty = self.node(TypeNode::String, span)?;
                self.emit(Instr::Const(c));
                self.push(ty, span);
            }
            Syntax::Name if self.text(node) == "None" => {
                self.contextual(Blank::None, want, expect, span)?;
            }
            Syntax::Annotated => self.annotated(node, want)?,
            Syntax::Name => {
                let name = self.text(node);
                let (at, ty) = self.global(name, span)?;
                self.emit(Instr::Global { at, ty });
                let path = self.root(ReferenceKind::Value, name, span, span);
                self.push_path(ty, span, path);
            }
            Syntax::Paren => {
                let inner = parts.next().ok_or_else(|| internal("an empty `(`"))?;
                work.push(Work::Paren(node));
                // A sibling still without a type is waited for inside too.
                let inner_expect = match (want, expect) {
                    (Some(want), _) => Expect::Type(want),
                    (None, Expect::Sibling { .. }) => expect,
                    (None, _) => Expect::Nothing,
                };
                work.push(Work::Enter(inner, inner_expect));
            }
            Syntax::Unary => {
                let (Some(operand), Some(op), _) = operation(node) else {
                    return Err(internal("a lone operator"));
                };
                work.push(Work::Unary(node, self.code.len(), op));
                work.push(Work::Enter(operand, Expect::Nothing));
            }
            Syntax::Binary => {
                let (Some(left), Some(op), Some(right)) = operation(node) else {
                    return Err(internal("a binary operator without two operands"));
                };

                let mut left_expect = Expect::Nothing;

                if matches!(op, Syntax::AndAnd | Syntax::OrOr) {
                    work.push(Work::LogicExit(node, op));
                    work.push(Work::Enter(right, Expect::Nothing));
                    work.push(Work::Logic(node, op));
                } else if matches!(op, Syntax::EqEq | Syntax::NotEq) {
                    // Each operand is expected to be of the other's type.
                    let slot = self.sibling_slot();
                    work.push(Work::Binary(node, op));
                    work.push(Work::Finish(right, slot));
                    work.push(Work::Settle(right, slot));
                    work.push(Work::Enter(right, Expect::Sibling { slot, depth: 0 }));
                    work.push(Work::Settle(left, slot));
                    left_expect = Expect::Sibling { slot, depth: 0 };
                } else {
                    work.push(Work::Binary(node, op));
                    work.push(Work::Enter(right, Expect::Nothing));
                }

                work.push(Work::Enter(left, left_expect));
            }
            Syntax::Call => {
                let (name, text) =
                    callee(node, self.source).ok_or_else(|| internal("a call without a name"))?;

                if text == "Some" {
                    return self.enter_some(node, want, expect, work);
                }

                let found = if name.value() == Syntax::Path {
                    self.find_path(name)
                        .map(|associated| Work::Path(node, associated, text))
                } else {
                    match self.function(&text, name.span()) {
                        Ok(overloads) => {
                            let path = self.root(ReferenceKind::Function, &text, name.span(), span);
                            Ok(Work::Call(node, overloads, text, path))
                        }
                        Err(error) => Err(error),
                    }
                };

                let args = args_of(node);
                let mut expects = vec![Expect::Nothing; args.len()];

                match found {
                    Ok(found) => {
                        if let Work::Call(_, overloads, ..) = &found {
                            for (n, expect) in expects.iter_mut().enumerate() {
                                *expect = self.param_expect(overloads, args.len(), n);
                            }
                        }

                        work.push(found);
                    }
                    Err(error) if error.is_fatal() => return Err(error),
                    Err(error) => {
                        self.report(error);
                        work.push(Work::Discard(node, args.len()));
                    }
                }

                push_expected(work, &args, &expects);
            }
            Syntax::Method | Syntax::Field | Syntax::Index => {
                let receiver = parts.next().ok_or_else(|| internal("no receiver"))?;

                work.push(match node.value() {
                    Syntax::Method => Work::Method(node),
                    Syntax::Field => Work::Field(node),
                    _ => Work::Index(node),
                });
                work.push(Work::Enter(receiver, Expect::Nothing));
            }
            Syntax::Unwrap => {
                let operand = parts.next().ok_or_else(|| internal("no operand"))?;
                work.push(Work::Unwrap(node));
                work.push(Work::Enter(operand, Expect::Nothing));
            }
            Syntax::Error => {
                // Its error is reported; what it holds is checked, but
                // nothing about it.
                let parts = parts.collect::<Vec<_>>();
                work.push(Work::Discard(node, parts.len()));
                work.extend(
                    parts
                        .into_iter()
                        .rev()
                        .map(|n| Work::Enter(n, Expect::Nothing)),
                );
            }
            Syntax::List if exprs(node).next().is_none() => {
                self.contextual(Blank::List, want, expect, span)?;
            }
            Syntax::List => {
                work.push(Work::List {
                    node,
                    start: self.code.len(),
                });

                let entry = match want.and_then(|want| self.types.get(want)) {
                    Some(TypeNode::List(entry)) => Some(*entry),
                    _ => None,
                };

                let entries = parts.collect::<Vec<_>>();
                self.push_siblings(work, entries, entry);
            }
            Syntax::Map => self.map(node, want, expect, work)?,
            kind => return Err(internal(format!("{kind:?} is not an expression"))),
        }

        Ok(())
    }

    /// The type `expect` expects, if it is known by now.
    fn expected(&self, expect: Expect) -> Option<TypeId> {
        let ty = match expect {
            Expect::Nothing => None,
            Expect::Type(ty) => Some(ty),
            Expect::Sibling { slot, depth } => {
                // A layer is only waited in while the slot has no type, so
                // this rarely walks.
                let mut ty = self.s.siblings.get(slot).and_then(|s| s.ty);

                for _ in 0..depth {
                    ty = match self.types.get(ty?) {
                        Some(TypeNode::Option(inner)) => Some(*inner),
                        _ => None,
                    };
                }

                ty
            }
        };

        ty.filter(|ty| *ty != self.error)
    }

    /// A new group of siblings, of no type yet.
    fn sibling_slot(&mut self) -> usize {
        let slot = self.s.siblings.len();
        self.s.siblings.push(Sibling::default());
        slot
    }

    /// After a sibling of `slot`: the slot takes its type, unless an
    /// earlier sibling gave it one or it is in error or waiting, and each
    /// `None` waiting for it gets it.
    fn settle(&mut self, slot: usize) {
        let ty = self.s.values.last().map(|v| v.ty);
        let ty = ty.filter(|ty| *ty != self.error && *ty != self.pending);

        let Some(sibling) = self.s.siblings.get_mut(slot) else {
            return;
        };

        let (Some(ty), None) = (ty, sibling.ty) else {
            return;
        };

        sibling.ty = Some(ty);
        let pending = std::mem::take(&mut sibling.pending);
        let mut layers = Vec::new();

        for p in pending {
            // The type of each `Some` around it, outermost first, then its
            // own, each the option the one before holds.
            layers.clear();
            layers.push(ty);

            for _ in 0..p.depth {
                let inner = match layers.last().and_then(|ty| self.types.get(*ty)) {
                    Some(TypeNode::Option(inner)) => *inner,
                    _ => break,
                };

                layers.push(inner);
            }

            let (own, peeled) = match layers.last() {
                Some(own) if layers.len() == p.depth.saturating_add(1) => (*own, true),
                _ => (ty, false),
            };

            let fits = peeled && p.shape.fits(self.types.get(own));

            if fits {
                if let Some(instr) = self.code.get_mut(p.code) {
                    *instr = p.shape.instr(own);
                }

                // The `Some`s, innermost first.
                for (n, layer) in layers.iter().rev().skip(1).enumerate() {
                    let at = p.code.saturating_add(n).saturating_add(1);

                    if let Some(instr) = self.code.get_mut(at) {
                        *instr = Instr::Some(*layer);
                    }
                }
            }

            let Some(value) = self.s.values.get_mut(p.value) else {
                continue;
            };

            if fits {
                value.ty = ty;
                continue;
            }

            value.ty = self.error;

            // A `Some` around it that the slot's type has no option for
            // leaves it with no type, as written after a sibling.
            let expected = peeled.then(|| self.shown(own, p.span));
            self.report(Diagnostic::new(p.span, p.shape.error(expected)));
        }
    }

    /// After the siblings of `slot`: each `None`, `[]` or `{}` still
    /// waiting has no type.
    fn finish_slot(&mut self, slot: usize) {
        let pending = match self.s.siblings.get_mut(slot) {
            Some(sibling) => std::mem::take(&mut sibling.pending),
            None => return,
        };

        for p in pending {
            if let Some(value) = self.s.values.get_mut(p.value) {
                value.ty = self.error;
                self.report(Diagnostic::new(p.span, p.shape.error(None)));
            }
        }
    }

    /// `None`, `[]` or `{}`, of the type `want` expects, or, among the
    /// siblings of a slot that has no type yet, waiting for one.
    fn contextual(
        &mut self,
        shape: Blank,
        want: Option<TypeId>,
        expect: Expect,
        span: Span<u32>,
    ) -> Result<(), Diagnostic> {
        match (want, expect) {
            (None, Expect::Sibling { slot, depth }) => self.defer(shape, slot, depth, span),
            _ => self.typed(shape, want, span),
        }
    }

    /// `shape` among the siblings of `slot`, before any has a type: its
    /// instruction is given its type when a later sibling has one.
    fn defer(
        &mut self,
        shape: Blank,
        slot: usize,
        depth: usize,
        span: Span<u32>,
    ) -> Result<(), Diagnostic> {
        let (code, value) = (self.code.len(), self.s.values.len());
        let sibling = self
            .s
            .siblings
            .get_mut(slot)
            .ok_or_else(|| internal("a literal of no siblings"))?;
        sibling.pending.push(Pending {
            shape,
            code,
            value,
            depth,
            span,
        });
        self.emit(shape.instr(self.pending));
        self.push(self.pending, span);
        Ok(())
    }

    /// Enter `nodes`, siblings in order, each expected to be `ty`, or of
    /// the type of the first of them found to have one.
    fn push_siblings(&mut self, work: &mut Vec<Work<'a>>, nodes: Vec<N<'a>>, ty: Option<TypeId>) {
        if let Some(ty) = ty {
            work.extend(
                nodes
                    .into_iter()
                    .rev()
                    .map(|n| Work::Enter(n, Expect::Type(ty))),
            );
            return;
        }

        let slot = self.sibling_slot();

        if let Some(last) = nodes.last() {
            work.push(Work::Finish(*last, slot));
        }

        for node in nodes.into_iter().rev() {
            work.push(Work::Settle(node, slot));
            work.push(Work::Enter(node, Expect::Sibling { slot, depth: 0 }));
        }
    }

    /// What argument `n` of `len` is expected to be: the parameter every
    /// overload of that many parameters has there, if they agree.
    fn param_expect(&mut self, overloads: &'a [Overload], len: usize, n: usize) -> Expect {
        let mut params = overloads
            .iter()
            .filter(|o| o.takes(len))
            .filter_map(|o| o.param(n));

        let Some(first) = params.next().and_then(|p| self.declared(p)) else {
            return Expect::Nothing;
        };

        for param in params {
            if self.declared(param) != Some(first) {
                return Expect::Nothing;
            }
        }

        Expect::Type(first)
    }

    /// `None::<T>`, an `Option<T>` whatever is expected, which is
    /// reported if it is another type.
    fn annotated(&mut self, node: N<'a>, want: Option<TypeId>) -> Result<(), Diagnostic> {
        let span = node.span();
        let text = node
            .children()
            .find(|n| n.value() == Syntax::TypeToken)
            .map(|n| self.text(n))
            .ok_or_else(|| internal("an annotation without a type"))?;
        let (inner, _) = type_prefix(text).map_err(|_| internal("an annotation of no type"))?;
        let ty = self.intern(&Type::option(inner), span)?;

        if let Some(want) = want.filter(|want| *want != ty) {
            return Err(Diagnostic::new(
                span,
                ErrorKind::AnnotatedNone {
                    annotated: self.shown(ty, span),
                    expected: self.shown(want, span),
                },
            ));
        }

        self.emit(Instr::None(ty));
        self.push(ty, span);
        Ok(())
    }

    /// `shape` of the type `want` expects.
    fn typed(
        &mut self,
        shape: Blank,
        want: Option<TypeId>,
        span: Span<u32>,
    ) -> Result<(), Diagnostic> {
        let Some(want) = want else {
            return Err(Diagnostic::new(span, shape.error(None)));
        };

        if !shape.fits(self.types.get(want)) {
            return Err(Diagnostic::new(
                span,
                shape.error(Some(self.shown(want, span))),
            ));
        }

        self.emit(shape.instr(want));
        self.push(want, span);
        Ok(())
    }

    /// `Some(...)`: its one argument is expected to be what `want`, if an
    /// option, holds.
    fn enter_some(
        &mut self,
        node: N<'a>,
        want: Option<TypeId>,
        expect: Expect,
        work: &mut Vec<Work<'a>>,
    ) -> Result<(), Diagnostic> {
        let args = args_of(node);

        if args.len() != 1 {
            let at = node
                .children()
                .find(|n| n.value() == Syntax::Args)
                .map_or(node.span(), |n| n.span());

            self.report(Diagnostic::new(
                at,
                ErrorKind::ArgumentCount {
                    callee: Callee::Function("Some".to_owned()),
                    expected: Arity::Exactly(1).to_string(),
                    found: args.len(),
                },
            ));
            work.push(Work::Discard(node, args.len()));
            push_args(work, node);
            return Ok(());
        }

        let value = match (want, expect) {
            // A sibling without a type yet: its argument waits a layer in.
            (None, Expect::Sibling { slot, depth }) => Expect::Sibling {
                slot,
                depth: depth.saturating_add(1),
            },
            _ => match want.and_then(|want| self.types.get(want)) {
                Some(TypeNode::Option(value)) => Expect::Type(*value),
                _ => Expect::Nothing,
            },
        };

        work.push(Work::Some(node));
        push_expected(work, &args, &[value]);
        Ok(())
    }

    /// After the argument of `Some(...)`.
    fn some(&mut self, node: N<'a>) -> Result<(), Diagnostic> {
        let value = self.pop()?;
        let span = node.span();

        if value.ty == self.error {
            self.push(self.error, span);
            return Ok(());
        }

        // Around a literal waiting for its slot, it waits with it, and is
        // given its type when the literal is.
        if value.ty == self.pending {
            self.emit(Instr::Some(self.pending));
            self.push(self.pending, span);
            return Ok(());
        }

        let ty = self.node(TypeNode::Option(value.ty), span)?;
        self.emit(Instr::Some(ty));
        self.push(ty, span);
        Ok(())
    }

    fn string(&mut self, text: String) -> Result<u32, Diagnostic> {
        if let Some(c) = self.s.strings.get(&text) {
            return Ok(*c);
        }

        let c = count(self.constants.len())?;
        self.constants.push(Constant::String(text.clone()));
        self.s.strings.insert(text, c);
        Ok(c)
    }

    /// The slot the environment holds the global `name` in, and its
    /// type, which is interned the first time it is used.
    fn global(&mut self, name: &str, at: Span<u32>) -> Result<(u32, TypeId), Diagnostic> {
        let Some(slot) = self.env.slot(name) else {
            let kind = if self.env.functions.contains_key(name) {
                ErrorKind::FunctionAsValue(name.to_owned())
            } else {
                ErrorKind::UnknownName {
                    name: name.to_owned(),
                    suggestion: suggest(name, self.env.names.keys()),
                }
            };

            return Err(Diagnostic::new(at, kind));
        };

        if let Some(ty) = self.s.global_types.get(&slot.at) {
            return Ok((slot.at, *ty));
        }

        let ty = self
            .types
            .copy_from(&self.env.types, slot.ty_id, &mut self.s.env_types)
            .ok_or_else(|| internal("an environment type outside its table"))?;
        self.hold(ty, at)?;
        self.globals.push(Global {
            name: name.to_owned(),
            ty,
            slot: slot.at,
        });
        self.s.global_types.insert(slot.at, ty);
        Ok((slot.at, ty))
    }

    fn function(&self, name: &str, at: Span<u32>) -> Result<&'a [Overload], Diagnostic> {
        let env = self.env;

        match env.functions.get(name) {
            Some(overloads) if !overloads.is_empty() => Ok(overloads),
            _ if env.names.contains_key(name) => Err(Diagnostic::new(
                at,
                ErrorKind::NotAFunction(name.to_owned()),
            )),
            _ => Err(Diagnostic::new(
                at,
                ErrorKind::UnknownFunction {
                    name: name.to_owned(),
                    suggestion: suggest(name, env.functions.keys()),
                },
            )),
        }
    }

    fn find_path(&self, path: N<'_>) -> Result<Associated, Diagnostic> {
        let mut names = path.children().filter(|n| n.value() == Syntax::NameToken);

        let (Some(ty), Some(name)) = (names.next(), names.next()) else {
            return Err(internal("a path without two names"));
        };

        methods::find_path(self.text(ty), self.text(name)).map_err(|error| match error {
            PathError::UnknownType => Diagnostic::new(
                ty.span(),
                ErrorKind::UnknownPathType(self.text(ty).to_owned()),
            ),
            PathError::Unknown(ty, available) => Diagnostic::new(
                name.span(),
                ErrorKind::UnknownAssociated {
                    ty,
                    name: self.text(name).to_owned(),
                    available,
                },
            ),
        })
    }

    fn unary(&mut self, node: N<'a>, start: usize, op: Syntax) -> Result<(), Diagnostic> {
        let value = self.pop()?;
        let span = node.span();

        let (want, instr) = match op {
            Syntax::Minus => (self.int, Instr::Neg),
            _ => (self.bool, Instr::Not),
        };

        if value.ty == self.error {
            self.push(self.error, span);
            return Ok(());
        }

        if value.ty != want {
            return Err(Diagnostic::new(
                span,
                ErrorKind::Operator {
                    op,
                    operands: vec![self.shown(value.ty, span)],
                },
            ));
        }

        // `-12` is a constant, so lists of negative numbers fold too.
        let folded = match self.code.get(start..) {
            Some([Instr::Int(n)]) if op == Syntax::Minus => n.checked_neg(),
            _ => None,
        };

        match folded {
            Some(n) => {
                self.truncate(start);
                self.emit(Instr::Int(n));
            }
            None => self.emit(instr),
        }

        self.push(want, span);
        Ok(())
    }

    fn binary(&mut self, node: N<'a>, op: Syntax) -> Result<(), Diagnostic> {
        let right = self.pop()?;
        let left = self.pop()?;
        let span = node.span();

        let (instr, result) = match op {
            Syntax::Plus => (Instr::Add, self.int),
            Syntax::Minus => (Instr::Sub, self.int),
            Syntax::Star => (Instr::Mul, self.int),
            Syntax::Slash => (Instr::Div, self.int),
            Syntax::Percent => (Instr::Rem, self.int),
            Syntax::Lt => (Instr::Lt, self.bool),
            Syntax::Le => (Instr::Le, self.bool),
            Syntax::Gt => (Instr::Gt, self.bool),
            Syntax::Ge => (Instr::Ge, self.bool),
            Syntax::EqEq => (Instr::Eq, self.bool),
            Syntax::NotEq => (Instr::Ne, self.bool),
            op => return Err(internal(format!("{op:?} is not a binary operator"))),
        };

        if self.any_error(&[left, right]) {
            self.push(self.error, span);
            return Ok(());
        }

        let fits = match op {
            Syntax::EqEq | Syntax::NotEq => left.ty == right.ty && self.types.comparable(left.ty),
            _ => left.ty == self.int && right.ty == self.int,
        };

        if !fits {
            return Err(Diagnostic::new(
                span,
                ErrorKind::Operator {
                    op,
                    operands: vec![self.shown(left.ty, span), self.shown(right.ty, span)],
                },
            ));
        }

        // Options are compared layer by layer, not as one word.
        let instr = match (instr, self.types.get(left.ty)) {
            (Instr::Eq, Some(TypeNode::Option(_))) => Instr::OptionEq(left.ty),
            (Instr::Ne, Some(TypeNode::Option(_))) => Instr::OptionNe(left.ty),
            (instr, _) => instr,
        };

        self.emit(instr);
        self.push(result, span);
        Ok(())
    }

    fn logic(&mut self, node: N<'a>, op: Syntax) -> Result<(), Diagnostic> {
        let right = self.pop()?;
        let left = self.pop()?;
        let span = node.span();

        let jump = self
            .s
            .jumps
            .pop()
            .ok_or_else(|| internal("no jump to patch"))?;

        let skip = self
            .code
            .len()
            .checked_sub(jump)
            .and_then(|n| n.checked_sub(1))
            .ok_or_else(|| internal("a jump after its target"))?;
        let skip = count(skip)?;

        match self.code.get_mut(jump) {
            Some(Instr::And(n) | Instr::Or(n)) => *n = skip,
            _ => return Err(internal("the jump to patch is gone")),
        }

        if self.any_error(&[left, right]) {
            self.push(self.error, span);
            return Ok(());
        }

        if left.ty != self.bool || right.ty != self.bool {
            return Err(Diagnostic::new(
                span,
                ErrorKind::Operator {
                    op,
                    operands: vec![self.shown(left.ty, span), self.shown(right.ty, span)],
                },
            ));
        }

        self.push(self.bool, span);
        Ok(())
    }

    fn call(
        &mut self,
        node: N<'a>,
        overloads: &'a [Overload],
        name: String,
        path: Option<u32>,
        values: &[Value],
    ) -> Result<(), Diagnostic> {
        let found = values.iter().map(|v| v.ty).collect::<Vec<_>>();
        let span = node.span();

        if self.any_error(values) {
            self.push(self.error, span);
            return Ok(());
        }

        let mut first = None;

        for overload in overloads {
            match self.overload(overload, &found, span)? {
                Ok(resolved) => {
                    self.emit_call(&name, resolved, &found, span)?;

                    if let Some(value) = self.s.values.last_mut() {
                        value.path = path;
                    }

                    return Ok(());
                }
                Err(mismatch) => {
                    first.get_or_insert(mismatch);
                }
            }
        }

        let callee = |_: &Self, _| Callee::Function(name.clone());

        match (overloads, first) {
            ([_], Some(unfit)) => {
                let mismatch = match unfit {
                    Unfit::Mismatch(mismatch) => mismatch,
                    Unfit::Argument(n, _, param) => {
                        let at = values.get(n).map_or(span, |v| v.span);
                        let shown = param.filter(|_| self.reporter.keeps(at.start));
                        Mismatch::Argument(n, shown.map(Type::to_string).unwrap_or_default())
                    }
                };

                let args = args_of(node);
                Err(self.described(mismatch, callee, values, &args, node))
            }
            _ => Err(Diagnostic::new(
                span,
                ErrorKind::NoOverload {
                    function: name,
                    found: found.iter().map(|t| self.shown(*t, span)).collect(),
                    candidates: overloads.iter().map(Overload::describe).collect(),
                },
            )),
        }
    }

    /// The return type of `overload` called with `found`, or why it does
    /// not take them.
    fn overload(
        &mut self,
        overload: &'a Overload,
        found: &[TypeId],
        at: Span<u32>,
    ) -> Result<Result<TypeId, Unfit<&'a Type>>, Diagnostic> {
        if !overload.takes(found.len()) {
            return Ok(Err(Unfit::Mismatch(match overload.repeated {
                None => Mismatch::Count(Arity::Exactly(overload.params.len())),
                Some(_) => Mismatch::Takes(overload.describe()),
            })));
        }

        for (n, found) in found.iter().enumerate() {
            let Some(param) = overload.param(n) else {
                let arity = Arity::Exactly(overload.params.len());
                return Ok(Err(Unfit::Mismatch(Mismatch::Count(arity))));
            };

            if self.declared_at(param, at)? != *found {
                // Its type is shown only by a kept diagnostic.
                return Ok(Err(Unfit::Argument(n, Shape::Var, Some(param))));
            }
        }

        Ok(Ok(self.declared_at(&overload.ret, at)?))
    }

    fn emit_call(
        &mut self,
        name: &str,
        ret: TypeId,
        found: &[TypeId],
        span: Span<u32>,
    ) -> Result<(), Diagnostic> {
        let key = (name.to_owned(), found.to_vec());

        let f = match self.s.function_ids.get(&key) {
            Some(f) => *f,
            None => {
                let f = count(self.functions.len())?;

                for ty in found.iter().copied().chain([ret]) {
                    self.hold(ty, span)?;
                }

                self.functions.push(HostFunction {
                    name: name.to_owned(),
                    params: found.to_vec(),
                    ret,
                });
                self.s.function_ids.insert(key, f);
                f
            }
        };

        self.emit(Instr::Call(f));
        self.push(ret, span);
        Ok(())
    }

    /// After the arguments of a call of the path `path`.
    fn path(
        &mut self,
        node: N<'a>,
        associated: Associated,
        path: String,
        values: &[Value],
    ) -> Result<(), Diagnostic> {
        let span = node.span();

        if self.any_error(values) {
            self.push(self.error, span);
            return Ok(());
        }

        let found = values
            .iter()
            .map(|v| Id(&self.types, v.ty))
            .collect::<Vec<_>>();
        let associated = associated.for_receiver(found.first().copied());
        let called = associated.call(&found).map(|t| t.map(|t| t.1));

        let ret = match called {
            Ok(t) => self.resolve(associated.ret(), t, span)?,
            Err(unfit) => {
                let unfit = unfit.map(|t| t.1);
                let callee = |_: &Self, _| Callee::Function(path);
                let args = args_of(node);
                return Err(self.mismatch(unfit, callee, values, &args, node));
            }
        };

        let mut reference = None;

        let instr = match associated {
            Associated::Function(function) => Some((function.instr)(count(values.len())?)),
            Associated::Method(method) => {
                let receiver = values
                    .first()
                    .ok_or_else(|| internal("a method's path without a receiver"))?;
                reference = self.continue_path(method, receiver.path, args(node).nth(1));
                let held = match self.types.get(receiver.ty) {
                    Some(TypeNode::List(held) | TypeNode::Option(held)) => Some(*held),
                    _ => None,
                };
                (method.instr)(receiver.ty, held)
            }
        };

        let instr =
            instr.ok_or_else(|| internal(format_args!("`{path}` without an instruction")))?;
        self.emit(instr);
        self.push_path(ret, span, reference);
        Ok(())
    }

    /// The reference that calling `method` on a receiver that is part of
    /// `path` is still part of, with `arg` its first argument: through
    /// `unwrap_or`, and a list's or map's `get`, which is a step.
    fn continue_path(
        &mut self,
        method: &MethodSig,
        path: Option<u32>,
        arg: Option<N<'_>>,
    ) -> Option<u32> {
        match (method.receiver, method.name, arg) {
            (Shape::Option(_), "unwrap_or", _) => path,
            (Shape::List(_), "get", Some(arg)) => {
                self.record_index(path, false, arg);
                path
            }
            (Shape::Map(..), "get", Some(arg)) => {
                self.record_index(path, true, arg);
                path
            }
            _ => None,
        }
    }

    /// The type `shape` is with `T` as `t`, added to the table: `None`
    /// when it holds `T` and `t` is not known.
    fn resolve_shape(
        &mut self,
        shape: Shape,
        t: Option<TypeId>,
        at: Span<u32>,
    ) -> Result<Option<TypeId>, Diagnostic> {
        let node = match shape {
            Shape::Int => TypeNode::Int,
            Shape::Bool => TypeNode::Bool,
            Shape::String => TypeNode::String,
            Shape::Var => return Ok(t),
            Shape::List(inner) => match self.resolve_shape(*inner, t, at)? {
                Some(entry) => TypeNode::List(entry),
                None => return Ok(None),
            },
            Shape::Option(inner) => match self.resolve_shape(*inner, t, at)? {
                Some(value) => TypeNode::Option(value),
                None => return Ok(None),
            },
            Shape::Map(key, value) => {
                let key = self.resolve_shape(*key, t, at)?;
                let value = self.resolve_shape(*value, t, at)?;

                match (key, value) {
                    (Some(key), Some(value)) => TypeNode::Map { key, value },
                    _ => return Ok(None),
                }
            }
        };

        self.node(node, at).map(Some)
    }

    /// The result `ret` of a call that bound `T` to `t`.
    fn resolve(
        &mut self,
        ret: Shape,
        t: Option<TypeId>,
        at: Span<u32>,
    ) -> Result<TypeId, Diagnostic> {
        self.resolve_shape(ret, t, at)?
            .ok_or_else(|| internal("a result with `T` unbound"))
    }

    /// The diagnostic for a call that does not take its arguments, the
    /// callee as `callee` shows it at a span: only a kept diagnostic
    /// builds the types it shows.
    fn mismatch(
        &self,
        unfit: Unfit<TypeId>,
        callee: impl FnOnce(&Self, Span<u32>) -> Callee,
        values: &[Value],
        args: &[N<'_>],
        node: N<'_>,
    ) -> Diagnostic {
        let mismatch = match unfit {
            Unfit::Mismatch(mismatch) => mismatch,
            Unfit::Argument(n, param, t) => {
                let at = values.get(n).map_or(node.span(), |v| v.span);
                let t = t.map(|t| self.shown(t, at));
                Mismatch::Argument(n, param.describe(t.as_ref()))
            }
        };

        self.described(mismatch, callee, values, args, node)
    }

    fn described(
        &self,
        mismatch: Mismatch,
        callee: impl FnOnce(&Self, Span<u32>) -> Callee,
        values: &[Value],
        args: &[N<'_>],
        node: N<'_>,
    ) -> Diagnostic {
        match mismatch {
            Mismatch::Count(_) | Mismatch::Takes(_) => {
                let expected = match mismatch {
                    Mismatch::Count(arity) => arity.to_string(),
                    Mismatch::Takes(takes) | Mismatch::Argument(_, takes) => takes,
                };
                let at = node
                    .children()
                    .find(|n| n.value() == Syntax::Args)
                    .map_or(node.span(), |n| n.span());

                Diagnostic::new(
                    at,
                    ErrorKind::ArgumentCount {
                        callee: callee(self, at),
                        expected,
                        found: args.len(),
                    },
                )
            }
            Mismatch::Argument(n, expected) => match values.get(n) {
                Some(value) => Diagnostic::new(
                    value.span,
                    ErrorKind::ArgumentType {
                        callee: callee(self, value.span),
                        index: n.saturating_add(1),
                        expected,
                        found: self.shown(value.ty, value.span),
                    },
                ),
                None => internal("a mismatch past the arguments"),
            },
        }
    }

    fn method(&mut self, node: N<'a>, work: &mut Vec<Work<'a>>) -> Result<(), Diagnostic> {
        let receiver = *self
            .s
            .values
            .last()
            .ok_or_else(|| internal("a method without a receiver"))?;
        let name_node = name_of(node).ok_or_else(|| internal("a method without a name"))?;
        let name = self.text(name_node);

        if receiver.ty == self.error {
            work.push(Work::Discard(node, args_of(node).len().saturating_add(1)));
            push_args(work, node);
            return Ok(());
        }

        let view = Id(&self.types, receiver.ty);

        let Some(method) = methods::find(view, name) else {
            let at = name_node.span();
            let available = methods::method_names(view);
            self.report(Diagnostic::new(
                at,
                ErrorKind::UnknownMethod {
                    available,
                    receiver: self.shown(receiver.ty, at),
                    method: name.to_owned(),
                },
            ));
            work.push(Work::Discard(node, args_of(node).len().saturating_add(1)));
            push_args(work, node);
            return Ok(());
        };

        // Each argument is expected to be its parameter, with `T` as the
        // receiver binds it.
        let bound = method.bind(view).map(|t| t.map(|t| t.1));
        work.push(Work::MethodExit(node, method));

        let first = work.len();

        for (n, arg) in args(node).enumerate() {
            let ty = match (method.sig.param(n), bound) {
                (Some(param), Some(t)) => self.resolve_shape(param, t, node.span()).ok().flatten(),
                _ => None,
            };
            work.push(Work::Enter(arg, ty.map_or(Expect::Nothing, Expect::Type)));
        }

        // Entered first to last, so pushed last to first.
        if let Some(entered) = work.get_mut(first..) {
            entered.reverse();
        }

        Ok(())
    }

    fn method_exit(
        &mut self,
        node: N<'a>,
        method: &MethodSig,
        values: &[Value],
    ) -> Result<(), Diagnostic> {
        let receiver = self.pop()?;
        let span = node.span();

        if self.any_error(values) {
            self.push(self.error, span);
            return Ok(());
        }

        let found = values
            .iter()
            .map(|v| Id(&self.types, v.ty))
            .collect::<Vec<_>>();
        let called = method
            .call(Id(&self.types, receiver.ty), &found)
            .map(|t| t.map(|t| t.1));

        let ret = match called {
            Ok(t) => self.resolve(method.sig.ret, t, span)?,
            Err(unfit) => {
                // The receiver's type, shown only by a kept diagnostic.
                let callee = |this: &Self, at| Callee::Method {
                    receiver: this.shown(receiver.ty, at),
                    name: method.name.to_owned(),
                };
                let args = args_of(node);
                return Err(self.mismatch(unfit.map(|t| t.1), callee, values, &args, node));
            }
        };

        let held = match self.types.get(receiver.ty) {
            Some(TypeNode::List(held) | TypeNode::Option(held)) => Some(*held),
            _ => None,
        };
        let instr = (method.instr)(receiver.ty, held).ok_or_else(|| {
            internal(format_args!(
                "`{}` of a {}",
                method.name,
                self.ty(receiver.ty)
            ))
        })?;
        self.emit(instr);
        let path = self.continue_path(method, receiver.path, args(node).next());
        self.push_path(ret, span, path);
        Ok(())
    }

    fn field(&mut self, node: N<'a>) -> Result<(), Diagnostic> {
        let receiver = self.pop()?;
        let name_node = name_of(node).ok_or_else(|| internal("a field without a name"))?;
        let name = self.text(name_node);
        self.read_field(receiver, name, name_node.span(), node.span(), true)
    }

    /// Read the field `name` of `receiver`, `at` naming it.
    fn read_field(
        &mut self,
        receiver: Value,
        name: &str,
        at: Span<u32>,
        span: Span<u32>,
        dotted: bool,
    ) -> Result<(), Diagnostic> {
        if receiver.ty == self.error {
            self.push(self.error, span);
            return Ok(());
        }

        let Some(TypeNode::Record(fields)) = self.types.get(receiver.ty) else {
            let receiver = self.shown(receiver.ty, at);

            let kind = if dotted {
                ErrorKind::NoFields {
                    receiver,
                    field: name.to_owned(),
                }
            } else {
                ErrorKind::NotIndexable(receiver)
            };

            return Err(Diagnostic::new(at, kind));
        };

        let Some((at_word, field)) = self.types.field_named(receiver.ty, name) else {
            return Err(Diagnostic::new(
                at,
                ErrorKind::UnknownField {
                    field: name.to_owned(),
                    fields: fields.iter().map(|f| f.name.to_string()).collect(),
                },
            ));
        };

        let ty = field.ty;
        self.emit(Instr::Field {
            at: count(at_word)?,
            ty,
        });

        if let (Some(path), Some(recorder)) = (receiver.path, self.recorder.as_mut()) {
            // A dotted field is part of its node; a quoted one is its
            // string.
            recorder.field(path, name, at, if dotted { span } else { at });
        }

        self.push_path(ty, span, receiver.path);
        Ok(())
    }

    /// `operand!`: the value of an option, which fails the run when absent.
    fn unwrap(&mut self, node: N<'a>) -> Result<(), Diagnostic> {
        let operand = self.pop()?;

        if operand.ty == self.error {
            self.push(self.error, node.span());
            return Ok(());
        }

        let Some(TypeNode::Option(value)) = self.types.get(operand.ty) else {
            return Err(Diagnostic::new(
                node.span(),
                ErrorKind::UnwrapNonOption(self.shown(operand.ty, node.span())),
            ));
        };

        let value = *value;
        self.emit(Instr::Unwrap(operand.ty));
        self.push_path(value, node.span(), operand.path);
        Ok(())
    }

    fn index(&mut self, node: N<'a>, work: &mut Vec<Work<'a>>) -> Result<(), Diagnostic> {
        let receiver = *self
            .s
            .values
            .last()
            .ok_or_else(|| internal("an index without a receiver"))?;
        let index = exprs(node)
            .nth(1)
            .ok_or_else(|| internal("an index without an index"))?;

        let error = match self.types.get(receiver.ty) {
            _ if receiver.ty == self.error => None,
            Some(TypeNode::List(_) | TypeNode::Map { .. }) => {
                work.push(Work::IndexExit(node));
                work.push(Work::Enter(index, Expect::Nothing));
                return Ok(());
            }
            Some(TypeNode::Record(_)) => {
                let name = match index.value() {
                    Syntax::String => unescape(self.text(index)),
                    _ => None,
                };

                match name {
                    Some(name) => {
                        self.pop()?;
                        return self.read_field(receiver, &name, index.span(), node.span(), false);
                    }
                    None => Some(Diagnostic::new(index.span(), ErrorKind::RecordIndex)),
                }
            }
            _ => Some(Diagnostic::new(
                receiver.span,
                ErrorKind::NotIndexable(self.shown(receiver.ty, receiver.span)),
            )),
        };

        if let Some(error) = error {
            self.report(error);
        }

        // The index is still checked, then dropped with the receiver.
        work.push(Work::Discard(node, 2));
        work.push(Work::Enter(index, Expect::Nothing));
        Ok(())
    }

    fn index_exit(&mut self, node: N<'a>) -> Result<(), Diagnostic> {
        let index = self.pop()?;
        let list = self.pop()?;
        let index_node = exprs(node)
            .nth(1)
            .ok_or_else(|| internal("an index without an index"))?;

        if self.any_error(&[index, list]) {
            self.push(self.error, node.span());
            return Ok(());
        }

        let entry = match self.types.get(list.ty) {
            Some(TypeNode::List(entry)) => *entry,
            Some(TypeNode::Map { key, value }) => {
                let (key, value) = (*key, *value);

                if index.ty != key {
                    return Err(Diagnostic::new(
                        index.span,
                        ErrorKind::KeyType {
                            map: self.shown(list.ty, index.span),
                            key: self.shown(key, index.span),
                            found: self.shown(index.ty, index.span),
                        },
                    ));
                }

                let hex = hex_literal(index_node, self.source);
                self.emit(if hex {
                    Instr::MapIndexHex(list.ty)
                } else {
                    Instr::MapIndex(list.ty)
                });
                self.record_index(list.path, true, index_node);
                self.push_path(value, node.span(), list.path);
                return Ok(());
            }
            _ => return Err(internal("indexing other than a list or a map")),
        };

        if index.ty != self.int {
            return Err(Diagnostic::new(
                index.span,
                ErrorKind::IndexType {
                    list: self.shown(list.ty, index.span),
                    found: self.shown(index.ty, index.span),
                },
            ));
        }

        self.emit(Instr::Index(entry));
        self.record_index(list.path, false, index_node);
        self.push_path(entry, node.span(), list.path);
        Ok(())
    }

    fn list(&mut self, node: N<'a>, start: usize, values: &[Value]) -> Result<(), Diagnostic> {
        let span = node.span();

        let Some(first) = values.first() else {
            return Err(internal("a list literal of no entries"));
        };

        let entry = first.ty;

        // Each entry of another type than the first is its own mistake,
        // unless either is already in error.
        let mut fits = entry != self.error;

        for (at, value) in values.iter().enumerate().skip(1) {
            if value.ty == self.error {
                fits = false;
            } else if entry != self.error && value.ty != entry {
                fits = false;
                self.report(Diagnostic::new(
                    value.span,
                    ErrorKind::ListEntry {
                        index: at.saturating_add(1),
                        expected: self.shown(entry, value.span),
                        found: self.shown(value.ty, value.span),
                    },
                ));
            }
        }

        if !fits {
            self.push(self.error, span);
            return Ok(());
        }

        let ty = self.node(TypeNode::List(entry), span)?;

        // A list of constants is a constant.
        let items = self.code.get(start..).and_then(|code| {
            code.iter()
                .map(|instr| match *instr {
                    Instr::Int(v) => Some(Scalar::Int(v)),
                    Instr::Bool(v) => Some(Scalar::Bool(v)),
                    Instr::Const(c) => Some(Scalar::Const(c)),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()
        });

        match items {
            Some(items) if items.len() == values.len() => {
                self.truncate(start);

                let c = count(self.constants.len())?;
                self.constants.push(Constant::List { entry, items });
                self.emit(Instr::Const(c));
            }
            _ => {
                self.emit(Instr::List {
                    len: count(values.len())?,
                    entry,
                });
            }
        }

        self.push(ty, span);
        Ok(())
    }

    /// A map literal: its keys are checked here, as literals of one type
    /// given once each, then its entries are compiled in key order.
    fn map(
        &mut self,
        node: N<'a>,
        want: Option<TypeId>,
        expect: Expect,
        work: &mut Vec<Work<'a>>,
    ) -> Result<(), Diagnostic> {
        // An `Error` part is an entry without its `:`, already reported.
        let parts = node
            .children()
            .filter(|n| matches!(n.value(), Syntax::Entry | Syntax::Error))
            .collect::<Vec<_>>();

        if parts.is_empty() {
            return self.contextual(Blank::Map, want, expect, node.span());
        }

        // Names as keys make a record, literals a map, as the first key
        // says.
        let first = parts
            .iter()
            .find(|n| n.value() == Syntax::Entry)
            .and_then(|n| exprs(*n).next());

        if first.is_some_and(|key| key.value() == Syntax::Name) {
            return self.record(node, &parts, want, work);
        }

        let literal_first = first.is_some_and(|key| matches!(self.key(key), MapKey::Literal(_)));

        let mut entries = Vec::with_capacity(parts.len());
        let mut keys = Vec::with_capacity(parts.len());
        let mut fits = true;

        for part in &parts {
            if part.value() != Syntax::Entry {
                fits = false;
                continue;
            }

            let mut exprs = exprs(*part);

            let (Some(key), Some(value)) = (exprs.next(), exprs.next()) else {
                return Err(internal("a map entry without a key and a value"));
            };

            match self.key(key) {
                MapKey::Literal(literal) => keys.push((literal, key.span())),
                MapKey::Broken => fits = false,
                MapKey::Other => {
                    let kind = if literal_first && key.value() == Syntax::Name {
                        ErrorKind::RecordKeyMixed { record: false }
                    } else {
                        ErrorKind::MapKeyLiteral
                    };

                    self.report(Diagnostic::new(key.span(), kind));
                    fits = false;
                }
            }

            entries.push((key, value));
        }

        let order = if fits { self.key_order(&keys) } else { None };

        let Some(order) = order else {
            // Its values are still checked, then dropped. Its keys are
            // literals or already reported.
            let values = parts.iter().filter_map(|part| match part.value() {
                Syntax::Entry => exprs(*part).nth(1),
                _ => Some(*part),
            });
            let values = values.collect::<Vec<_>>();
            work.push(Work::Discard(node, values.len()));
            let value = match want.and_then(|want| self.types.get(want)) {
                Some(TypeNode::Map { value, .. }) => Some(*value),
                _ => None,
            };
            self.push_siblings(work, values, value);
            return Ok(());
        };

        // The keys, sorted, are a constant list.
        let mut items = Vec::with_capacity(order.len());
        let mut values = Vec::with_capacity(order.len());

        for at in &order {
            let (Some((literal, _)), Some((_, value))) = (keys.get(*at), entries.get(*at)) else {
                return Err(internal("a map entry past the entries"));
            };

            items.push(match literal {
                KeyLit::Int(n) => Scalar::Int(*n),
                KeyLit::String(s) => Scalar::Const(self.string(s.clone())?),
            });
            values.push(*value);
        }

        let span = node.span();

        let key = match keys.first() {
            Some((KeyLit::Int(_), _)) => self.int,
            _ => self.node(TypeNode::String, span)?,
        };

        self.node(TypeNode::List(key), span)?;
        let c = count(self.constants.len())?;
        self.constants.push(Constant::List { entry: key, items });

        work.push(Work::Map {
            node,
            order,
            keys: c,
            key,
        });

        let value = match want.and_then(|want| self.types.get(want)) {
            Some(TypeNode::Map { value, .. }) => Some(*value),
            _ => None,
        };

        self.push_siblings(work, values, value);
        Ok(())
    }

    /// A record literal, `{name: value, ...}`: its fields are checked
    /// here, as names given once each, then its values are compiled in
    /// name order, each expected to be the field of the record `want`
    /// expects, if it has it.
    fn record(
        &mut self,
        node: N<'a>,
        parts: &[N<'a>],
        want: Option<TypeId>,
        work: &mut Vec<Work<'a>>,
    ) -> Result<(), Diagnostic> {
        let mut fields = Vec::with_capacity(parts.len());
        let mut values = Vec::with_capacity(parts.len());
        let mut fits = true;

        for part in parts {
            if part.value() != Syntax::Entry {
                fits = false;
                values.push(*part);
                continue;
            }

            let mut exprs = exprs(*part);

            let (Some(key), Some(value)) = (exprs.next(), exprs.next()) else {
                return Err(internal("a record entry without a key and a value"));
            };

            values.push(value);

            if key.value() == Syntax::Name {
                fields.push((self.text(key), key.span(), value));
                continue;
            }

            fits = false;

            // A key with a syntax error inside is reported already.
            if !matches!(self.key(key), MapKey::Broken) {
                self.report(Diagnostic::new(
                    key.span(),
                    ErrorKind::RecordKeyMixed { record: true },
                ));
            }
        }

        // The sort is stable, so a field given again follows where it is
        // first given.
        fields.sort_by(|a, b| a.0.cmp(b.0));

        for pair in fields.windows(2) {
            if let [(name, first, _), (again, at, _)] = pair
                && name == again
            {
                fits = false;
                self.report(Diagnostic::new(
                    *at,
                    ErrorKind::RepeatedField {
                        field: (*name).to_owned(),
                        first: *first,
                    },
                ));
            }
        }

        if !fits {
            // Its values are still checked, then dropped.
            work.push(Work::Discard(node, values.len()));
            work.extend(
                values
                    .into_iter()
                    .rev()
                    .map(|n| Work::Enter(n, Expect::Nothing)),
            );
            return Ok(());
        }

        let want = want.filter(|want| matches!(self.types.get(*want), Some(TypeNode::Record(_))));
        let mut names = Vec::with_capacity(fields.len());
        let mut entered = Vec::with_capacity(fields.len());

        for (name, span, value) in fields {
            let expect = want
                .and_then(|want| self.types.field_named(want, name))
                .map_or(Expect::Nothing, |(_, field)| Expect::Type(field.ty));
            names.push((name.to_owned(), span));
            entered.push((value, expect));
        }

        work.push(Work::Record { node, names, want });

        for (value, expect) in entered.into_iter().rev() {
            work.push(Work::Enter(value, expect));
        }

        Ok(())
    }

    /// After a record's values, in name order.
    fn record_exit(
        &mut self,
        node: N<'a>,
        names: Vec<(String, Span<u32>)>,
        want: Option<TypeId>,
        values: &[Value],
    ) -> Result<(), Diagnostic> {
        let span = node.span();

        if self.any_error(values) {
            self.push(self.error, span);
            return Ok(());
        }

        if let Some(want) = want
            && !self.fields_fit(want, &names)
        {
            self.push(self.error, span);
            return Ok(());
        }

        let fields = names
            .into_iter()
            .zip(values)
            .map(|((name, _), value)| FieldNode {
                name: Arc::from(name),
                ty: value.ty,
            })
            .collect();

        let ty = self.node(TypeNode::Record(fields), span)?;
        self.emit(Instr::Record(ty));
        self.push(ty, span);
        Ok(())
    }

    /// Whether `names`, sorted, are the fields of the record type `want`,
    /// reporting each it lacks and each missing.
    fn fields_fit(&mut self, want: TypeId, names: &[(String, Span<u32>)]) -> bool {
        let Some(TypeNode::Record(expected)) = self.types.get(want) else {
            return true;
        };

        // Both are sorted by name, so one walk finds what differs.
        let mut extra = Vec::new();
        let mut missing = Vec::new();
        let mut want_fields = expected.iter().peekable();

        for (name, at) in names {
            while let Some(field) = want_fields.next_if(|f| *f.name < **name) {
                missing.push(field.name.to_string());
            }

            if want_fields.next_if(|f| *f.name == **name).is_none() {
                extra.push((name.clone(), *at));
            }
        }

        missing.extend(want_fields.map(|f| f.name.to_string()));

        if extra.is_empty() && missing.is_empty() {
            return true;
        }

        // Built once, and only if a diagnostic that shows it is kept.
        let mut expected = None;
        let mut shown = |this: &Self, at: Span<u32>| {
            if !this.reporter.keeps(at.start) {
                return Type::int();
            }

            expected.get_or_insert_with(|| this.ty(want)).clone()
        };

        for (field, at) in extra {
            let expected = shown(self, at);
            self.report(Diagnostic::new(
                at,
                ErrorKind::ExtraField { field, expected },
            ));
        }

        if !missing.is_empty() {
            let expected = shown(self, self.span);
            self.report(Diagnostic::new(
                self.span,
                ErrorKind::MissingFields {
                    fields: missing,
                    expected,
                },
            ));
        }

        false
    }

    /// Where each of `keys`, in the order they are written, goes in key
    /// order, if they are of one type and each given once; each that is not
    /// is reported.
    fn key_order(&mut self, keys: &[(KeyLit, Span<u32>)]) -> Option<Vec<usize>> {
        let mut fits = true;

        if let Some((first, _)) = keys.first() {
            for (at, (key, span)) in keys.iter().enumerate().skip(1) {
                if key.is_int() != first.is_int() {
                    fits = false;
                    self.report(Diagnostic::new(
                        *span,
                        ErrorKind::MapKeyMixed {
                            index: at.saturating_add(1),
                            expected: first.ty(),
                            found: key.ty(),
                        },
                    ));
                }
            }
        }

        if !fits {
            return None;
        }

        // The sort is stable, so a key given again follows where it is
        // first given, and each repeat is found by the one sort.
        let mut order = (0..keys.len()).collect::<Vec<_>>();
        order.sort_by(|a, b| keys.get(*a).map(|k| &k.0).cmp(&keys.get(*b).map(|k| &k.0)));

        let mut first: Option<&(KeyLit, Span<u32>)> = None;
        let mut repeats = Vec::new();

        for entry in order.iter().filter_map(|at| keys.get(*at)) {
            match first {
                Some((key, at)) if *key == entry.0 => {
                    let key = match key {
                        KeyLit::Int(n) => Key::Int(*n),
                        KeyLit::String(s) => Key::string(s),
                    };

                    repeats.push(Diagnostic::new(
                        entry.1,
                        ErrorKind::RepeatedKey {
                            key: key.to_string(),
                            first: *at,
                        },
                    ));
                }
                _ => first = Some(entry),
            }
        }

        if repeats.is_empty() {
            return Some(order);
        }

        for repeat in repeats {
            self.report(repeat);
        }

        None
    }

    /// The value of the map key `node`.
    fn key(&self, node: N<'_>) -> MapKey {
        // A key with a syntax error inside is reported already, not as
        // other than a literal as well. Only the key is looked into: a walk
        // goes on past its node, which made each key cost the rest of the
        // input.
        if node.walk().inside().any(|n| n.value() == Syntax::Error) {
            return MapKey::Broken;
        }

        let (node, negative) = match node.value() {
            Syntax::Unary if operator(node) == Some(Syntax::Minus) => match exprs(node).next() {
                Some(operand) => (operand, true),
                None => return MapKey::Broken,
            },
            _ => (node, false),
        };

        match node.value() {
            Syntax::Integer => match parse_int(self.text(node), negative) {
                Some((n, _)) => MapKey::Literal(KeyLit::Int(n)),
                None => MapKey::Broken,
            },
            Syntax::String if !negative => match unescape(self.text(node)) {
                Some(s) => MapKey::Literal(KeyLit::String(s)),
                None => MapKey::Broken,
            },
            _ => MapKey::Other,
        }
    }

    /// After a map's values, in key order.
    fn map_exit(
        &mut self,
        node: N<'a>,
        order: &[usize],
        keys: u32,
        key: TypeId,
        values: &[Value],
    ) -> Result<(), Diagnostic> {
        let span = node.span();

        // The values in the order they are written.
        let mut written = vec![None; order.len()];

        for (value, at) in values.iter().zip(order) {
            if let Some(slot) = written.get_mut(*at) {
                *slot = Some(*value);
            }
        }

        let written = written
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| internal("a map value missing"))?;

        let Some(first) = written.first() else {
            return Err(internal("a map without entries"));
        };

        let entry = first.ty;
        let mut fits = entry != self.error;

        for (at, value) in written.iter().enumerate().skip(1) {
            if value.ty == self.error {
                fits = false;
            } else if entry != self.error && value.ty != entry {
                fits = false;
                self.report(Diagnostic::new(
                    value.span,
                    ErrorKind::MapValue {
                        index: at.saturating_add(1),
                        expected: self.shown(entry, value.span),
                        found: self.shown(value.ty, value.span),
                    },
                ));
            }
        }

        if !fits {
            self.push(self.error, span);
            return Ok(());
        }

        let ty = self.node(TypeNode::Map { key, value: entry }, span)?;
        self.emit(Instr::Map { keys, map: ty });
        self.push(ty, span);
        Ok(())
    }

    /// The program, unless any diagnostic was reported.
    fn finish(&mut self) -> Result<(Program, DebugInfo), Diagnostics> {
        if let Some(diagnostics) = std::mem::take(&mut self.reporter).finish() {
            return Err(diagnostics);
        }

        let [value] = self.s.values.as_slice() else {
            return Err(Diagnostics::one(internal("not one value at the end")));
        };

        let program = Program::verify(
            self.env.fingerprint(),
            std::mem::take(&mut self.types),
            std::mem::take(&mut self.constants),
            std::mem::take(&mut self.globals),
            std::mem::take(&mut self.functions),
            std::mem::take(&mut self.code),
            value.ty,
        )
        .map_err(|e| {
            Diagnostics::one(internal(format!("the compiled program is invalid: {e:#}")))
        })?;

        Ok((program, DebugInfo::new(std::mem::take(&mut self.spans))))
    }
}

/// The literal an index or a key is written as, with its span inside any
/// parentheses, or `None` and the span of the expression that computes it.
fn literal(node: N<'_>, source: &str) -> (Option<Literal>, Span<u32>) {
    let mut node = node;

    // Each parenthesis is looked into once, so this is bounded by the
    // expression.
    while node.value() == Syntax::Paren {
        match exprs(node).next() {
            Some(inner) => node = inner,
            None => break,
        }
    }

    let text = |n: N<'_>| source.get(n.range()).unwrap_or_default();

    let literal = match node.value() {
        Syntax::Integer => parse_int(text(node), false).map(|(n, _)| Literal::Int(n)),
        Syntax::String => unescape(text(node)).map(Literal::String),
        Syntax::Unary if operator(node) == Some(Syntax::Minus) => exprs(node)
            .next()
            .filter(|n| n.value() == Syntax::Integer)
            .and_then(|n| parse_int(text(n), true))
            .map(|(n, _)| Literal::Int(n)),
        _ => None,
    };

    (literal, node.span())
}

/// Whether `node` is an integer literal written in hexadecimal, under
/// a minus or parentheses or not.
fn hex_literal(node: N<'_>, source: &str) -> bool {
    let mut node = node;

    while node.value() == Syntax::Paren {
        match exprs(node).next() {
            Some(inner) => node = inner,
            None => return false,
        }
    }

    let hex = |n: N<'_>, negative: bool| {
        n.value() == Syntax::Integer
            && source
                .get(n.range())
                .and_then(|t| parse_int(t, negative))
                .is_some_and(|(_, hex)| hex)
    };

    match node.value() {
        Syntax::Integer => hex(node, false),
        Syntax::Unary if operator(node) == Some(Syntax::Minus) => {
            exprs(node).next().is_some_and(|n| hex(n, true))
        }
        _ => false,
    }
}

/// What a map's key is.
enum MapKey {
    Literal(KeyLit),
    /// In error, already reported.
    Broken,
    /// Other than a literal.
    Other,
}

/// A map key's value. Their order is the machine's: `Int`s by value,
/// `String`s by their bytes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum KeyLit {
    Int(i64),
    String(String),
}

impl KeyLit {
    fn is_int(&self) -> bool {
        matches!(self, Self::Int(_))
    }

    fn ty(&self) -> Type {
        match self {
            Self::Int(_) => Type::int(),
            Self::String(_) => Type::string(),
        }
    }
}

fn is_expr(kind: Syntax) -> bool {
    matches!(
        kind,
        Syntax::Integer
            | Syntax::String
            | Syntax::Bool
            | Syntax::Name
            | Syntax::Annotated
            | Syntax::Paren
            | Syntax::Unary
            | Syntax::Binary
            | Syntax::Call
            | Syntax::Method
            | Syntax::Field
            | Syntax::Index
            | Syntax::Unwrap
            | Syntax::List
            | Syntax::Map
            | Syntax::Error
    )
}

/// The expressions directly inside `node`.
fn exprs<'a>(node: N<'a>) -> impl DoubleEndedIterator<Item = N<'a>> {
    node.children().filter(|n| is_expr(n.value()))
}

/// The operator token of a unary or binary node.
fn operator(node: N<'_>) -> Option<Syntax> {
    node.children()
        .map(|n| n.value())
        .find(|kind| crate::syntax::is_operator(*kind))
}

/// A unary node's operand and operator, or a binary node's operands and
/// operator, found in one pass over its children.
fn operation(node: N<'_>) -> (Option<N<'_>>, Option<Syntax>, Option<N<'_>>) {
    let (mut first, mut op, mut second) = (None, None, None);

    for child in node.children() {
        let kind = child.value();

        if is_expr(kind) {
            if first.is_none() {
                first = Some(child);
            } else if second.is_none() {
                second = Some(child);
            }
        } else if op.is_none() && crate::syntax::is_operator(kind) {
            op = Some(kind);
        }
    }

    (first, op, second)
}

/// The name of a method or field: the `Name` after its `.`.
fn name_of(node: N<'_>) -> Option<N<'_>> {
    node.children()
        .skip_while(|n| n.value() != Syntax::Dot)
        .find(|n| n.value() == Syntax::Name)
}

/// The arguments of a call or method.
fn args_of(node: N<'_>) -> Vec<N<'_>> {
    args(node).collect()
}

/// The arguments of a call or method, without collecting them.
fn args(node: N<'_>) -> impl Iterator<Item = N<'_>> {
    node.children()
        .find(|n| n.value() == Syntax::Args)
        .into_iter()
        .flat_map(exprs)
}

fn push_args<'a>(work: &mut Vec<Work<'a>>, node: N<'a>) {
    work.extend(
        args_of(node)
            .into_iter()
            .rev()
            .map(|n| Work::Enter(n, Expect::Nothing)),
    );
}

/// Enter `args`, each expected to be what `expects` has at its index.
fn push_expected<'a>(work: &mut Vec<Work<'a>>, args: &[N<'a>], expects: &[Expect]) {
    for (n, arg) in args.iter().enumerate().rev() {
        let expect = expects.get(n).copied().unwrap_or(Expect::Nothing);
        work.push(Work::Enter(*arg, expect));
    }
}

fn count(n: usize) -> Result<u32, Diagnostic> {
    u32::try_from(n).map_err(|_| Diagnostic::new(Span::new(0, 0), ErrorKind::TooLarge))
}

fn internal(message: impl std::fmt::Display) -> Diagnostic {
    Diagnostic::new(Span::new(0, 0), ErrorKind::Internal(message.to_string()))
}

/// A declared name `name` may be a misspelling of: one equal but for
/// case, else the nearest within two edits, if it is unique.
fn suggest<'n>(name: &str, names: impl Iterator<Item = &'n String> + Clone) -> Option<String> {
    if let Some(same) = names.clone().find(|n| n.eq_ignore_ascii_case(name)) {
        return Some(same.clone());
    }

    let len = name.chars().count();
    let limit = (len / 3).clamp(1, 2);
    let mut best: Option<(usize, &String)> = None;
    let mut tied = false;

    for candidate in names {
        // The distance is at least the difference in length, so a name far
        // longer than every candidate costs nothing to rule out: the work
        // is bounded by the declared names, never by the input.
        if len.abs_diff(candidate.chars().count()) > limit {
            continue;
        }

        let d = distance(name, candidate);

        if d > limit || d >= name.len() || d >= candidate.len() {
            continue;
        }

        match best {
            Some((b, _)) if d > b => {}
            Some((b, _)) if d == b => tied = true,
            _ => {
                best = Some((d, candidate));
                tied = false;
            }
        }
    }

    best.filter(|_| !tied).map(|(_, n)| n.clone())
}

/// The Levenshtein distance between `a` and `b`.
fn distance(a: &str, b: &str) -> usize {
    let b = b.chars().collect::<Vec<_>>();
    let mut row = (0..=b.len()).collect::<Vec<_>>();

    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = i;
        let mut next = vec![i.saturating_add(1)];

        for (j, cb) in b.iter().enumerate() {
            let above = row.get(j.saturating_add(1)).copied().unwrap_or(usize::MAX);
            let left = next.last().copied().unwrap_or(usize::MAX);
            let cost = usize::from(ca != *cb);

            next.push(
                diagonal
                    .saturating_add(cost)
                    .min(above.saturating_add(1))
                    .min(left.saturating_add(1)),
            );
            diagonal = above;
        }

        row = next;
    }

    row.last().copied().unwrap_or(0)
}
