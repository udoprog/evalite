//! Values set in a store for programs to read, and given back by them.

use std::cmp::Ordering;
use std::fmt;
use std::iter::FusedIterator;
use std::ops::Deref;
use std::slice;
use std::sync::Arc;

use crate::message::Found;
use crate::types::is_field_name;

/// A value set in a store for programs to read, or given back by one: an
/// `Int`, a `Bool`, a `String`, a list, a record, a map, or an option.
///
/// It is opaque. Build one with [`Value::int`], [`Value::bool`],
/// [`Value::string`], [`Value::list`], [`Value::record`], [`Value::map`],
/// [`Value::none`] and [`Value::some`] (or `From`), and read one back with the `as_*`
/// try-decoders, which give `None` when the value is of another shape and
/// never panic.
///
/// Decoding is a family of borrowing try-functions, one per shape, rather
/// than a single `decode::<T>()`: each one maps to one of evalite's types,
/// reads without copying, and nested values decode by chaining them inside
/// an `Option`-returning closure or function with `?`.
///
/// An `Option<T>` is [`Value::none`] or [`Value::some`] of a `T`, never a
/// bare `T`.
///
/// ```
/// use evalite::Value;
///
/// let health = Value::record([
///     ("boxes", Value::int(7)),
///     ("count", Value::list([Value::int(3), Value::int(1)])),
/// ]);
///
/// let count = health.field("count").and_then(Value::as_list);
/// let count: Option<Vec<i64>> = count.map(|c| c.iter().filter_map(Value::as_int).collect());
/// assert_eq!(count, Some(vec![3, 1]));
/// assert_eq!(health.to_string(), "{boxes: 7, count: [3, 1]}");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Value(pub(crate) Repr);

/// What a [`Value`] holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Repr {
    Int(i64),
    Bool(bool),
    String(String),
    List(Vec<Value>),
    /// A record's fields by name.
    Record(Record),
    /// An absent `Option<T>`.
    None,
    /// A present `Option<T>`.
    Some(Box<Value>),
    /// A map's entries, sorted by key with each key once: `Int`s, then
    /// `String`s, then any other keys, which fit no map, as given.
    Map(Vec<(Value, Value)>),
}

/// A record field's name: owned when a host built the record, shared with
/// the record type when it was read from memory, so a read copies no name
/// and a host's record costs no reference count.
#[derive(Clone)]
pub(crate) enum Name {
    Owned(Box<str>),
    Shared(Arc<str>),
}

impl Deref for Name {
    type Target = str;

    #[inline]
    fn deref(&self) -> &str {
        match self {
            Self::Owned(name) => name,
            Self::Shared(name) => name,
        }
    }
}

impl From<String> for Name {
    #[inline]
    fn from(name: String) -> Self {
        Self::Owned(name.into_boxed_str())
    }
}

impl From<&str> for Name {
    #[inline]
    fn from(name: &str) -> Self {
        Self::Owned(Box::from(name))
    }
}

impl PartialEq for Name {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl Eq for Name {}

impl PartialOrd for Name {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Name {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        (**self).cmp(&**other)
    }
}

impl fmt::Debug for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        (**self).fmt(f)
    }
}

/// A record's fields, sorted by name with each name once: a value read
/// from memory is built from its type's fields, which are in that order,
/// without a tree node per record.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Record(Vec<(Name, Value)>);

impl Record {
    /// Fields already sorted by name with each name once, as a record
    /// type's are.
    pub(crate) fn from_sorted(fields: Vec<(Name, Value)>) -> Self {
        Self(fields)
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    fn position(&self, name: &str) -> Result<usize, usize> {
        self.0.binary_search_by(|(n, _)| (**n).cmp(name))
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Value> {
        let n = self.position(name).ok()?;
        self.0.get(n).map(|(_, v)| v)
    }

    pub(crate) fn contains_key(&self, name: &str) -> bool {
        self.position(name).is_ok()
    }

    /// Set the field `name`, keeping the order: appending when it sorts
    /// last, as fields read in name order do.
    pub(crate) fn insert(&mut self, name: Name, value: Value) {
        if self.0.last().is_none_or(|(last, _)| *last < name) {
            self.0.push((name, value));
            return;
        }

        match self.position(&name) {
            Ok(n) => {
                if let Some(field) = self.0.get_mut(n) {
                    field.1 = value;
                }
            }
            Err(n) => self.0.insert(n, (name, value)),
        }
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&str, &Value) -> bool) {
        self.0.retain(|(n, v)| keep(n, v));
    }

    pub(crate) fn iter(&self) -> slice::Iter<'_, (Name, Value)> {
        self.0.iter()
    }

    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = (&str, &mut Value)> {
        self.0.iter_mut().map(|(n, v)| (&**n, v))
    }

