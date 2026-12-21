//! `for` loops over `x.items()`, `x.keys()`, and `x.values()`.
//!
//! The converter lowers these as it lowers any loop over a method call, since
//! it cannot tell a dict from an instance whose class defines the method. Here,
//! with the module's classes known, a loop over an instance of a class that
//! defines the method (`collections.Counter`'s included) is left as it is, so
//! the method is called
//! as CPython calls it (and a generator method is consumed by
//! `ir::generators`, which runs next). Any other receiver is taken to be a
//! dict (a `Counter`, `defaultdict`, `OrderedDict`, or `ChainMap` as the dict
//! it reads as), and the loop walks its entry slots in place through the
//! `__dict_key_at` / `__dict_val_at` intrinsics, allocating nothing. A loop
//! whose shape the walk does not cover (`for kv in d.items()`, a star target)
//! is left as a loop over the method's result, which code generation builds as
//! a list.

use super::build::{assign, call, cmp, for_, idx, int, known, mcall, v};
use super::collections::shared::{self, Imported};
use super::collections::spec::{self, Kind};
use super::infer::{bind, Types};
use crate::ir::{
    IRBody, IRCompareOp, IRConstant, IRExpr, IRModule, IROp, IRParam, IRStatement, IRType,
    DATA_METHOD, DEL_ITEM_METHOD, DEL_SLICE_METHOD, DICT_KEY_AT_FN, DICT_VAL_AT_FN, VIEW_METHOD,
    WALK_NEXT_FN,
};
use std::collections::{HashMap, HashSet};

const VIEWS: [&str; 3] = ["items", "keys", "values"];

/// The prefix of the local a dict-view loop parks the dict it walks in. It
/// starts `__dict_`, which `len()` reads as a compiler-made collection.
pub const DICT_VIEW_PREFIX: &str = "__dict_view_";

/// The methods that change a dict or a set in place.
const CHANGING_METHODS: [&str; 14] = [
    "pop",
    "popitem",
    "clear",
    "update",
    "setdefault",
    "add",
    "discard",
    "remove",
    "difference_update",
    "intersection_update",
    "symmetric_difference_update",
    "move_to_end",
    DEL_ITEM_METHOD,
    DEL_SLICE_METHOD,
];

/// Whether a loop's body changes a dict or a set itself, so that a walk over
/// one can find it changed and raise CPython's `RuntimeError`: an item
/// assignment, a `del` of an item, a method that changes one in place, or an
/// in-place set operator. The analysis of what can raise asks this of every
/// loop. A collection changed through a call to a function is not seen here,
/// and a walk that finds that traps instead.
pub fn may_change_collection(statements: &[IRStatement]) -> bool {
    let mut found = false;
    let mut probe = IRBody {
        statements: statements.to_vec(),
    };
    let _ = super::finalize::visit_body(&mut probe, &mut |e| {
        if let IRExpr::MethodCall { method_name, .. } = e {
            found |= CHANGING_METHODS.contains(&method_name.as_str());
        }
        Ok(())
    });
    found || statements.iter().any(statement_changes)
}

fn statement_changes(stmt: &IRStatement) -> bool {
    let any = |body: &IRBody| body.statements.iter().any(statement_changes);
    match stmt {
        IRStatement::IndexAssign { .. } => true,
        IRStatement::AugAssign { op, .. } | IRStatement::AttributeAugAssign { op, .. } => {
            matches!(op, IROp::BitOr | IROp::BitAnd | IROp::Sub | IROp::BitXor)
        }
        IRStatement::If {
            then_body,
            else_body,
            ..
        } => any(then_body) || else_body.as_deref().is_some_and(any),
        IRStatement::While { body, .. } | IRStatement::With { body, .. } => any(body),
        IRStatement::For {
            body, else_body, ..
        } => any(body) || else_body.as_deref().is_some_and(any),
        IRStatement::TryExcept {
            try_body,
            except_handlers,
            finally_body,
        } => {
            any(try_body)
                || except_handlers.iter().any(|h| any(&h.body))
                || finally_body.as_deref().is_some_and(any)
        }
        _ => false,
    }
}

