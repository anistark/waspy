//! The methods `@dataclass` writes: `__init__`, `__eq__`, and `__repr__`.
//!
//! CPython writes them from a class's own annotated fields and the ones its
//! dataclass bases have, so they are written once every base is in the
//! module, the ones other files define included (`ir::bases`). Until then a
//! class carries its own fields as hidden class variables ([`marked`]).

use super::build::{call, cmp, mcall, method, text, v};
use super::collections::concat;
use crate::ir::{
    IRBoolOp, IRClass, IRCompareOp, IRConstant, IRExpr, IRFunction, IRModule, IRParam, IRStatement,
    IRType, IRVariable, ParamStar,
};
use anyhow::Result;
use std::collections::HashMap;

/// The hidden class variable every dataclass has until its methods are
/// written.
const DATACLASS: &str = "<dataclass>";
/// The prefixes of the ones its fields are: without a default, and with one.
const REQUIRED: &str = "<field>";
const DEFAULTED: &str = "<field=>";

/// One `name: type [= default]` field of a `@dataclass` body, in source order.
#[derive(Clone, Debug)]
pub(crate) struct DataclassField {
    pub(crate) name: String,
    pub(crate) ty: IRType,
    pub(crate) default: Option<IRExpr>,
}

/// A dataclass's own fields, as the hidden class variables it carries them in.
pub(crate) fn marked(fields: Vec<DataclassField>) -> Vec<IRVariable> {
    let none = || IRExpr::Const(IRConstant::None);
    let mut out = vec![IRVariable {
        name: DATACLASS.to_string(),
        value: none(),
        var_type: None,
    }];
    out.extend(fields.into_iter().map(|field| {
        let prefix = if field.default.is_some() {
            DEFAULTED
        } else {
            REQUIRED
        };
        IRVariable {
            name: format!("{prefix}{}", field.name),
            value: field.default.unwrap_or_else(none),
            var_type: Some(field.ty),
        }
    }));
    out
}

/// The fields a class states, when it is a dataclass.
fn own_fields(class: &IRClass) -> Option<Vec<DataclassField>> {
    class.class_vars.iter().find(|v| v.name == DATACLASS)?;
    let fields = class.class_vars.iter().filter_map(|var| {
        let (name, default) = match var.name.strip_prefix(DEFAULTED) {
            Some(name) => (name, Some(var.value.clone())),
            None => (var.name.strip_prefix(REQUIRED)?, None),
        };
        Some(DataclassField {
            name: name.to_string(),
            ty: var.var_type.clone().unwrap_or(IRType::Unknown),
            default,
        })
    });
    Some(fields.collect())
}

/// The class and its bases, nearest first, a base two of them share after
/// both: CPython's MRO.
fn lineage<'a>(class: &'a IRClass, by_name: &HashMap<&str, &'a IRClass>) -> Vec<&'a IRClass> {
    fn walk<'a>(
        class: &'a IRClass,
        by_name: &HashMap<&str, &'a IRClass>,
        path: &mut Vec<&'a str>,
        out: &mut Vec<&'a IRClass>,
    ) {
        // A cycle is reported where the classes are laid out.
        if path.contains(&class.name.as_str()) {
            return;
        }
        path.push(&class.name);
        out.retain(|c| c.name != class.name);
        out.push(class);
        for base in class.bases.iter().filter_map(|b| by_name.get(b.as_str())) {
            walk(base, by_name, path, out);
        }
        path.pop();
    }
    let mut out = Vec::new();
    walk(class, by_name, &mut Vec::new(), &mut out);
    out
}

/// A dataclass's fields as CPython collects them: its bases' from the far end
/// of the MRO, then its own, one stated again keeping its first place.
fn all_fields(class: &IRClass, by_name: &HashMap<&str, &IRClass>) -> Vec<DataclassField> {
    let mut fields: Vec<DataclassField> = Vec::new();
    for c in lineage(class, by_name).into_iter().rev() {
        for field in own_fields(c).unwrap_or_default() {
            match fields.iter_mut().find(|f| f.name == field.name) {
                Some(stated) => *stated = field,
                None => fields.push(field),
            }
        }
    }
    fields
}

