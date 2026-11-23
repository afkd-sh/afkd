//! The lexical frames of a code walk's locals, parameters and loop variables, indexed by
//! name, so that looking a name up, or checking a declaration against its block, is a
//! probe and not a scan of every binding in scope. The resolver and the checker each
//! keep a stack of these, with bindings of their own.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

/// A binding a frame holds: what it is looked up by.
pub(crate) trait Named<'p> {
    fn name(&self) -> &'p str;
}

/// A name hashed and compared up to ASCII case, as the case-only checks (§2.4) read
/// names, with no lowercase copy made.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Folded<'p>(pub(crate) &'p str);

impl PartialEq for Folded<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.0.eq_ignore_ascii_case(other.0)
    }
}

impl Eq for Folded<'_> {}

impl Hash for Folded<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        for byte in self.0.bytes() {
            state.write_u8(byte.to_ascii_lowercase());
        }
        // As `str`'s own hash ends, so no name's hash is a prefix of another's.
        state.write_u8(0xff);
    }
}

/// A stack of lexical frames of bindings, innermost last, each in the order bound. Each
/// name's bindings and each frame's first binding of each name up to ASCII case are
/// indexed, innermost last.
pub(crate) struct Frames<'p, T> {
    /// Every binding in scope: the outermost frame's first, each frame's in the order
    /// bound.
    bindings: Vec<T>,
    /// Where each frame starts in `bindings`, innermost last.
    starts: Vec<usize>,
    /// Where each name is bound in `bindings`, innermost last.
    names: HashMap<&'p str, Vec<usize>>,
    /// Where each frame's first binding of each name up to ASCII case is, innermost last.
    folded: HashMap<Folded<'p>, Vec<usize>>,
}

impl<T> Default for Frames<'_, T> {
    fn default() -> Self {
        Self {
            bindings: Vec::new(),
            starts: Vec::new(),
            names: HashMap::new(),
            folded: HashMap::new(),
        }
    }
}