/// Rewrite every dict-view loop of the module's functions and methods.
pub fn lower_dict_views(module: &mut IRModule) {
    let mut types = Types::of_module(module);
    let imported = shared::imported(module);
    shared::extend(&mut types, &imported);
    let globals = global_types(module, &mut types);
    let classes = Classes::of(module, &types, &imported);
    let mut next = 0;
    let mut lower = |params: &[IRParam], class: Option<&str>, body: &mut IRBody| {
        // A name the function binds is not the module's variable.
        let mut own = super::finalize::local_names(params, body);
        for name in declared_globals(body) {
            own.remove(&name);
        }
        types.globals = globals
            .iter()
            .filter(|(name, _)| !own.contains(*name))
            .map(|(name, ty)| (name.clone(), ty.clone()))
            .collect();
        let mut pass = Pass {
            types: &types,
            classes: &classes,
            next,
        };
        pass.body(body, &mut params_env(params, class));
        next = pass.next;
    };
    for func in &mut module.functions {
        lower(&func.params, None, &mut func.body);
    }
    for class in &mut module.classes {
        for method in &mut class.methods {
            lower(&method.params, Some(&class.name), &mut method.body);
        }
    }
}

/// The names a body declares `global`.
fn declared_globals(body: &IRBody) -> HashSet<String> {
    let mut out = HashSet::new();
    for stmt in &body.statements {
        if let IRStatement::Global(names) = stmt {
            out.extend(names.iter().cloned());
        }
        for nested in super::infer::nested_bodies(stmt) {
            out.extend(declared_globals(nested));
        }
    }
    out
}

/// What each module variable holds, where its definition and every function
/// assigning it (the top level's statements are functions too) agree; one
/// that is given two types is `Unknown`. The variables were not typed at
/// all, so a top-level loop over a `Counter`'s items walked the instance as
/// if it were the dict inside it, and printed whatever memory it found there.
fn global_types(module: &IRModule, types: &mut Types) -> HashMap<String, IRType> {
    fn assigned(
        body: &IRBody,
        names: &HashSet<String>,
        types: &mut Types,
        env: &mut HashMap<String, IRType>,
    ) {
        for stmt in &body.statements {
            let mut bound = HashMap::new();
            {
                // `bind` keeps a name's first type, so it is shown none.
                let mut seen = env.clone();
                for name in names {
                    seen.remove(name);
                }
                let before: HashSet<String> = seen.keys().cloned().collect();
                bind(stmt, types, &mut seen);
                bound.extend(seen.into_iter().filter(|(n, _)| !before.contains(n)));
            }
            for (name, ty) in bound {
                if names.contains(&name) {
                    note(types, name, ty);
                } else {
                    env.insert(name, ty);
                }
            }
            for nested in super::infer::nested_bodies(stmt) {
                assigned(nested, names, types, env);
            }
        }
    }
    fn note(types: &mut Types, name: String, ty: IRType) {
        let slot = types.globals.entry(name).or_insert_with(|| ty.clone());
        if *slot != ty {
            *slot = IRType::Unknown;
        }
    }
    for var in &module.variables {
        let ty = match &var.var_type {
            Some(ty) if known(ty) => ty.clone(),
            _ => types.of(&var.value, &HashMap::new()),
        };
        note(types, var.name.clone(), ty);
    }
    let methods = module.classes.iter().flat_map(|c| {
        let class = Some(c.name.as_str());
        c.methods.iter().map(move |m| (m, class))
    });
    for (func, class) in module.functions.iter().map(|f| (f, None)).chain(methods) {
        let names = declared_globals(&func.body);
        if !names.is_empty() {
            let mut env = params_env(&func.params, class);
            assigned(&func.body, &names, types, &mut env);
        }
    }
    types.globals.clone()
}

