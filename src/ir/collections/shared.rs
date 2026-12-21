//! The classes deriving from a `UserDict`, `UserList`, or `UserString`, as
//! the other files of the program see them.
//!
//! Such a class takes its base's constructor, whose arguments the pass writes
//! for each call (`user::arguments`), so a file that makes an instance of one
//! has to know what the class is. The file that defines it records it, and
//! one that imports it reads it back (`ir::shared`).

use super::user::UserClass;
use crate::ir::infer::Types;
use crate::ir::{shared, IRModule, IRType};
use std::collections::HashMap;

/// The key the program's files share these classes under.
const KEY: &str = "collections.user";

/// One class, with what a pass reads of a class of its own file.
#[derive(Clone, Debug)]
pub(crate) struct SharedClass {
    pub(crate) user: UserClass,
    bases: Vec<String>,
    /// Its methods, with their declared results.
    methods: Vec<(String, IRType)>,
}

pub(crate) type Imported = shared::Imported<SharedClass>;

/// Record the classes `module` defines for the program's other files.
pub(crate) fn record(module: &IRModule, found: &HashMap<String, UserClass>) {
    let classes = module.classes.iter().filter_map(|class| {
        let user = found.get(&class.name)?.clone();
        let methods = class
            .methods
            .iter()
            .map(|m| (m.name.clone(), m.return_type.clone()))
            .collect();
        let bases = class.bases.clone();
        Some((
            class.name.clone(),
            SharedClass {
                user,
                bases,
                methods,
            },
        ))
    });
    shared::record(KEY, module, classes);
}

pub(crate) fn imported(module: &IRModule) -> Imported {
    Imported::of(KEY, module)
}

/// Type calls of the classes, and their methods, as a file's own are.
pub(crate) fn extend(types: &mut Types, imported: &Imported) {
    for (binding, class) in imported.all() {
        types.classes.insert(class.name.clone());
        types
            .bases
            .insert(class.name.clone(), class.item.bases.clone());
        for (method, result) in &class.item.methods {
            if crate::ir::infer::fully_known(result) {
                types
                    .methods
                    .insert((class.name.clone(), method.clone()), result.clone());
            }
        }
        if *binding != class.name {
            // An annotation holds the name as the file writes it.
            types
                .bases
                .insert(binding.clone(), vec![class.name.clone()]);
            types
                .returns
                .insert(binding.clone(), IRType::Class(class.name.clone()));
        }
    }
}

/// Each class's name, bases, and methods' names, with its other names in the
/// file as classes deriving from it.
pub(crate) fn lineages(imported: &Imported) -> Vec<(String, Vec<String>, Vec<String>)> {
    let mut out = Vec::new();
    for (binding, class) in imported.all() {
        let methods = class.item.methods.iter().map(|(m, _)| m.clone()).collect();
        out.push((class.name.clone(), class.item.bases.clone(), methods));
        if *binding != class.name {
            out.push((binding.clone(), vec![class.name.clone()], Vec::new()));
        }
    }
    out
}