/// Write every dataclass's methods. One the class body defines wins, as in
/// CPython.
pub(crate) fn write_methods(module: &mut IRModule) -> Result<()> {
    let mut written: Vec<(usize, Vec<IRFunction>)> = Vec::new();
    {
        let by_name: HashMap<&str, &IRClass> = module
            .classes
            .iter()
            .map(|c| (c.name.as_str(), c))
            .collect();
        for (at, class) in module.classes.iter().enumerate() {
            if own_fields(class).is_none() {
                continue;
            }
            let fields = all_fields(class, &by_name);
            let mut defaulted: Option<&str> = None;
            for field in &fields {
                match (&field.default, defaulted) {
                    (Some(_), None) => defaulted = Some(&field.name),
                    (None, Some(before)) => {
                        return Err(crate::core::errors::type_error(
                            format!(
                                "non-default argument '{}' follows default argument '{before}' in \
                                 dataclass '{}'",
                                field.name, class.name
                            ),
                            None,
                        )
                        .into());
                    }
                    _ => {}
                }
            }
            let post_init = lineage(class, &by_name)
                .iter()
                .any(|c| c.methods.iter().any(|m| m.name == "__post_init__"));
            written.push((at, methods(class, &fields, post_init)));
        }
    }
    for (at, methods) in written {
        for m in &methods {
            let mut body = m.body.clone();
            super::finalize::visit_body(&mut body, &mut |e: &mut IRExpr| {
                if let IRExpr::Const(IRConstant::String(s)) = e {
                    module.memory_layout.add_string(s);
                }
                Ok(())
            })?;
        }
        let class = &mut module.classes[at];
        module.memory_layout.add_string(&class.name);
        class.class_vars.retain(|v| !is_mark(&v.name));
        class.methods.extend(methods);
    }
    Ok(())
}

fn is_mark(name: &str) -> bool {
    name == DATACLASS || name.starts_with(REQUIRED) || name.starts_with(DEFAULTED)
}

fn methods(class: &IRClass, fields: &[DataclassField], post_init: bool) -> Vec<IRFunction> {
    let has = |name: &str| class.methods.iter().any(|m| m.name == name);
    let param = |name: &str, ty: IRType, default_value: Option<IRExpr>| IRParam {
        name: name.to_string(),
        param_type: ty,
        default_value,
        keyword_only: false,
        star: ParamStar::None,
    };
    let of_class = || IRType::Class(class.name.clone());
    let field = |object: &str, name: &str| IRExpr::Attribute {
        object: Box::new(v(object)),
        attribute: name.to_string(),
    };
    let mut out = Vec::new();

    if !has("__init__") {
        let mut params = vec![param("self", of_class(), None)];
        params.extend(
            fields
                .iter()
                .map(|f| param(&f.name, f.ty.clone(), f.default.clone())),
        );
        let mut body: Vec<IRStatement> = fields
            .iter()
            .map(|f| IRStatement::AttributeAssign {
                object: v("self"),
                attribute: f.name.clone(),
                value: v(&f.name),
                annotation: Some(f.ty.clone()),
            })
            .collect();
        if post_init {
            let call = mcall(v("self"), "__post_init__", Vec::new());
            body.push(IRStatement::Expression(call));
        }
        out.push(method("__init__", params, IRType::Unknown, body));
    }

    // Two instances of one class, with equal fields. CPython answers
    // NotImplemented for another class, its subclass's included, and `==` is
    // then whether they are one object.
    if !has("__eq__") {
        let class_of = |object: &str| field(object, "__class__");
        let mut equal = cmp(class_of("self"), IRCompareOp::Is, class_of("other"));
        for f in fields {
            equal = IRExpr::BoolOp {
                left: Box::new(equal),
                right: Box::new(cmp(
                    field("self", &f.name),
                    IRCompareOp::Eq,
                    field("other", &f.name),
                )),
                op: IRBoolOp::And,
            };
        }
        out.push(method(
            "__eq__",
            vec![
                param("self", of_class(), None),
                param("other", of_class(), None),
            ],
            IRType::Bool,
            vec![IRStatement::Return(Some(equal))],
        ));
    }

    // `name=value!r` for each field, after the name of the instance's class.
    if !has("__repr__") {
        let mut parts = vec![class_name_of("self")];
        let mut label = "(".to_string();
        for (i, f) in fields.iter().enumerate() {
            if i > 0 {
                label.push_str(", ");
            }
            label.push_str(&f.name);
            label.push('=');
            parts.push(text(&std::mem::take(&mut label)));
            parts.push(call("repr", vec![field("self", &f.name)]));
        }
        label.push(')');
        parts.push(text(&label));
        out.push(method(
            "__repr__",
            vec![param("self", of_class(), None)],
            IRType::String,
            vec![IRStatement::Return(Some(concat(parts)))],
        ));
    }
    out
}

/// `type(object).__name__`.
pub(crate) fn class_name_of(object: &str) -> IRExpr {
    IRExpr::Attribute {
        object: Box::new(IRExpr::Attribute {
            object: Box::new(v(object)),
            attribute: "__class__".to_string(),
        }),
        attribute: "__name__".to_string(),
    }
}
