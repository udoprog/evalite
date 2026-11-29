use std::borrow::Cow;
use std::fmt;

use crate::memory::{self, Fuel, Words};
use crate::types::{TypeId, TypeNode, Types};
use crate::value::Value;
use crate::word::Word;

/// A value held in a [`Globals`](crate::Globals) store, read in place:
/// each method reads only the words it needs, so a host inspecting part of
/// a large value builds no [`Value`] for the rest of it.
///
/// Made by [`Globals::get_ref`](crate::Globals::get_ref), and for a run's
/// value by [`Run::run_ref`](crate::Run::run_ref). Each method gives `None`
/// when the value is not of the kind it reads.
///
/// ```
/// use evalite::{Environment, Globals, Type, Value};
///
/// let mut env = Environment::new();
/// let skill = Type::record([("dots", Type::int()), ("tags", Type::list(Type::string()))]);
/// env.value("skills", Type::map(Type::string(), skill))?;
///
/// let mut globals = Globals::new(&env);
/// let skill = |dots, tag: &str| {
///     Value::record([("dots", Value::int(dots)), ("tags", Value::list([Value::string(tag)]))])
/// };
/// globals.set("skills", &Value::map([
///     (Value::string("brawl"), skill(2, "fists")),
///     (Value::string("occult"), skill(3, "ghosts")),
/// ]))?;
///
/// let skills = globals.get_ref("skills").ok_or("not set")?;
/// let occult = skills.key(&Value::string("occult")).ok_or("no key")?;
/// assert_eq!(occult.field("dots").and_then(|d| d.as_int()), Some(3));
/// let tag = occult.field("tags").and_then(|t| t.index(0));
/// assert_eq!(tag.and_then(|t| t.string()).as_deref(), Some("ghosts"));
///
/// let dots: i64 = skills.entries().filter_map(|(_, s)| s.field("dots")?.as_int()).sum();
/// assert_eq!(dots, 5);
/// assert_eq!(skills.to_value(), globals.get("skills"));
/// # Ok::<_, Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Copy)]
pub struct ValueRef<'a> {
    words: Mem<'a>,
    types: &'a Types,
    at: usize,
    ty: TypeId,
}

/// Where a [`ValueRef`] reads: a store's words, or a run's.
#[derive(Clone, Copy)]
enum Mem<'a> {
    Store(&'a [Word]),
    Run(&'a RunWords<'a>),
}

/// The words a run's value is read from: the store's, then the machine's
/// after them.
#[derive(Debug)]
pub(crate) struct RunWords<'a> {
    store: &'a [Word],
    words: &'a [Word],
    /// The steps reading the value whole may spend: a run's value may
    /// refer to a part many times, so its parts are not bounded by the
    /// words it takes.
    fuel: u64,
}

impl<'a> RunWords<'a> {
    pub(crate) fn new(store: &'a [Word], words: &'a [Word], fuel: u64) -> Self {
        Self { store, words, fuel }
    }

    fn part(&self, at: usize, n: usize) -> Option<&'a [Word]> {
        match at.checked_sub(self.store.len()) {
            Some(at) => self.words.slice(at, n),
            None => self.store.slice(at, n),
        }
    }
}

impl Mem<'_> {
    fn fuel(&self) -> u64 {
        match self {
            Mem::Store(_) => u64::MAX,
            Mem::Run(run) => run.fuel,
        }
    }
}

impl<'a> Mem<'a> {
    #[inline]
    fn part(&self, at: usize, n: usize) -> Option<&'a [Word]> {
        match self {
            Mem::Store(words) => words.slice(at, n),
            Mem::Run(run) => run.part(at, n),
        }
    }
}

impl Words for Mem<'_> {
    #[inline]
    fn word(&self, at: usize) -> Option<Word> {
        match self {
            Mem::Store(words) => words.get(at).copied(),
            Mem::Run(run) => match at.checked_sub(run.store.len()) {
                Some(at) => run.words.get(at).copied(),
                None => run.store.get(at).copied(),
            },
        }
    }

    fn end(&self) -> usize {
        match self {
            Mem::Store(words) => words.len(),
            Mem::Run(run) => run.store.len().saturating_add(run.words.len()),
        }
    }

    #[inline]
    fn slice(&self, at: usize, n: usize) -> Option<&[Word]> {
        self.part(at, n)
    }
}

impl<'a> ValueRef<'a> {
    /// The value at `at` in a store's `words`.
    pub(crate) fn new(words: &'a [Word], types: &'a Types, at: usize, ty: TypeId) -> Self {
        Self {
            words: Mem::Store(words),
            types,
            at,
            ty,
        }
    }

    /// The value at `at` in a run's `words`.
    pub(crate) fn in_run(words: &'a RunWords<'a>, types: &'a Types, at: usize, ty: TypeId) -> Self {
        Self {
            words: Mem::Run(words),
            types,
            at,
            ty,
        }
    }