    pub(crate) fn keys(&self) -> impl DoubleEndedIterator<Item = &Name> {
        self.0.iter().map(|(n, _)| n)
    }

    pub(crate) fn values(&self) -> impl DoubleEndedIterator<Item = &Value> {
        self.0.iter().map(|(_, v)| v)
    }
}

impl FromIterator<(Name, Value)> for Record {
    /// Sorted by name; of a name given twice the last is kept.
    fn from_iter<I: IntoIterator<Item = (Name, Value)>>(iter: I) -> Self {
        let mut fields = iter.into_iter().collect::<Vec<_>>();
        // Stable, so of a name given twice the last is last.
        fields.sort_by(|(a, _), (b, _)| a.cmp(b));

        let mut kept = Vec::<(Name, Value)>::with_capacity(fields.len());

        for (name, value) in fields {
            match kept.last_mut() {
                Some(last) if last.0 == name => last.1 = value,
                _ => kept.push((name, value)),
            }
        }

        Self(kept)
    }
}

impl fmt::Debug for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map()
            .entries(self.0.iter().map(|(n, v)| (n, v)))
            .finish()
    }
}

/// The order of map keys: `Int`s by value, then `String`s by their bytes,
/// then every other key, as equal.
pub(crate) fn key_order(a: &Value, b: &Value) -> Ordering {
    match (&a.0, &b.0) {
        (Repr::Int(a), Repr::Int(b)) => a.cmp(b),
        (Repr::String(a), Repr::String(b)) => a.cmp(b),
        (Repr::Int(_), _) => Ordering::Less,
        (_, Repr::Int(_)) => Ordering::Greater,
        (Repr::String(_), _) => Ordering::Less,
        (_, Repr::String(_)) => Ordering::Greater,
        _ => Ordering::Equal,
    }
}

/// Whether `a` and `b` are the same `Int` or `String` key.
fn same_key(a: &Value, b: &Value) -> bool {
    matches!(
        (&a.0, &b.0),
        (Repr::Int(_), Repr::Int(_)) | (Repr::String(_), Repr::String(_))
    ) && key_order(a, b) == Ordering::Equal
}

impl Value {
    /// An `Int`.
    ///
    /// ```
    /// use evalite::Value;
    ///
    /// assert_eq!(Value::int(i64::MIN).as_int(), Some(i64::MIN));
    /// assert_eq!(Value::int(i64::MAX).as_int(), Some(i64::MAX));
    /// assert_eq!(Value::int(3), Value::from(3));
    /// ```
    pub const fn int(value: i64) -> Self {
        Self(Repr::Int(value))
    }

    /// A `Bool`.
    ///
    /// ```
    /// use evalite::Value;
    ///
    /// assert_eq!(Value::bool(true).as_bool(), Some(true));
    /// assert_eq!(Value::bool(false), Value::from(false));
    /// ```
    pub const fn bool(value: bool) -> Self {
        Self(Repr::Bool(value))
    }

    /// A `String`.
    ///
    /// ```
    /// use evalite::Value;
    ///
    /// assert_eq!(Value::string("Essence").as_str(), Some("Essence"));
    /// assert_eq!(Value::string(String::from("a")), Value::from("a"));
    /// ```
    pub fn string(value: impl Into<String>) -> Self {
        Self(Repr::String(value.into()))
    }

    /// A list of these entries, which should all be of one type for it to
    /// be set; setting checks that.
    ///
    /// ```
    /// use evalite::Value;
    ///
    /// let list = Value::list([Value::int(1), Value::int(2)]);
    /// assert_eq!(list.as_list().map(<[Value]>::len), Some(2));
    /// assert_eq!(list.to_string(), "[1, 2]");
    /// ```
    pub fn list(entries: impl IntoIterator<Item = Value>) -> Self {
        Self(Repr::List(entries.into_iter().collect()))
    }

