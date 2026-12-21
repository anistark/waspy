//! Classes a file derives from that the program's other files define.
//!
//! Each file is lowered on its own, and a module pass reads a class through
//! its bases: what its constructor takes, which methods are generators or
//! coroutines, whether it has an `__enter__`, its metaclass. `class B(A)`
//! with `A` from another file would show the passes a `B` with nothing of
//! what `A` gives it, so the file borrows `A`, and what `A` derives from, for
//! as long as its passes run:
//!
//! 1. every file's classes are recorded as written ([`record`]), before any
//!    pass has changed one;
//! 2. [`borrow`] names each imported base as the program does (`from mod
//!    import A as Z`, `mod.A`) and puts a copy of it ahead of the file's
//!    classes;
//! 3. once the passes are done, [`give_back`] takes the copies out again,
//!    with everything the passes wrote for them alone: the file defining a
//!    class is the one that lowers it.
//!
//! A pass that tells the program's other files about a file's classes skips
//! the borrowed ones ([`is_borrowed`]; `ir::shared::record` does).

use super::finalize::{local_names, visit_body, visit_expr};
use super::shared::{self, Defined, Imported};
use crate::ir::{is_internal_function, IRClass, IRExpr, IRImport, IRInitItem, IRModule};
use anyhow::Result;
use std::collections::{HashMap, HashSet};

/// The key the program's files share their classes under.
const KEY: &str = "classes";

/// Metadata key prefix: a class this module borrows. The entries are gone
/// again once the module is lowered.
const BORROWED_KEY: &str = "borrowed_class:";

/// A class as its file writes it, and what that file imports, which says
/// what the names of its bases are.
#[derive(Clone, Debug)]
pub(crate) struct Written {
    class: IRClass,
    imports: Vec<IRImport>,
}

/// Whether `module` borrows the class `name` from another file.
pub(crate) fn is_borrowed(module: &IRModule, name: &str) -> bool {
    module
        .metadata
        .contains_key(&format!("{BORROWED_KEY}{name}"))
}

/// Record the classes a file defines, before any pass changes one.
pub(crate) fn record(module: &IRModule) {
    let classes = module.classes.iter().map(|class| {
        let written = Written {
            class: class.clone(),
            imports: module.imports.clone(),
        };
        (class.name.clone(), written)
    });
    shared::record(KEY, module, classes);
}

/// What a file's borrowing changed, undone by [`give_back`].
pub(crate) struct Borrowed {
    classes: HashSet<String>,
    /// The standard-library modules imported for their sake.
    modules: Vec<String>,
}

/// The class a base's name is in the file that writes it, when one of the
/// program's other files defines it.
fn named<'i>(base: &str, imported: &'i Imported<Written>) -> Option<&'i Defined<Written>> {
    imported.names.get(base).or_else(|| {
        let (path, name) = base.rsplit_once('.')?;
        imported.through_path(path, name)
    })
}

/// A standard-library class by its whole name, when a `from` import gives
/// `base` its short one.
fn library_class(base: &str, imports: &[IRImport]) -> Option<(String, String)> {
    imports.iter().find_map(|import| {
        let name = import.name.as_ref().filter(|_| import.is_from_import)?;
        let bound = import.alias.as_ref().unwrap_or(name);
        (bound == base && crate::stdlib::is_stdlib_module_path(&import.module))
            .then(|| (import.module.clone(), format!("{}.{name}", import.module)))
    })
}

/// Write each read of another file's class as the class's own name:
/// `mod.A.__init__(self)`, `isinstance(x, mod.A)`, and an alias's `Z.f(self)`.
/// A name the function binds, or the module assigns, is not the import.
fn name_classes(module: &mut IRModule, imported: &Imported<Written>) -> Result<()> {
    let assigned: HashSet<String> = module.variables.iter().map(|v| v.name.clone()).collect();
    let rewrite = |expr: &mut IRExpr, locals: &HashSet<String>| -> Result<()> {
        let shadows = |name: &str| locals.contains(name) || assigned.contains(name);
        let found = match &*expr {
            IRExpr::Attribute { object, attribute } => {
                imported.through(object, attribute, &shadows)
            }
            IRExpr::Variable(name) => imported
                .names
                .get(name)
                .filter(|class| class.name != *name && !shadows(name)),
            _ => None,
        };
        if let Some(class) = found {
            *expr = IRExpr::Variable(class.name.clone());
        }
        Ok(())
    };
    let methods = module.classes.iter_mut().flat_map(|c| &mut c.methods);
    for f in module.functions.iter_mut().chain(methods) {
        let locals = local_names(&f.params, &mut f.body);
        visit_body(&mut f.body, &mut |e: &mut IRExpr| rewrite(e, &locals))?;
    }
    let none = HashSet::new();
    let class_vars = module.classes.iter_mut().flat_map(|c| &mut c.class_vars);
    for var in module.variables.iter_mut().chain(class_vars) {
        visit_expr(&mut var.value, &mut |e: &mut IRExpr| rewrite(e, &none))?;
    }
    Ok(())
}

