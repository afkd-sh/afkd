//! The declarations of a config tree, as far as `afkd fmt` can see them: what it reads to
//! judge whether the struct a top-level constant's literal names may be written as the
//! header of a settings body (§5.3). The judging is the resolver's own,
//! [`header_read`], with this index answering where a name is
//! declared, so a literal is rewritten only where the load reads the body back as the same
//! constant. A name the index cannot place, one no indexed file declares, a package
//! directory outside the tree, a plugin's, a std package's or a conf pack's type, is not
//! judged a struct, and its literal stays as written.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::ast::{self, ImportKind, Item, QName};
use crate::fence::PLUGINS_DIR;
use crate::fmt::is_settings_path;
use crate::package::{check_path, is_script_file, is_test_name, leaf, FileId};
use crate::parser::parse;
use crate::resolve::{header_read, AliasEnds, BodyHeader};

/// The package files of a config tree and the declarations in them, which `afkd fmt` reads
/// to tell a struct a settings body may name from any other name.
///
/// A file is indexed in the package of its directory, `""` for the config root, and a
/// script, a file with a `main` proc and no service, which loads alone, in a package of its
/// own. Settings files, plugins' files, test files and files that do not parse are not
/// indexed.
#[derive(Debug, Default)]
pub struct TreeDecls {
    /// Each indexed file, by the [`FileId`] made from its place here.
    files: Vec<Indexed>,
    /// The place in `files` of each indexed path.
    by_path: HashMap<String, usize>,
    /// Each package, by its directory.
    packages: HashMap<String, Package>,
}

/// One indexed file.
#[derive(Debug)]
struct Indexed {
    /// The directory of the package it is in.
    package: String,
    /// Its tree.
    file: ast::File,
    /// What each name its imports bind stands for: the directory of a package, and `None`
    /// for a plugin or a std package, whose types the index does not hold.
    binds: HashMap<String, Option<String>>,
}

/// One package.
#[derive(Debug)]
struct Package {
    /// Its directory, relative to the config root.
    dir: String,
    /// Where each top-level declaration is, by name: the file, and the item in it.
    names: HashMap<String, (usize, usize)>,
}

impl TreeDecls {
    /// The index of `files`, `(path, text)` with each path relative to the config root.
    #[must_use]
    pub fn new(files: &[(String, String)]) -> Self {
        let mut tree = Self::default();
        for (path, src) in files {
            if let Some(file) = package_file(path, src) {
                tree.add(path, file);
            }
        }
        tree
    }

    /// The index of the package directories `dirs`, relative to the config root, and of every
    /// package directory their files import in turn, each read once, so a cycle of imports
    /// ends. `read` lists one directory's files as `(path, text)`, each path relative to the
    /// root.
    #[must_use]
    pub fn gather(dirs: &[&str], mut read: impl FnMut(&str) -> Vec<(String, String)>) -> Self {
        let mut queue: VecDeque<String> = dirs.iter().map(|dir| (*dir).to_owned()).collect();
        let mut seen: HashSet<String> = queue.iter().cloned().collect();
        let mut files = Vec::new();
        while let Some(dir) = queue.pop_front() {
            for (path, src) in read(&dir) {
                if let Some(file) = package_file(&path, &src) {
                    for import in &file.imports {
                        let named = import.kind == ImportKind::Package
                            && check_path(&import.path, import.path_span).is_none();
                        if named && seen.insert(import.path.clone()) {
                            queue.push_back(import.path.clone());
                        }
                    }
                }
                files.push((path, src));
            }
        }
        Self::new(&files)
    }

    /// Indexes `file`, the package file at `path`.
    fn add(&mut self, path: &str, file: ast::File) {
        let dir = if is_script_file(&file, false) {
            // A script's own package, no import can name.
            format!("\0{path}")
        } else {
            path.rsplit_once('/').map_or("", |(dir, _)| dir).to_owned()
        };
        let at = self.files.len();
        let package = self.packages.entry(dir.clone()).or_insert_with(|| Package {
            dir: dir.clone(),
            names: HashMap::new(),
        });
        for (index, item) in file.items.iter().enumerate() {
            if let Item::Decl(decl) = item {
                package
                    .names
                    .entry(decl.name.name.clone())
                    .or_insert((at, index));
            }
        }
        let binds = file
            .imports
            .iter()
            .map(|import| {
                let name = import
                    .alias
                    .as_ref()
                    .map_or_else(|| leaf(&import.path), |alias| alias.name.as_str());
                let package = (import.kind == ImportKind::Package).then(|| import.path.clone());
                (name.to_owned(), package)
            })
            .collect();
        self.by_path.insert(path.to_owned(), at);
        self.files.push(Indexed {
            package: dir,
            file,
            binds,
        });
    }