    /// A record of these fields. A name given twice keeps its last value.
    ///
    /// ```
    /// use evalite::Value;
    ///
    /// let record = Value::record([("boxes", Value::int(7)), ("Brawl (bar)", Value::int(1))]);
    /// assert_eq!(record.field("boxes"), Some(&Value::int(7)));
    /// assert_eq!(record.to_string(), r#"{"Brawl (bar)": 1, boxes: 7}"#);
    /// ```
    pub fn record<K>(fields: impl IntoIterator<Item = (K, Value)>) -> Self
    where
        K: Into<String>,
    {
        Self(Repr::Record(
            fields
                .into_iter()
                .map(|(k, v)| (Name::from(k.into()), v))
                .collect(),
        ))
    }

    /// A map of these entries, each a key and its value, which should be
    /// of the map type's key and value types for it to be set; setting
    /// checks that. A key given twice keeps its last value, and the entries are
    /// kept in key order, so two maps of the same entries are equal however
    /// they were given.
    ///
    /// ```
    /// use evalite::Value;
    ///
    /// let map = Value::map([
    ///     (Value::int(0x2A), Value::string("b")),
    ///     (Value::int(1), Value::string("a")),
    ///     (Value::int(0x2A), Value::string("c")),
    /// ]);
    /// assert_eq!(map.to_string(), r#"{1: "a", 42: "c"}"#);
    /// assert_eq!(map.as_map().map(<[_]>::len), Some(2));
    ///
    /// let named = Value::map([(Value::string("x"), Value::int(1))]);
    /// assert_eq!(named.to_string(), r#"{"x": 1}"#);
    /// ```
    pub fn map(entries: impl IntoIterator<Item = (Value, Value)>) -> Self {
        let mut entries = entries.into_iter().collect::<Vec<_>>();
        // Stable, so of a key given twice the last is last.
        entries.sort_by(|(a, _), (b, _)| key_order(a, b));

        let mut kept = Vec::<(Value, Value)>::with_capacity(entries.len());

        for (key, value) in entries {
            match kept.last_mut() {
                Some(last) if same_key(&last.0, &key) => last.1 = value,
                _ => kept.push((key, value)),
            }
        }

        Self(Repr::Map(kept))
    }

    /// An absent `Option<T>`.
    ///
    /// ```
    /// use evalite::Value;
    ///
    /// assert_eq!(Value::none().as_option(), Some(None));
    /// assert_eq!(Value::none().to_string(), "None");
    /// ```
    pub const fn none() -> Self {
        Self(Repr::None)
    }

    /// A present `Option<T>`.
    ///
    /// ```
    /// use evalite::Value;
    ///
    /// let value = Value::some(Value::int(2));
    /// assert_eq!(value.as_option(), Some(Some(&Value::int(2))));
    /// assert_eq!(value.to_string(), "Some(2)");
    /// ```
    pub fn some(value: Value) -> Self {
        Self(Repr::Some(Box::new(value)))
    }

    /// The `Int` it is, or `None` if it is anything else.
    ///
    /// ```
    /// use evalite::Value;
    ///
    /// assert_eq!(Value::int(-4).as_int(), Some(-4));
    /// assert_eq!(Value::int(i64::MIN).as_int(), Some(i64::MIN));
    /// assert_eq!(Value::int(i64::MAX).as_int(), Some(i64::MAX));
    ///
    /// assert_eq!(Value::bool(true).as_int(), None);
    /// assert_eq!(Value::string("1").as_int(), None);
    /// assert_eq!(Value::list([Value::int(1)]).as_int(), None);
    /// assert_eq!(Value::record([("a", Value::int(1))]).as_int(), None);
    /// assert_eq!(Value::none().as_int(), None);
    /// // An option is never its value: unwrap it with `as_option` first.
    /// assert_eq!(Value::some(Value::int(1)).as_int(), None);
    /// ```
    pub fn as_int(&self) -> Option<i64> {
        match self.0 {
            Repr::Int(n) => Some(n),
            _ => None,
        }
    }

