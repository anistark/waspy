//! Names a file imports from the program's other files.
//!
//! Each file is lowered on its own, so a pass that has to know what an
//! imported name is (a function's parameters, for the arguments a call leaves
//! out) reads what the file defining it recorded. [`record`] keeps a file's
//! definitions for the others (`ir::program`), and [`Imported`] reads them
//! back under the names this file's imports give them: `from mod import f
//! [as g]`, `mod.f`, `pkg.mod.f`.
//!
//! Merged files share one namespace, so a definition's name is the program's,
//! and the module an import names need not be the one that defines it (a
//! package's `__init__` hands on what it imports).

use crate::ir::{program, IRExpr, IRImport, IRModule};
use std::collections::{HashMap, HashSet};

/// A definition of one of the program's files.
#[derive(Clone, Debug)]
pub(crate) struct Defined<T> {
    pub(crate) name: String,
    /// The module that defines it, as `__name__` reads there.
    pub(crate) module: String,
    pub(crate) item: T,
}

/// One per name and module: the files are lowered twice, and the second
/// lowering records what the first did.
impl<T> PartialEq for Defined<T> {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.module == other.module
    }
}

/// Record what `module` defines, for the program's other files. What it
/// borrows of theirs (`ir::bases`) is not its own to record.
pub(crate) fn record<T: Clone + 'static>(
    key: &'static str,
    module: &IRModule,
    items: impl Iterator<Item = (String, T)>,
) {
    let defined_in = module
        .sources
        .first()
        .map(|s| s.module.clone())
        .unwrap_or_default();
    let defined: Vec<Defined<T>> = items
        .filter(|(name, _)| !super::bases::is_borrowed(module, name))
        .map(|(name, item)| Defined {
            name,
            module: defined_in.clone(),
            item,
        })
        .collect();
    if !defined.is_empty() {
        program::entries(key, defined);
    }
}

/// What a file imports of what the others recorded.
pub(crate) struct Imported<T> {
    /// By each name the file calls one by.
    pub(crate) names: HashMap<String, Defined<T>>,
    /// The user modules the file names, each with the last part of the module
    /// it has to be where an import could name something else (`from pkg
    /// import mod`).
    modules: HashMap<String, Option<String>>,
    defined: HashMap<String, Defined<T>>,
}

impl<T: Clone + 'static> Imported<T> {
    pub(crate) fn of(key: &'static str, module: &IRModule) -> Imported<T> {
        // A name this file defines is its own.
        let own: HashSet<&str> = module
            .classes
            .iter()
            .map(|c| c.name.as_str())
            .filter(|c| !super::bases::is_borrowed(module, c))
            .chain(module.functions.iter().map(|f| f.name.as_str()))
            .collect();
        Imported::read(key, &module.imports, &own)
    }

    /// What a file with these imports, and these names of its `own`, sees of
    /// the others.
    pub(crate) fn read(
        key: &'static str,
        imports: &[IRImport],
        own: &HashSet<&str>,
    ) -> Imported<T> {
        let defined: HashMap<String, Defined<T>> = program::recorded_entries::<Defined<T>>(key)
            .into_iter()
            .filter(|d| !own.contains(d.name.as_str()))
            .map(|d| (d.name.clone(), d))
            .collect();
        let mut imported = Imported {
            names: HashMap::new(),
            modules: HashMap::new(),
            defined,
        };
        if imported.defined.is_empty() {
            return imported;
        }
        for import in imports {
            if crate::stdlib::is_stdlib_module_path(&import.module) {
                continue;
            }
            match import.name.as_ref().filter(|_| import.is_from_import) {
                None => {
                    let binding = import.alias.as_ref().unwrap_or(&import.module);
                    imported.modules.insert(binding.clone(), None);
                }
                Some(name) => {
                    let binding = import.alias.as_ref().unwrap_or(name).clone();
                    if let Some(found) = imported.defined.get(name) {
                        imported.names.insert(binding, found.clone());
                    } else {
                        imported.modules.insert(binding, Some(name.clone()));
                    }
                }
            }
        }
        imported
    }

    /// The definition `object.attribute` names, when `object` is a module
    /// and no local `shadows` its name.
    pub(crate) fn through(
        &self,
        object: &IRExpr,
        attribute: &str,
        shadows: &dyn Fn(&str) -> bool,
    ) -> Option<&Defined<T>> {
        if self.modules.is_empty() {
            return None;
        }
        let path = dotted(object)?;
        if shadows(path.split('.').next().unwrap_or(&path)) {
            return None;
        }
        self.through_path(&path, attribute)
    }

    /// The definition `path.name` names, `path` being a module's name in the
    /// file.
    pub(crate) fn through_path(&self, path: &str, name: &str) -> Option<&Defined<T>> {
        let has_to_be = self.modules.get(path)?;
        self.defined.get(name).filter(|d| {
            has_to_be
                .as_ref()
                .map_or(true, |last| d.module.rsplit('.').next() == Some(last))
        })
    }

    /// The definition `name` is in the file of `module`.
    pub(crate) fn defined_in(&self, name: &str, module: &str) -> Option<&Defined<T>> {
        self.defined.get(name).filter(|d| d.module == module)
    }

    /// The definition the program knows as `name`, whether or not this file
    /// can name it.
    pub(crate) fn known(&self, name: &str) -> Option<&Defined<T>> {
        self.defined.get(name)
    }

    /// Every definition the file can name, by a name it goes by, in order.
    pub(crate) fn all(&self) -> impl Iterator<Item = (&String, &Defined<T>)> {
        let through = self
            .defined
            .values()
            .filter(|_| !self.modules.is_empty())
            .map(|d| (&d.name, d));
        let mut all: Vec<(&String, &Defined<T>)> = self.names.iter().chain(through).collect();
        all.sort_by_key(|(name, d)| (*name, &d.module, &d.name));
        all.into_iter()
    }
}

/// `a.b.c` as the dotted path it spells.
fn dotted(expr: &IRExpr) -> Option<String> {
    match expr {
        IRExpr::Variable(name) => Some(name.clone()),
        IRExpr::Attribute { object, attribute } => Some(format!("{}.{attribute}", dotted(object)?)),
        _ => None,
    }
}