    /// Whether the declarations indexed say a settings body may name `name`, the struct of a
    /// literal in the file at `path`: [`header_read`] finds it a struct that takes no type
    /// parameters, itself or through aliases that take none. False for a path that is not
    /// indexed.
    pub(crate) fn body_may_name(&self, path: &str, name: &QName) -> bool {
        let Some(&at) = self.by_path.get(path) else {
            return false;
        };
        let header = header_read(
            FileId::at(at),
            name,
            &AliasEnds::new(),
            |file, name| self.named(file, name),
            |pkg, decl| self.top_file(pkg, decl),
        );
        header == BodyHeader::Constant
    }

    /// The declaration `Name` or `pkg.Name` names in `file`, an alias as it is, with its
    /// package.
    fn named(&self, file: FileId, name: &QName) -> Option<(&str, &ast::Decl)> {
        let from = self.files.get(file.index())?;
        let (package, ty) = match name.segments.as_slice() {
            [ty] => (&from.package, ty),
            [pkg, ty] => (from.binds.get(&pkg.name)?.as_ref()?, ty),
            _ => return None,
        };
        let package = self.packages.get(package)?;
        let &(at, item) = package.names.get(&ty.name)?;
        match self.files[at].file.items.get(item)? {
            Item::Decl(decl) => Some((package.dir.as_str(), decl)),
            Item::Daemon(_) | Item::Test(_) => None,
        }
    }

    /// The file top-level declaration `decl` of package `pkg` is in.
    fn top_file(&self, pkg: &str, decl: &ast::Decl) -> Option<FileId> {
        let &(at, item) = self.packages.get(pkg)?.names.get(&decl.name.name)?;
        match self.files[at].file.items.get(item)? {
            Item::Decl(found) if std::ptr::eq(found, decl) => Some(FileId::at(at)),
            _ => None,
        }
    }
}

