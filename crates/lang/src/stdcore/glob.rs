//! `fs.glob`'s pattern (reference §14.2), shared by the engine's walk over the disk and a test's
//! walk over its in-memory tree: how a pattern is read, the two texts that refuse one, and how a
//! name matches a name of a pattern.

/// `fs.glob`'s `message` for an empty pattern.
pub const EMPTY_PATTERN: &str = "the pattern is empty";

/// `fs.glob`'s `message` for a `**` that shares its name with other text.
pub const GLOBSTAR_ALONE: &str =
    "** must be a whole name between separators, as in \"docs/**/*.md\"";

/// One name of an `fs.glob` pattern, between separators.
#[derive(Debug, PartialEq, Eq)]
pub enum Component {
    /// A name without `*` or `?`, matched as written.
    Literal(String),
    /// A name with `*` or `?`, matched against each entry of a directory.
    Wild(String),
    /// `**`: zero or more directories, or every entry beneath when it is the last name.
    Globstar,
}

/// An `fs.glob` pattern, read.
#[derive(Debug, PartialEq, Eq)]
pub struct Pattern {
    /// Whether it starts at the root.
    pub absolute: bool,
    /// Its names, empty ones dropped.
    pub components: Vec<Component>,
}

impl Pattern {
    /// Reads `pattern`, split on `/`, or says why it is wrong.
    ///
    /// # Errors
    ///
    /// [`EMPTY_PATTERN`] for an empty pattern, and [`GLOBSTAR_ALONE`] for a name that holds `**`
    /// among other text.
    pub fn parse(pattern: &str) -> Result<Self, &'static str> {
        if pattern.is_empty() {
            return Err(EMPTY_PATTERN);
        }
        let components = pattern
            .split('/')
            .filter(|name| !name.is_empty())
            .map(|name| match name {
                "**" => Ok(Component::Globstar),
                name if name.contains("**") => Err(GLOBSTAR_ALONE),
                name if name.contains(['*', '?']) => Ok(Component::Wild(name.to_owned())),
                name => Ok(Component::Literal(name.to_owned())),
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            absolute: pattern.starts_with('/'),
            components,
        })
    }
}

/// Whether `name` matches `pattern`, whose `*` matches any run of characters and `?` one. A
/// name that starts with `.` matches only a pattern that does too.
#[must_use]
pub fn name_matches(pattern: &str, name: &str) -> bool {
    if name.starts_with('.') && !pattern.starts_with('.') {
        return false;
    }
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let (mut p, mut n) = (0, 0);
    // The last `*` seen and the name position it matches up to, to widen on a miss.
    let mut star = None;
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, n));
                p += 1;
            }
            Some(&c) if c == '?' || c == name[n] => {
                p += 1;
                n += 1;
            }
            _ => match star {
                Some((star_p, star_n)) => {
                    p = star_p + 1;
                    n = star_n + 1;
                    star = Some((star_p, star_n + 1));
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pattern_reads_its_names_and_refuses_a_part_globstar() {
        let pattern = Pattern::parse("/docs//**/rapport ?.md/").unwrap();
        assert_eq!(
            pattern,
            Pattern {
                absolute: true,
                components: vec![
                    Component::Literal("docs".into()),
                    Component::Globstar,
                    Component::Wild("rapport ?.md".into()),
                ],
            }
        );
        assert_eq!(
            Pattern::parse("[a].md").unwrap().components,
            [Component::Literal("[a].md".into())],
            "a bracket is literal"
        );
        assert_eq!(Pattern::parse(""), Err(EMPTY_PATTERN));
        for wrong in ["a**", "**b/c", "x/***", "logs/日本**"] {
            assert_eq!(Pattern::parse(wrong), Err(GLOBSTAR_ALONE), "{wrong}");
        }
    }

    #[test]
    fn a_name_matches_stars_and_one_character_per_question_mark() {
        for (pattern, name, matches) in [
            ("*.md", "rapport — 日本.md", true),
            ("*.md", "notes.txt", false),
            ("?.md", "日.md", true),
            ("??.md", "日.md", false),
            ("a*b*c", "a-x-b-y-c", true),
            ("a*b*c", "a-x-c-y-b", false),
            ("*", "", true),
            ("**x", "yyx", true),
            ("*", ".git", false),
            (".*", ".git", true),
            ("?git", ".git", false),
            ("plain", "plain", true),
        ] {
            assert_eq!(
                name_matches(pattern, name),
                matches,
                "{pattern} on {name:?}"
            );
        }
    }
}
