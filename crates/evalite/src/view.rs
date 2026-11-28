use std::fmt;

use crate::memory::{self, Fuel};
use crate::types::{TypeId, TypeNode, Types};
use crate::value::Value;
use crate::word::Word;

/// A value held in a [`Globals`](crate::Globals) store, read in place:
/// each method reads only the words it needs, so a host inspecting part of
/// a large value builds no [`Value`] for the rest of it.
///
/// Made by [`Globals::get_ref`](crate::Globals::get_ref). Each method
/// gives `None` when the value is not of the kind it reads.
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
    words: &'a [Word],
    types: &'a Types,
    at: usize,
    ty: TypeId,
}

impl<'a> ValueRef<'a> {
    pub(crate) fn new(words: &'a [Word], types: &'a Types, at: usize, ty: TypeId) -> Self {
        Self {
            words,
            types,
            at,
            ty,
        }
    }

    fn node(&self) -> Option<&'a TypeNode> {
        self.types.get(self.ty)
    }

    fn word(&self) -> Option<Word> {
        self.words.get(self.at).copied()
    }

    fn at(&self, at: usize, ty: TypeId) -> Self {
        Self { at, ty, ..*self }
    }

    /// The `Int` it is.
    pub fn as_int(&self) -> Option<i64> {
        match self.node()? {
            TypeNode::Int => Some(self.word()?.as_int()),
            _ => None,
        }
    }

    /// The `Bool` it is.
    pub fn as_bool(&self) -> Option<bool> {
        match self.node()? {
            TypeNode::Bool => self.word()?.as_bool().ok(),
            _ => None,
        }
    }

    /// The `String` it is, copied out of the store.
    pub fn string(&self) -> Option<String> {
        match self.node()? {
            TypeNode::String => {
                let (at, len) = self.word()?.as_reference().ok()?;
                memory::string(self.words, at, len).ok()
            }
            _ => None,
        }
    }

    /// The option it is: `Some(None)` when absent, `Some(Some(value))`
    /// when present.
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
    pub fn field(&self, name: &str) -> Option<Self> {
        let (offset, field) = self.types.field_named(self.ty, name)?;
        let (start, _) = self.word()?.as_reference().ok()?;
        Some(self.at(start.checked_add(offset)?, field.ty))
    }

    /// The fields of the record it is, in name order.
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
    pub fn len(&self) -> Option<usize> {
        match self.node()? {
            TypeNode::List(_) | TypeNode::Map { .. } => Some(self.word()?.as_reference().ok()?.1),
            _ => None,
        }
    }

    /// Whether the list or map it is has no entries.
    pub fn is_empty(&self) -> Option<bool> {
        self.len().map(|len| len == 0)
    }

    /// The entry `n` of the list it is.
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
    pub fn key(&self, key: &Value) -> Option<Self> {
        let TypeNode::Map { value, .. } = self.node()? else {
            return None;
        };

        let (start, len) = self.word()?.as_reference().ok()?;
        let stride = self.types.width(*value).saturating_add(1);
        let at = memory::find_key(self.words, start, len, stride, key).ok()??;
        Some(self.at(at.checked_add(1)?, *value))
    }

    /// The entries of the map it is, each a key and its value, in key
    /// order; empty if it is not a map.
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
    /// builds it.
    pub fn to_value(&self) -> Option<Value> {
        let mut fuel = Fuel::UNLIMITED;
        memory::read(self.words, self.types, self.at, self.ty, &mut fuel).ok()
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