/// Put a copy of every class the file's classes derive from, and another
/// file defines, ahead of them.
pub(crate) fn borrow(module: &mut IRModule) -> Result<Borrowed> {
    let mut borrowed = Borrowed {
        classes: HashSet::new(),
        modules: Vec::new(),
    };
    let imported: Imported<Written> = Imported::of(KEY, module);
    name_classes(module, &imported)?;
    let own: HashSet<String> = module.classes.iter().map(|c| c.name.clone()).collect();
    let mut pending: Vec<Defined<Written>> = Vec::new();
    for class in &mut module.classes {
        let names = class.bases.iter_mut().chain(class.metaclass.iter_mut());
        for base in names.filter(|b| !own.contains(b.as_str())) {
            if let Some(found) = named(base, &imported) {
                refuse_written_out(&class.name, found, &imported)?;
                *base = found.name.clone();
                pending.push(found.clone());
            }
        }
    }

    // Each copy's own bases, under the names its file gives them.
    let mut copies: Vec<IRClass> = Vec::new();
    while let Some(Defined { name, module, item }) = pending.pop() {
        if own.contains(&name) || !borrowed.classes.insert(name) {
            continue;
        }
        let beside: Imported<Written> = Imported::read(KEY, &item.imports, &HashSet::new());
        let Written { mut class, imports } = item;
        for base in class.bases.iter_mut().chain(class.metaclass.iter_mut()) {
            let found = beside
                .defined_in(base, &module)
                .or_else(|| named(base, &beside));
            if let Some(found) = found {
                *base = found.name.clone();
                pending.push(found.clone());
            } else if let Some((library, whole)) = library_class(base, &imports) {
                borrowed.modules.push(library);
                *base = whole;
            } else if let Some((library, _)) = base.rsplit_once('.') {
                if crate::stdlib::is_stdlib_module_path(library) {
                    borrowed.modules.push(library.to_string());
                }
            }
        }
        class.position = 0;
        copies.push(class);
    }
    if copies.is_empty() {
        return Ok(borrowed);
    }

    // The passes for the library classes the copies derive from run only
    // where their module is imported.
    let has = |m: &str| {
        let plain = |i: &IRImport| i.module == m && !i.is_from_import && i.alias.is_none();
        module.imports.iter().any(plain)
    };
    let mut wanted = std::mem::take(&mut borrowed.modules);
    wanted.sort();
    wanted.dedup();
    wanted.retain(|m| !has(m));
    for library in &wanted {
        module.imports.push(IRImport {
            module: library.clone(),
            name: None,
            alias: None,
            is_from_import: false,
            is_star_import: false,
            is_conditional: false,
            is_dynamic: false,
            conditional_fallbacks: Vec::new(),
        });
    }
    borrowed.modules = wanted;
    for name in &borrowed.classes {
        module
            .metadata
            .insert(format!("{BORROWED_KEY}{name}"), String::new());
    }
    copies.append(&mut module.classes);
    module.classes = in_base_order(copies);
    Ok(borrowed)
}