impl<'p, T: Named<'p>> Frames<'p, T> {
    /// Opens a frame holding `frame`'s bindings, in order.
    pub(crate) fn push(&mut self, frame: Vec<T>) {
        self.starts.push(self.bindings.len());
        for binding in frame {
            self.bind(binding);
        }
    }

    /// Closes the innermost frame, if any.
    pub(crate) fn pop(&mut self) {
        let Some(start) = self.starts.pop() else {
            return;
        };
        for binding in self.bindings.drain(start..).rev() {
            let name = binding.name();
            if let Some(places) = self.names.get_mut(name) {
                places.pop();
                if places.is_empty() {
                    self.names.remove(name);
                }
            }
            let fold = Folded(name);
            if let Some(places) = self.folded.get_mut(&fold) {
                if places.last().is_some_and(|&at| at >= start) {
                    places.pop();
                    if places.is_empty() {
                        self.folded.remove(&fold);
                    }
                }
            }
        }
    }

    /// Binds `binding` in the innermost frame.
    pub(crate) fn bind(&mut self, binding: T) {
        let start = *self.starts.last().expect("a declaration is inside a frame");
        let at = self.bindings.len();
        let name = binding.name();
        self.names.entry(name).or_default().push(at);
        let places = self.folded.entry(Folded(name)).or_default();
        if places.last().is_none_or(|&first| first < start) {
            places.push(at);
        }
        self.bindings.push(binding);
    }

    /// The binding `name` reads: the innermost frame's that binds it, the last bound.
    pub(crate) fn get(&self, name: &str) -> Option<&T> {
        let &at = self.names.get(name)?.last()?;
        Some(&self.bindings[at])
    }

    /// The index, counted from the outermost frame's first binding, of the binding
    /// [`get`](Self::get) reads for `name`. A binding bound before [`bound`](Self::bound) gave
    /// a count has an index below it, and one bound after has an index at or above it.
    pub(crate) fn position(&self, name: &str) -> Option<usize> {
        self.names.get(name)?.last().copied()
    }

    /// How many bindings are in scope, in every frame.
    pub(crate) fn bound(&self) -> usize {
        self.bindings.len()
    }

    /// The binding `name` reads, as [`get`](Self::get) finds it, to change.
    pub(crate) fn get_mut(&mut self, name: &str) -> Option<&mut T> {
        let &at = self.names.get(name)?.last()?;
        Some(&mut self.bindings[at])
    }

    /// The innermost frame's binding of `name`. A frame binds a name once, but for a
    /// reserved word, which is reported and bound all the same: then this is the last.
    pub(crate) fn in_innermost(&self, name: &str) -> Option<&T> {
        let &start = self.starts.last()?;
        let &at = self.names.get(name)?.last()?;
        (at >= start).then(|| &self.bindings[at])
    }

    /// The innermost frame's first binding equal to `name` up to ASCII case: `name`
    /// itself when the frame binds it, so a caller asks after checking for that.
    pub(crate) fn first_folded(&self, name: &str) -> Option<&T> {
        let &start = self.starts.last()?;
        let &at = self.folded.get(&Folded(name))?.last()?;
        (at >= start).then(|| &self.bindings[at])
    }

    /// Every binding in scope, the innermost frame's first, each frame's last bound
    /// first.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &T> {
        self.bindings.iter().rev()
    }

    /// Whether no frame is open.
    pub(crate) fn is_empty(&self) -> bool {
        self.starts.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::{Folded, Frames, Named};
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    /// A binding: its name, and which declaration of it this is.
    #[derive(Debug, PartialEq)]
    struct B(&'static str, u32);

    impl Named<'static> for B {
        fn name(&self) -> &'static str {
            self.0
        }
    }

    fn hash(folded: Folded<'_>) -> u64 {
        let mut hasher = DefaultHasher::new();
        folded.hash(&mut hasher);
        hasher.finish()
    }

    #[test]
    fn get_reads_the_innermost_binding_and_the_outer_one_again_after_pop() {
        let mut frames = Frames::default();
        frames.push(vec![B("path", 1)]);
        frames.push(Vec::new());
        frames.bind(B("path", 2));
        assert_eq!(frames.get("path"), Some(&B("path", 2)));
        frames.pop();
        assert_eq!(frames.get("path"), Some(&B("path", 1)));
        frames.pop();
        assert_eq!(frames.get("path"), None);
        assert!(frames.is_empty());
    }

    #[test]
    fn get_mut_changes_the_binding_get_reads() {
        let mut frames = Frames::default();
        frames.push(vec![B("path", 1)]);
        frames.push(Vec::new());
        frames.bind(B("path", 2));
        frames.get_mut("path").expect("the inner path").1 = 3;
        assert_eq!(
            frames.get("path"),
            Some(&B("path", 3)),
            "the change is read"
        );
        frames.pop();
        assert_eq!(
            frames.get("path"),
            Some(&B("path", 1)),
            "the outer binding is untouched"
        );
        assert_eq!(frames.get_mut("tag"), None, "a name never bound");
    }

    #[test]
    fn in_innermost_ignores_an_outer_frame() {
        let mut frames = Frames::default();
        frames.push(vec![B("count", 1)]);
        frames.push(Vec::new());
        assert_eq!(frames.in_innermost("count"), None);
        assert_eq!(frames.get("count"), Some(&B("count", 1)));
        frames.bind(B("count", 2));
        assert_eq!(frames.in_innermost("count"), Some(&B("count", 2)));
    }

    #[test]
    fn first_folded_reads_the_innermost_frame_s_first_case_variant() {
        let mut frames = Frames::default();
        frames.push(vec![B("媒体_count", 1)]);
        frames.push(Vec::new());
        assert_eq!(frames.first_folded("媒体_COUNT"), None);
        frames.bind(B("媒体_Count", 2));
        frames.bind(B("媒体_COUNT", 3));
        assert_eq!(frames.first_folded("媒体_cOUNT"), Some(&B("媒体_Count", 2)));
        frames.pop();
        assert_eq!(frames.first_folded("媒体_cOUNT"), Some(&B("媒体_count", 1)));
        frames.pop();
        assert_eq!(frames.first_folded("媒体_cOUNT"), None);
    }

    #[test]
    fn a_name_bound_twice_in_a_frame_reads_the_last_and_is_gone_after_one_pop() {
        let mut frames = Frames::default();
        frames.push(Vec::new());
        frames.bind(B("int", 1));
        frames.push(Vec::new());
        frames.bind(B("int", 2));
        frames.bind(B("int", 3));
        assert_eq!(frames.get("int"), Some(&B("int", 3)));
        assert_eq!(frames.in_innermost("int"), Some(&B("int", 3)));
        assert_eq!(frames.first_folded("INT"), Some(&B("int", 2)));
        frames.pop();
        assert_eq!(frames.get("int"), Some(&B("int", 1)));
        assert_eq!(frames.first_folded("INT"), Some(&B("int", 1)));
    }

    #[test]
    fn frames_taken_and_restored_read_as_before() {
        let mut frames = Frames::default();
        frames.push(vec![B("model", 1), B("paths", 1)]);
        frames.push(Vec::new());
        frames.bind(B("tag", 1));
        let hidden = std::mem::take(&mut frames);
        assert!(frames.is_empty());
        assert_eq!(frames.get("tag"), None);
        frames.push(Vec::new());
        frames.bind(B("tag", 2));
        frames.pop();
        assert!(frames.is_empty());
        frames = hidden;
        assert_eq!(frames.get("tag"), Some(&B("tag", 1)));
        assert_eq!(frames.in_innermost("tag"), Some(&B("tag", 1)));
        assert_eq!(frames.get("model"), Some(&B("model", 1)));
    }

    #[test]
    fn position_is_where_get_reads_and_bound_counts_every_binding() {
        let mut frames = Frames::default();
        assert_eq!(frames.bound(), 0);
        frames.push(vec![B("model", 1), B("paths", 1)]);
        assert_eq!(frames.bound(), 2);
        assert_eq!(frames.position("model"), Some(0));
        assert_eq!(frames.position("paths"), Some(1));
        let before = frames.bound();
        frames.push(Vec::new());
        frames.bind(B("paths", 2));
        frames.bind(B("tag", 1));
        assert_eq!(frames.bound(), 4);
        // The inner `paths` is the one `get` reads, and it is past `before`.
        assert_eq!(frames.position("paths"), Some(2));
        assert!(frames.position("paths").is_some_and(|at| at >= before));
        assert!(frames.position("model").is_some_and(|at| at < before));
        assert_eq!(frames.position("tag"), Some(3));
        assert_eq!(frames.position("never"), None);
        frames.pop();
        assert_eq!(frames.bound(), 2);
        assert_eq!(frames.position("paths"), Some(1));
        assert_eq!(frames.position("tag"), None);
    }

    #[test]
    fn iter_reads_the_innermost_frame_first_and_each_frame_last_bound_first() {
        let mut frames = Frames::default();
        frames.push(vec![B("a", 1), B("b", 1)]);
        frames.push(Vec::new());
        frames.bind(B("c", 1));
        frames.bind(B("d", 1));
        let names: Vec<_> = frames.iter().map(|b| b.0).collect();
        assert_eq!(names, ["d", "c", "b", "a"]);
    }

    #[test]
    fn folded_hashes_and_compares_up_to_ascii_case_only() {
        assert_eq!(Folded("aB"), Folded("Ab"));
        assert_eq!(hash(Folded("aB")), hash(Folded("Ab")));
        assert_eq!(hash(Folded("ünï_x")), hash(Folded("ünï_X")));
        // Only ASCII folds: `Ü` is not `ü`.
        assert_ne!(Folded("Ünï"), Folded("ünï"));
        assert_ne!(hash(Folded("ab")), hash(Folded("a")));
    }
}