/// The tree of the package file `src` at `path`, or `None` for a file the index leaves out: a
/// settings file, one of a plugin, a test file, and one that does not parse.
fn package_file(path: &str, src: &str) -> Option<ast::File> {
    let plugin = path.split('/').next() == Some(PLUGINS_DIR);
    if plugin || is_settings_path(std::path::Path::new(path)) || is_test_name(path) {
        return None;
    }
    // The agent kinds feed only a syntax error's hint.
    let parsed = parse(src, &[]);
    parsed.diagnostics.is_empty().then_some(parsed.file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(files: &[(&str, &str)]) -> TreeDecls {
        let files: Vec<(String, String)> = files
            .iter()
            .map(|(path, src)| ((*path).to_owned(), (*src).to_owned()))
            .collect();
        TreeDecls::new(&files)
    }

    /// Whether a settings body in the file at `path` of `decls` may name `written`.
    fn may(decls: &TreeDecls, path: &str, written: &str) -> bool {
        let src = format!("X :: {written}{{ }}\n");
        let file = parse(&src, &[]).file;
        let Some(Item::Decl(decl)) = file.items.first() else {
            panic!("no declaration");
        };
        let ast::DeclValue::Const(value) = &decl.value else {
            panic!("no constant");
        };
        let ast::ExprKind::StructLit { name, .. } = &value.kind else {
            panic!("no literal");
        };
        decls.body_may_name(path, name)
    }

    const TEAM: &str = "Team :: struct {\n  key: str,\n}\n";
    const BOX: &str = "Box[T] :: struct {\n  value: T,\n}\n";

    #[test]
    fn a_plain_struct_is_named_in_a_sibling_file_or_an_imported_package() {
        let decls = tree(&[
            ("daemon.afk", "import \"team\"\nimport \"ops/crew\" as c\n"),
            ("types.afk", TEAM),
            ("team/team.afk", TEAM),
            ("ops/crew/crew.afk", TEAM),
        ]);
        assert!(may(&decls, "daemon.afk", "Team"));
        assert!(may(&decls, "daemon.afk", "team.Team"));
        assert!(may(&decls, "daemon.afk", "c.Team"));
        assert!(may(&decls, "team/team.afk", "Team"));
    }

    #[test]
    fn an_alias_of_a_plain_struct_is_named_too() {
        let decls = tree(&[
            ("daemon.afk", "import \"team\"\n"),
            ("types.afk", &format!("{TEAM}Crew :: Team\n")),
            ("team/team.afk", &format!("{TEAM}Squad :: Team\n")),
        ]);
        assert!(may(&decls, "daemon.afk", "Crew"));
        assert!(may(&decls, "daemon.afk", "team.Squad"));
    }

    #[test]
    fn a_generic_struct_is_not_named() {
        let decls = tree(&[
            ("daemon.afk", "import \"team\"\n"),
            ("types.afk", BOX),
            ("team/team.afk", BOX),
        ]);
        assert!(!may(&decls, "daemon.afk", "Box"));
        assert!(!may(&decls, "daemon.afk", "team.Box"));
    }

    #[test]
    fn an_alias_that_takes_type_parameters_or_names_a_generic_struct_is_not_named() {
        let decls = tree(&[
            ("daemon.afk", ""),
            (
                "types.afk",
                &format!("{BOX}{TEAM}Slot[T] :: Box[T]\nPair[T] :: Team\nIntBox :: Box[int]\nBare :: Box\n"),
            ),
        ]);
        assert!(!may(&decls, "daemon.afk", "Slot"));
        assert!(!may(&decls, "daemon.afk", "Pair"));
        // An alias with its types given builds a struct of them, which a body may name.
        assert!(may(&decls, "daemon.afk", "IntBox"));
        assert!(!may(&decls, "daemon.afk", "Bare"));
    }

    #[test]
    fn an_alias_of_a_plugins_struct_or_an_undeclared_name_is_not_named() {
        let decls = tree(&[
            ("daemon.afk", ""),
            (
                "types.afk",
                "import \"@acme/helpdesk\"\n\nAcct :: helpdesk.Account\nTwice :: Acct\n",
            ),
        ]);
        assert!(!may(&decls, "daemon.afk", "Acct"));
        assert!(!may(&decls, "daemon.afk", "Twice"));
        assert!(!may(&decls, "daemon.afk", "helpdesk.Account"));
        assert!(!may(&decls, "daemon.afk", "Nowhere"));
        assert!(!may(&decls, "daemon.afk", "afkd.Run"));
    }

    #[test]
    fn a_package_directory_missing_from_the_tree_is_not_named() {
        let decls = tree(&[
            ("daemon.afk", "import \"team\"\nimport \"fs\"\n"),
            ("types.afk", TEAM),
        ]);
        assert!(!may(&decls, "daemon.afk", "team.Team"));
        assert!(!may(&decls, "daemon.afk", "fs.Team"));
        assert!(!may(&decls, "daemon.afk", "other.Team"));
        assert!(!may(&decls, "missing.afk", "Team"));
    }

    #[test]
    fn a_script_is_a_package_of_its_own() {
        let decls = tree(&[
            ("job.afk", "main :: proc() {\n}\n"),
            ("types.afk", TEAM),
            ("other.afk", "Own :: struct {\n  n: int,\n}\n"),
        ]);
        assert!(!may(&decls, "job.afk", "Team"));
        assert!(may(&decls, "types.afk", "Team"));
        let script = tree(&[("job.afk", &format!("{TEAM}main :: proc() {{\n}}\n"))]);
        assert!(may(&script, "job.afk", "Team"));
    }

    #[test]
    fn settings_plugin_test_and_unparsed_files_are_not_indexed() {
        let decls = tree(&[
            ("daemon.afk", ""),
            ("plugins/@acme/helpdesk.afk", TEAM),
            ("plugins/types.afk", TEAM),
            ("things_test.afk", TEAM),
            ("broken.afk", "Team :: (\n"),
        ]);
        assert!(!may(&decls, "daemon.afk", "Team"));
        assert!(!may(&decls, "things_test.afk", "Team"));
        assert!(!may(&decls, "plugins/types.afk", "Team"));
    }

    #[test]
    fn gather_reads_each_directory_once_and_ends_on_a_cycle() {
        let tree = [
            ("", vec![("daemon.afk", "import \"a\"\nimport \"b\"\n")]),
            (
                "a",
                vec![("a/a.afk", "import \"b\"\nA :: struct {\n  n: int,\n}\n")],
            ),
            (
                "b",
                vec![("b/b.afk", "import \"a\"\nimport \"../up\"\nimport \"a\"\n")],
            ),
        ];
        let mut reads: Vec<String> = Vec::new();
        let decls = TreeDecls::gather(&[""], |dir| {
            reads.push(dir.to_owned());
            tree.iter()
                .filter(|(at, _)| *at == dir)
                .flat_map(|(_, files)| files)
                .map(|(path, src)| ((*path).to_owned(), (*src).to_owned()))
                .collect()
        });
        assert_eq!(reads, ["", "a", "b"]);
        assert!(may(&decls, "b/b.afk", "a.A"));
        assert!(may(&decls, "daemon.afk", "a.A"));
    }
}