    /// The `Bool` it is, or `None` if it is anything else.
    ///
    /// ```
    /// use evalite::Value;
    ///
    /// assert_eq!(Value::bool(true).as_bool(), Some(true));
    /// assert_eq!(Value::bool(false).as_bool(), Some(false));
    ///
    /// assert_eq!(Value::int(1).as_bool(), None);
    /// assert_eq!(Value::string("true").as_bool(), None);
    /// assert_eq!(Value::list([Value::bool(true)]).as_bool(), None);
    /// assert_eq!(Value::record([("a", Value::bool(true))]).as_bool(), None);
    /// assert_eq!(Value::none().as_bool(), None);
    /// assert_eq!(Value::some(Value::bool(true)).as_bool(), None);
    /// ```
    pub fn as_bool(&self) -> Option<bool> {
        match self.0 {
            Repr::Bool(b) => Some(b),
            _ => None,
        }
    }

    /// The `String` it is, or `None` if it is anything else.
    ///
    /// ```
    /// use evalite::Value;
    ///
    /// assert_eq!(Value::string("Brawl (bar)").as_str(), Some("Brawl (bar)"));
    /// assert_eq!(Value::string("").as_str(), Some(""));
    ///
    /// assert_eq!(Value::int(1).as_str(), None);
    /// assert_eq!(Value::bool(true).as_str(), None);
    /// assert_eq!(Value::list([Value::string("a")]).as_str(), None);
    /// assert_eq!(Value::record([("a", Value::string("a"))]).as_str(), None);
    /// assert_eq!(Value::none().as_str(), None);
    /// assert_eq!(Value::some(Value::string("a")).as_str(), None);
    /// ```
    pub fn as_str(&self) -> Option<&str> {
        match &self.0 {
            Repr::String(s) => Some(s),
            _ => None,
        }
    }

    /// The entries of the list it is, or `None` if it is anything else.
    ///
    /// ```
    /// use evalite::Value;
    ///
    /// // A `List<Option<Int>>`.
    /// let list = Value::list([Value::some(Value::int(i64::MAX)), Value::none()]);
    /// let entries: Option<Vec<Option<i64>>> = list
    ///     .as_list()
    ///     .and_then(|l| l.iter().map(|v| v.as_option().map(|o| o.and_then(Value::as_int))).collect());
    /// assert_eq!(entries, Some(vec![Some(i64::MAX), None]));
    ///
    /// assert_eq!(Value::list([]).as_list(), Some(&[][..]));
    ///
    /// assert_eq!(Value::int(1).as_list(), None);
    /// assert_eq!(Value::bool(true).as_list(), None);
    /// assert_eq!(Value::string("[1]").as_list(), None);
    /// assert_eq!(Value::record([("a", Value::list([]))]).as_list(), None);
    /// assert_eq!(Value::none().as_list(), None);
    /// assert_eq!(Value::some(Value::list([])).as_list(), None);
    /// ```
    pub fn as_list(&self) -> Option<&[Value]> {
        match &self.0 {
            Repr::List(items) => Some(items),
            _ => None,
        }
    }