/// An Enum and a pydantic model are written out from the class statement
/// (`ir::pystdlib`, `ir::shims`), a subclass of one too, and another file's
/// class statement is not there to write it from: the subclass would have
/// none of its members or fields.
fn refuse_written_out(
    class: &str,
    base: &Defined<Written>,
    imported: &Imported<Written>,
) -> Result<()> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut pending = vec![base];
    while let Some(c) = pending.pop() {
        if !seen.insert(&c.name) {
            continue;
        }
        let written = &c.item.class;
        let is_enum = written
            .methods
            .iter()
            .filter(|m| m.name == "__init__")
            .any(|m| {
                let mut names = HashSet::new();
                mentions(&m.body, &mut names);
                names.contains("_name_") && names.contains("_value_")
            });
        let model = format!("{}pydantic_", crate::ir::PY_PREFIX);
        let what = if is_enum {
            "an Enum"
        } else if written.bases.iter().any(|b| b.starts_with(&model)) {
            "a pydantic model"
        } else {
            let names = written.bases.iter();
            pending.extend(names.filter_map(|b| imported.known(b.rsplit('.').next().unwrap_or(b))));
            continue;
        };
        return Err(crate::core::errors::unsupported_feature(
            format!(
                "class '{class}' derives from '{}', {what} another file defines, which is not \
                 supported. Hint: define the two in one file",
                base.name
            ),
            None,
        )
        .into());
    }
    Ok(())
}

/// Every name a piece of IR holds, as its debug text quotes them. The text
/// between two names is taken for one too, which nothing is called, so a
/// quote inside a string cannot hide what follows it.
fn mentions<T: std::fmt::Debug>(ir: &T, out: &mut HashSet<String>) {
    let text = format!("{ir:?}");
    out.extend(text.split('"').map(str::to_string));
}

/// Take the borrowed classes out again, and what the passes wrote for them:
/// a method lifted out of one, the state class of a generator in one, a
/// lambda, and whatever else nothing of the file's own reads.
pub(crate) fn give_back(module: &mut IRModule, borrowed: Borrowed) {
    if borrowed.classes.is_empty() {
        return;
    }
    module
        .metadata
        .retain(|key, _| !key.starts_with(BORROWED_KEY));
    module.imports.retain(|i| {
        i.is_from_import || i.alias.is_some() || !borrowed.modules.iter().any(|m| m == &i.module)
    });
    let for_borrowed = |name: &str| {
        // A generator's state class is named for its function.
        let name = ["__Gen_", crate::ir::CORO_CLASS_PREFIX]
            .iter()
            .find_map(|prefix| name.strip_prefix(prefix))
            .unwrap_or(name);
        let lifted = [
            crate::ir::GEN_METHOD_PREFIX,
            crate::ir::CORO_METHOD_PREFIX,
            crate::ir::METACLASS_FN_PREFIX,
        ]
        .iter()
        .find_map(|prefix| name.strip_prefix(prefix));
        borrowed.classes.contains(name)
            || lifted.is_some_and(|rest| {
                // The longest class name it starts with is the one it is of.
                let of = |c: &&String| {
                    rest.strip_prefix(c.as_str())
                        .is_some_and(|r| r.starts_with('_'))
                };
                let theirs = borrowed.classes.iter().filter(of).map(|c| c.len()).max();
                let ours = module
                    .classes
                    .iter()
                    .map(|c| &c.name)
                    .filter(|c| !borrowed.classes.contains(*c))
                    .filter(of)
                    .map(|c| c.len())
                    .max();
                theirs > ours
            })
            || name
                .split_once('.')
                .is_some_and(|(class, _)| borrowed.classes.contains(class))
    };

    let mut gone: HashMap<String, HashSet<String>> = HashMap::new();
    let mut rest: HashMap<String, HashSet<String>> = HashMap::new();
    let mut note = |name: &str, ir: &dyn std::fmt::Debug| {
        let into = if for_borrowed(name) {
            &mut gone
        } else {
            &mut rest
        };
        mentions(&ir, into.entry(name.to_string()).or_default());
    };
    for f in &module.functions {
        note(&f.name, f);
    }
    for c in &module.classes {
        note(&c.name, c);
    }
    for v in &module.variables {
        note(&v.name, v);
    }

    // What the file's own definitions read, and what they read in turn.
    let stated: HashSet<&str> = module
        .sources
        .iter()
        .flat_map(|s| &s.items)
        .filter_map(|item| match item {
            IRInitItem::Class(name) => Some(name.as_str()),
            _ => None,
        })
        .collect();
    let variables: HashSet<&str> = module.variables.iter().map(|v| v.name.as_str()).collect();
    let functions: HashSet<&str> = module.functions.iter().map(|f| f.name.as_str()).collect();
    let written_by_a_pass = |name: &str| {
        !variables.contains(name)
            && if functions.contains(name) {
                is_internal_function(name) && name != crate::ir::MAIN_BLOCK_FN
                    || name.starts_with("__lambda_")
            } else {
                !stated.contains(name)
            }
    };
    // What is reached from some definitions, through the borrowed ones or
    // only through what stays.
    let reach = |from: Vec<&String>, through_gone: bool| -> HashSet<String> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut pending: Vec<String> = from.into_iter().cloned().collect();
        while let Some(name) = pending.pop() {
            if !seen.insert(name.clone()) {
                continue;
            }
            let theirs = gone.get(&name).filter(|_| through_gone);
            let read = rest.get(&name).into_iter().chain(theirs).flatten();
            pending.extend(
                read.filter(|n| rest.contains_key(*n) || gone.contains_key(*n))
                    .cloned(),
            );
        }
        seen
    };
    let for_them = reach(gone.keys().collect(), true);
    let kept = reach(
        rest.keys()
            .filter(|n| !written_by_a_pass(n) || !for_them.contains(*n))
            .collect(),
        false,
    );
    let stays = |name: &str| kept.contains(name) && !gone.contains_key(name);
    module.functions.retain(|f| stays(&f.name));
    module.classes.retain(|c| stays(&c.name));
    module.variables.retain(|v| stays(&v.name));
    for source in &mut module.sources {
        source.items.retain(|item| match item {
            IRInitItem::Variable(name) => !gone.contains_key(name),
            _ => true,
        });
    }
}

