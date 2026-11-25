//! [`Entries`]: a map's entries, or a struct's or an instance's fields, held as a sorted
//! list.

use std::fmt;
use std::ops::Index;
use std::slice;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::Value;

/// One entry: its key, and its value.
type Entry = (String, Value);

/// A borrowed entry as a map yields one.
type EntryRef<'a> = (&'a String, &'a Value);

/// An iterator over an [`Entries`]' entries, in key order.
type Iter<'a> = std::iter::Map<slice::Iter<'a, Entry>, fn(&'a Entry) -> EntryRef<'a>>;

/// A map's entries, or a struct's or an instance's fields (§4.1, §5.8, §5.11): each key
/// once, in byte-wise order, as a sorted list. A `BTreeMap` allocates a whole node of
/// eleven slots for its first key, about 900 bytes, so a map nested 100 deep would hold
/// that much at each level; this holds one slot an entry.
///
/// Reads are a `BTreeMap`'s: [`get`](Self::get) by binary search, iteration in key order,
/// equality entry by entry, and the same `Debug` text.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct Entries(Vec<Entry>);

impl Entries {
    /// No entries.
    #[must_use]
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    /// Entries from pairs in written order, the first of a key written twice kept, as a
    /// map literal keeps it (§4.1), with no room to spare.
    #[must_use]
    pub fn first_wins(mut pairs: Vec<Entry>) -> Self {
        // A stable sort keeps a key's writings in order, so `dedup_by` keeps the first.
        pairs.sort_by(|(a, _), (b, _)| a.cmp(b));
        pairs.dedup_by(|(later, _), (earlier, _)| later == earlier);
        // A pushed list holds four slots for one entry.
        pairs.shrink_to_fit();
        Self(pairs)
    }

    /// How many entries there are.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The value at `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.find(key).ok().map(|at| &self.0[at].1)
    }

    /// The value at `key`, to change.
    pub fn get_mut(&mut self, key: &str) -> Option<&mut Value> {
        self.find(key).ok().map(|at| &mut self.0[at].1)
    }

    /// Whether `key` has an entry.
    #[must_use]
    pub fn contains_key(&self, key: &str) -> bool {
        self.find(key).is_ok()
    }

    /// Sets `key` to `value`, returning the value it replaced. Each call moves the entries
    /// after it, so build a wide one by collecting.
    pub fn insert(&mut self, key: String, value: Value) -> Option<Value> {
        match self.find(&key) {
            Ok(at) => Some(std::mem::replace(&mut self.0[at].1, value)),
            Err(at) => {
                self.0.insert(at, (key, value));
                None
            }
        }
    }

    /// Takes the value at `key` out.
    pub fn remove(&mut self, key: &str) -> Option<Value> {
        self.find(key).ok().map(|at| self.0.remove(at).1)
    }

    /// The entries, in key order.
    pub fn iter(&self) -> Iter<'_> {
        self.0.iter().map(split)
    }

    /// The keys, in order.
    pub fn keys(&self) -> impl ExactSizeIterator<Item = &String> {
        self.0.iter().map(|(key, _)| key)
    }

    /// The values, in their keys' order.
    pub fn values(&self) -> impl ExactSizeIterator<Item = &Value> {
        self.0.iter().map(|(_, value)| value)
    }

    /// Where `key` is, or where it would go.
    fn find(&self, key: &str) -> Result<usize, usize> {
        self.0.binary_search_by(|(at, _)| at.as_str().cmp(key))
    }
}

/// The later of a key written twice wins, as a `BTreeMap` collected keeps it.
impl FromIterator<Entry> for Entries {
    fn from_iter<I: IntoIterator<Item = Entry>>(iter: I) -> Self {
        let mut pairs: Vec<Entry> = iter.into_iter().collect();
        pairs.reverse();
        Self::first_wins(pairs)
    }
}

/// The later of a key written twice wins, the added pair over the one already there, as
/// `BTreeMap::extend` keeps it. The entries are collected again rather than inserted one by
/// one, since each insert moves the entries after it.
impl Extend<Entry> for Entries {
    fn extend<I: IntoIterator<Item = Entry>>(&mut self, iter: I) {
        let held = std::mem::take(&mut self.0);
        *self = held.into_iter().chain(iter).collect();
    }
}

impl<const N: usize> From<[Entry; N]> for Entries {
    fn from(pairs: [Entry; N]) -> Self {
        pairs.into_iter().collect()
    }
}

impl IntoIterator for Entries {
    type Item = Entry;
    type IntoIter = std::vec::IntoIter<Entry>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a> IntoIterator for &'a Entries {
    type Item = EntryRef<'a>;
    type IntoIter = Iter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// The value at a key, which must have an entry, as a `BTreeMap` indexes.
impl Index<&str> for Entries {
    type Output = Value;