    /// The fields of the record it is, by name in order, or `None` if it is
    /// anything else.
    ///
    /// ```
    /// use evalite::Value;
    ///
    /// let record = Value::record([("count", Value::list([Value::int(3)])), ("boxes", Value::int(7))]);
    /// let fields: Vec<(&str, String)> = record
    ///     .as_record()
    ///     .map(|fields| fields.map(|(name, value)| (name, value.to_string())).collect())
    ///     .unwrap_or_default();
    /// assert_eq!(fields, [("boxes", "7".to_owned()), ("count", "[3]".to_owned())]);
    /// assert_eq!(record.as_record().map(|f| f.len()), Some(2));
    ///
    /// assert!(Value::int(1).as_record().is_none());
    /// assert!(Value::bool(true).as_record().is_none());
    /// assert!(Value::string("{}").as_record().is_none());
    /// assert!(Value::list([]).as_record().is_none());
    /// assert!(Value::none().as_record().is_none());
    /// assert!(Value::some(Value::record([("a", Value::int(1))])).as_record().is_none());
    /// ```
    pub fn as_record(&self) -> Option<Fields<'_>> {
        match &self.0 {
            Repr::Record(fields) => Some(Fields {
                iter: fields.iter(),
            }),
            _ => None,
        }
    }

    /// The field `name` of the record it is, or `None` if it has no such
    /// field or is not a record.
    ///
    /// ```
    /// use evalite::Value;
    ///
    /// let health = Value::record([
    ///     ("boxes", Value::int(7)),
    ///     ("count", Value::list([Value::int(3), Value::int(i64::MIN)])),
    /// ]);
    /// assert_eq!(health.field("boxes").and_then(Value::as_int), Some(7));
    /// let last = health.field("count").and_then(Value::as_list).and_then(|c| c.last());
    /// assert_eq!(last.and_then(Value::as_int), Some(i64::MIN));
    ///
    /// assert_eq!(health.field("missing"), None);
    /// assert_eq!(Value::int(1).field("boxes"), None);
    /// assert_eq!(Value::bool(true).field("boxes"), None);
    /// assert_eq!(Value::string("boxes").field("boxes"), None);
    /// assert_eq!(Value::list([]).field("boxes"), None);
    /// assert_eq!(Value::none().field("boxes"), None);
    /// assert_eq!(Value::some(health.clone()).field("boxes"), None);
    /// ```
    pub fn field(&self, name: &str) -> Option<&Value> {
        match &self.0 {
            Repr::Record(fields) => fields.get(name),
            _ => None,
        }
    }

    /// The entries of the map it is, each a key and its value, in key
    /// order, or `None` if it is anything else.
    ///
    /// ```
    /// use evalite::Value;
    ///
    /// let map = Value::map([(Value::int(7), Value::bool(true)), (Value::int(-1), Value::bool(false))]);
    /// let keys: Vec<i64> = map
    ///     .as_map()
    ///     .map(|entries| entries.iter().filter_map(|(k, _)| k.as_int()).collect())
    ///     .unwrap_or_default();
    /// assert_eq!(keys, [-1, 7]);
    ///
    /// assert_eq!(Value::map([]).as_map(), Some(&[][..]));
    /// assert!(Value::list([]).as_map().is_none());
    /// assert!(Value::record([("a", Value::int(1))]).as_map().is_none());
    /// ```
    pub fn as_map(&self) -> Option<&[(Value, Value)]> {
        match &self.0 {
            Repr::Map(entries) => Some(entries),
            _ => None,
        }
    }

    /// The option it is: `Some(None)` when absent, `Some(Some(value))` when
    /// present, and `None` if it is not an option.
    ///
    /// ```
    /// use evalite::Value;
    ///
    /// assert_eq!(Value::none().as_option(), Some(None));
    /// let some = Value::some(Value::int(i64::MIN));
    /// assert_eq!(some.as_option().flatten().and_then(Value::as_int), Some(i64::MIN));
    ///
    /// // An `Option<List<Int>>`.
    /// let some = Value::some(Value::list([Value::int(1)]));
    /// assert_eq!(some.as_option().flatten().and_then(Value::as_list).map(<[Value]>::len), Some(1));
    ///
    /// assert_eq!(Value::int(1).as_option(), None);
    /// assert_eq!(Value::bool(false).as_option(), None);
    /// assert_eq!(Value::string("none").as_option(), None);
    /// assert_eq!(Value::list([]).as_option(), None);
    /// assert_eq!(Value::record([("a", Value::none())]).as_option(), None);
    /// ```
    pub fn as_option(&self) -> Option<Option<&Value>> {
        match &self.0 {
            Repr::None => Some(None),
            Repr::Some(value) => Some(Some(value)),
            _ => None,
        }
    }

    /// What it is, as an error names it.
    pub(crate) fn describe(&self) -> Found {
        match self.0 {
            Repr::Int(_) => Found::Int,
            Repr::Bool(_) => Found::Bool,
            Repr::String(_) => Found::String,
            Repr::List(_) => Found::List,
            Repr::Record(_) => Found::Record,
            Repr::None => Found::None,
            Repr::Some(_) => Found::Some,
            Repr::Map(_) => Found::Map,
        }
    }
}

/// The fields of a record [`Value`], by name in order, from
/// [`Value::as_record`].
///
/// ```
/// use evalite::Value;
///
/// let record = Value::record([("b", Value::int(2)), ("a", Value::int(1))]);
/// let mut fields = record.as_record().into_iter().flatten();
/// assert_eq!(fields.next(), Some(("a", &Value::int(1))));
/// assert_eq!(fields.next(), Some(("b", &Value::int(2))));
/// assert_eq!(fields.next(), None);
/// ```
#[derive(Debug, Clone)]
pub struct Fields<'a> {
    iter: slice::Iter<'a, (Name, Value)>,
}

