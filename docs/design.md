# evalite design

This document describes how evalite works, and the decisions behind it, for
review. Sections 1 to 9 describe `main` as of Globals 4 (e5e312bd, inserting
and removing entries). Section 10 is the globals store's plan: decided, and
built up to Globals 4.

Every card that changes the design updates this file in the same commit,
including each decision taken and the alternatives it was weighed against
(board rule, 2026-11-27). The crate docs (`crates/evalite/src/lib.rs`) are the
user-facing reference. This file covers the internals and the reasons for them.

Source files are named relative to `crates/evalite/src/`.

## Contents

1. [Goals and invariants](#1-goals-and-invariants)
2. [The language](#2-the-language)
3. [Pipeline](#3-pipeline)
4. [The type table](#4-the-type-table)
5. [Memory layout](#5-memory-layout)
6. [The machine](#6-the-machine)
7. [Slots and the store](#7-slots-and-the-store)
8. [Stored formats and verification](#8-stored-formats-and-verification)
9. [Structures, completions and references](#9-structures-completions-and-references)
10. [The globals store](#10-the-globals-store)

---

## 1. Goals and invariants

evalite runs small, strictly typed expressions written by untrusted users,
such as character-sheet formulas (`wits.min(dexterity) + athletics`).
A host declares the names and functions an expression may use, compiles it
once, stores the program, and runs it many times.

The invariants every change must keep:

- **Untrusted input.** Source text, stored program bytes, stored structure
  bytes, `Type::parse`/`Value::parse` input, and structure edits may all come
  from an attacker. A host's own `Environment` and `Value`s are trusted for
  validity, but their size is still bounded where cheap to do so.
- **Bounded on any input.** Every stage is bounded in time, memory and stack:
  - nothing recurses over input-sized structures (all walks use explicit
    stacks);
  - no stage does work that grows faster than its input;
  - costs that come from user text, such as name suggestions, are bounded by
    what the host declared.
- **No panics** in runtime code (`no_panics` policy). The workspace denies
  `unwrap_used`, `expect_used`, `panic`, `indexing_slicing`, `string_slice`
  and `arithmetic_side_effects` in clippy. Runtime code uses `get`,
  `checked_*` and `saturating_*` and returns errors.
- **Every mistake is an error, before running where possible.** Type errors,
  unknown names and syntax errors are compile errors. Overflow, division by
  zero, out-of-range indexes, missing map keys, unwrapping `None`, running out
  of fuel and host failures are run errors. Nothing converts implicitly.
- **Small and strictly typed.** Each expression has one type. There are no
  loops, no user-defined functions and no closures, so every run terminates
  within its code length times a constant, plus host calls.
- **Small public surface** (crate docs, "What is public"):
  - types are opaque, with no public fields and no public enums of internal
    variants;
  - values are built through constructors and read through try-accessors;
  - errors are inspected through `Display` and `labels()`.

## 2. The language

An expression is one line. The grammar (crate docs, "The language") is,
loosest first:

```text
expr     = or
or       = and ("||" and)*
and      = compare ("&&" compare)*
compare  = sum (("==" | "!=" | "<" | "<=" | ">" | ">=") sum)?
sum      = product (("+" | "-") product)*
product  = unary (("*" | "/" | "%") unary)*
unary    = ("-" | "!") unary | postfix
postfix  = primary ("." name args? | "[" expr "]" | "!")*
primary  = integer | string | "true" | "false" | name args?
         | name "::" name args
         | "(" expr ")" | "[" (expr ("," expr)*)? "]"
args     = "(" (expr ("," expr)*)? ")"
name     = [A-Za-z_][A-Za-z0-9_]*
integer  = [0-9]+ | ("0x" | "0X") [0-9A-Fa-f]+
string   = '"' ([^"\\] | '\"' | '\\')* '"'
```

Comparisons do not chain: `a < b < c` is an error.

**Types** (`types.rs`, `Type`/`Kind`):

| Type | Notes |
|---|---|
| `Int` | i64. `-12` is `-` applied to `12`, folded to a constant. Hex literals `0x1A` keep their spelling in structures. |
| `Bool` | `true`, `false`. |
| `String` | Literals with only `\"` and `\\` escapes. No string operators. Strings are used as arguments, map keys and record indexes. |
| `List<T>` | `[a, b]`: entries of one type. `[]` takes its type from context, like `None` (empty literals, below). |
| `Option<T>` | Comes from declared names and functions, `list.get(i)` and `map.get(k)`. It nests: `Option<Option<Int>>` is `None`, `Some(None)` or `Some(Some(1))`. |
| records | `{boxes: Int, "Brawl (bar)": Int}`, with fields sorted by name. Read with `.boxes`, or `["Brawl (bar)"]` for a field that isn't a valid name. Written in expressions as `{boxes: 7}`, below. |
| `Map<K, V>` | `K` is `Int` or `String`, which is checked at declaration (`DeclareError`) and in stored tables. Read with `m[k]` (a run error when missing) or `m.get(k)`. |

**Option literals:** `Some(e)` is an `Option<T>` of `e`'s `T`. `None` takes
its type from where it is written, the *expected type* (3.3), and is a compile
error without one (`` `None` needs a type from where it is used ``) or where
the expected type is not an option. `Some` and `None` are reserved in
expressions; declared names are lowercase, so no value or function can take
them (`some`, `none` stay legal names). Where an expected type comes from:

- a list's entries and a map's values: the list's or map's own expected type,
  else the first sibling found to have a type, before or after it
  (`[None, Some(1)]`, `{1: None, 2: Some(3)}`), also for a `None` inside
  `Some(...)` of a sibling (`[Some(None), Some(Some(1))]`), and also when
  the map's keys are in error (`{1: None, 1: Some(1)}` reports only the
  repeated key);
- `Some(...)` expected to be `Option<T>` expects `T` of its argument;
- a host function's parameter, when every overload taking that many
  arguments agrees on it (`f(None)`), a repeated parameter's type for each
  argument it is given for (`min(None, Some(1))`);
- a method's parameter, with `T` bound by its receiver
  (`opt.unwrap_or(None)` on an `Option<Option<Int>>`);
- the operands of `==`/`!=`, each the other's type (`bonus == None`,
  `Some(None) == Some(Some(1))`);
- parentheses pass it through, a sibling's wait too (`[(None), Some(1)]`);
- the whole expression, compiled with `compile_as(source, env, options, ty)`
  (or `Structure::compile_as`) as a value of `ty`: `None` against
  `Option<Int>`, `{boxes: None}` against `{boxes: Option<Int>}`, `[]`
  against `List<String>`. Its type must then be exactly `ty`, else
  `expected Option<Int>, found Int` at the expression (3.3).

Not covered (gaps, each a later card if wanted): a path call's arguments
(`Option::unwrap_or(x, None)`), a `None` inside a list, map or record that
is itself a sibling (`[[None], [Some(1)]]`, `[{a: None}, {a: Some(1)}]`, as
the inner literal is typed by its own parts and the slot's type comes only
after it; the reverse order checks), which would need a field or entry path
per pending literal where `Some(...)` needs only a depth, and an overloaded
host function whose overloads disagree on the parameter even when only one
overload fits the call (`h(None)` with `h(Option<Int>)` and `h(List<Int>)`
expects nothing, as overloads are told apart only after the arguments are
typed). An explicit annotation, `None::<T>`, reaches those.

**Annotated `None` (phase 4):** `None::<T>` is an `Option<T>` whatever its
context. `T` is written in the type grammar of `Type::parse` (`Int`,
`List<Int>`, `Map<String, Int>`, `{a: Int, "b c": Bool}`), read by the same
code: the parser hands the source after `<` to `literal::type_prefix` (the
`Cursor` of `Type::parse`, stopping after the type rather than requiring the
end), so the type is one `TypeToken` inside an `Annotated` node (`None`,
`::`, `<`, the type, `>`), nested at most `MAX_TYPE_DEPTH` levels as any
type is. The checker parses the token again and interns `Option<T>`. Where an
expected type also exists and differs, it is an error (`` this `None` is
Option<Int>, but an Option<Bool> is expected here ``) and the expression is
in error, so its consumer reports nothing more. A sibling slot with no type
yet takes `Option<T>` from it, so `[None, None::<Bool>]` checks. `::<` after
any other name is an error (`` only `None` takes a type in `::<..>` ``); a
type the cursor refuses is reported at its place in the expression, and the
tokens up to the `>` closing the annotation are skipped as one `Invalid`
token, with no other error (the end, or a closer of a group the annotation
is in, stops the skip; inside a group the skipped text opens, only its
closer counts, and any other closer stops the skip, so `(None::<{ ) + 3`
skips just the `{`; at most `max_depth` groups opened, past which an opener
stops it), which keeps recovery linear (`tests::recovery_is_linear`
has annotation inputs). Whitespace after the type or the skipped text is
outside the error node.
Highlighting classes names inside `::<..>` as types (a record field's name as
a member), with `<`/`>` as punctuation, and the playground's completion offers
the type names after `::<`, a `Map`'s `,` and a record field's `:`.

In a `Structure` it is a leaf node, `Repr::Annotated { ty }`, holding the
type as written (its `TypeToken`'s text, so the spelling round-trips; the
space around it inside `<..>` does not), rendered `None::<ty>`. A stored
one is re-read with `Type::parse` when decoded, so its length and depth are
bounded as any type text's and its rendered text always parses back (section
8). Not taken: the type as nested structure nodes, which would need a second
tree encoding for types and a new recursion surface in the decoder. A type
names no values, so references and rewrites pass the node through.

Not taken: the same turbofish on empty literals (`[]::<Int>`,
`{}::<String, Int>`). They are primaries, so `::<` there would be a postfix in
the operator position, a second path rather than this one, and `[]` takes
the element type where `None` takes the option's, so the type grammar would
differ (`T` and `K, V` rather than the whole type). Context covers them as it
does `None`; an annotation for them can follow the same token approach if a
case needs one.

**Empty literals (phase 3):** `[]` is a `List<T>` and `{}` a `Map<K, V>` of
the expected type, from the same places as `None` (`[[], [1]]`,
`{1: [], 2: [true]}`, `[{}, {1: 2}]`, `total([])`, `opt.unwrap_or([])`).
Without one each is a compile error (`` an empty list `[]` needs a type from
where it is used ``, ending "or give it at least one entry"); where the
expected type is of another kind, `` `[]` is a list, but an Int is expected
here ``. The same gaps as `None` apply: `[[[]], [[1]]]` does not check, since
the innermost `[]` is a sibling only of nothing. `[].len()` is an error: a
receiver has no expected type. A record with no fields is not given by `{}`
here; whether `{}` can mean one is left to the record literal card
(be43c072). Alternatives: keep `[]`/`{}` errors and require an entry
(the old rule, which leaves no way to write an empty default); a distinct
spelling per kind (`List::new()`), which still needs the type from context
or an annotation.

**Operators:**

- `+ - * / %` take `Int`s.
- `< <= > >=` take `Int`s and give `Bool`.
- `== !=` take two values of one *comparable* type: `Int`, `Bool`, or an
  option of a comparable type, however nested (`bonus == None`,
  `Some(Some(true)) != Some(None)`). Two options are equal when both are
  absent at the same layer, or both present with equal values. Strings,
  lists, records and maps are not comparable. Two options of one type that is
  not comparable get no "unwrap first" hint, since unwrapping would not
  help.
- `&& ||` take `Bool`s and short-circuit.
- Unary `-` takes an `Int` and `!` a `Bool`.
- Postfix `x!` unwraps an option, and fails the run when it is absent.

**Methods** come from one table in `methods.rs` (`METHODS`), with signatures
written once as `sig::Shape` with one type variable `T`:

| On | Methods |
|---|---|
| `Int` | `abs()`, `min(Int)`, `max(Int)`, `clamp(Int, Int)` |
| `Option<T>` | `unwrap_or(T) -> T`, `is_some()`, `is_none()` |
| `List<T>` | `get(Int) -> Option<T>`, `len()` |
| `Map<Int, T>`, `Map<String, T>` | `get(K) -> Option<T>`, `len()` (listed once per key type, since `T` is the value type) |

**Path functions:**

- `Int::min(Int, ...)` and `Int::max(Int, ...)` take one or more arguments
  (`FUNCTIONS`).
- Every method is also a path function taking the receiver first, such as
  `Option::unwrap_or(x, 0)` and `Map::get(m, k)`. `Associated::for_receiver`
  picks the per-key-type map method.

**Host functions:**

- Declared with `Environment::function(name, params, ret)`.
- A name may have several overloads, and a call takes the first whose
  parameter types equal the argument types exactly.
- Redeclaring the same parameters replaces the return type.
- `Environment::function_repeated(name, params, repeated, min, ret)`
  declares one whose last parameter repeats: `params`, then `repeated` at
  least `min` times (`min(Int...)` with 1, `concat(String...)` with 0).
  The host gets every argument in one `Vec`, as for fixed ones. A separate
  method rather than a builder or a parameter enum, so `function` keeps its
  shape and the five arguments read in call order.
- No two overloads of a name may take the same argument types, but for the
  same declaration again (which replaces the return type): one a call
  could match as well as an earlier one is `DeclareKind::Overlaps`, in
  either order of declaration (`min(Int, Int)` and `min(Int...)`). Fixed
  overloads only ever overlap when equal, so first-match order still
  decides nothing among them that it didn't before. Two repeated
  overloads overlap when they repeat the same type, or when the one of
  more fixed parameters has minimum 0 and its fixed parameters can be the
  other's repeated ones: a call stopping at them takes both
  (`f(Int...)` and `f(Bool...)` both take `f()`, `g(Int...)` and
  `g(Int, Bool...)` both take `g(1)`). A fixed overload overlaps a
  repeated one the same way, by stopping at its own parameters, so
  `h(String)` beside `h(String, Int...)` of minimum 1 is fine. The check
  costs the parameters of each overload of the name.
- `min` is at most `MAX_REPEATED_MIN` (32768, half of `DEFAULT_MAX_LEN`:
  the most arguments a call of the default length can have, each but the
  last followed by a comma); past it is `DeclareKind::MinTooLarge`, so no
  host declaration asks for an unbounded count.
- Signatures render the repeated one as `Int...` (`min(Int...) -> Int`),
  without the minimum, which errors give: `` `min` takes one or more Int,
  found 0 ``, and in an overload list `(Bool) or (Int) then two or more
  Int`; a minimum of 0 reads `any number of Int`.
- A program records each distinct (name, argument types) it calls, so a
  repeated overload called with 2 and with 3 arguments is two host
  functions of the program (`Program::functions`); the stored format is
  unchanged. The entries are bounded by the calls, each by its arguments.
- Completion offers a call with a hole for each argument it takes at the
  fewest, one for a repeated parameter of minimum 0 (`min(_)`,
  `concat(_)`), and at most eight for the repeated parameter however
  large its minimum, so a completion stays small (a call short of the
  minimum is the usual arity error once filled), and each argument past the fixed ones wants the repeated
  type.

**Values:**

- Declared with `Environment::value(name, ty)`, each once: redeclaring a
  name is `DeclareKind::Redeclared`, since its slot never moves (section 7).

**Names:**

- Value and function names are lowercase (`is_value_name`): a lowercase
  letter or `_`, then lowercase letters, digits and `_`.
- The lexer accepts any ASCII name, so `Strength` lexes, but no environment
  can declare it.
- Field names may be any string. Fields that aren't ASCII identifiers are
  written `["..."]`.

**Types and values as text** (`literal.rs`):

- `Type::parse` and `Value::parse` read what `Display` prints, iteratively,
  refusing input over `DEFAULT_MAX_LEN` and types over `MAX_TYPE_DEPTH`. A
  type literal cannot reach `MAX_TYPE_NODES`: each node takes two bytes.
- `Value::parse` follows the type, so its nesting is bounded by the type's.
- Map values are written `{1: "a"}`. `Value::parse` refuses a duplicate key.
  `Value::map` sorts its entries and keeps the last of a repeated key.
- `Value::parse` reads `Int`s in decimal only: `0x1A` is refused there.
- Options print and parse as `None` and `Some(..)`, the spelling of the
  expression syntax; lowercase `none` / `some(..)` is refused (a breaking
  change in 0.3). Alternatives rejected: keep lowercase (two spellings for one
  value), accept both (two texts for one value).
- evalite-sockel's `VariablesEditor` (and so the playground) does not use
  `Value::parse`: a variable's value is an expression, compiled with
  `compile_as` against an empty environment and the declared type, then run
  once (7e8fbd2e, user's choice) on a machine whose limits follow the parse
  `max_len`: a word of memory and four steps per source byte over the
  defaults, so any value the parser accepts runs, and nothing unbounded does. So it is highlighted, its errors are
  underlined in place, it completes `Some(_)`, `None` and record fields from
  the declared type, and it may compute (`[1, 2 * 3]`). No row reads another,
  so rows have no order and no cycles. `ExpressionEditor` takes the type as
  its `expected` prop, and `check: false` while the type does not parse, so
  only the type's error shows. Alternative kept for hosts: `Value::parse`,
  which reads the same literal text without a compiler.

**Map literals** (f3b53baf, landed; decided by the user):

- Syntax is `{k: v, ...}`.
- Keys are literals only: an integer (decimal or hex, optionally negated) or a
  string. All keys are the same kind, which gives `Map<Int, V>` or
  `Map<String, V>`.
- A duplicate key is a compile error that points at both keys. `0x10` and
  `16` count as duplicates.
- All values have one type. `{}` is an empty map typed from context (empty
  literals, section 2).
- Braces nest against `max_depth`.
- The literal compiles to the map layout of section 5. The checker sorts the
  keys once (O(n log n), finding repeats in the same pass) into a constant
  `List<K>`, and `Instr::Map { keys, map }` pops one value per key. The
  verifier checks that the keys constant is a non-empty, strictly ascending
  `List<K>`, so no verified program can build an unsorted map.
- **Values are evaluated in key order, not source order.** This is observable
  only through which run error or host call comes first. The alternative,
  checking key order at run time, would let a tampered but verified program
  fault. Map literals took the stored program `FORMAT` to 5 (now 6, section 8).
- An all-constant map literal is not folded into one constant (lists are);
  it is built at run time.
- Structures get a map node (with a structure `FORMAT` bump), and completion
  offers `{_: _}`.

**Record literals** (be43c072; the user answered that bare-name keys make a
record):

- `{boxes: 7, count: [1]}`, whose keys are names, is a record
  `{boxes: Int, count: List<Int>}`, fields sorted by name. Integer or string
  keys (`{"a": 1}`, `{1: x}`) still make a map. The first key decides: a
  name makes a record, anything else a map, and a key of the other kind is
  an error (`RecordKeyMixed`). So `{"a": 1}` is a map, never a record, and a
  field that isn't a name cannot be written (an accepted gap: such a record
  comes only from the environment). A key is a name only as written: the
  key `wits` is the field `wits`, not the value of the global `wits`, which
  no map key could be either (keys are literals).
- A field given twice is an error pointing at both (`RepeatedField`).
- With an expected record type (3.3), each field's value expects that
  record's field of its name, so `{a: None}` types where a record is
  expected (`[specialties, {brawl: None, athletics: 1}]`). The literal's
  field names are then checked against it: each extra field is reported at
  its key (`ExtraField`), the missing ones once at the literal
  (`MissingFields`), and the literal gets the error type, so the context does
  not report it again. A field's value of the wrong type is still reported by
  the context (as an argument, list entry, ...), as before.
- The checker sorts the fields once (O(n log n), a stable sort that finds
  repeats in one pass), enters the values in name order and emits
  `Instr::Record(ty)`, which pops them, the first deepest, into a new heap
  block. **Values are evaluated in name order**, as a map's are in key order.
  The verifier checks the type is a record of at least one field and pops one
  value of each field's type. Record literals took the stored program
  `FORMAT` to 11.
- Structures need no new node: a record literal is a map node whose keys are
  `Name` nodes, and its text compiles as above. A structure's hole `_` in a
  key's place is a hole there, while in text `{_: 1}` is a record of the
  field `_`.
- Completion: a record literal's value hole wants the field of the record its
  place takes (`Up::RecordField`), not a sibling's type; a key hole in it is
  offered no map key literals. A key hole whose literal's place takes a record
  is offered the record's fields not yet written, sorted by name, as
  `CompletionKind::Key` (the cost is the record's size).
- Highlighting: a name before a single `:` is a `Member`, as a field.

## 3. Pipeline

```text
source text ──lexer──> tokens ──parser──> syntree Tree (with Error nodes)
     │                                           │
     │                     Environment ──> checker/compiler (check.rs)
     │                                           │  one iterative walk
     │                                           ▼
     │                              Program parts ──> Program::verify ──> Program
     │                                                       ▲              │
Structure ──render (to_text)──> source text                  │        Machine::load
                                     stored bytes ──decode───┘              │ ◀── Globals
                                                                           Run  (set once)
                                                                            │
                                                                     run / run_with
                                                                            ▼
                                                                    Outcome | RunError
```

A `Structure` compiles by rendering its text and compiling that text, so the
two have one checker and identical errors (section 9).

### 3.1 Lexer (`lexer.rs`)

- A cursor over `&str` that gives one token at a time, whitespace included.
- Rejected text, such as an unknown character, a lone `=`/`&`/`|`, a bad
  escape, an unterminated string or `0x` without digits, becomes a `Rejected`
  token plus a diagnostic. The lexer skips past it (a whole string literal
  when one starts there), so lexing always makes progress.
- `parse_int` checks the range: an integer past `i64` is a compile error at
  the literal.
- Bounds: linear in the input, with no allocation per token.

### 3.2 Parser (`parser.rs`)

- Builds a lossless `syntree` tree (`Syntax` kinds in `syntax.rs`). Every byte
  is covered, whitespace included, and nodes never end in whitespace.
- The flavor `Flavor` is compact: `u32` pointers and widths, and no token
  index (`EmptyVec`), since evalite never queries one. Storage is syntree's
  default `Vec`. `Builder` node/token capacities, its checkpoints
  (`reserve_checkpoints`, a quarter of the length, at least 16) and the
  parser's `frames`/`groups` stacks are pre-reserved from
  `source.len().min(DEFAULT_MAX_LEN)`, and single-token literals and plain/dot
  names use `open`/`close` directly instead of `checkpoint`/`close_at`.
- It is not recursive. It is a two-state loop (`Operand`/`Operator`) with
  three explicit stacks:
  - `frames`: pending prefix operators, binary operators and groups;
  - `groups`: open `(`, `[`, args and index;
  - binding powers: `OR` < `AND` < `COMPARE` < `SUM` < `PRODUCT`.
- Error recovery:
  - every syntax error is reported and wrapped in an `Error` node, which the
    checker treats as any type and never reports again;
  - `skip` consumes tokens up to a `,` of the innermost group, a closer, a
    binary operator or the end;
  - a mismatched closer closes the groups inside the one it matches, and each
    of those is reported once;
  - each token is consumed once, so recovery is linear.
- Bounds:
  - input longer than `u32::MAX` is refused (`TooLong`);
  - input longer than `Options::max_len` (`DEFAULT_MAX_LEN` = 64 KiB) is
    refused before lexing;
  - nesting: each prefix operator, parenthesis, list, argument list and index
    is a level, up to `Options::max_depth` (`DEFAULT_MAX_DEPTH` = 32). Past
    it, the construct is reported once (`TooDeep`) and its contents are
    skipped as an `Error` node without nesting further;
  - binary chains don't nest: `1+1+…+1` is flat in the frames.
- Diagnostics are collected by `Reporter` (`error.rs`), which keeps the
  `MAX_DIAGNOSTICS` (100) earliest in the source plus one "and N more" entry.
  Once full, each new report costs a constant 100-entry scan.

### 3.3 Checker and compiler (`check.rs`)

- One iterative walk over the tree, using a `Work` stack of
  enter-node/after-children items. It types every node and emits code in the
  same pass. Values on the compiler's stack carry their `TypeId` and span.
- An **error type** (`TypeId(u32::MAX)`, never in the table) is given to
  anything in error. Every rule passes it through silently, so each mistake is
  reported exactly once (`rank + true + bonus` reports only `rank + true`).
- Names:
  - an unknown name or function gets a suggestion from `suggest`: a
    case-insensitive match, or the unique nearest within two edits;
  - candidates whose length differs by more than the limit are skipped before
    any Levenshtein work, so the cost is bounded by the declared names, not by
    the input.
- Globals:
  - a name is looked up in the environment (`Environment::slot`), which
    gives its slot and declared type;
  - its type is interned the first time the program uses it (cached by slot
    in `global_types`), and the program records it once as a `Global`
    (name, type, slot) in first-use order;
  - `Instr::Global { at }` takes the environment's slot, so a name has the
    same offset in every program compiled from one environment (section 7).
- Host calls are deduplicated by (name, argument types) into the program's
  `functions` table.
- Constants:
  - strings are interned once per program;
  - a list whose entries are all literals (ints, bools, strings, constant
    lists, and negated ints, which are folded) becomes a `Constant::List`;
  - other lists emit `Instr::List { len, entry }`.
- `&&`/`||` emit `And(skip)`/`Or(skip)` with a forward skip that is patched
  after the right operand.
- Expected types (2, option literals):
  - types are still found bottom-up; the expected type is only passed down,
    as `Work::Enter(node, Expect)`, where `Expect` is nothing, a `TypeId`,
    or a *sibling slot*. Only `None`, `[]` and `{}` need it; every other expression is
    still checked against its context where the context takes it, so a
    mismatch reads as before;
  - a record literal's field values expect the expected record's field of
    their name, found by binary search in the interned record;
  - a sibling slot (`Compiler::siblings`) is one group: a list's entries, a
    map's values (in key order, as they are compiled), the operands of `==`.
    `Work::Settle` after each sibling gives the slot the first non-error
    type; an entry entered later reads it in O(1);
  - a `None`, `[]` or `{}` entered before its slot has a type is *pending*:
    it emits `Instr::None` or `Instr::Empty` of a placeholder type
    (`TypeId(u32::MAX - 1)`, like the error type never in the table) and
    records (`Blank` kind, instruction, stack value) in the slot. When the
    slot gets its type each pending literal is patched once, or reported if
    the type is not of its kind (an option, a list, a map); `Work::Finish`
    after the last sibling reports what is still pending. No code before a
    pending literal is truncated (constant folding stops at `None`, `Empty`
    and `Some`), so the index stays valid;
  - a sibling slot's `Expect` carries a *depth*: `Some(...)` in a slot with
    no type yet enters its argument one layer deeper, and parentheses pass
    it on unchanged. A pending literal records its depth and span
    (`Pending`); each `Some` around it emits `Instr::Some` of the
    placeholder and leaves the placeholder on the stack, so the literal and
    its `Some`s are `depth + 1` consecutive instructions. When the slot gets
    its type `T`, it is peeled `depth` option layers once, each `Some`
    patched to its layer and the literal to the innermost, or the literal
    reported (no type if a layer is not an option, as in the other order);
  - the root: `run` takes the expected result type of `compile_as`, interns
    it once (an error if it nests too deep or is too large) and enters the
    root with `Expect::Type` of it. After the walk the one value left must
    have that `TypeId` (types are hash-consed, so the id is the type), else
    `ResultType` (`expected T, found U`) at the root's span; a value in
    error is not reported again, so `None` against `Int` reads only as the
    `None` error. `compile`, `compile_with` and `compile_debug` pass none.
    The API is a separate function, not an `Options` field: `Options` is
    `Copy` and `const` and says how to parse, which a `Type` would break;
    the program's `result_type` is already stored, so nothing changes there;
  - every expected type is a `TypeId` handle, copied, never a cloned `Type`.
    A host function's parameter and result types are interned on first use
    and found again by where the environment holds them
    (`Compiler::declared`), as interning walks the whole type. A method's
    resolved parameters and result are added to the table from their
    `Shape` and the bound `T`'s `TypeId` (`Compiler::resolve_shape`). So the
    walk stays linear (`check_tests::option_literals_are_linear`, which
    covers `[]` and `{}` too);
  - calls are matched on `TypeId`s too, never a built `Type`: `Shape::bind`,
    `Signature::call` and the method table are generic over `sig::View`, a
    type's outer node and what it holds, which both `&Type` (completions)
    and `sig::Id`, a `TypeId` in its table (the checker), give. `T` binds to
    an `Id`, compared in constant time as the table holds each type once.
    A mismatch comes back as `Unfit`, the parameter's `Shape` and the bound
    `T`, described only for a kept diagnostic, and `Callee::Method`'s
    receiver is built only then, so a method, path or host function call
    costs the same however large its receiver or arguments
    (`tests::calling_on_large_types_is_bounded`). Only the outer shape and
    `T` matter, so no per-`TypeId` cache of built types is needed;
  - diagnostics are the one place a `TypeId` becomes an owned `Type` (a
    tree, up to `MAX_TYPE_NODES` nodes). `Compiler::shown` builds it only
    when `Reporter::keeps` says the diagnostic will be kept, else it puts
    `Int` in its place, as a dropped diagnostic is never shown; `fields_fit`
    builds the expected record once for all its diagnostics. As errors are
    found close to source order, only about `MAX_DIAGNOSTICS` builds are
    made whatever the number of errors; one found earlier in the source
    than a kept one replaces it and costs a build
    (`tests::reporting_large_types_is_bounded`). Not taken: an
    `Arc<Type>` per `TypeId`, which needs `Type`'s public, owned
    `ErrorKind` fields to change, and still costs one build per type;
  - alternatives: unification with type variables (a fresh variable per
    `None`, solved at the end) handles every nesting, but needs a
    substitution table, an occurs check and a second pass to emit typed code,
    for a language whose only unknowns are `None` and, later, `[]`/`{}`.
    Explicit-only annotations (`None::<Int>` everywhere) are simpler still,
    but noisy for the common case where the context is plain; `None::<T>`
    is there for the cases context does not reach.
- `finish` hands the parts to `Program::verify`. The compiler never states the
  program's memory: the verifier computes it, so compiled and stored programs
  are checked the same way.
- References (section 9.3): when asked, the same walk records every reference
  through a `Recorder`. There is no second checker.
- Bounds:
  - linear in the tree;
  - types are interned (section 4);
  - a type nesting past `MAX_TYPE_DEPTH` is a compile error (`TypeTooDeep`),
    and past `MAX_TYPE_NODES` written out `TypeTooLarge`;
  - counts past `u32` are `TooLarge`.

### 3.4 Program (`program.rs`)

A `Program` holds:

- `types`: its own `Types` table;
- `constants`;
- `globals`: a (name, type, slot) list in first-use order;
- `functions`: (name, params, ret);
- `code`: a `Vec<Instr>`;
- `ops`: the code as it runs, made from `code` the first time it runs, never
  stored (section 6.2);
- `result`: the result type;
- `memory`: `Memory { stack, heap, constants, globals }` in words;
- `layout`: the environment's fingerprint (section 7).

It also keeps `global_types` (the globals' types as `Type`s, built the
first time `Program::globals()` lists them, in a `OnceLock`, not when the
program is made: building them was a fifth of `compile` and half of
`from_bytes` on a sheet) and `constant_at`.

It carries no source text. `DebugInfo` (a span per instruction) is optional,
from `compile_debug`, and stored separately; the other compiles record no
spans.

A `Session` keeps the buffers no program takes between compiles: the
parser's frame and group stacks, and the compiler's work list, value stack,
jumps, sibling slots and name maps. The tree's storage is syntree's and is
not reused.

### 3.5 Verifier (`Program::verify`)

The verifier runs the code once over types instead of values (`Model`: a
stack of `TypeId`s and a running word count). The model is a persistent
stack whose equal stacks share one id, hash-consed by (stack below, type on
top), so a jump records the stack it lands with, and the target compares
it, in constant time however deep the stack is. It checks:

- every constant is well typed, and a constant list's `Scalar::Const` entries
  refer only to earlier constants;
- globals: valid, unique names and known types, and slots that fit in
  `u32` words and share no word (sorted by slot, each must start at or
  after the previous one's end, `GlobalsOverlap`). `Instr::Global` must
  name a recorded (slot, type);
- host functions: valid names, a unique (name, params), known types;
- each instruction's operands match its type operands (`Field` at an existing
  offset with that type, `Index`/`Get` on that list type, `MapIndex`/`MapGet`
  on that map type, and so on);
- `==`/`!=` take only `Int`/`Int` or `Bool`/`Bool`, and `OptionEq`/
  `OptionNe` two options of their type, which must be comparable;
- jumps only go forward and within the code, both landing paths agree on the
  stack, and no jump lands in nothing;
- exactly one value of the result type is left.

It computes the stack's peak in words, and heap as the sum of the words of
lists built. Because every word's kind is proven here, the machine never
inspects what a word is.

It also bounds the globals' and host functions' types written out: the sum
over every global, parameter and return type, and everything they reach,
are each at most `MAX_GLOBAL_TYPE_NODES` (2^21), since `Program::globals()`
and `Program::functions()` hand out built `Type`s. The compiler counts the
same totals as it adds each global and host function (`Held`, each type id
marked once), and reports the first to cross as `ErrorKind::TypesTooLarge`,
so a compiled program never fails this check in `Program::verify`. `functions()` builds
them in one `to_types` pass, so it walks the table once, not once per type.

### 3.6 Machine (`vm.rs`)

Section 6.

### 3.7 Where the limits are

| Limit | Value | Where | Bounds |
|---|---|---|---|
| `Options::max_len` | 64 KiB default | parser | source bytes, before lexing |
| `u32` source | 4 GiB | parser | spans fit `u32` |
| `Options::max_depth` | 32 default | parser | nesting of prefix ops and groups |
| `MAX_DIAGNOSTICS` | 100 | `Reporter` | diagnostics kept |
| `MAX_TYPE_DEPTH` | 64 | `Environment`, `Types`, literals, stored tables | type nesting |
| `MAX_TYPE_NODES` (public) | 65 536 | `Environment`, `Types::add`, stored tables | one type's nodes with shared parts written out; a declared type over it is `DeclareKind::TypeTooLarge`, a value's is `ErrorKind::TypeTooLarge` |
| `MAX_GLOBAL_TYPE_NODES` | 2^21 | compiler, verifier | a program's globals' and host functions' types written out, together; the compiler reports `ErrorKind::TypesTooLarge` at the global or call that crosses it, the verifier refuses stored bytes |
| `Limits::memory` | 1024 words default | `Machine` | stack + heap + constants + returned parts |
| `Globals::with_limit` | 2^20 words default (`DEFAULT_GLOBALS`) | `Globals` | the parts of the store's values, freed blocks included; the slots are not counted |
| store + machine | 2^32 words | `Machine::load` | one address space, so every address fits a reference (`PastAddressSpace`) |
| `Limits::fuel` | 1000 default | `Run` | steps per run |
| `MAX_STEPS` | 4096 | completions | type walks per value when searching paths |
| `MAX_KEY_SHOWN` | 64 chars | messages | a string key quoted in an error |
| `MAX_QUOTED` | 32 chars | literals | input quoted in an error |
| `Word::reference` | 32 + 32 bits | machine | addresses and lengths fit `u32`; `measure` refuses a set or returned string, list or map longer than `u32::MAX` (`TooLong`) before anything is written or freed |

## 4. The type table

`Types` (`types.rs`) is a per-program, append-only table of `TypeNode`s:
`Int`, `Bool`, `String`, `List(id)`, `Option(id)`, `Record(Vec<FieldNode>)`
(sorted by name, each name once) and `Map { key, value }`. `Map` is appended
last, which keeps the stored encoding of the older variants.

- **Parts come first.** A node only refers to earlier ids, so the table is
  never recursive data, and every walk over it is a forward or backward scan.
- **Interning.** Each distinct node is in the table once, so type equality is
  `TypeId` equality. That is how the checker and verifier compare types.
  - The leaves are found without hashing (`leaves`).
  - Other nodes are found through `heads: HashMap<u64, TypeId>` keyed by the
    node's hash, with collisions chained through `next`. `Passthrough` makes
    the map use the precomputed hash as is.
  - `intern(&Type)` builds a `Type` tree bottom-up with an explicit work list.
    It finds an existing record without cloning field names.
  - `Environment` pre-interns each declared slot's type into its own `Types`
    table (`Slot::ty_id`), and `Compiler` copies only the reachable subgraph of
    used globals via `Types::copy_from`, caching `env -> program` ids across
    globals in one compile.
- **Hashing.** Keys an untrusted writer chooses freely, names above all,
  are hashed with keyed SipHash (`RandomState`) or sorted; only integer keys
  use the fast hasher.
  - `FxHasher` (rotate, xor, multiply by `0x517cc1b727220a95`), exposed as
    `FxBuildHasher` seeded from the table's random seed, serves ids, slots
    and tags: list, option and map nodes in `heads`, the verifier's
    `Model::ids` and `sorted`, and the compiler's
    `global_types` and `declared` (keyed by slot and by the address of an
    environment's `Type`; a `Session` keeps them, with the seed of the
    compile that first allocated them). It hashes a byte string's length first
    and packs its tail zero-padded, so leading NULs count.
  - It is not safe for chosen strings, whatever the seed: the multiplier is
    `1 mod 4`, so words differing only in bit 62 give states differing only
    in the top two bits, which the rotate brings to bits 3 and 4 of the next
    round, where the next word can cancel them (in a name, `'0'`→`'p'` at
    byte `8j+7` with `'a'`→`'i'` or `'y'` at byte `8j+8`). So records in
    `heads` are hashed, names and field ids together, with SipHash keyed per
    table, and the compiler's `strings` and `function_ids` use std's
    `RandomState`. The verifier finds a repeated global name or function
    signature by sorting them (`first_repeat`), O(n log n) comparisons
    however they are chosen and no hashing for the few a program has, and
    looks a `Global`'s slot up by binary search in the globals sorted by
    slot, which the overlap check sorts anyway.
  - The seed and keys make hashes differ between tables and processes. They
    are never stored and never used for identity outside one table. The
    layout fingerprint (section 7) is a separate, fixed FNV-1a hash.
- **Per-node facts**, computed once when a node is added and kept beside
  it in one `Entry` (one `Vec` for the table, not one per fact):
  - `depth`: nesting, refused past `MAX_TYPE_DEPTH`;
  - `size`: nodes with shared parts written out, saturating, refused past
    `MAX_TYPE_NODES`;
  - `width`: the words a value of the type takes where it is held
    (section 5);
  - `offsets`: each record field's word offset, in name order, so
    `field_at` (the verifier's `Field` check) and `field_named` (the
    compiler's field access) are binary searches, not scans of the fields,
    then the words the fields take together (`record_len`), so a walk
    checks a record's size in O(1) however wide it is.
- **Back to `Type`.** `to_type`/`to_types` build `Type` trees from the leaves
  up over the ids reached (`reach`), each reached id once. `reached_size`
  gives what such a build holds, which the verifier bounds for globals.
  `matches` compares an id against a `Type` without building either.
- **Stored tables** (`from_stored`):
  - every part comes before what holds it;
  - records are sorted with unique names;
  - map keys are `Int` or `String`;
  - nothing is too large or too deep;
  - no node repeats (each must be added at its own index).

## 5. Memory layout

Memory is a flat array of 64-bit `Word`s. `word.rs` is the only code that
knows the bit layout.

| Kind | Words where held | Encoding |
|---|---|---|
| `Int` | 1 | two's complement i64 |
| `Bool` | 1 | 0 or 1 (anything else is a fault when read as a Bool) |
| `String` | 1 | reference: (start, byte length); bytes packed 8 per word, little-endian |
| `List<T>` | 1 | reference: (start, entries); entries `width(T)` words each, contiguous |
| record | 1 | reference: (start, words); fields at fixed offsets in name order |
| `Map<K, V>` | 1 | reference: (start, entries); entries `1 + width(V)` words, sorted by key |
| `Option<T>`, `T` with a niche | 1 | `T`'s word, or `Word::NONE` (all ones) when absent |
| `Option<T>`, `T` without a niche | 1 + `width(T)` | tag word (0/1), then `T`'s words, zero when absent |

**References.** A reference packs the address in the low 32 bits and the
length in the high 32 bits. The one pair that would equal `Word::NONE`
(`u32::MAX` parts at `u32::MAX`) is refused, so no reference is all ones.

**Niches.** `Bool`, `String`, `List`, record and `Map` values are never
`Word::NONE`, so their options take one word. `Int` uses every bit pattern,
and an option's absence is itself a value of the outer option, so
`Option<Int>` and `Option<Option<_>>` are tagged:

```text
Option<Int>            [tag][int]                 2 words
Option<Option<Int>>    [tag][tag][int]            3 words
Option<Option<Bool>>   [tag][bool-or-NONE]        2 words
Option<List<Int>>      [ref-or-NONE]              1 word
```

**Records** are not inline: a record is one reference word to its fields'
block. So every value is one word where held, except tagged options.
`field_offsets` gives each field's offset in name order:

```text
{a: Int, b: Option<Int>, c: List<Int>}
  ref ──> [a][b.tag][b.int][c ref] ──> [c0][c1]...
           0   1      2      3
```

**Maps** are sorted entry blocks. `Int` keys sort by value and `String` keys
by their bytes (`key_order`, which matches `Value::map`'s sort). A lookup is a
binary search over the entries (`find_key`), comparing strings word by word:

```text
Map<Int, Option<Int>>   ref(start, 3) ──> [k0][tag][v][k1][tag][v][k2][tag][v]
                                           stride = 1 + width(V) = 3
```

**In a store** a list or a map that has entries also has a capacity: its
block starts with a header word (`memory::HEADER`, an `Int`, the entries it
has room for) and the reference points past it, at the entries, so a run
sees exactly the layout above and never reads the header (section 7). An
empty one has no block and no header. A run's own lists and maps have none.

```text
List<Int> in a store    ref(start, 2) ──────┐
                                    [cap=4][e0][e1][ spare ][ spare ]
                                            ^start
```

Setting a value refuses unsorted entries (`Fault::MapUnsorted`), and so
does a host function's result. `Value::map` always sorts, so a host can't
produce them through the public API.

**Shared value code** (`memory.rs`). Checking a `Value` against a type
(`measure`, with a path-naming rerun on a mismatch), writing it (`write`),
reading it back (`read`), the sizes of the blocks a value's parts take
(`measure_parts`, which checks it too) and the blocks a held value's parts are in (`blocks`) are free
functions over a `Words`/`WordsMut` trait: a word getter, the end of
memory, a setter and an allocator, plus `alloc_entries` for a list's or a
map's entries, which a store overrides to write the capacity header (the
default, a run's memory, allocates the entries alone). `measure_parts` and
`blocks` are only used by the store, so they count the header in a list's or map's
block. A run's memory and a `Globals` store
both implement it, so values have one layout and one checker wherever they
are held. Every walk uses an explicit work list.

## 6. The machine

### 6.1 Memory regions

A `Machine` reserves `Limits::memory` words (`words: Box<[Word]>`) on its
first load that passes the checks below, keeping them for later loads, and
runs one program at a time over a `Globals` store (section 7). `Machine::new`
takes no memory, so a machine refused for its size (a `u32::MAX`-word one
over any store is `PastAddressSpace`) never makes the allocation.
`Machine::load(&program, &globals)`:

1. refuses a program the store does not accept (`OtherLayout`, naming the
   first global it does not hold, section 7);
2. refuses one whose `memory().total()` exceeds the machine
   (`TooMuchMemory`);
3. refuses a store and machine whose words together are past 2^32
   (`PastAddressSpace`), so every address fits a reference;
4. reserves the machine's words if it has not yet, copies the constants
   in, and gives a `Run`.

A run addresses **one space** (decision A, section 10.5): the store's words
from 0, then the machine's. Reads dispatch on the address (`Words::word`:
below `base` the store, else the machine); writes go only to the machine
(`WordsMut::set_word` refuses an address below `base`, and `copy`, the one
bulk move, refuses a destination there with `Fault::WriteToStore`). A
range that straddles the boundary is refused. The word layout is
unchanged, so references into the store and into scratch look alike:

```text
0         store_len = base       len ──>              limit       stack_base      end
| slots | store parts | built lists, host results | constants | stack ──> |
  the store, read-only  ^ grows up (alloc), up to     copied at   stack_cap words,
                          limit minus the heap still  load        sp deep
                          reserved
```

- `Instr::Global { at, ty }` reads the store's slot words at `at`, after
  checking the slot's set flag (section 7). The program's values are never
  copied: loading costs the constants, however large the values are.
- The **heap reservation** (`heap`) is the verifier's count of list words the
  code may build. Returned values may use only `limit - len - heap`
  (`left()`), so the program's own lists always fit.
- `Outcome::memory` is the peak of `len - base`, plus the peak of `sp`, plus
  the constants: the machine's words only.
- A read that may be in either memory pays one comparison for the
  dispatch. Pushes and pops skip it, as the stack is always the machine's,
  and so does a one-word `Instr::Global`, always the store's. The stack is
  the last `stack_cap` of the machine's words (`stack_at` into them,
  checked at load), so a push past its top is past them: `push` and `pop`
  index `words` at `stack_at + sp` with one bounds check, which is also the
  depth check (`stage/long` 2.91 → 2.65 µs). Benchmarks
  against bind-per-run: `sheet/evaluate` 36.1 → 11.7 µs, a characterize
  sheet of 400 formulas over a 10 000-entry map 99 ms → 31 µs, and the
  370-read `stage/long` unchanged (`benches/README.md`).

### 6.2 Instructions

The `Instr` enum in `program.rs`:

| Instr | Effect |
|---|---|
| `Int(i64)`, `Bool(bool)` | push a literal |
| `Const(c)` | push a reference to constant `c` |
| `Global { at, ty }` | push the `width(ty)` words of the store's slot at word `at`; an unset slot is a run error |
| `Neg`, `Not`, `Abs` | unary on the top word |
| `Add` `Sub` `Mul` `Div` `Rem` | checked arithmetic; overflow and division by zero are run errors |
| `Lt` `Le` `Gt` `Ge`, `Eq` `Ne` | comparisons (`Eq`/`Ne` compare one word) |
| `And(skip)`, `Or(skip)` | pop a Bool. If it decides the result, push it back and skip forward `skip` instructions |
| `Field { at, ty }` | pop a record reference, push its field at offset `at` |
| `Index(entry)`, `Get(entry)` | list indexing: an error, or an option, when out of range |
| `List { len, entry }` | move the top `len` entries from the stack into a new heap block |
| `Record(ty)` | move the top `record_len` words, its fields in name order, into a new heap block, and push its reference |
| `Min(n)`, `Max(n)`, `Clamp` | `Int` folds. `Clamp` errors when low > high |
| `UnwrapOr(opt)`, `Unwrap(opt)`, `IsSome(opt)`, `IsNone(opt)` | options, tagged or niche, decided by `opt`'s type |
| `Some(opt)`, `None(opt)` | make an option of type `opt`: `Some` puts a present tag below its value when `opt` is tagged and is a no-op in a niche; `None` pushes an absent tag and zeros, or `Word::NONE` |
| `OptionEq(opt)`, `OptionNe(opt)` | pop two options of type `opt` (of `Int`s, `Bool`s or such options, which the verifier checks) and push whether they are equal. Each tagged layer compares its tag: both absent is equal whatever the zeros after, both present goes a layer in; the innermost word (an `Int`, a `Bool`, or a niche `Option<Bool>`) compares as it is. A step per layer, fewer than the option's width, without recursion |
| `Empty(ty)` | push an empty list or map of type `ty` (the verifier refuses any other type): a reference of length 0, which takes no words and whose start is never read |
| `Len` | a list's or map's length from its reference |
| `Call(f)` | call host function `f` |
| `MapIndex(map)`, `MapIndexHex(map)`, `MapGet(map)` | binary search. A missing key is an error naming the key, or an absent option. `MapIndexHex` is `MapIndex` of a key written as a hex literal (`0x1A`, `-0x1A`, in parentheses or not), which the error shows as `` `0x1A` `` (uppercase digits) instead of decimal |

Operands are pushed in source order, so a binary operator finds its right
operand on top. Instructions whose work depends on a type carry the `TypeId`,
and the verifier has checked it against the stack model. The machine still
bounds-checks every memory access (`get`, `put`, `inside`). A failed check is
a `Fault`, meaning "a program evalite did not make", which compiled or
verified programs never cause.

**Ops** (`op.rs`). A program runs as `Program::ops()`, not as `code` itself.
They are made from the verified code the first time the program runs, in a
`OnceLock`, and never stored: `to_bytes` writes `code`, so the stored format
does not change. Making them in `verify` instead cost `from_bytes` 5–12%,
for programs that may never run. There is one op per instruction, at the
same index. Each instruction's op has what its types say worked out when
the op is made: a `Global`'s or `Field`'s width, whether an option is
tagged and its value's width (`UnwrapOrTagged(width)` or `UnwrapOr`, and so
on), a map's value width and key kind, a record's fields and words. The run
loop matches the op once and looks up no types, except for `OptionEq`,
which walks its layers. An instruction whose type is not what it needs
becomes `Op::Fault`, failing as the instruction would. An op is 16 bytes,
as an instruction is.

Some ops fuse a short run of instructions, of which only the last may
jump:

| Op | Runs | Steps |
|---|---|---|
| `AddGlobal(at)` | `Global` of a one-word value, `Add` | 2 |
| `GlobalUnwrapOr { at, default }` | `Global` of an `Option<Int>`, `Int(default)`, `UnwrapOr`, reading the tag and value in the store | 3 |
| `FieldUnwrapOr { at, default }` | `Field` of an `Option<Int>`, `Int(default)`, `UnwrapOr` | 3 |
| `UnwrapOrInt(default)` | `Int(default)`, `UnwrapOr` of an `Option<Int>` | 2 |
| `GlobalIsSome`, `GlobalIsNone { at, width, tagged }` | `Global` of an option, `IsSome`/`IsNone`, reading only its tag or word in the store | 2 |
| `GlobalField { at, field, width }` | `Global` of a record, `Field` (not of an `Option<Int>` that `FieldUnwrapOr` takes) | 2 |
| `AddInt(n)` … `RemInt(n)` | `Int(n)`, `Add`/`Sub`/`Mul`/`Div`/`Rem` | 2 |
| `CmpInt(cmp, n)` | `Int(n)`, a comparison | 2 |
| `Branch { cmp, or, skip }` | a comparison, `And(skip)`/`Or(skip)` | 2 |
| `BranchInt { cmp, or, skip, n }` | `Int(n)`, a comparison, `And`/`Or` | 3 |

A fused op runs the instructions from its own index, then moves past them.
The instructions after its first keep their own ops, so a jump that lands
between them runs them as it would (`(flag || a < b) && c` lands its `Or`
on the `And` of `a < b &&`'s `Branch`). A fused op checks and counts the
stack its instructions would use one by one (`Run::room`), so
`Outcome::memory` and the stack faults are unchanged. An error names the
instruction that failed: an overflow in `AddGlobal`'s `Add` is at its
second instruction (`Run::later`, `Run::failed`).
`fused_ops_run_as_their_instructions` checks this, and the fuel of section
6.3. It runs hand-picked programs (each comparison at, below and above its
operand, alone and branching) and 2 000 random ones both as they run and one
instruction at a time, each paid for alone (`op::plain`), at many fuels,
with the store set and unset. It requires the same value, steps, memory, or
error and labels, and that every fused op ran. Fusing cuts the dispatches
of a sheet's typical formula about in half (perf pass B, page
`perf-pass-b`); folding the instructions into ops and the fused ops of pass
B2 took `stage/long` a further 1.05 µs → 0.83 µs (page `perf-pass-b2`).

`step`, which runs an op, is called from one place in the run loop, so it is
inlined there. A second call site (a fused op's fallback) made it a call and
cost `stage/deep` +42%. The op it runs is read from the table and never
replaced in the loop: an early version had the fuel check hand back the op
to run, which kept it in memory and doubled `stage/is_none_16` (60 → 118
ns) though it ran half the instructions. The loop is
`Run::execute`, which `run_with` and `run_ref_with` both run. It and `step`
are `#[inline(always)]`, so each of the two has its own loop with `step`
inlined in it. Left to rustc, `step` became a call (`stage/long` +24%), and
an `#[inline(never)]` loop shared by the two cost `sheet/evaluate` 5–10%.
Forcing both inline measured `sheet/evaluate` −8%, `stage/long` −8% and
`stage/deep` +7% against main b81dd47.

### 6.3 Fuel

`Limits::fuel` (default 1000) steps per run:

- one per instruction;
- plus `len` for `List`, and the entries for `Map`;
- plus `n` for `Min(n)`/`Max(n)`;
- plus, for `MapIndex`/`MapGet`, one per key the binary search probes and
  one per word of a `String` key compared, so a lookup costs about
  log(entries) × key words, not a step however long its keys are;
- plus the words of the parts of each value a host function returns;
- plus the words of the parts of each argument `Call` reads for the host,
  and of the program's value when the run reads it back (`Run::result`).

The reads (`memory::read`) take a `memory::Fuel` and spend from it before
reading each part: a string's words, a list's `len × width`, a map's
`len × (width + 1)`, a record's words. That is what `measure` gives for the
same value, so passing a value to the host costs what returning it does.
The cost is checked against the fuel left before the part is read, so a
run past its fuel stops without doing the work: without it, a store value
of up to 2^32 words could be read by a single step (a 500k-entry map passed
200 times took seconds on 599 steps). `Globals::get` reads with
`Fuel::UNLIMITED`, as it is bounded by the value the host set.
An `Int` or a `Bool` is read straight from its word, without the work
list. Those two `Vec`s were about half of a small program's run
(`stage/pool` 54 → 31 ns, with the ops). So is a list of `Int`s or `Bool`s,
and a record of only those (`memory::flat`), in one loop over its words:
`read/table`, 64 `Int`s, 457 → 247 ns.

A string is read through `Words::slice`, the words that hold it, from one
part of memory (no value straddles the store and the machine's words). On a
little-endian target those words' memory is the string's bytes
(`word::packed`), so a read is a UTF-8 check and one copy, and
`ValueRef::string` borrows it with no copy at all. Elsewhere the bytes are
copied out a word at a time. `string/read/4096` went 392 → 143 ns (the safe
bulk copy alone: 287 ns). `word::packed` is the crate's one `unsafe` block.
It reinterprets `&[Word]` as `&[u8]`, which is sound because `Word` is
`repr(transparent)` over `u64` and `u8` takes any bits at any alignment.
Its tests (`word::tests`) run under Miri. The UTF-8 check stays: skipping
it would be sound only if every `String`-typed reference a verified program
makes points at bytes that came from a `&str`. That holds through the type
system and every write of the VM, not through one local check.

Steps are paid for a run of ops at once (`Ops::runs`). The run from an op
is the ops after it, one after another, through the first that may jump
(`And`, `Or`, `Branch`, `BranchInt`) or spends steps of its own as it runs
(`List`, `Map`, `Record`, `Min`, `Max`, `Call`, `MapIndex`, `MapGet`). Its
steps are those of its instructions, so a run that ends has paid exactly
what one instruction at a time would, and the one that spends more spends
it with as much left as it would. The loop pays when what it paid is used
up: at the start, after a jump and after each run. A run may start at any
op, as one does when a jump lands. When fewer steps are left than the run
takes, the rest of the program runs one instruction at a time, each paid
for alone (`Ops::plain`, made then), so a run out of fuel stops at the same
instruction with the same error. A fused op's first instruction then runs
alone.

A record `Value` holds its fields as a `Vec` sorted by name, each name
once (`value::Record`), found by binary search. A read builds it from the
record type's fields, which are in that order, so it allocates one vector
per record rather than a B-tree node: reading a map of two-field records
back took a third less time at 10 000 entries and half at 100 000 once
records stopped being `BTreeMap`s, most of the difference malloc and
free (`scale/get_map`).

A field's name (`value::Name`) is owned when the host built the record and
shared otherwise: a record type's `FieldNode` holds its name as an
`Arc<str>`, and a read takes another reference to it rather than copying
it (about 15 to 25% off `get_map` and `record_get`). Names a host gives
stay a plain `Box<str>`, so building and dropping a host's records costs
no reference count (an `Arc` there made `update/set_whole` 14% slower).

Running out is a run error. There are no backward jumps, so even without
fuel a run is bounded by its code length. Fuel bounds the work per run that
the host pays for.

Setting a store's values costs no fuel. It is bounded by the value's
size, which the host supplies, and by the store's limit.

### 6.4 Host calls

- The host is the `Host` trait, which any `FnMut(&str, Vec<Value>) ->
  Result<Value, String>` implements.
- `Call(f)` pops the arguments, reads them out as `Value`s, and calls
  `host.call(name, args)`.
- The returned value is checked against the declared return type (`measure`),
  charged to fuel, checked against `left()`, and written onto the stack, with
  its parts in the heap area.
- A host error becomes `RunError` `HostFailed`, with the host's message as
  its `source()`.
- `run()` uses `NoHost`, whose every call fails.

### 6.5 Errors and labels

- **Compile errors** are `Diagnostics`: a list of `Diagnostic { span, kind }`
  in source order (`error.rs`). Their `labels()` give a primary label, plus
  notes such as where an unclosed group needed closing.
- **Run errors** are `RunError` (`message.rs`): a chain of `Frame`s, one
  `Message` each, with an optional `Location::Instr(pc)`.
  - The `.context(...)` pattern adds frames, such as "while running
    instruction 2" and "while running the program".
    On the run path (the loop, `Machine::load`, reading the result and host
    calls), frames are added only on error (`Run::failed`, `map_err`):
    a message passed to `.context` is dropped on success too, and that
    drop on every load cost `sheet/evaluate` 18%.
  - Messages hold plain ids (globals, functions, `TypeId`s). Names are
    resolved only when the error is shown, through the `Names` trait:
    a `Program` for run errors.
  - `labels(&program, Some(&debug))` maps each instruction location through
    `DebugInfo` to a source span.
- **Store errors** are `StoreError`, with context frames such as "at
  instruction 0" and "while verifying the program".
- **Store errors from setting** are `GlobalsError`: the same `Message`
  frames ("expected Int, found Bool", "at `health.count[1]`", "while
  setting `health`"), shown against the store's own layout (its `Names`:
  slot index → name, its type table) when the error is made, since the
  caller has no program to resolve them with. Its `labels()` have no spans.
- **Value mismatches** (setting, host results) name the path into the
  value (`Root` plus `Seg`s: field, index, map key or key-of-entry). The
  first walk keeps no path. Only on a mismatch is it re-run with a `Nodes`
  trail to name where.

## 7. Slots and the store

Globals 1 (da3c369c) gave the `Environment` the layout. Globals 2
(5885897e) holds the values in a `Globals` store that runs read in place
(section 10). Globals 3 (8823970e) updates a part of a value in place by
path. Globals 4 (e5e312bd) inserts and removes the entries of lists and
maps, which have room to grow. Globals 5 (ae875cb2) reuses freed words
across sizes and compacts the store, so it takes at most twice the words
of its values.

**Slots.** `Environment` keeps `slots: Vec<Slot { name, ty, at }>` in
declaration order, plus a name-ordered index (`names`) for lookup and for
`values()`:

- `Environment::value` gives each value the next slot: word `at` is the sum
  of the widths of every value declared before it. The width is `width(ty)`,
  computed from the `Type` the same way `Types::width` computes it from the
  id: one word, or a word more than its value for a tagged option.
- Slots never move. Redeclaring a name is `DeclareKind::Redeclared`, and the
  first declaration stands. Environments are append-only (decision D,
  section 10.5). Slot words past `u32::MAX` are `DeclareKind::TooManySlots`.
- A record is one reference word, so its fields are not slots.

**Fingerprint.** `Environment::fingerprint()` is a 64-bit FNV-1a hash of the
layout, kept up to date as each value is declared (O(type size), bounded by
`MAX_TYPE_NODES`). It covers, for each value in declaration order, the name's
length (u64 LE) and bytes, then its type in pre-order, as one tag byte per node:

- `Int` 0, `Bool` 1, `String` 2;
- `List` 3 and `Option` 4, then the inner type;
- `Record` 5, then the field count, then each field's name and type in
  name order;
- `Map` 6, then key and value.

It never uses the table's random seed, so it is the same in every process
and on every platform. A test pins its values. Functions are not part of it.

**Programs.** The compiler emits `Instr::Global { at: slot, ty }` and
records each read global as (name, type, slot), with the fingerprint as
`Program::fingerprint()`. `Environment::accepts(&program)` and
`Globals::accepts(&program)` (decision C) share `env::refused`, which
accepts a program when each global it reads is declared with an equal type
at the same slot. Appending values keeps stored programs accepted. Checking
every read costs the program's global types, which are bounded by
`MAX_GLOBAL_TYPE_NODES`; `Types::matches` compares each one's id in the
program's table against the declared `Type` without building it, following
lists and options inline and keeping one work list across a load's globals
for records and maps nested in records and maps, so a load of leaf,
option and flat record globals allocates nothing. `Machine::load` refuses a program its store does
not accept.

There is no fingerprint fast path (removed in the store hardening card,
e3868667). A matching fingerprint is no proof of the same layout: FNV-1a 64
collisions cost about 2^32 work, and in characterize environments the
layout comes from user-defined sheet templates, so it is untrusted. A
collision would let a program read a slot's words as another type. The
machine bounds-checks every access, so that would be a fault, not
unsafety, but faults are reserved for evalite's own bugs. Stored bytes
could claim any fingerprint anyway. So every program, compiled or decoded,
is checked read by read, which is linear in its reads. The fingerprint is
kept as stored metadata and a quick hint (`Program::fingerprint()` against
`Environment::fingerprint()`), never as grounds to accept.

**Accepted once, accepted again.** What a hash cannot prove, identity
can. A store's layout (`globals::Layout`: its slots, their types and
names, and its type table) never changes once made, and each layout gets
an id from a process-wide counter (`next_layout_id`, from 1; 0 once all
2^64 are taken, which proves nothing and is never cached), so an id names
exactly one layout. The layout is shared as an `Arc<Layout>`: the
environment caches it (`Environment::layout`, a `SharedLayout` around a
`OnceLock`), made by the first store made from it and handed to every
store after, so all the stores of an unchanged environment, and their
clones, hold the same layout and id (930cc03f; before it, every store made
its own, about 40 ns per declared value, and had its own id). Declaring a
value clears the cache, so a store made after has a new layout and id;
stores made before keep theirs. A refused declaration changes nothing and
keeps it; declaring a function keeps it too, as functions are not in a
store's layout. A clone of the environment shares the cache until either
declares another value. Nothing writes to a shared layout: a store that
needed another would make a new one with a new id. A program holds
`accepted`, an `AtomicU64` (so `Program` stays `Send + Sync`) with the id
of the last layout that accepted it. `Globals::refused` (and so
`Machine::load` and `Globals::accepts`) skips `env::refused` when the ids
match, and records the id after a full check accepts; a refusal leaves it
as it was. So a program accepted by one store loads into every store of
the same unchanged environment without a check. Any other store, one of
an environment changed since or of another environment declaring the same
values, has another id and is checked read by read. The cell keeps one
id, so a program loaded against stores of two layouts in turn is checked
each time; stores of one environment, as sheets and characterize make,
check it once. `Relaxed` ordering is enough: the id stands for an
immutable layout, so no other memory is published with it. The
environment's own `Environment::accepts` is not cached: an environment
grows, and it is not on the load path.

The alternative was an explicit token: `Globals::accept(&Program) ->
Accepted`, handed to `Machine::load`. It says the same, but every host
would have to keep the token beside the program; the cache needs nothing
of them.

**The store** (`globals.rs`). `Globals::new(&env)` (or `with_limit(&env,
words)`) takes the environment's shared layout, made on first use from its
slots (name, `Type`, slot word) with each type interned into a type table
of its own and the fingerprint recorded, and zeroes its slot area. It
holds the values declared when it is made; one declared later is not in
it, and a program reading it is refused at load. Its memory:

- `words`: the slot area (`env.slot_words()` words), then the heap of
  parts, grown by bump allocation. A list's or map's block is its capacity
  header, then room for its capacity of entries (section 5);
- `set`: a flag per word of the slot area, true at the first word of each
  set slot. `Instr::Global { at, .. }` checks `set[at]`; unset, it is
  `Message::Unset`, naming the program's global with that slot, as an
  error of the instruction (decision 7: only a read fails, so `ready &&
  rank > 2` runs with `rank` unset when `ready` is false);
- `free`: freed blocks by size (`BTreeMap<usize, Vec<usize>>`), and
  `free_words`, their total (Globals 5, below).

`set(name, &value)`:

1. finds the slot by name (`NotDeclared` names the name, which the layout
   cannot);
2. `measure`s the value against the slot's type (path-named mismatch),
   listing the block sizes its parts need in the same walk
   (`measure_parts`), and lists the blocks the old value's parts hold
   (`blocks`, when set). A value of a type without parts (an `Int`, a
   `Bool`, an option of one) skips to step 4, written in place;
3. plans the blocks (a `Plan`, below): frees the old blocks, then takes a
   block for each needed size, from the free lists or past the heap's end.
   If what it takes past the end is past the limit it is `TooLarge`, and
   the plan is undone, before any word changed, so a failed set leaves the
   store as it was. When the old value has parts the store then compacts
   with them last and takes their words, else, when words are free, it
   compacts once and tries again from step 1 (see "Compact and retry",
   below);
4. `write`s the new value at the slot, its parts taking the planned blocks
   by size;
5. sets the flag, and compacts when more than half the heap is free.

So replacing a value with one of the same shape reuses its blocks and the
store does not grow (`replacing_a_part_frees`). The cost is O(old value +
new value), plus a log per block for the free-list map.

`get(name)` reads a set value back (`None` when unset or not declared).
`get_ref(name)` gives a `ValueRef`, the value read in place: `as_int`,
`field`, `key` (a binary search), `index`, `entries` and the like read only
the words they need, so a host inspecting part of a large value builds no
`Value` for the rest.

`Run::run_ref` gives a run's value the same way, as an `OutcomeRef` that
borrows the machine. Its `ValueRef` reads the store's words, then the
machine's after them (`view::RunWords`), while a store's reads one slice
(`Mem`). A store's values are trees, but a run's value may refer to one part
many times (`[grid, grid, grid]`), so a run's `to_value` spends at most the
fuel the run had left, as `run_with`'s read does, and gives `None` past it.
The view does not spend fuel itself, so `OutcomeRef::steps` leaves out the
read. `ValueRef`'s methods are `#[inline]`: without that, a host crate
calls each one, and the branch on the memory kind put them past rustc's
automatic cross-crate inlining (`scale/view_sum` +35%). With it,
`view_key` is 32 → 14 ns. `a_run_read_in_place_is_its_value` checks the
view against `run_with` over 500 random programs and a set of hand-picked
ones, at fuels 0 to 39 and unlimited.

**Updates by path** (Globals 3). `set_at(&path, &value)` replaces one part
of a set value: a record's field, a list's entry, or the value of a map's
key. The path is the `Path` of section 9.3, whose steps are literal fields,
keys and indexes, never `Dynamic`. A path without steps is `set` (so it may
set an unset value); `get_at(&path)` reads a part (`None` for anything
`set_at` would refuse; no steps is `get`).

1. `locate` walks the steps from the slot, each against the type it
   reached, keeping the `Seg`s of the path so far:
   - through each present option first (tagged: check the tag, step past
     it; niche: check the word is not `Word::NONE`), as `bonus!.dice`
     reads `bonus.dice` (section 9.3);
   - a field: `Types::field_index` (binary search by name), then the
     record's reference word, its size checked against the type, then the
     field's offset;
   - a key: the key's kind against the map's key type, then
     `memory::find_key`, a binary search of the sorted entries comparing
     `Int`s, or a string's words against the key's bytes. The part is the
     word after the key;
   - an index: `0 <= index < len`, then `start + index × width`.

   It never writes, so any error leaves the store as it was. A step error
   carries `AtPath`, the part it was taken from.
2. `replace` is `set`'s steps 2 to 4 at that word: `measure_parts` checks
   the value against the part's type (a mismatch inside it is named by the
   whole path, `at sheet.tracks[1].marks[1]`) and gives its sizes, with
   `blocks` of the old part, the limit is checked before anything changes,
   the old part's blocks are freed, and the new part is `write`n in place.
   The words around it (the record's other fields, the list's other
   entries, the map's keys) are untouched, so a map stays sorted.

So a fixed-size part (`Int`, `Bool`, a tag and its words) is written over
in place and a part with blocks takes blocks of its sizes, reusing the old
part's, so a same-shaped replace does not grow the store. The cost is
O(path) steps, a binary search per key step (a word per 8 bytes of a
`String` key per probe), plus O(old part + new part). The old part is
walked to free it; a part has no other record of its blocks.

Errors carry `SettingAt { path }`, the path as the caller wrote it
(`Path`'s `Display`), outermost. The new messages: `FunctionPath`
(a `Path::function`, which a store never holds), `NotSet` (steps into an
unset value), `NoStep { ty, step }` (a field the record lacks, or a step of
the wrong kind: `Int has no field "max"`, `List<..> has no key 0`),
`NoneOnPath`, `KeyMistyped` (`expected an Int key, found String`), and the
run's `NoSuchKey` and `IndexOutOfRange` for a missing key or index.
Inserting is `insert`, below.

**Inserting and removing** (Globals 4). `insert(&path, &value)`,
`push(&path, &value)` and `remove(&path) -> Value` change how many entries
a list or a map has. The path of an insert or a remove ends with the entry:
a list's index or a map's key (`Path::value("skills").string_key("occult")`),
and the path before it is `locate`d as `set_at`'s, then through any present
options to the list or map (`locate_entries`). `push`'s path is to the list.

- A list `insert` takes an index from 0 to `len` (`len` appends, as `push`
  does); `remove` one below `len`. A map `insert` binary-searches the key
  (`memory::search_key`, which gives the entry's index or the index that
  keeps the keys in order): a key it has is replaced as `set_at` replaces
  it; a new one is written at its index. A map `remove` of a missing key is
  `NoSuchKey`.
- **Room.** `set` writes a list or map with exactly the room it needs
  (capacity = len), so a set value takes a header word more than before and
  nothing else. An insert into a full one (`len == cap`) moves it to a new
  block of `max(2 × cap, 4)` entries, copying the entries before the new one
  and after it into place, and frees the old block; otherwise the entries
  after it move one stride along (`copy_within`). A `remove` moves those
  after it back. When the length falls below a quarter of the capacity and
  the capacity is above 4, the capacity halves (at least 4) **in place**:
  the header is rewritten and the block's second half is freed as a block
  of its own. An emptied list or map frees its whole block. So the capacity
  is at most `max(4, 4 × len)`, and 0 exactly when empty.
- **Checks first.** Every operation finds the step, checks the value (and
  key) against the entry's type with the path named, refuses a length past
  what a reference holds (`memory::check_len`, as `set` does), and plans
  the blocks it takes (when it grows, the new block first, then the old one
  freed, then the value's blocks, as `replace` does) before it changes a
  word. So a failed insert leaves the store as it
  was, and a remove takes no words and cannot fail for want of them. A
  fault after the first change (a bug) leaves the value unset, as
  `replace` does, rather than pointing at freed blocks.
- **Cost.** O(path) steps and a binary search per key, plus the value, plus
  the entries moved: those after the index, or all of them when it grows.
  Growth is amortized O(1) words per entry added. A remove also reads the
  removed value back, to give it, and walks it to free its blocks.

Errors carry `InsertingAt`, `PushingOnto` or `RemovingAt { path }`,
outermost. The new messages: `NotEntryPath` (a path to insert or remove at
that ends with a field, or has no steps) and `NotList { ty }` (`push` onto
something else); a step of the wrong kind is `NoStep`, an index past the end
`IndexOutOfRange`. `Fault::BadCapacity` is a header below its length.

The `update/*` benchmarks (`benches/README.md`) change single entries of a
100 000-entry `Map<Int, {dice, rank}>`, 1 000 updates an iteration: a field
by `set_at` takes 0.13 µs an update, an entry set by `insert` of a key the
map has 0.43 µs, and a new key inserted then removed 4.9 µs an operation
(each moves about half of the 300 000 entry words). Rebuilding the map with
one entry changed and setting it whole takes 79 ms an update.

The limit counts the heap, freed blocks and capacity headers and spare
room included, and not the slots. It is kept inside 2^32 minus the slot
area, so every store address fits a reference.

**Reuse and compaction** (Globals 5). Exact-size free lists alone leak: a
list pushed to 100 entries and removed to 20, over and over, asks for a
129-word block as it grows and frees a 64-word tail as it shrinks, sizes
it never asks for again, so at a limit of 4 096 words a push failed at
the 30th cycle with 65 words live.

- **Taking a block** (`Heap::take`): the free block of the smallest size
  that holds it (`free.range(n..)`, a log in the sizes there are), so a
  block of the size asked for first. What it leaves of a larger one is
  freed as a block of its own. With none, the block is taken past the
  heap's end.
- **Plans.** An operation's changes to the free lists are made before it
  writes a word, and logged (`Plan`: blocks taken and freed, in order,
  and the words taken past the end). `settle` keeps the plan when what is
  taken past the end fits in the words left, growing the heap, and
  otherwise undoes it from the log, last first, so the free lists are as
  they were, and is `TooLarge`. So the limit check is the allocation
  itself, never an estimate of it. The blocks a value's parts are given
  are kept by size (`Pool`), and its `write` takes them as it reaches each
  part (`Planned`, the heap as `WordsMut`); a block left over, a fault,
  is freed. A plan takes the largest blocks first, so smaller ones take
  what larger ones leave. The blocks no free one holds are taken past the
  end as one region, which the write hands out in order (a block of a
  size the pool has none left of comes from it), so a fresh value costs
  no map operation per block; with no free blocks at all the sizes are
  only summed; a growing list's or map's new block is taken
  before its old block is freed, as its entries are copied out of it.
- **Compaction** (`Heap::compacted`), after any update that leaves more
  than half the heap free (`free_words × 2 > heap`): from each set slot,
  with an explicit work list, every block is copied after the slots in the
  order it is reached, and the reference word to it is rewritten in the
  copy; lists and maps keep their header and room, and their entries are
  visited when their type may hold parts. Values are trees, so each block
  is copied once, and the copy is O(live words); a copy past the old
  heap's words, which sharing would need, is a fault. It is built in a new
  word vector and swapped in whole, so a fault leaves the store as it was.
  An empty string, list or map's reference is rewritten too, as its start
  may lie past the new end. It runs only when the free words outnumber the
  live ones, and none are free after it, so it copies fewer words than
  were freed since the one before: amortized O(1) a word freed.
- **What it keeps.** After every update the store takes at most twice the
  words of its values (`heap ≤ 2 × live`), and no block is lost
  (`heap = live + free`), which the random update tests check after every
  step. Shrinking stays in place (Globals 4): its freed tail is taken
  again, or compacted away, and a remove takes no words.
- **Stats.** `Globals::stats()` gives `GlobalsStats`: `live` (the words of
  the set values' parts, headers and room included), `spare` (of those,
  lists' and maps' room past their entries), `free` and `heap` (live and
  free, what the limit counts). It walks the values, O(live words).

- **Compact and retry** (Globals 5b). The limit counts free words, so a
  fragmented store, one with free words but no free block big enough, would
  refuse a `set`, `set_at`, `insert` or `push` that compacting makes room
  for. When `settle` refuses for the limit and the store has free words,
  `Globals::fitting` compacts once and runs the operation again from the
  start, finding its path afresh, as compaction moves the parts. It is
  refused only if it still does not fit. At most one compaction an
  operation, O(live words) (a hopeless operation costs one). A refused
  operation still leaves every value as it was, as compaction keeps them
  all and the retry's plan is undone as before; only the layout, which no
  value shows, may be compacted. `remove` takes no words, so it never
  retries.

  A replace (`set`, `set_at`, or `insert` of a key the map has) whose old
  value has parts retries differently (Globals 6): freed blocks are never
  merged, so a grown value fits in no block its own parts leave, and a
  plain compaction keeps those parts live. `Globals::reclaim` instead
  compacts with the replaced value's parts moved last
  (`Heap::compacted`'s `last`, which walks each part's old address beside
  its new one and defers the subtree there), so they end the heap; it cuts
  them off and takes the new blocks from where they started. The limit
  then counts only the other values' words, so the replace is refused only
  when the store with the new value would not fit, and the "words left" in
  its error is that figure. Refused, the cut parts are put back, so every
  value is as it was, the store compacted, and `fitting`, finding no free
  words, does not retry again. Cost: one compaction, plus copying the old
  value's words out and back on a refusal. A push or insert that grows a
  full list or map still takes the new block before the old is freed (the
  Globals 4 decision table): the old entries are copied out of it, so its
  words cannot be reclaimed the same way without copying them first, and
  growth takes at most the list's own room again.

Compaction otherwise only runs once more than half the heap is free.
## 8. Stored formats and verification

All versioned stored forms are a `format: u32` encoded with musli
`storage`, then the body, a value of its own (`framed.rs`). A reader decodes
the number alone and checks it before it decodes the body, so bytes of a
later format whose body changed layout are refused as `WrongFormat`, not
`NotDecoded`.

**Programs:** `Program::to_bytes`/`from_bytes`, `FORMAT` = 14 (4 added `Map`,
5 map literals, 6 each global's slot and the layout fingerprint, 7 dropped
`Memory::globals`, as a program's values are in the store, not the
machine, 8 moved the number ahead of the body, 9 added `Some` and `None`, 10 added
`Empty`, 11 added `Record`, 12 added `OptionEq` and `OptionNe`, 13 added
`MapIndexHex`, 14 stored the code as one byte string). The body is
`Stored { types, constants, globals, functions, code, result, memory, layout }`,
where each global is (name, type, slot). `layout` is last, so a length
prefix's offset doesn't depend on its varint width.

`code` is one byte string (`bytecode.rs`), not a musli value per
instruction. Each instruction is an opcode byte, then its operands,
little-endian, as many bytes as the opcode says: none (`Add`, `Len`, ...),
a `Bool`'s one byte (0 or 1), one `u32` or type id (`Const`, `And`,
`Get`, ...), two (`Global`, `Field`, `List`, `Map`), or an `Int`'s
`i64`, so 1, 2, 5 or 9 bytes. A first pass checks every opcode and that
the last instruction ends with the bytes, and counts them, so the code is
allocated once at its size; a second makes the instructions. Any other
opcode, a `Bool` byte other than 0 or 1, or bytes ending inside an
instruction is `NotDecoded`, naming the instruction ("instruction 3 has no
opcode 255"). Every operand value decodes; what it refers to (types,
constants, globals, functions, jumps) is the verifier's to check, as
before. Every byte string that decodes writes back as the same bytes.
Decoding instructions one musli enum at a time was most of `from_bytes`
on code-heavy programs. FORMAT 14 took `stage/long/from_bytes` 16.6 →
11.6 µs (−30%) and `sheet/from_bytes` 150 → 139 µs (−8%). In exchange,
stored code is about 1.4 times larger, as operands are no longer varints:
5.5 bytes an instruction on a 370-term sum, against 3.9 (card c0dfc19b,
page `perf-pass-b4`).

`from_bytes`:

1. decodes the number (`NotDecoded` on failure) and requires
   `format == FORMAT` exactly (`WrongFormat`): older programs are
   recompiled, not migrated;
2. decodes the body (`NotDecoded`), the code as above;
3. checks the type table (`Types::from_stored`, section 4);
4. runs the full verifier (section 3.5);
5. requires the declared `memory` to equal the computed memory
   (`MemoryMismatch`).

What a verified program guarantees:

- every instruction is well typed against a sound stack model;
- jumps are forward and consistent;
- one result of the declared type is left;
- the memory it declares is exactly what it uses;
- names are valid and unique, and no two globals' slots share a word, so
  setting one never changes what another reads;
- all types are in bounds.

So the machine may run it on bare words, and any remaining fault is a bug in
evalite, not in the bytes.

Stored bytes have no size cap, so loading them is kept close to linear in
their size, whatever the bytes repeat or share:

- a jump records and compares a stack id, not a copy of the stack (section
  3.5);
- `Field` is a binary search of the record's offsets (section 4);
- a map-key constant is checked sorted once, however many `Map`
  instructions share it, since string keys compare byte by byte;
- the globals' and host functions' types written out are bounded together
  (section 3.5).

**Store values:** `Globals::to_bytes`/`from_bytes`, `FORMAT` = 2 (2 moved
the number ahead of the body). The body is `Stored { values }`, each value
`{ name, parts }` for a set slot, in slot order. `parts` is the value
flattened in pre-order: `Int`, `Bool`, `String`, `None`, `Some` (its value
follows), `List(n)` (n entries follow), `Map(n)` (n key, value pairs
follow, in key order) and `Record(names)` (the field names, sorted and
unique, whose values follow in that order). The store's words, free blocks
and spare room are not stored, so the in-memory layout may change without a
format bump. `from_bytes(&env, bytes)` (or `from_bytes_with_limit`):

1. decodes the number (`NotDecoded`) and requires `format == FORMAT`
   (`WrongFormat`), then the body (`NotDecoded`);
2. for each value, requires its name declared (`NotDeclared`) and not
   stored before (`ValueTwice`);
3. builds the value from its parts with an explicit list of open
   containers, at most `MAX_TYPE_DEPTH` deep (`ValueTooDeep`), refusing
   parts that end early or run past the value, unsorted or repeated field
   names, and map keys not strictly ascending; a count reserves nothing, so
   `List(u64::MAX)` costs only the entries that follow;
4. sets it as `Globals::set` does: checked against the declared type with
   path-named errors, the length checks, and the store's limit.

A fresh store takes each block by bump, so the store read back has no free
words and no spare room. Reading is linear in the bytes, and the values
built are a constant times their size. The stored form names no types: the
environment given decides them, and a value of another type is refused, not
migrated (`migrate` carries values between environments, section 10).

**Debug info:** `DebugInfo::to_bytes`/`from_bytes` is a list of
`(start, end)` spans, and refuses a span that ends before it starts. It is
not versioned and is kept apart from the program.

**Structures:** `Structure::to_bytes`/`from_bytes`, `FORMAT` = 5 (2 added
`Repr::Hex`, 3 `Repr::Map`, 4 moved the number ahead of the body, 5 added
`Repr::Annotated`). The body is `Stored { nodes, root }`, with only the live
nodes, renumbered in post order. It still reads format 4, whose body is the
same, and formats 1 to 3, whose nodes are all format 5's:
they wrote `Stored { format, nodes, root }` with the number inside, so their
bytes start with that struct's field count, 3, which is never a later
format's number. `from_bytes` checks:

- every part index exists;
- no node has two parents, and the root has none;
- the root exists;
- every node is reachable from the root, which together with the parent
  check rules out cycles;
- every `Annotated` node's type parses with `Type::parse`
  (`AnnotationNotAType`).

These checks are linear.

**What is not stored:**

- source text;
- environments (only the layout's fingerprint and the read slots), nor
  whether a program was compiled here, so a decoded program is checked read
  by read at load (section 7);
- a store's words (its values are stored as values, above);
- type table hashes.

`Type`/`Value` text forms (section 2) round-trip through `Display`.

## 9. Structures, completions and references

### 9.1 Structures (`structure.rs`)

A `Structure` is an expression as a table of `Node`s for a point-and-click
editor:

- `nodes: Vec<Node>`;
- `parents: Vec<Option<NodeId>>`;
- `root`.

A `Node` wraps a private `Repr`, one variant per expression kind:

- `Hole`, `Int`, `Hex`, `Bool`, `String`, `Name`;
- `Unary`, `Binary`, `Call`, `Method`, `Field`, `Index`, `List`, `Unwrap`,
  `Map`;
- `Annotated`, a `None::<T>` holding its type as text (section 2).

A method or field whose name is `None` is a *member hole*. The encoding is the
stored form's, so variants keep their order.

- **Tree invariant.** Every node is part of at most one other, and the root of
  none. Edits (`add`, `replace`, `set_root`, `graft`) check it in
  `check_free`:
  - each part exists;
  - each part is used once;
  - no part is the root or already attached;
  - no part is an ancestor of the node being replaced (walking up, bounded by
    the node count).

  The parts, and the replaced node's old parts, are checked against sets,
  so an edit is linear in its parts plus the replaced node's depth.

  Nodes orphaned by edits stay in the table until stored.
- **Text.**
  - `to_text`/`text_of` render iteratively (`render`), adding parentheses
    where binding power needs them (`Repr::power`; negative literals bind as
    prefix).
  - `from_text` parses and builds nodes, dropping parentheses and reading
    `_` as a hole. Each node's parts are the nodes built just before it,
    so it adds them without `check_free`.
- **Compiling.**
  1. `check_nodes` reports every hole and every name that can't be written
     (invalid or reserved: `true`, `false`, `_`), in text order, except
     the option literals: a `Name("None")` and a `Call` of `Some` are
     written as they are, sorted by
     each node's start from a map built once over the rendered spans.
  2. Otherwise the rendered text goes through `parse_with` and
     `compile_parsed`.
  3. Each diagnostic is mapped to the innermost node whose rendered span
     holds it (`locate`).

  So a structure compiles exactly as its text, with the same program and the
  same errors, plus `StructureError::node`.

### 9.2 Completions (`complete.rs`)

`Structure::complete(env, at, root_type)` lists what fits at node `at`:

1. **What the place wants** (`want`). Walk up from `at` to the nearest parent
   whose expected type is known:
   - an operator's operand, or `==`'s other side;
   - a method or call argument from its signature or the host overloads that
     still fit;
   - a field or method name of the receiver;
   - an index (Int for lists, the key type for maps, String for records);
   - a list entry, from a sibling's type;
   - a record literal's value, from the field of its name of the record the
     literal's place takes;
   - the argument of `Some(_)`: the value of each option its place takes.

   Passing through lists without a typed sibling, `[_]` receivers, `!` and
   `Some(_)` records `Up` steps (`Entry`, `ListOf`, `OptionOf`, `SomeOf`),
   which are applied back down. `==`'s other side gives its type when it is
   comparable, options included. The result is `Want::Any` or `OneOf(patterns)`. The walk is bounded
   by the node count. Sibling and receiver types come from compiling those
   subtrees (`compile_at`).
2. **Candidates at a value place** (`values`):
   - *paths* from every env value: the value, `x!`, `x.method(_…)`, and the
     fields and `[_]` entries that can still reach a wanted type
     (`Want::reachable`), each walk capped at `MAX_STEPS`;
   - host functions whose return type fits;
   - `Int::min`/`Int::max` by shape;
   - literals `0`, `true`, `false`, `""`;
   - `Some(_)` where an option fits, and `None` where the place names one
     option type (a sibling, a parameter, `==`'s other side, or the
     `root_type`, which the expression is then compiled against with
     `compile_as`). Neither is offered to `!`, whose operand is already
     known to be an option;
   - `[_]`;
   - `Int` operators and `-_`, `Bool` operators and `!_`;
   - `_!`.

   At a record's index place, the record's field names are offered as string
   literals.
3. **At a member hole** (`members`): the receiver is compiled for its type.
   Fields and methods whose result reaches the wanted type are offered.
4. Candidates are deduplicated by label. A candidate whose label would exceed
   `DEFAULT_MAX_LEN` is dropped, so every pick parses back.

**Candidate recipes.** A `Completion` holds an `Insert`: an `Expr` recipe, a
`Field(name)` or a `Method { name, args }`. `Expr` is one of:

- `Literal`, `List`, `Binary`, `Unary`, `Unwrap`;
- `Call { function, args }`;
- `Path { name, steps: [Field | Entry], end: Value | Unwrap | Method }`.

`apply(at, completion)` builds the recipe in place, adding hole nodes for
every argument, entry index and operand, then `replace`s `at`. Nodes are made
only for the completion applied. A field that isn't a valid name becomes
`["name"]`, and a method keeps its existing arguments when the arity matches.

**Highlighting** (`highlight.rs`, public module): the lexer's tokens are
classified (keyword, ident, type, member, number, string, operator,
punctuation, whitespace, error) over the whole source, with rejected text as
`Error`. A name is a member after `.` or before a single `:` (a record
literal's field), a type before `::` (but not `::<`), and `Some`/`None`
otherwise a keyword, so `None` in `None::<Int>` is one. Names inside the
`::<..>` annotation are types. It is linear.

### 9.3 References (`references.rs`, landed in 5554ba4, b128c319)

`evalite::references(source, &env, &options)` and
`Structure::references(&env, &options)` list every name an expression uses,
with the path it reads, in source order:

- `Reference`: `kind()` (`ReferenceKind::{Value, Function}`,
  `#[non_exhaustive]`), `name()`, `span()` of the name, `node()` (the
  `Name`/`Call` node, for structures), and `steps()`.
- `Step`: `kind()` (`StepKind::{Field, Key, Index, Dynamic}`,
  `#[non_exhaustive]`), `name()` (a field, however it is spelled), `key()`
  (an `Int`/`String` `Value`), `index()`, `span()` (exactly the bytes to
  patch: the name, `"x y"` with quotes, the literal with its `-`, or the whole
  computed expression), and `node()`.
- Paths continue through `!`, `unwrap_or` and list/map `get`, including the
  path forms `Option::unwrap_or(o, d)` and `Map::get(m, k)`, because what they
  give is still part of the value. `get` adds a step. Paths end at anything
  else (`len`, `is_some`, arithmetic). So `a.unwrap_or(b).c` reports `a.c`
  and `b` alone. A host call is a root, and its path continues from its
  result (`f(a).dice`).
- How it works:
  - The checker records the references itself. Each compiler stack value
    carries an optional reference index, and `Recorder` appends steps as
    names, fields, indexes, methods, path calls, unwraps and calls are typed.
  - The expression must compile, and the program is still verified.
  - Structure node ids come from the rendered spans through one `HashMap`
    (`locate_nodes`). It is one linear pass.
  - When nothing is recorded, compile carries only an extra `None` per value.

Decisions (user, 2026-11-27, on b128c319; shape by the lead on landing):

| Question | Picked | Alternatives |
|---|---|---|
| What counts as a reference | globals, fields, literal keys and indexes, and host function names, as paths; computed steps marked `Dynamic` | only globals and field paths; only literal map keys |
| Typed or untyped | typed: needs the `Environment`, and the expression must check | untyped (syntax shape only); both |
| How it is computed | recorded by the checker's own walk | a second, reference-only type walk |
| API shape | `Reference`/`Step` structs plus `#[non_exhaustive]` kind enums, like `Completion`/`CompletionKind` | a data-carrying `Step` enum, which would make spans and node ids public fields |
| Where paths continue | through `!`, `unwrap_or`, `get` | end at every method |

Not exposed: whether a key literal was written in hex. Phase 2 reads it from
the span text or the `Hex` node.

### 9.4 Rewrite (`rewrite.rs`, 2a7885af)

`evalite::rewrite(source, &env, &rewrite, &options) -> (String, usize)` and
`Structure::rewrite(&env, &rewrite, &options) -> usize` replace one path with
another wherever an expression reads it, or a path past it, and give how
many references were rewritten:

- `Path` is the host's owned path: `Path::value(name)` or
  `Path::function(name)`, then `.field(name)`, `.int_key(n)`,
  `.string_key(s)` and `.index(n)`. It has literal steps only, and
  `Display`s as `specialties[26].dice`. `Reference::starts_with(&path)` tests
  a reference against it. A dynamic step starts with no literal step.
- `Rewrite::new(from, to)`, optionally `.check(&new_env)`. `from` and `to`
  must start at the same kind of name and have the same kinds of steps (an
  Int key and a String key are different kinds). Each part that differs is replaced in place, which covers renaming a value, a
  host function or a field along a path, and re-keying. `to`'s root must be a
  valid name.
- References are found against `env`, the environment the expression
  compiles against now. With `check`, the result must compile against that
  environment (usually the one with the new names), else nothing changes.
  The check also runs when nothing matched, so it reports formulas the new
  environment breaks.
- Text: each change is a span edit of exactly its bytes, so spacing and
  parentheses are kept. A dotted field whose new name isn't a plain field
  name becomes `["x y"]`, replacing from its `.`. A quoted field stays quoted.
  An `Int` key or index written in hex stays hex, with its `0x`/`0X` and
  digit case.
- Structures: node edits on a clone, swapped in only on success. A `Name` or
  `Call` is renamed, a `Field` is renamed or becomes an `Index` by a new
  `String` node, a `String` node is replaced, and an `Int`/`Hex` literal is
  replaced with one of the same kind.
- Cost: one references walk, then the edits sorted by start, so linear in
  the expression plus the edits (and the sort).
- `RewriteError` is opaque. Its causes are a shape mismatch, an invalid new
  name, the source failing to compile, and the result failing the check.
  `{:#}` and `source()` give the compile errors.

Decisions (lead, 2026-11-27, recommended options):

| Question | Picked | Alternatives |
|---|---|---|
| Path type | an owned, public `Path` builder with literal steps (also for Globals 3) | `&[Step]`, which hosts cannot build because steps carry spans; a data-carrying public enum |
| Key steps | `int_key`/`string_key` builders, so a path never holds a non-key value | `key(Value)` refused later for other kinds |
| Which rewrites | same root kind and same step kinds, so every changed part is a token edit | any prefix to any prefix, which can't be expressed when the path runs through `unwrap_or(..)` or `get(..)` |
| Two environments | find against `env`; check against an optional `Rewrite::check` env | check against `env` itself, which can't hold both the old and the new names of a renamed field |
| API shape | a `Rewrite` value passed to `evalite::rewrite` / `Structure::rewrite`, like `references` | free functions with six arguments, `from`, `to` and an `Option<&Environment>` among them |
| Count | references that read `from`; 0 when `from == to` | edits made |
| `i64::MIN` keys | refused by the check, since the literal can't be written; unchecked, it is written and doesn't compile | a special form |

## 10. The globals store

Decided by the lead on 2026-11-27 with its recommended options. The user
approved the direction and reviews the decisions here. Globals 1 is built
(section 7): environment-owned slots, the fingerprint, and the read
compatibility check. Globals 2 is built (sections 6.1 and 7): the store,
`set`/`get`, set flags, the store limit, runs reading the store in place,
and `Run::bind` removed. Globals 3 is built (section 7): `set_at`/`get_at`
by path. Globals 4 is built (sections 5 and 7): capacity, growth and
shrinking, `insert`/`push`/`remove`. Globals 5 is built (section 7):
reuse across sizes, compaction, `stats()`. Globals 6 is built (sections 8
and 10.2): `to_bytes`/`from_bytes` of values and `migrate`. Breaking changes
are allowed (board rule, 2026-11-27).

### 10.1 Why

A host such as a character sheet has one set of values (the sheet) and many
formulas over it. Before Globals 2 each run of each formula re-bound every
global it read, copying the whole value, including every list, map and
record it held, into the run's memory. A sheet with a 100 000-entry map paid
for copying that map on every formula that read one entry. The store makes
the sheet's values persistent:

- they are written once and updated in place by path;
- runs read them where they are.

### 10.2 The model

- **One store per sheet instance.** A `Globals` store is built from an
  `Environment` (`Globals::new(&env)`). It holds its own word memory: a slot
  area, plus a heap for the parts of strings, lists, records and maps. It
  records the environment's layout fingerprint.
- **Fixed slots** (built). The `Environment` gives each global a slot when it is
  declared, in declaration order: a word offset with width `width(ty)` (one
  word, or more for a tagged option). Slots never move. A record is one
  reference word, so its fields aren't flattened into slots.
- **The compiler maps names to slots** (built). `Compiler::global` looks up the
  environment's slot instead of allocating per program, so
  `Instr::Global { at: slot, ty }` means the same thing in every program
  compiled from one environment. Programs keep the names, slots and types they
  read, for messages, references and verification.
- **Layout fingerprint** (built, section 7). A stable 64-bit hash of the
  ordered (name, type) list. It uses a fixed algorithm (FNV-1a), never the
  per-table random seed of section 4, so it is identical across processes.
  Programs carry it as metadata. Loading a program the store's environment
  doesn't `accepts` (every read slot matching; a matching fingerprint alone
  is not enough) is refused.
- **Runs read the store, read-only** (built). `machine.load(&program,
  &globals)` then `run.run()`/`run.run_with(host)`: the store is given at
  load, so load can refuse a program the store does not accept. A run reads
  globals in place and allocates temporaries (built lists, host results, the
  stack) only in the machine's own scratch memory. There is no bind per run,
  and `Run::bind` is removed. Reading an unset global is a run error naming
  it.
- **In-place updates by path** (built).
  - Setting: `set(name, &Value)`, `set_at(path, &Value)`, `get`, `get_at`.
  - Maps: `insert`/`remove`, the key the path's last step.
  - Lists: `push`/`insert`/`remove`, the index the path's last step.
  - Every operation is type-checked against the declared type, with
    path-named errors as `set` gives (built for `set`).
- **Amortized spare capacity** (built).
  - Store lists and maps have a capacity, kept in a header word just before
    the entries. The reference word keeps (start, len), so runs see the
    run-time layout of section 5 unchanged.
  - Growth past capacity doubles (minimum 4).
  - Shrinking below a quarter of capacity halves, so there's no thrash. It
    halves in place, freeing the second half of the block.
- **Immediate freeing.** Values never share parts (every value is a tree), so
  replacing or removing a value frees its old parts at once, with no
  reference counts or tracing.
- **Store limits.** The store has a word limit (part of `Limits` or its own),
  which counts the heap including free blocks. `set` and growth fail cleanly
  past it.
- **Reuse and compaction** (built). Freed blocks are taken again by any
  block they hold, the smallest first. When free words exceed half the
  heap, the store compacts:
  - it walks the live values from the slots with an explicit work list
    (they're trees, so each block is reached once);
  - it copies them densely and rewrites the references;
  - this is O(live size), and memory stays proportional to the live data.
- **Persistence and migration** (built).
  - `to_bytes` writes each set slot's value (not raw words) in the musli
    storage format, versioned.
  - `from_bytes(&env, bytes)` re-checks every value against the environment
    with `set`'s bounds, then rebuilds densely.
  - `migrate(&old, &new_env)` carries over each value whose name still exists
    with an equal type. Record fields carry over by name when only fields
    were added or removed. A new field without a value leaves the global
    unset, and each dropped value is reported with a reason and its old
    value (`Dropped`, `DropReason`).

Store memory:

```text
| slot area: slot 0 | slot 1 (2 words) | ... | heap: parts, free blocks ...           |
              │                                  ┌─────┬──────┬──────┬───────┐
              └── ref(start, len) ──────────────>│ cap │ e0   │ e1   │ spare │
                                                 └─────┴──────┴──────┴───────┘
                                               header word ^start
```

### 10.3 Phases

| Card | Phase | Changes |
|---|---|---|
| da3c369c | Globals 1 (built) | Environment-owned slots, layout fingerprint, stored `FORMAT` bump recording the fingerprint and read slots. Transitional: `Run::bind` remains and writes into the slot layout. The verifier checks every global read against the recorded (slot, type). |
| 5885897e | Globals 2 (built) | `Globals` store with `set`/`get`, set flags, a word limit, runs reading the store read-only, `Run::bind` removed. Updates cli, compare, sockel, playground, benches (a one-store, many-formulas bench modelled on characterize) and docs. |
| 8823970e | Globals 3 (built) | `set_at`/`get_at` by path, reusing the references path type. Literal steps only, existing keys and indexes only. O(path + new value), plus O(log n) per map step. |
| e5e312bd | Globals 4 (built) | Capacity, growth and shrink. Map `insert`/`remove` (binary search plus a `copy_within` shift). List `push`/`insert`/`remove`. Bench: 1 000 single-entry updates on a 100 000-entry map versus a whole-map set. |
| ae875cb2 | Globals 5 (built) | Best-fit reuse of freed blocks, compaction at more than half free, `stats()` (live, spare, free, heap). |
| fbaa6f18 | Globals 6 (built) | `to_bytes`/`from_bytes` of values, `migrate` between layouts. |

They wait on each other in order. Globals 1 waited on this document, map
literals (f3b53baf) and references (b128c319), which all touch
`check.rs`/`program.rs`.

### 10.4 Decisions (lead, 2026-11-27)

| # | Question | Picked | Alternatives and why not |
|---|---|---|---|
| 1 | Slot granularity | One slot per global, width `width(ty)` | Flattened per field. It would make record fields directly addressable, but it ties the layout to every record's shape, so adding a field moves slots. Records are already one reference word. |
| 2 | Who owns name → slot | The `Environment`, the single source | Per program, as today. Offsets then differ per program, so no shared store is possible. |
| 3 | How a program knows its store | A layout fingerprint stored in the `Program` and checked at load | Matching names at every load (slower, and every program repeats it), or no check (unsafe: a slot of another type would be read as this one). |
| 4 | Fingerprint algorithm | Fixed and stable across processes | The table's `RandomState` seed differs per process. |
| 5 | Runtime between phases | Globals 1 keeps `Run::bind`, writing into the new slots | A single big-bang change. |
| 6 | Values per run | Read in place, read-only. Temporaries in scratch | Copy on load (the cost the store exists to remove). |
| 7 | Unset globals | A set flag per slot. Reading an unset global is a run error naming it | Default values (hide mistakes), or refusing to run unless all are set (a program may read only set ones). |
| 8 | Store limit | A word limit, `set` failing cleanly | Unbounded (unsafe for hosts storing user data). |
| 9 | Update paths | `Path` from References 2 (9.4), literal steps only | A separate path type. A dynamic step has no single target. |
| 10 | Missing key or index in `set_at` | Error. Inserting is Globals 4 | Upsert (blurs set and insert). |
| 11 | Container capacity | A header word before the entries, with the reference keeping (start, len) | Capacity in the reference word (changes the run-time layout and halves the address bits), or exact-size reallocation per update (O(n) per insert). |
| 12 | Growth and shrink | Double past capacity (min 4). Halve below a quarter | A fixed increment (quadratic total cost). Halving at a half (thrash). |
| 13 | Freeing | Immediate, as values share no parts | Reference counting or tracing GC (unneeded without sharing). |
| 14 | Reuse | Size-class free lists plus compaction at more than half free | Bump-only with periodic full rebuild (spiky). Free lists alone (fragmentation grows without bound). |
| 15 | Persistence | Values, re-verified on load, rebuilt densely | Raw words (fast, but it ties bytes to the in-memory layout and needs a word-level verifier). |
| 16 | Migration | Carry over by name with equal type. Record fields by name. A new field without a value leaves the global unset, reported | Refuse the whole store on any change (hostile to evolving sheets). Implicit defaults. |

**Taken while building Globals 2** (worker, 2026-11-27, within the card's
decisions):

| Question | Picked | Alternatives and why not |
|---|---|---|
| Where the store meets the run | `Machine::load(&program, &globals)`, the run borrowing the store | `run.run_with(&globals, host)` as the card sketched: load could not refuse a program of another layout, and every run entry point would take the store. |
| When an unset global fails | When `Instr::Global` reads it, as an error of the instruction | Checking every read global before the run: refuses a run that would not read it (`a && b`). |
| Set errors | `GlobalsError`, opaque, its frames shown against the store's names when made | `RunError`: its names resolve against a program, which a caller setting a value does not have, and another program's ids would name the wrong values. |
| "Simple free" | Exact-size free lists, reused by the next block of that size; the limit checked by matching the new value's block sizes against free and old blocks before changing anything | Bump only (a store replacing values grows until its limit); freeing only a block at the heap's end (order-dependent); checking the limit without reuse (a same-size replace fails at the limit). |
| What the store limit counts | The heap, freed blocks included; not the slots, which the environment bounds | Slots too: the limit would depend on how many values are declared. |
| `Memory::globals` | Removed, `FORMAT` 7 | Kept: it counted the slots as machine memory, which they no longer are. |
| The fingerprint fast path | Only for programs compiled here; a decoded program is checked read by read. **Superseded** (e3868667): no fast path at all, every program is checked read by read | For every program: stored bytes may keep the fingerprint and tamper the types, which reads a slot as another type (a fault). A compiled program's fingerprint can collide too, from an untrusted layout. |

**Taken while building Globals 3** (worker, 2026-11-27, within the card's
decisions):

| Question | Picked | Alternatives and why not |
|---|---|---|
| Options along a path | Stepped through when present, as references continue through `!` (9.3); an absent one is `NoneOnPath` | Refusing any path through an option: `Path` has no unwrap step, so a field of an `Option<record>` could not be set but by replacing the whole option. |
| A path without steps | `set`/`get` of the value, unset or not | An error: a host building paths would special-case the root. |
| Steps into an unset value | `NotSet`, an error | Treating it as a missing part: the cause is the value, not the step. |
| Cost | O(path + old part + new part), plus a binary search per key | O(path + new part) as the card sketched: freeing the old part's blocks needs its blocks, found by walking it. Replacing an `Int` in a 100 000-entry map is still O(log n). |
| How the error names the path | `while setting <path>` from `Path`'s `Display`, plus `at <prefix>` for a step error and `at <full path>` for a mismatch inside the value | Only `Seg`s: a failing step (a field the record lacks) has no `Seg`. |
| Key lookup | `memory::find_key` over `Words`, comparing a string's words with the key's bytes | Writing the key into the store to reuse the machine's `find_key`: it charges fuel and needs scratch memory. |

**Taken while building Globals 4** (worker, 2026-11-27, within the card's
decisions):

| Question | Picked | Alternatives and why not |
|---|---|---|
| The shape of `insert`/`remove` | One `insert(&path, &value)` and one `remove(&path)` for lists and maps, the path ending with the index or key; `push(&path_to_list, &value)`; `remove` gives the removed value | `insert(path_to_map, key, &value)` as the card sketched, with list versions beside it: two names for each operation, and a key passed apart from the path `set_at` already takes it in. |
| The room a `set` gives | Exactly the entries it writes, plus the header | At least 4, or a power of two: a set value of small lists (a map of records holding lists) would take up to four times its words, for growth most never have. Growth doubles from there. |
| An empty list or map | No block and no header; the first entry takes a block of 4 | A header-only block: a word for each empty list, and a capacity that says nothing. |
| How a shrink halves | In place: rewrite the header, free the block's second half | Moving to a new block of half the room, as the card sketched: it copies the entries and needs free words, so a remove could fail at the limit. |
| Where a grown block comes from | A new block, taken from the free lists or by bump, before the old one is freed | Growing in place when the block ends the heap: faster for the last list written, but a second path for little gain before Globals 5's compaction. |
| A missing key or index on `remove` | `NoSuchKey`/`IndexOutOfRange`, as `set_at` | Ignoring it (`Option`): a host removing what is not there has a stale view. |
| A path through an option to the list or map | Stepped through when present, as `set_at`'s steps are | Refusing it: `Path` has no unwrap step, so a list in an `Option` could not be pushed onto. |

**Taken while building Globals 5** (worker, 2026-11-27, within the card's
decisions):

| Question | Picked | Alternatives and why not |
|---|---|---|
| Size classes | A free list per exact size, a block taken from the smallest size that holds it (best fit, a `BTreeMap` range), the rest freed again | Power-of-two classes as the card sketched: a class holds blocks smaller than some requests in it, so a request either searches its class or is rounded up to the next one (up to twice the words, or a same-shaped replace no longer reusing its own blocks). A map keyed by size finds the best fit in a log. |
| How the limit is checked | The allocation itself, planned and logged before any word is written, undone when it does not fit | An estimate of it, as Globals 2's exact-size count was: with splitting, what fits depends on the order blocks are taken, and an estimate below it would fail mid-write, a fault. |
| When to compact | After an update that leaves more than half the heap free | When an operation hits the limit: it would move the values of an operation that then fails, and needs the path found again. |
| Compacting lists and maps | Keep their room | Trimming it to their length: the next insert would move them again. |
| Shrinking | In place, as Globals 4 does | Moving to a fresh block of half the room: it takes words, so a remove could fail at the limit; best fit and compaction take the freed tail again. |
| `stats()` | `live`, `spare`, `free` and `heap` words, by walking the values | Counters kept as values change: a walk is a check that no block is lost, which the tests use. |

**Taken while building Globals 6** (worker, 2026-11-27, within the card's
decisions):

| Question | Picked | Alternatives and why not |
|---|---|---|
| The stored value form | A flat list of parts in pre-order, each container with its count or field names | musli of a recursive `Value`: decoding hostile bytes would recurse as deep as they nest. A type-directed form without tags: smaller, but a value read against the wrong type could decode as garbage of the right shape instead of being refused. |
| Types in the bytes | None: the environment given decides each value's type | Storing each value's type: `from_bytes` would still have to refuse any other type, and `migrate` works between stores, which hold their types already. |
| Checking a read value | Build it (depth capped at `MAX_TYPE_DEPTH`, counts never reserved), then `set` it | A walk of its own over parts and type: a second type check beside `set`'s, which could drift from it. |
| A value `env` declares with another type, or does not declare | Refused, the whole read failing | Dropping it, as `migrate` does: `from_bytes` reads one layout's bytes; changes go through `migrate`. |
| The read store's limit | `DEFAULT_GLOBALS`, or `from_bytes_with_limit`; never from the bytes | Stored in the bytes: hostile bytes would pick their own limit. |
| When a record gains a field | Type level: the value is dropped whatever it holds, even when no record of the type is in it (an absent option, an empty list) | Value level, carrying values with no such record: whether a value survives would depend on what it holds now. |
| Which reason wins | A changed part type (`Retyped`, both whole types) over a new field (`NewField`, the record type and the field) | The first found: the order would depend on the walk. |
| Filling a new field | The caller, from the old value `Dropped` gives back, with `set` | A default per field or a fill callback: implicit defaults were refused (decision 16), and a callback is API this card does not need. |
| The migrated store | Built densely in the new layout, with the old store's limit | The new environment's default limit: a store that fit would no longer fit. |
| Errors | `GlobalsError`, `{:#}` ending `while reading stored values` | `StoreError` as programs: errors setting a value name the store's values, which only `GlobalsError` resolves. |

### 10.5 Questions raised while writing this

The lead decided each of these on 2026-11-27, taking the recommended option
(board rule). The phase cards carry the decisions.

- **Decided:** A, one address space split at a boundary (Globals 2). B,
  refuse redeclaring, with an ordered slot list in `Environment` (Globals 1).
  C, accept on a fingerprint match, or else when every read (name, slot,
  type) matches (Globals 1); the fingerprint match was later dropped as
  grounds to accept (e3868667, section 7). D, append-only environments, with removal as a
  new layout plus `migrate` (Globals 1/6). B and C are built (section 7):
  `DeclareKind::Redeclared`, and `Environment::accepts`.

- **A. Two memories in one run (Globals 2).** Today `Instr::Global` and every
  reference address one `words` slice. With a separate read-only store and
  scratch memory, a reference word must say which memory it points into.
  - *Recommended:* one address space split at a boundary. Store words take
    addresses `[0, store_len)` and scratch words follow. Reads dispatch on
    the address, and writes only ever go to scratch. This needs no change to
    the word layout, and the verifier's guarantees carry over.
  - *Alternatives:* a tag bit in references (costs address bits), or copying
    the read globals' parts into scratch (the cost the store removes).
  - The 32-bit address field caps store plus scratch at 2^32 words.
- **B. Declaration order and redeclaring (Globals 1).** Globals 1 says
  "redeclaring a name is an error, as today", but today `Environment::value`
  *replaces* an existing name's type. Also, `Environment.values` is a
  `BTreeMap` (name order), so it has no declaration order to assign slots by.
  Globals 1 must add an ordered slot list and decide redeclaration.
  - *Recommended:* refuse redeclaring with a new `DeclareError` kind, since
    slots never move.
  - *Alternative:* allow replacing only with an equal type.
- **C. Fingerprint versus read slots (Globals 1).** A whole-layout
  fingerprint makes appending any global invalidate every stored program,
  even ones that don't read it. Programs also record their read
  (name, slot, type).
  - *Recommended:* accept a program when its fingerprint matches (the fast
    path), or else when each read (name, slot, type) matches the store. Slots
    never move, so appending stays compatible.
  - *Alternative:* the strict fingerprint as decided, simpler but forcing
    recompiles.
- **D. Removed globals (Globals 1/6).** "Slots never move" means removing a
  global from an environment leaves a hole, or builds a new environment
  (a new layout, migrated with `migrate`).
  - *Recommended:* environments are append-only. Removal is a new layout plus
    `migrate`.