/// What the loops need to know of the module's classes, the ones the
/// standard-library passes write (`collections.Counter`, ...) included.
struct Classes {
    bases: HashMap<String, Vec<String>>,
    /// The view methods each class defines itself.
    views: HashMap<String, HashSet<String>>,
    /// The instance each class's methods store in a field, where every
    /// store agrees (`self.bag: Bag = Bag()`).
    fields: HashMap<String, HashMap<String, IRType>>,
}

impl Classes {
    fn of(module: &IRModule, types: &Types, imported: &Imported) -> Classes {
        let mut classes = Classes {
            bases: HashMap::new(),
            views: HashMap::new(),
            fields: HashMap::new(),
        };
        for (name, bases, methods) in shared::lineages(imported) {
            classes.bases.insert(name.clone(), bases);
            let views = methods
                .into_iter()
                .filter(|m| VIEWS.contains(&m.as_str()))
                .collect();
            classes.views.insert(name, views);
        }
        for class in &module.classes {
            classes
                .bases
                .insert(class.name.clone(), class.bases.clone());
            let views = class
                .methods
                .iter()
                .filter(|m| VIEWS.contains(&m.name.as_str()))
                .map(|m| m.name.clone())
                .collect();
            classes.views.insert(class.name.clone(), views);
            let mut fields = HashMap::new();
            for method in &class.methods {
                let env = params_env(&method.params, Some(&class.name));
                record_fields(&method.body, types, &env, &mut fields);
            }
            classes.fields.insert(class.name.clone(), fields);
        }
        classes
    }

    /// The class and its bases, depth first, each once.
    fn lineage(&self, class: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut stack = vec![class.to_string()];
        while let Some(c) = stack.pop() {
            if out.contains(&c) {
                continue;
            }
            if let Some(bases) = self.bases.get(&c) {
                stack.extend(bases.iter().rev().cloned());
            }
            out.push(c);
        }
        out
    }

    /// Whether `class`'s `method` is `UserDict`'s, whose loops read each
    /// value through `__getitem__` as they go.
    fn reads_through_getitem(&self, class: &str, method: &str) -> bool {
        self.lineage(class)
            .iter()
            .find(|c| self.views.get(*c).is_some_and(|v| v.contains(method)))
            .is_some_and(|owner| spec::kind_of_class(owner) == Some(Kind::UserDict))
    }

    fn defines(&self, class: &str, method: &str) -> bool {
        self.lineage(class)
            .iter()
            .any(|c| self.views.get(c).is_some_and(|v| v.contains(method)))
    }

    fn field(&self, class: &str, field: &str) -> IRType {
        self.lineage(class)
            .iter()
            .find_map(|c| self.fields.get(c).and_then(|f| f.get(field)).cloned())
            .unwrap_or(IRType::Unknown)
    }
}

/// The instances a method's `self.<field> = value` stores, by annotation or
/// by the value's type; a field given two different ones is `Unknown`.
fn record_fields(
    body: &IRBody,
    types: &Types,
    env: &HashMap<String, IRType>,
    fields: &mut HashMap<String, IRType>,
) {
    for stmt in &body.statements {
        if let IRStatement::AttributeAssign {
            object: IRExpr::Variable(name) | IRExpr::Param(name),
            attribute,
            value,
            annotation,
        } = stmt
        {
            if name == "self" {
                let ty = match annotation {
                    Some(ty @ IRType::Class(_)) => ty.clone(),
                    _ => types.of(value, env),
                };
                if matches!(ty, IRType::Class(_)) {
                    let slot = fields.entry(attribute.clone()).or_insert(ty.clone());
                    if *slot != ty {
                        *slot = IRType::Unknown;
                    }
                }
            }
        }
        for nested in super::infer::nested_bodies(stmt) {
            record_fields(nested, types, env, fields);
        }
    }
}