/// The classes with each after its bases, and otherwise as they were: the
/// entry file's come before those of the files it imports, and code
/// generation lays a class out over its bases.
pub(crate) fn in_base_order(classes: Vec<IRClass>) -> Vec<IRClass> {
    let at: HashMap<String, usize> = classes
        .iter()
        .enumerate()
        .map(|(i, c)| (c.name.clone(), i))
        .collect();
    fn place(
        i: usize,
        classes: &[IRClass],
        at: &HashMap<String, usize>,
        placed: &mut [bool],
        order: &mut Vec<usize>,
    ) {
        if std::mem::replace(&mut placed[i], true) {
            return;
        }
        for base in &classes[i].bases {
            if let Some(&b) = at.get(base) {
                place(b, classes, at, placed, order);
            }
        }
        order.push(i);
    }
    let mut placed = vec![false; classes.len()];
    let mut order = Vec::with_capacity(classes.len());
    for i in 0..classes.len() {
        place(i, &classes, &at, &mut placed, &mut order);
    }
    let mut slots: Vec<Option<IRClass>> = classes.into_iter().map(Some).collect();
    order.into_iter().filter_map(|i| slots[i].take()).collect()
}

/// The order the program's files are first lowered in: a file after the ones
/// its classes' bases are defined in, so what it records of its classes is
/// read from what those files recorded. `modules` is each file's module name.
pub(crate) fn lowering_order(modules: &[String]) -> Vec<usize> {
    let all: Vec<Defined<Written>> = crate::ir::program::recorded_entries(KEY);
    let mut needs: HashMap<&str, HashSet<String>> = HashMap::new();
    for class in &all {
        let beside: Imported<Written> = Imported::read(KEY, &class.item.imports, &HashSet::new());
        let written = &class.item.class;
        for base in written.bases.iter().chain(&written.metaclass) {
            if beside.defined_in(base, &class.module).is_some() {
                continue;
            }
            if let Some(found) = named(base, &beside) {
                needs
                    .entry(class.module.as_str())
                    .or_default()
                    .insert(found.module.clone());
            }
        }
    }
    fn place(
        i: usize,
        modules: &[String],
        needs: &HashMap<&str, HashSet<String>>,
        placed: &mut [bool],
        order: &mut Vec<usize>,
    ) {
        if std::mem::replace(&mut placed[i], true) {
            return;
        }
        for (j, module) in modules.iter().enumerate() {
            if needs
                .get(modules[i].as_str())
                .is_some_and(|n| n.contains(module))
            {
                place(j, modules, needs, placed, order);
            }
        }
        order.push(i);
    }
    let mut placed = vec![false; modules.len()];
    let mut order = Vec::with_capacity(modules.len());
    for i in 0..modules.len() {
        place(i, modules, &needs, &mut placed, &mut order);
    }
    order
}