    #[inline]
    fn node(&self) -> Option<&'a TypeNode> {
        self.types.get(self.ty)
    }

    #[inline]
    fn word(&self) -> Option<Word> {
        self.words.word(self.at)
    }

    #[inline]
    fn at(&self, at: usize, ty: TypeId) -> Self {
        Self { at, ty, ..*self }
    }

    /// The `Int` it is.
    #[inline]
    pub fn as_int(&self) -> Option<i64> {
        match self.node()? {
            TypeNode::Int => Some(self.word()?.as_int()),
            _ => None,
        }
    }

    /// The `Bool` it is.
    #[inline]
    pub fn as_bool(&self) -> Option<bool> {
        match self.node()? {
            TypeNode::Bool => self.word()?.as_bool().ok(),
            _ => None,
        }
    }

    /// The `String` it is, borrowed in place where the target allows it
    /// (little-endian), else copied out.
    #[inline]
    pub fn string(&self) -> Option<Cow<'a, str>> {
        match self.node()? {
            TypeNode::String => {
                let (at, len) = self.word()?.as_reference().ok()?;
                let packed = self.words.part(at, len.div_ceil(8))?;
                memory::packed_str(packed, len).ok()
            }
            _ => None,
        }
    }

    /// The option it is: `Some(None)` when absent, `Some(Some(value))`
    /// when present.
    #[inline]
    pub fn option(&self) -> Option<Option<Self>> {
        let TypeNode::Option(inner) = self.node()? else {
            return None;
        };

        let word = self.word()?;

        if self.types.tagged(self.ty).is_some() {
            if !word.as_bool().ok()? {
                return Some(None);
            }

            return Some(Some(self.at(self.at.checked_add(1)?, *inner)));
        }

        if word.is_none() {
            return Some(None);
        }

        Some(Some(self.at(self.at, *inner)))
    }

    /// The field `name` of the record it is.
    #[inline]
    pub fn field(&self, name: &str) -> Option<Self> {
        let (offset, field) = self.types.field_named(self.ty, name)?;
        let (start, _) = self.word()?.as_reference().ok()?;
        Some(self.at(start.checked_add(offset)?, field.ty))
    }

    /// The fields of the record it is, in name order.
    #[inline]
    pub fn fields(&self) -> Option<impl ExactSizeIterator<Item = (&'a str, Self)> + 'a> {
        let TypeNode::Record(fields) = self.node()? else {
            return None;
        };

        let (start, _) = self.word()?.as_reference().ok()?;
        let this = *self;

        Some(
            fields
                .iter()
                .zip(self.types.offsets(self.ty))
                .map(move |(field, offset)| {
                    (
                        &*field.name,
                        this.at(start.saturating_add(*offset), field.ty),
                    )
                }),
        )
    }

    /// The entries of the list it is, or of the map it is.
    #[inline]
    pub fn len(&self) -> Option<usize> {
        match self.node()? {
            TypeNode::List(_) | TypeNode::Map { .. } => Some(self.word()?.as_reference().ok()?.1),
            _ => None,
        }
    }

    /// Whether the list or map it is has no entries.
    #[inline]
    pub fn is_empty(&self) -> Option<bool> {
        self.len().map(|len| len == 0)
    }

    /// The entry `n` of the list it is.
    #[inline]
    pub fn index(&self, n: usize) -> Option<Self> {
        let TypeNode::List(entry) = self.node()? else {
            return None;
        };

        let (start, len) = self.word()?.as_reference().ok()?;

        if n >= len {
            return None;
        }

        let at = n
            .checked_mul(self.types.width(*entry))?
            .checked_add(start)?;
        Some(self.at(at, *entry))
    }

    /// The entries of the list it is, in order; empty if it is not a list.
    #[inline]
    pub fn items(&self) -> impl ExactSizeIterator<Item = Self> + 'a {
        let (start, len, width, entry) = match self.node() {
            Some(TypeNode::List(entry)) => match self.word().map(Word::as_reference) {
                Some(Ok((start, len))) => (start, len, self.types.width(*entry), *entry),
                _ => (0, 0, 0, self.ty),
            },
            _ => (0, 0, 0, self.ty),
        };

        let this = *self;
        (0..len).map(move |n| this.at(n.saturating_mul(width).saturating_add(start), entry))
    }

    /// The value of `key` in the map it is, found by binary search.
    #[inline]
    pub fn key(&self, key: &Value) -> Option<Self> {
        let TypeNode::Map { value, .. } = self.node()? else {
            return None;
        };

        let (start, len) = self.word()?.as_reference().ok()?;
        let stride = self.types.width(*value).saturating_add(1);
        let at = memory::find_key(&self.words, start, len, stride, key).ok()??;
        Some(self.at(at.checked_add(1)?, *value))
    }

    /// The entries of the map it is, each a key and its value, in key
    /// order; empty if it is not a map.
    #[inline]
    pub fn entries(&self) -> impl ExactSizeIterator<Item = (Self, Self)> + 'a {
        let (start, len, stride, key, value) = match self.node() {
            Some(TypeNode::Map { key, value }) => match self.word().map(Word::as_reference) {
                Some(Ok((start, len))) => {
                    let stride = self.types.width(*value).saturating_add(1);
                    (start, len, stride, *key, *value)
                }
                _ => (0, 0, 0, self.ty, self.ty),
            },
            _ => (0, 0, 0, self.ty, self.ty),
        };

        let this = *self;

        (0..len).map(move |n| {
            let at = n.saturating_mul(stride).saturating_add(start);
            (this.at(at, key), this.at(at.saturating_add(1), value))
        })
    }

    /// The whole value, built as [`Globals::get`](crate::Globals::get)
    /// builds it. A run's value spends at most the fuel the run had left,
    /// as [`Run::run`](crate::Run::run) does to read it, and is `None`
    /// past that.
    pub fn to_value(&self) -> Option<Value> {
        let mut fuel = Fuel::new(self.words.fuel());
        memory::read(&self.words, self.types, self.at, self.ty, &mut fuel).ok()
    }
}

impl fmt::Debug for ValueRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.to_value() {
            Some(value) => value.fmt(f),
            None => f.write_str("<unreadable>"),
        }
    }
}