/// The parameters' declared types, with an untyped `self` of a method taken
/// to be an instance of its class.
fn params_env(params: &[crate::ir::IRParam], class: Option<&str>) -> HashMap<String, IRType> {
    let mut env: HashMap<String, IRType> = params
        .iter()
        .map(|p| (p.name.clone(), p.param_type.clone()))
        .collect();
    if let (Some(class), Some(first)) = (class, params.first()) {
        if first.name == "self" && matches!(first.param_type, IRType::Unknown) {
            env.insert(first.name.clone(), IRType::Class(class.to_string()));
        }
    }
    env
}

struct Pass<'a> {
    types: &'a Types,
    classes: &'a Classes,
    next: usize,
}

impl Pass<'_> {
    fn body(&mut self, body: &mut IRBody, env: &mut HashMap<String, IRType>) {
        let statements = std::mem::take(&mut body.statements);
        for stmt in statements {
            let mut produced = self.walk(stmt, env);
            for stmt in &mut produced {
                for nested in super::finalize::nested_bodies_mut(stmt) {
                    self.body(nested, env);
                }
                bind(stmt, self.types, env);
            }
            body.statements.extend(produced);
        }
    }

    /// What the receiver is: a field of an instance, by what its class's
    /// methods store in it, or anything the IR shows.
    fn receiver(&self, object: &IRExpr, env: &HashMap<String, IRType>) -> IRType {
        if let IRExpr::Attribute { object, attribute } = object {
            if let IRType::Class(class) = self.types.of(object, env) {
                return self.classes.field(&class, attribute);
            }
        }
        self.types.of(object, env)
    }

    /// A loop over a `UserDict`'s view: over the keys it holds, reading each
    /// value through `__getitem__` as the loop reaches it, as CPython's
    /// `ItemsView` and `ValuesView` do.
    fn walk_mapping(
        &mut self,
        object: IRExpr,
        method: &str,
        target: String,
        body: IRBody,
    ) -> Vec<IRStatement> {
        let n = self.next;
        self.next += 1;
        let mapping = format!("__uview_{n}");
        let hidden = format!("__ukey_{n}");
        let read = |key: &str| idx(v(&mapping), v(key));
        let mut statements = body.statements;
        let (key, mut head) = match (method, statements.first()) {
            ("keys", _) => (target, Vec::new()),
            ("values", _) => (hidden.clone(), vec![assign(&target, read(&hidden))]),
            (
                _,
                Some(IRStatement::TupleUnpack {
                    targets,
                    value: IRExpr::Variable(element),
                    starred: None,
                }),
            ) if *element == target && targets.len() == 2 => {
                let (key, value) = (targets[0].clone(), targets[1].clone());
                statements.remove(0);
                let head = vec![assign(&value, read(&key))];
                (key, head)
            }
            _ => (
                hidden.clone(),
                vec![assign(
                    &target,
                    IRExpr::TupleLiteral(vec![v(&hidden), read(&hidden)]),
                )],
            ),
        };
        head.extend(statements);
        vec![
            assign(&mapping, object),
            for_(&key, mcall(v(&mapping), VIEW_METHOD, Vec::new()), head),
        ]
    }

    /// The dict walk a loop becomes, or the statement back as it was.
    fn walk(&mut self, stmt: IRStatement, env: &HashMap<String, IRType>) -> Vec<IRStatement> {
        let IRStatement::For {
            target,
            iterable:
                IRExpr::MethodCall {
                    object,
                    method_name,
                    arguments,
                },
            body,
            else_body: None,
        } = stmt
        else {
            return vec![stmt];
        };
        let keep = |object: Box<IRExpr>,
                    method_name: String,
                    arguments: Vec<IRExpr>,
                    body: Box<IRBody>| IRStatement::For {
            target: target.clone(),
            iterable: IRExpr::MethodCall {
                object,
                method_name,
                arguments,
            },
            body,
            else_body: None,
        };
        if !VIEWS.contains(&method_name.as_str()) || !arguments.is_empty() {
            return vec![keep(object, method_name, arguments, body)];
        }
        let mut object = object;
        // An `OrderedDict`'s iterator has its own rules (see `WALK_NEXT_FN`).
        let mut ordered = false;
        if let IRType::Class(class) = self.receiver(&object, env) {
            ordered = spec::kind_of_class(&class) == Some(Kind::OrderedDict);
            if self.classes.reads_through_getitem(&class, &method_name) {
                return self.walk_mapping(*object, &method_name, target, *body);
            }
            if self.classes.defines(&class, &method_name) {
                return vec![keep(object, method_name, arguments, body)];
            }
            // A `Counter`, `defaultdict`, or `OrderedDict` reads as the dict
            // it holds, and a `ChainMap` as its maps merged: walk that.
            let held = match spec::kind_of_class(&class) {
                Some(Kind::Counter | Kind::DefaultDict | Kind::OrderedDict) => Some(DATA_METHOD),
                Some(Kind::ChainMap) => Some(VIEW_METHOD),
                _ => None,
            };
            if let Some(held) = held {
                object = Box::new(mcall(*object, held, Vec::new()));
            }
        }
        // `for k, v in x.items()` reaches here as a loop binding a hidden
        // element that its first statement unpacks into the two targets.
        let mut statements = body.statements;
        let bindings: Vec<(String, &str)> = match method_name.as_str() {
            "items" => match statements.first() {
                Some(IRStatement::TupleUnpack {
                    targets,
                    value: IRExpr::Variable(element),
                    starred: None,
                }) if element == &target && targets.len() == 2 => vec![
                    (targets[0].clone(), DICT_KEY_AT_FN),
                    (targets[1].clone(), DICT_VAL_AT_FN),
                ],
                _ => Vec::new(),
            },
            "keys" => vec![(target.clone(), DICT_KEY_AT_FN)],
            _ => vec![(target.clone(), DICT_VAL_AT_FN)],
        };
        if bindings.is_empty() {
            let body = Box::new(IRBody { statements });
            return vec![keep(object, method_name, arguments, body)];
        }
        if method_name == "items" {
            statements.remove(0);
        }

        let n = self.next;
        self.next += 1;
        let dict = format!("{DICT_VIEW_PREFIX}{n}");
        let counter = format!("__dview_at_{n}");
        let size = format!("__dview_len_{n}");
        let key = format!("__dview_key_{n}");
        // Each step checks the dict is the size it started at and its key
        // bound last has not moved, as CPython's iterator does.
        let may_change = may_change_collection(&statements);
        let mut inner = vec![
            assign(
                &counter,
                call(
                    WALK_NEXT_FN,
                    vec![
                        v(&dict),
                        v(&counter),
                        v(&size),
                        v(&key),
                        IRExpr::Const(IRConstant::Bool(may_change)),
                        int(i32::from(ordered)),
                    ],
                ),
            ),
            IRStatement::If {
                condition: cmp(v(&counter), IRCompareOp::Lt, int(0)),
                then_body: Box::new(IRBody {
                    statements: vec![IRStatement::Break],
                }),
                else_body: None,
            },
            assign(&key, call(DICT_KEY_AT_FN, vec![v(&dict), v(&counter)])),
        ];
        for (name, intrinsic) in bindings {
            let value = if intrinsic == DICT_KEY_AT_FN {
                v(&key)
            } else {
                call(intrinsic, vec![v(&dict), v(&counter)])
            };
            inner.push(assign(&name, value));
        }
        inner.extend(statements);
        vec![
            assign(&dict, *object),
            assign(&counter, int(-1)),
            assign(&size, call("len", vec![v(&dict)])),
            IRStatement::While {
                condition: IRExpr::Const(crate::ir::IRConstant::Bool(true)),
                body: Box::new(IRBody { statements: inner }),
            },
        ]
    }
}