    fn index(&self, index: &str) -> &Value {
        self.get(index).expect("no entry found for key")
    }
}

/// As a `BTreeMap` of the same entries prints.
impl fmt::Debug for Entries {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

/// Written as the sorted list of pairs, so the text is the same however the entries were built.
impl Serialize for Entries {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

/// Read back through [`Entries::first_wins`], so the entries are sorted with each key once
/// whatever the text held.
impl<'de> Deserialize<'de> for Entries {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::<Entry>::deserialize(deserializer).map(Self::first_wins)
    }
}

/// An entry as a map yields it.
fn split((key, value): &Entry) -> EntryRef<'_> {
    (key, value)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn int(n: i64) -> Value {
        Value::Int(n)
    }

    /// Keys out of order, a wide and an empty one, and `a` written twice.
    fn pairs() -> Vec<Entry> {
        vec![
            ("z".into(), int(1)),
            ("a".into(), int(2)),
            ("日本 ✓".into(), Value::List(vec![int(3)])),
            (String::new(), Value::Map(Entries::new())),
            ("a".into(), int(4)),
        ]
    }

    #[test]
    fn collecting_sorts_byte_wise_and_keeps_the_later_of_a_key() {
        let entries: Entries = pairs().into_iter().collect();
        assert_eq!(
            entries.keys().map(String::as_str).collect::<Vec<_>>(),
            ["", "a", "z", "日本 ✓"]
        );
        assert_eq!(entries.get("a"), Some(&int(4)));
        assert_eq!(entries.len(), 4);
    }

    #[test]
    fn first_wins_keeps_the_earlier_of_a_key_with_no_room_to_spare() {
        let entries = Entries::first_wins(pairs());
        assert_eq!(entries.get("a"), Some(&int(2)));
        assert_eq!(entries.0.capacity(), entries.len());
        // Room for four, as a literal's first push reserves.
        let mut one = Vec::with_capacity(4);
        one.push(("k".to_owned(), int(1)));
        assert_eq!(Entries::first_wins(one).0.capacity(), 1);
    }

    #[test]
    fn insert_and_remove_keep_the_order_and_find_each_key() {
        let mut entries = Entries::new();
        assert!(entries.is_empty());
        for (key, value) in pairs() {
            entries.insert(key, value);
        }
        assert_eq!(entries, pairs().into_iter().collect());
        assert_eq!(entries.insert("a".into(), int(5)), Some(int(4)));
        assert_eq!(entries.remove("z"), Some(int(1)));
        assert_eq!(entries.remove("z"), None);
        assert!(!entries.contains_key("z"));
        assert_eq!(
            entries
                .iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>(),
            ["", "a", "日本 ✓"]
        );
        for (key, value) in &entries {
            assert_eq!(entries.get(key), Some(value));
            assert_eq!(&entries[key.as_str()], value);
        }
        assert_eq!(entries.get("missing"), None);
    }

    #[test]
    fn extend_keeps_the_later_of_a_key_as_a_btree_map_does() {
        // Split the pairs so a key is written on both sides of the extend and twice after it.
        let pairs = pairs();
        let (held, added) = pairs.split_at(2);
        let mut entries: Entries = held.iter().cloned().collect();
        let mut map: BTreeMap<String, Value> = held.iter().cloned().collect();
        let added = [added, &[("z".into(), int(9)), ("z".into(), int(10))]].concat();
        entries.extend(added.iter().cloned());
        map.extend(added.iter().cloned());
        assert_eq!(entries, map.clone().into_iter().collect());
        assert_eq!(format!("{entries:?}"), format!("{map:?}"));
        assert_eq!(entries.get("a"), Some(&int(4)));
        assert_eq!(entries.get("z"), Some(&int(10)));
        let mut empty = Entries::new();
        empty.extend([]);
        assert!(empty.is_empty());
    }

    #[test]
    fn entries_written_out_of_order_with_a_repeat_read_back_as_first_wins() {
        let text = serde_json::to_string(&pairs()).unwrap();
        let read: Entries = serde_json::from_str(&text).unwrap();
        assert_eq!(read, Entries::first_wins(pairs()));
        assert_eq!(read.get("a"), Some(&int(2)));
        assert_eq!(read.0.capacity(), read.len());
        let again: Entries = serde_json::from_str(&serde_json::to_string(&read).unwrap()).unwrap();
        assert_eq!(again, read);
    }

    /// Failure messages and any `{:?}` text read as they did when the entries were a
    /// `BTreeMap`.
    #[test]
    fn debug_prints_as_a_btree_map_of_the_same_entries() {
        let map: BTreeMap<String, Value> = pairs().into_iter().collect();
        let entries: Entries = pairs().into_iter().collect();
        assert_eq!(format!("{entries:?}"), format!("{map:?}"));
        assert_eq!(format!("{entries:#?}"), format!("{map:#?}"));
        assert_eq!(
            entries.values().collect::<Vec<_>>(),
            map.values().collect::<Vec<_>>()
        );
        assert_eq!(format!("{:?}", Entries::new()), "{}");
    }
}