impl<'a> Iterator for Fields<'a> {
    type Item = (&'a str, &'a Value);

    fn next(&mut self) -> Option<Self::Item> {
        let (name, value) = self.iter.next()?;
        Some((&**name, value))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.iter.size_hint()
    }
}

impl DoubleEndedIterator for Fields<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        let (name, value) = self.iter.next_back()?;
        Some((&**name, value))
    }
}

impl ExactSizeIterator for Fields<'_> {}

impl FusedIterator for Fields<'_> {}

impl From<i64> for Value {
    /// An `Int`, as [`Value::int`].
    fn from(value: i64) -> Self {
        Self::int(value)
    }
}

impl From<bool> for Value {
    /// A `Bool`, as [`Value::bool`].
    fn from(value: bool) -> Self {
        Self::bool(value)
    }
}

impl From<&str> for Value {
    /// A `String`, as [`Value::string`].
    fn from(value: &str) -> Self {
        Self::string(value)
    }
}

impl From<String> for Value {
    /// A `String`, as [`Value::string`].
    fn from(value: String) -> Self {
        Self::string(value)
    }
}

enum Piece<'a> {
    Value(&'a Value),
    Text(&'static str),
    Key(&'a str),
}

impl fmt::Display for Value {
    /// Values as evalite writes them: `3`, `true`, `"Brawl"`, `[1, 2]`,
    /// `{athletics: 2, "Brawl (bar)": 1}`, maps as `{1: "a", 42: "b"}`,
    /// `none` and `some(2)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut stack = vec![Piece::Value(self)];

        while let Some(piece) = stack.pop() {
            match piece {
                Piece::Text(text) => f.write_str(text)?,
                Piece::Key(name) if is_field_name(name) => write!(f, "{name}: ")?,
                Piece::Key(name) => {
                    write_string(f, name)?;
                    f.write_str(": ")?;
                }
                Piece::Value(value) => match &value.0 {
                    Repr::Int(n) => write!(f, "{n}")?,
                    Repr::Bool(b) => write!(f, "{b}")?,
                    Repr::String(s) => write_string(f, s)?,
                    Repr::None => f.write_str("None")?,
                    Repr::Some(value) => {
                        f.write_str("Some(")?;
                        stack.push(Piece::Text(")"));
                        stack.push(Piece::Value(value));
                    }
                    Repr::List(items) => {
                        f.write_str("[")?;
                        stack.push(Piece::Text("]"));

                        for (n, item) in items.iter().enumerate().rev() {
                            stack.push(Piece::Value(item));

                            if n > 0 {
                                stack.push(Piece::Text(", "));
                            }
                        }
                    }
                    Repr::Map(entries) => {
                        f.write_str("{")?;
                        stack.push(Piece::Text("}"));

                        for (n, (key, value)) in entries.iter().enumerate().rev() {
                            stack.push(Piece::Value(value));
                            stack.push(Piece::Text(": "));
                            stack.push(Piece::Value(key));

                            if n > 0 {
                                stack.push(Piece::Text(", "));
                            }
                        }
                    }
                    Repr::Record(fields) => {
                        f.write_str("{")?;
                        stack.push(Piece::Text("}"));

                        for (n, (name, value)) in fields.iter().enumerate().rev() {
                            stack.push(Piece::Value(value));
                            stack.push(Piece::Key(name));

                            if n > 0 {
                                stack.push(Piece::Text(", "));
                            }
                        }
                    }
                },
            }
        }

        Ok(())
    }
}

/// `s` in quotes, escaping `"` and `\\`, as [`Value::parse`] and
/// [`Type::parse`](crate::Type::parse) read it back.
pub(crate) fn write_string(f: &mut fmt::Formatter<'_>, s: &str) -> fmt::Result {
    f.write_str("\"")?;

    for c in s.chars() {
        match c {
            '"' => f.write_str("\\\"")?,
            '\\' => f.write_str("\\\\")?,
            c => write!(f, "{c}")?,
        }
    }

    f.write_str("\"")
}
