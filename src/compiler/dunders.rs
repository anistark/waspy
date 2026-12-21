//! Operators and builtins on instances, through the class's special methods.
//!
//! `a + b`, `-a`, `x in c`, `c[k]`, `c[k] = v`, `a += b`, `len(c)`, `abs(a)`,
//! `int(a)`, `float(a)`, `hash(a)`, calling an instance, and testing one for
//! truth are each a call of a special method when the operand's static type is
//! a class that defines (or inherits) it. Most are rewritten here into the
//! method call they mean, so the call's argument conversion, virtual dispatch,
//! and exception checks are the ordinary method call's. The ones CPython checks
//! the answer of (`len()` and truth) are emitted here.
//!
//! There is no `NotImplemented` (the name is not defined), so the method the
//! rules pick answers: the left operand's own method, or the right operand's
//! reflected one when the left has none, or when the right is an instance of
//! a subclass of the left's class that overrides the reflected method.

use crate::compiler::context::CompilationContext;
use crate::compiler::emit::Function;
use crate::compiler::exceptions::ExcArg;
use crate::compiler::expression::emit_user_call;
use crate::compiler::function::{
    emit_call_depth_step, emit_post_call_check, emit_raise, infer_value_type,
};
use crate::ir::{
    IRCompareOp, IRConstant, IRExpr, IROp, IRStatement, IRType, IRUnaryOp, MethodKind,
};
use wasm_encoder::{BlockType, Instruction as I, MemArg};

/// Every special method an operator, a truth test, or a builtin calls.
pub(crate) const PROTOCOL_METHODS: &[&str] = &[
    "__add__",
    "__radd__",
    "__iadd__",
    "__sub__",
    "__rsub__",
    "__isub__",
    "__mul__",
    "__rmul__",
    "__imul__",
    "__truediv__",
    "__rtruediv__",
    "__itruediv__",
    "__mod__",
    "__rmod__",
    "__imod__",
    "__floordiv__",
    "__rfloordiv__",
    "__ifloordiv__",
    "__pow__",
    "__rpow__",
    "__ipow__",
    "__matmul__",
    "__rmatmul__",
    "__imatmul__",
    "__lshift__",
    "__rlshift__",
    "__ilshift__",
    "__rshift__",
    "__rrshift__",
    "__irshift__",
    "__or__",
    "__ror__",
    "__ior__",
    "__xor__",
    "__rxor__",
    "__ixor__",
    "__and__",
    "__rand__",
    "__iand__",
    "__neg__",
    "__pos__",
    "__invert__",
    "__contains__",
    "__getitem__",
    "__setitem__",
    "__len__",
    "__bool__",
    "__abs__",
    "__int__",
    "__float__",
    "__hash__",
    "__round__",
];

/// The method `op` calls on its left operand, the reflected one it calls on
/// its right, and the in-place one `+=` calls.
pub(crate) fn binary_methods(op: &IROp) -> (&'static str, &'static str, &'static str) {
    match op {
        IROp::Add => ("__add__", "__radd__", "__iadd__"),
        IROp::Sub => ("__sub__", "__rsub__", "__isub__"),
        IROp::Mul => ("__mul__", "__rmul__", "__imul__"),
        IROp::Div => ("__truediv__", "__rtruediv__", "__itruediv__"),
        IROp::Mod => ("__mod__", "__rmod__", "__imod__"),
        IROp::FloorDiv => ("__floordiv__", "__rfloordiv__", "__ifloordiv__"),
        IROp::Pow => ("__pow__", "__rpow__", "__ipow__"),
        IROp::MatMul => ("__matmul__", "__rmatmul__", "__imatmul__"),
        IROp::LShift => ("__lshift__", "__rlshift__", "__ilshift__"),
        IROp::RShift => ("__rshift__", "__rrshift__", "__irshift__"),
        IROp::BitOr => ("__or__", "__ror__", "__ior__"),
        IROp::BitXor => ("__xor__", "__rxor__", "__ixor__"),
        IROp::BitAnd => ("__and__", "__rand__", "__iand__"),
    }
}

/// Whether any class of the module defines `method`, which most expressions
/// answer without inferring a type.
fn defined_anywhere(ctx: &CompilationContext, method: &str) -> bool {
    ctx.class_map
        .values()
        .any(|ci| ci.methods.contains_key(method))
}

/// The class `expr` is an instance of, when its static type is one.
fn class_of(expr: &IRExpr, ctx: &CompilationContext) -> Option<String> {
    match infer_value_type(expr, ctx) {
        IRType::Class(c) => Some(c),
        _ => None,
    }
}

fn has(ctx: &CompilationContext, class: &str, method: &str) -> bool {
    ctx.get_class_info(class)
        .is_some_and(|ci| ci.methods.contains_key(method))
}

/// A field read off a local or parameter, which is not a property: reading it
/// runs nothing of the program's.
fn plain_field(expr: &IRExpr, ctx: &CompilationContext) -> bool {
    let IRExpr::Attribute { object, attribute } = expr else {
        return false;
    };
    if !matches!(object.as_ref(), IRExpr::Variable(_) | IRExpr::Param(_)) {
        return false;
    }
    match class_of(object, ctx) {
        Some(class) => !has(ctx, &class, attribute),
        None => false,
    }
}

/// A constant or a local: evaluating something else first cannot change it,
/// so the two operands may be evaluated in either order.
fn order_free(expr: &IRExpr) -> bool {
    match expr {
        IRExpr::Const(_) | IRExpr::Variable(_) | IRExpr::Param(_) => true,
        // A negative number is written as a negated constant.
        IRExpr::UnaryOp {
            operand,
            op: IRUnaryOp::Neg | IRUnaryOp::UAdd,
        } => matches!(operand.as_ref(), IRExpr::Const(_)),
        // A literal of such values only allocates, which nothing can see
        // happen earlier (`messages=[{"role": "user", "content": text}]`);
        // a dict's keys are constants, so hashing them runs no code.
        IRExpr::ListLiteral(items) | IRExpr::TupleLiteral(items) => items.iter().all(order_free),
        IRExpr::DictLiteral(entries) => entries
            .iter()
            .all(|(k, v)| matches!(k, IRExpr::Const(_)) && order_free(v)),
        _ => false,
    }
}

/// Whether `expr` is [`order_free`], or `+`, `-`, or `*` of ints over such
/// operands, which can neither raise (an int wraps here) nor change anything,
/// so it reads the same evaluated earlier: an index like `b[k + 1]`.
fn order_free_index(expr: &IRExpr, ctx: &CompilationContext) -> bool {
    match expr {
        IRExpr::BinaryOp {
            left,
            right,
            op: IROp::Add | IROp::Sub | IROp::Mul,
        } => [left, right].iter().all(|e| {
            order_free_index(e, ctx)
                && (matches!(
                    e.as_ref(),
                    IRExpr::Const(IRConstant::Int(_)) | IRExpr::BinaryOp { .. }
                ) || infer_value_type(e, ctx) == IRType::Int)
        }),
        other => order_free(other),
    }
}

fn call(object: &IRExpr, method: &str, arguments: Vec<IRExpr>) -> IRExpr {
    IRExpr::MethodCall {
        object: Box::new(object.clone()),
        method_name: method.to_string(),
        arguments,
    }
}

/// How an instance of a class reads as a builtin value, when it does: a named
/// tuple as the tuple of its fields, a `collections` class as the dict or
/// list it holds.
#[derive(Clone, Copy, PartialEq)]
enum View {
    /// A value made from the instance (a named tuple's tuple, a ChainMap's
    /// merged dict): reading it is reading the instance, changing it is not.
    Copy,
    /// The container the instance holds, so changing it changes the instance.
    Shared,
}

fn view_kind(ctx: &CompilationContext, class: &str) -> Option<View> {
    if has(ctx, class, crate::ir::DATA_METHOD) {
        Some(View::Shared)
    } else if has(ctx, class, crate::ir::VIEW_METHOD) {
        Some(View::Copy)
    } else {
        None
    }
}

/// Whether code generation refuses `what` on instances of `class` (its
/// `<refused>` class variable names it).
fn is_refused(ctx: &CompilationContext, class: &str, what: &str) -> bool {
    let Some(ci) = ctx.get_class_info(class) else {
        return false;
    };
    ci.mro.iter().any(|c| {
        matches!(
            ctx.get_class_info(c)
                .and_then(|ci| ci.class_var_values.get(crate::ir::REFUSED_VAR)),
            Some(IRExpr::TupleLiteral(items)) if items.iter().any(|i| {
                matches!(i, IRExpr::Const(crate::ir::IRConstant::String(s)) if s == what)
            })
        )
    })
}

/// What `class`'s view is: its view method's declared result.
fn view_type(ctx: &CompilationContext, class: &str) -> Option<IRType> {
    let method = match view_kind(ctx, class)? {
        View::Shared => crate::ir::DATA_METHOD,
        View::Copy => crate::ir::VIEW_METHOD,
    };
    let owner = ctx
        .get_class_info(class)?
        .method_owner
        .get(method)
        .cloned()
        .unwrap_or_else(|| class.to_string());
    ctx.get_function_info(&format!("{owner}::{method}"))
        .map(|f| f.return_type.clone())
}

/// Whether instances of `class` cannot be changed once made (its
/// `<frozen>` class variable says so): the `datetime` classes.
pub(crate) fn is_frozen(ctx: &CompilationContext, class: &str) -> bool {
    ctx.get_class_info(class)
        .is_some_and(|ci| ci.class_var_values.contains_key(crate::ir::FROZEN_VAR))
}

/// Whether instances of `class` are named tuples, which read as the tuple of
/// their fields.
pub(crate) fn is_named_tuple(ctx: &CompilationContext, class: &str) -> bool {
    view_kind(ctx, class) == Some(View::Copy)
        && matches!(view_type(ctx, class), Some(IRType::Tuple(_)))
}

/// `expr` read as the builtin value it is, when its class has a view.
fn view_of(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let class = class_of(expr, ctx)?;
    let method = match view_kind(ctx, &class)? {
        View::Shared => crate::ir::DATA_METHOD,
        View::Copy => crate::ir::VIEW_METHOD,
    };
    Some(call(expr, method, Vec::new()))
}

/// `expr` as what walking it yields: its view, or `<walk>` when that is not
/// what the view holds. CPython walks a sequence through `__getitem__`, so a
/// subclass overriding it is refused rather than walked as its data.
fn walk_of(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let class = class_of(expr, ctx)?;
    if is_refused(ctx, &class, crate::ir::REFUSE_WALK) {
        ctx.report(format!(
            "walking an instance of '{class}', a sequence whose __getitem__ a subclass overrides, \
             is not supported: CPython walks it through that method. Hint: walk `.data`, or \
             index it in a loop over range(len(x))"
        ));
    }
    if has(ctx, &class, crate::ir::WALK_METHOD) {
        return Some(call(expr, crate::ir::WALK_METHOD, Vec::new()));
    }
    view_of(expr, ctx)
}

/// `expr` as `dict(expr)` reads it: through `__getitem__` for a mapping that
/// has one written for that, else its view.
fn mapping_of(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let class = class_of(expr, ctx)?;
    if has(ctx, &class, crate::ir::MAPPING_METHOD) {
        return Some(call(expr, crate::ir::MAPPING_METHOD, Vec::new()));
    }
    view_of(expr, ctx)
}

/// `expr`'s shared view: the container it holds, which a change goes to.
fn shared_view_of(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let class = class_of(expr, ctx)?;
    (view_kind(ctx, &class)? == View::Shared)
        .then(|| call(expr, crate::ir::DATA_METHOD, Vec::new()))
}

/// `expr`'s view, when `expr` is an instance whose class reads as a builtin
/// value of `slot`'s kind (a dict-like class where a dict is expected, a
/// deque where a list is, a named tuple where a tuple is). A class that is
/// not a subclass of the builtin (ChainMap, whose view is a merged copy)
/// does not.
pub(crate) fn shared_view_for(
    expr: &IRExpr,
    slot: &IRType,
    ctx: &CompilationContext,
) -> Option<IRExpr> {
    if !matches!(
        slot,
        IRType::Dict(..) | IRType::List(_) | IRType::Tuple(_) | IRType::VarTuple(_)
    ) {
        return None;
    }
    let class = class_of(expr, ctx)?;
    let view = view_type(ctx, &class)?;
    let fits = match (view_kind(ctx, &class)?, &view, slot) {
        (View::Shared, IRType::Dict(..), IRType::Dict(..)) => true,
        // A deque is not a list in CPython.
        (View::Shared, _, _) => false,
        (View::Copy, IRType::Tuple(_), IRType::Tuple(_) | IRType::VarTuple(_)) => {
            is_named_tuple(ctx, &class)
        }
        _ => false,
    };
    fits.then(|| view_of(expr, ctx)).flatten()
}

/// What `json.dumps` serializes an instance as: a named tuple's tuple, and
/// the dict a dict-like `collections` class holds (which CPython serializes
/// as the dict subclass it is). `None` for any other value.
pub(crate) fn json_view(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let class = class_of(expr, ctx)?;
    match (view_kind(ctx, &class)?, view_type(ctx, &class)?) {
        (View::Shared, IRType::Dict(..)) => view_of(expr, ctx),
        (View::Copy, IRType::Tuple(_)) if is_named_tuple(ctx, &class) => view_of(expr, ctx),
        _ => None,
    }
}

/// `expr` as a named tuple's tuple if it is one, else itself.
fn viewed_tuple(expr: &IRExpr, ctx: &CompilationContext) -> IRExpr {
    match class_of(expr, ctx) {
        Some(c) if is_named_tuple(ctx, &c) => view_of(expr, ctx).expect("a named tuple has a view"),
        _ => expr.clone(),
    }
}

fn any_view(ctx: &CompilationContext) -> bool {
    defined_anywhere(ctx, crate::ir::VIEW_METHOD) || defined_anywhere(ctx, crate::ir::DATA_METHOD)
}

/// Whether a value of `ty` is a tuple, or a named tuple.
fn tuple_like(ty: &IRType, ctx: &CompilationContext) -> bool {
    match ty {
        IRType::Tuple(_) | IRType::VarTuple(_) => true,
        IRType::Class(c) => is_named_tuple(ctx, c),
        _ => false,
    }
}

/// The methods of its view a class answers for its instances (its
/// `<delegates>`): the ones whose meaning is the builtin value's.
fn delegates(ctx: &CompilationContext, class: &str, method: &str) -> bool {
    let Some(IRExpr::TupleLiteral(items)) = ctx
        .get_class_info(class)
        .and_then(|ci| ci.class_var_values.get(crate::ir::DELEGATES_VAR))
    else {
        return false;
    };
    items
        .iter()
        .any(|i| matches!(i, IRExpr::Const(crate::ir::IRConstant::String(s)) if s == method))
}

/// Report a call of a method `class` refuses, and say whether it was one.
fn refuse_method(class: &str, method: &str, ctx: &CompilationContext) -> bool {
    if !is_refused(ctx, class, method) {
        return false;
    }
    ctx.report(format!(
        "'{class}.{method}()' makes a new instance through the class's own __init__ or copies \
         its attributes, which is not supported here. Hint: define '{method}' in '{class}', or \
         make the instance yourself"
    ));
    true
}

/// Whether `class` reaches a plain `method` defined further down its MRO than
/// every variant of it, which then overrides them.
fn overrides_variants(ctx: &CompilationContext, class: &str, method: &str) -> bool {
    let Some(ci) = ctx.get_class_info(class) else {
        return false;
    };
    let Some(plain) = ci.method_owner.get(method) else {
        return false;
    };
    let at = |owner: &String| ci.mro.iter().position(|c| c == owner);
    let prefix = format!("{method}<");
    ci.method_owner
        .iter()
        .filter(|(m, _)| m.starts_with(&prefix))
        .all(|(_, owner)| at(plain) < at(owner))
}

/// Whether `class` has a variant of `method` for some argument type.
fn has_variants(ctx: &CompilationContext, class: &str, method: &str) -> bool {
    let prefix = format!("{method}<");
    ctx.get_class_info(class)
        .is_some_and(|ci| ci.methods.keys().any(|m| m.starts_with(&prefix)))
}

/// `obj.method(arg)` as the call of the variant of `method` for `arg`'s
/// type, or for the builtin value `arg` reads as. A method with variants and
/// none for the argument is refused.
fn rewrite_variant(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let IRExpr::MethodCall {
        object,
        method_name,
        arguments,
    } = expr
    else {
        return None;
    };
    // `super().m(x)` picks among the variants of the class it reaches.
    let is_super = matches!(object.as_ref(),
        IRExpr::FunctionCall { function_name, arguments }
            if function_name == "super" && arguments.is_empty());
    let class = if is_super {
        let current = ctx.current_class.as_ref()?;
        ctx.get_class_info(current)?
            .mro
            .iter()
            .skip(1)
            .find(|c| has_variants(ctx, c, method_name))?
            .clone()
    } else {
        class_of(object, ctx)?
    };
    if !has_variants(ctx, &class, method_name) {
        return None;
    }
    if refuse_method(&class, method_name, ctx) {
        return Some((**object).clone());
    }
    // A subclass's own method overrides the variants of the one it replaces.
    if overrides_variants(ctx, &class, method_name) {
        return None;
    }
    // `m.update(a=1)`: the keywords as the dict of strings they are.
    if !arguments.is_empty()
        && arguments
            .iter()
            .all(|a| matches!(a, IRExpr::Keyword { .. }))
    {
        let dict = IRExpr::DictLiteral(
            arguments
                .iter()
                .filter_map(|a| match a {
                    IRExpr::Keyword { name, value } => Some((
                        IRExpr::Const(crate::ir::IRConstant::String(name.clone())),
                        (**value).clone(),
                    )),
                    _ => None,
                })
                .collect(),
        );
        return Some(call(object, method_name, vec![dict]));
    }
    if let [arg] = arguments.as_slice() {
        if !matches!(arg, IRExpr::Keyword { .. }) {
            let ty = argument_type(arg, ctx);
            let named = |t: &IRType| {
                crate::ir::collections::spec::variant(method_name, t)
                    .filter(|n| has(ctx, &class, n))
            };
            if let Some(n) = named(&ty).or_else(|| fitting_variant(ctx, &class, method_name, &ty)) {
                return Some(call(object, &n, vec![arg.clone()]));
            }
            if let IRType::Class(c) = &ty {
                if let (Some(vt), Some(view)) = (view_type(ctx, c), mapping_of(arg, ctx)) {
                    if let Some(n) = named(&vt) {
                        return Some(call(object, &n, vec![view]));
                    }
                }
            }
            if has(ctx, &class, method_name) {
                return None;
            }
            // In the scan, a comprehension's variables may not be typed yet,
            // which leaves its elements unknown: code generation decides.
            if ctx.scanning.get() && has_unknown(&ty) {
                return None;
            }
            let shown = match method_name.as_str() {
                m if m == crate::ir::FROM_METHOD => format!("{class}()"),
                m => format!("{class}.{m}()"),
            };
            ctx.report(format!(
                "{shown} of a '{}' is not supported",
                crate::type_to_string(&ty)
            ));
            return Some((**object).clone());
        }
    }
    None
}

/// Whether a type has a part not known yet.
fn has_unknown(ty: &IRType) -> bool {
    match ty {
        IRType::Unknown => true,
        IRType::List(e) | IRType::Set(e) | IRType::VarTuple(e) | IRType::Optional(e) => {
            has_unknown(e)
        }
        IRType::Dict(k, v) => has_unknown(k) || has_unknown(v),
        IRType::Tuple(members) => members.iter().any(has_unknown),
        _ => false,
    }
}

/// What an argument is, the literals of ints and bools included, which
/// [`infer_value_type`] leaves to their emission.
fn argument_type(expr: &IRExpr, ctx: &CompilationContext) -> IRType {
    let one = |items: &[IRExpr]| {
        let types: Vec<IRType> = items.iter().map(|i| argument_type(i, ctx)).collect();
        match types.first() {
            Some(first) if types.iter().all(|t| t == first) => first.clone(),
            _ => IRType::Unknown,
        }
    };
    match expr {
        IRExpr::Const(crate::ir::IRConstant::Int(_)) => IRType::Int,
        IRExpr::Const(crate::ir::IRConstant::Bool(_)) => IRType::Bool,
        IRExpr::ListLiteral(items) if !items.is_empty() => IRType::List(Box::new(one(items))),
        IRExpr::SetLiteral(items) if !items.is_empty() => IRType::Set(Box::new(one(items))),
        IRExpr::TupleLiteral(items) => {
            IRType::Tuple(items.iter().map(|i| argument_type(i, ctx)).collect())
        }
        IRExpr::DictLiteral(pairs) if !pairs.is_empty() => {
            let keys: Vec<IRExpr> = pairs.iter().map(|(k, _)| k.clone()).collect();
            let values: Vec<IRExpr> = pairs.iter().map(|(_, v)| v.clone()).collect();
            IRType::Dict(Box::new(one(&keys)), Box::new(one(&values)))
        }
        IRExpr::UnaryOp {
            operand,
            op: IRUnaryOp::Neg | IRUnaryOp::UAdd,
        } if matches!(**operand, IRExpr::Const(_)) => argument_type(operand, ctx),
        other => infer_value_type(other, ctx),
    }
}

/// The one variant of `method` whose argument type `actual` fits where the
/// value's elements are not typed until they are emitted (`[1, 2]`, whose
/// ints are words until then): an untyped word fits an int or a bool.
fn fitting_variant(
    ctx: &CompilationContext,
    class: &str,
    method: &str,
    actual: &IRType,
) -> Option<String> {
    fn fits(a: &IRType, w: &IRType) -> bool {
        match (a, w) {
            _ if a == w => true,
            (IRType::Unknown | IRType::Any, IRType::Int | IRType::Bool) => true,
            (IRType::List(x), IRType::List(y))
            | (IRType::Set(x), IRType::Set(y))
            | (IRType::VarTuple(x), IRType::VarTuple(y)) => fits(x, y),
            (IRType::Dict(a, b), IRType::Dict(c, d)) => fits(a, c) && fits(b, d),
            (IRType::Tuple(xs), IRType::Tuple(ys)) => {
                xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| fits(x, y))
            }
            (IRType::Tuple(xs), IRType::VarTuple(y)) => xs.iter().all(|x| fits(x, y)),
            _ => false,
        }
    }
    let prefix = format!("{method}<");
    let variants: Vec<(&String, IRType)> = ctx
        .get_class_info(class)?
        .methods
        .keys()
        .filter_map(|m| {
            let w = m
                .strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix('>'))
                .and_then(crate::ir::collections::spec::decode)?;
            Some((m, w))
        })
        .collect();
    let only = |found: Vec<&String>| match found.as_slice() {
        [one] => Some((*one).clone()),
        _ => None,
    };
    let exact: Vec<&String> = variants
        .iter()
        .filter(|(_, w)| fits(actual, w))
        .map(|(m, _)| *m)
        .collect();
    if !exact.is_empty() {
        return only(exact);
    }
    // An int is taken where a float is, as an argument is.
    if matches!(actual, IRType::Int | IRType::Bool) {
        return only(
            variants
                .iter()
                .filter(|(_, w)| *w == IRType::Float)
                .map(|(m, _)| *m)
                .collect(),
        );
    }
    None
}

/// `od.popitem(last=False)` and `od.move_to_end(k, last=False)`: the
/// keyword in its place.
fn place_last(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let IRExpr::MethodCall {
        object,
        method_name,
        arguments,
    } = expr
    else {
        return None;
    };
    let at = match method_name.as_str() {
        "popitem" => 0,
        "move_to_end" => 1,
        _ => return None,
    };
    let (Some(IRExpr::Keyword { name, value }), Some(class)) =
        (arguments.last(), class_of(object, ctx))
    else {
        return None;
    };
    if name != "last" || !has(ctx, &class, method_name) || arguments.len() != at + 1 {
        return None;
    }
    let mut placed = arguments[..at].to_vec();
    placed.push((**value).clone());
    Some(call(object, method_name, placed))
}

/// The builtin functions that walk an argument, which take a viewed instance
/// as the value it reads as.
const WALKING_BUILTINS: &[&str] = &[
    "sum",
    "min",
    "max",
    "sorted",
    "enumerate",
    "zip",
    "set",
    "any",
    "all",
    "reversed",
    "__sorted_desc",
    "dict",
    "list",
    "tuple",
    "frozenset",
];

/// Arguments with each viewed instance replaced by its view, and each
/// `reversed()` by the list it walks, when any is.
fn view_arguments(arguments: &[IRExpr], ctx: &CompilationContext) -> Option<Vec<IRExpr>> {
    let views: Vec<Option<IRExpr>> = arguments
        .iter()
        .map(|a| match a {
            IRExpr::Keyword { .. } => None,
            other => reversed_walk(other, ctx).or_else(|| walk_of(other, ctx)),
        })
        .collect();
    if views.iter().all(Option::is_none) {
        return None;
    }
    Some(
        views
            .into_iter()
            .zip(arguments)
            .map(|(view, a)| view.unwrap_or_else(|| a.clone()))
            .collect(),
    )
}

/// An instance read as its view wherever CPython reads it as the builtin
/// value it is (or, for a dict or list subclass, is a subclass of).
fn rewrite_view(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    match expr {
        IRExpr::Indexing { container, index } => {
            let class = class_of(container, ctx)?;
            if has(ctx, &class, "__getitem__") {
                return None;
            }
            Some(IRExpr::Indexing {
                container: Box::new(view_of(container, ctx)?),
                index: index.clone(),
            })
        }
        IRExpr::Slicing {
            container,
            start,
            end,
            step,
        } => {
            let class = class_of(container, ctx)?;
            // A slice of a UserList or UserString is an instance of its class.
            if has(ctx, &class, crate::ir::WRAP_METHOD) {
                if refuse_method(&class, "__getitem__", ctx) {
                    return Some((**container).clone());
                }
                return Some(call(
                    container,
                    crate::ir::WRAP_METHOD,
                    vec![IRExpr::Slicing {
                        container: Box::new(view_of(container, ctx)?),
                        start: start.clone(),
                        end: end.clone(),
                        step: step.clone(),
                    }],
                ));
            }
            if has(ctx, &class, "__getitem__") {
                return None;
            }
            Some(IRExpr::Slicing {
                container: Box::new(view_of(container, ctx)?),
                start: start.clone(),
                end: end.clone(),
                step: step.clone(),
            })
        }
        IRExpr::CompareOp { left, right, op } => {
            let (lt, rt) = (infer_value_type(left, ctx), infer_value_type(right, ctx));
            let named = |t: &IRType| matches!(t, IRType::Class(c) if is_named_tuple(ctx, c));
            match op {
                IRCompareOp::In | IRCompareOp::NotIn => {
                    let class = class_of(right, ctx)?;
                    if has(ctx, &class, "__contains__") {
                        return None;
                    }
                    Some(IRExpr::CompareOp {
                        left: left.clone(),
                        right: Box::new(view_of(right, ctx)?),
                        op: op.clone(),
                    })
                }
                IRCompareOp::Is | IRCompareOp::IsNot => None,
                // A named tuple against a tuple or another named tuple, as
                // tuples compare.
                _ if (named(&lt) || named(&rt)) && tuple_like(&lt, ctx) && tuple_like(&rt, ctx) => {
                    Some(IRExpr::CompareOp {
                        left: Box::new(viewed_tuple(left, ctx)),
                        right: Box::new(viewed_tuple(right, ctx)),
                        op: op.clone(),
                    })
                }
                // An instance compared for equality with a builtin value, or
                // with an instance whose class has no `__eq__` of its own:
                // as the value it reads as.
                IRCompareOp::Eq | IRCompareOp::NotEq => {
                    let side = |e: &IRExpr, t: &IRType, other: &IRType| match t {
                        IRType::Class(c) if is_refused(ctx, c, "__eq__") => {
                            ctx.report(format!(
                                "comparing a {} with == is not supported",
                                c.split('<').next().unwrap_or(c)
                            ));
                            None
                        }
                        IRType::Class(c)
                            if view_kind(ctx, c).is_some()
                                && (!matches!(other, IRType::Class(_))
                                    || !has(ctx, c, "__eq__")) =>
                        {
                            mapping_of(e, ctx)
                        }
                        _ => None,
                    };
                    let (l, r) = (side(left, &lt, &rt), side(right, &rt, &lt));
                    if l.is_none() && r.is_none() {
                        return None;
                    }
                    Some(IRExpr::CompareOp {
                        left: Box::new(l.unwrap_or_else(|| (**left).clone())),
                        right: Box::new(r.unwrap_or_else(|| (**right).clone())),
                        op: op.clone(),
                    })
                }
                // A UserList or UserString orders against the builtin value
                // it holds as that value does.
                _ => {
                    let wrapped = |t: &IRType| matches!(t, IRType::Class(c) if has(ctx, c, crate::ir::WRAP_METHOD));
                    if wrapped(&lt) == wrapped(&rt) {
                        return None;
                    }
                    let side = |e: &IRExpr, t: &IRType| {
                        if wrapped(t) {
                            view_of(e, ctx)
                        } else {
                            Some(e.clone())
                        }
                    };
                    Some(IRExpr::CompareOp {
                        left: Box::new(side(left, &lt)?),
                        right: Box::new(side(right, &rt)?),
                        op: op.clone(),
                    })
                }
            }
        }
        // A named tuple concatenated or repeated is its tuple's.
        IRExpr::BinaryOp { left, right, op } if matches!(op, IROp::Add | IROp::Mul) => {
            let tuple_of = |e: &IRExpr| match class_of(e, ctx) {
                Some(c) if is_named_tuple(ctx, &c) => view_of(e, ctx),
                _ => None,
            };
            let (l, r) = (tuple_of(left), tuple_of(right));
            if l.is_none() && r.is_none() {
                return None;
            }
            Some(IRExpr::BinaryOp {
                left: Box::new(l.unwrap_or_else(|| (**left).clone())),
                right: Box::new(r.unwrap_or_else(|| (**right).clone())),
                op: op.clone(),
            })
        }
        IRExpr::MethodCall {
            object,
            method_name,
            arguments,
        } => {
            if let Some(class) = class_of(object, ctx) {
                let kind = view_kind(ctx, &class)?;
                if refuse_method(&class, method_name, ctx) {
                    return Some((**object).clone());
                }
                if has(ctx, &class, method_name) {
                    return None;
                }
                if method_name == "_replace" && is_named_tuple(ctx, &class) {
                    return replace(object, &class, arguments, ctx);
                }
                // A method the class does not define is its view's, for the
                // ones the class names as its view's.
                let _ = kind;
                if !delegates(ctx, &class, method_name) {
                    return None;
                }
                return Some(call(&view_of(object, ctx)?, method_name, arguments.clone()));
            }
            // A builtin method that walks its argument.
            if !matches!(method_name.as_str(), "join" | "extend" | "update") {
                return None;
            }
            Some(IRExpr::MethodCall {
                object: object.clone(),
                method_name: method_name.clone(),
                arguments: view_arguments(arguments, ctx)?,
            })
        }
        IRExpr::FunctionCall {
            function_name,
            arguments,
        } => {
            if ctx.get_function_info(function_name).is_some() {
                return None;
            }
            if function_name == "isinstance" {
                // `isinstance(c, Counter)`: whether `c`'s class is that
                // `collections` class, whatever it holds.
                if let [value, IRExpr::Variable(t)] = arguments.as_slice() {
                    if let Some((module, name)) = ctx.stdlib_imports.get(t) {
                        if module == "collections" && order_free(value) {
                            let wanted = crate::ir::collections::spec::Kind::named(name)?;
                            // `collections` classes are subclassed through
                            // the user classes, so look along the MRO.
                            let is = class_of(value, ctx).is_some_and(|c| {
                                ctx.get_class_info(&c).is_some_and(|ci| {
                                    ci.mro.iter().any(|m| {
                                        crate::ir::collections::spec::kind_of_class(m)
                                            == Some(wanted)
                                    })
                                })
                            });
                            return Some(IRExpr::Const(crate::ir::IRConstant::Bool(is)));
                        }
                    }
                }
                // A named tuple is a tuple, and a dict-like `collections`
                // class a dict.
                if let [value, IRExpr::Variable(t)] = arguments.as_slice() {
                    let ty = view_type(ctx, &class_of(value, ctx)?)?;
                    let is = match (t.as_str(), &ty) {
                        ("tuple", IRType::Tuple(_)) => true,
                        ("dict", IRType::Dict(..)) => {
                            view_kind(ctx, &class_of(value, ctx)?) == Some(View::Shared)
                        }
                        _ => return None,
                    };
                    if order_free(value) {
                        return Some(IRExpr::Const(crate::ir::IRConstant::Bool(is)));
                    }
                }
                return None;
            }
            // `bytes(b)` of a bytearray: a copy of the bytes it holds.
            if function_name == "bytes" && ctx.get_function_info(function_name).is_none() {
                let [arg] = arguments.as_slice() else {
                    return None;
                };
                return (class_of(arg, ctx)? == crate::ir::BYTEARRAY)
                    .then(|| call(arg, crate::ir::VIEW_METHOD, Vec::new()));
            }
            if function_name == "len" {
                let class = class_of(arguments.first()?, ctx)?;
                if has(ctx, &class, "__len__") {
                    return None;
                }
                return Some(IRExpr::FunctionCall {
                    function_name: function_name.clone(),
                    arguments: vec![view_of(&arguments[0], ctx)?],
                });
            }
            if !WALKING_BUILTINS.contains(&function_name.as_str()) {
                return None;
            }
            Some(IRExpr::FunctionCall {
                function_name: function_name.clone(),
                arguments: view_arguments(arguments, ctx)?,
            })
        }
        IRExpr::Comprehension {
            kind,
            element,
            value,
            generators,
        } => {
            // An instance iterated, or a named tuple unpacked from each
            // element.
            let views: Vec<Option<IRExpr>> = generators
                .iter()
                .map(|g| {
                    // `list(x)` is a comprehension that does nothing else, so
                    // nothing runs between the reads.
                    let copies = generators.len() == 1
                        && g.conditions.is_empty()
                        && g.targets.len() == 1
                        && matches!(element.as_ref(), IRExpr::Variable(e) if *e == g.targets[0]);
                    if let Some(class) = class_of(&g.iterable, ctx).filter(|_| !copies) {
                        if is_refused(ctx, &class, crate::ir::REFUSE_COMPREHENSION) {
                            ctx.report(format!(
                                "a comprehension over a mapping's values, when a subclass \
                                 overrides __getitem__, is not supported: each value would be \
                                 read before the comprehension runs ('{class}'). Hint: use a \
                                 for loop"
                            ));
                        }
                    }
                    reversed_walk(&g.iterable, ctx)
                        .or_else(|| walk_of(&g.iterable, ctx))
                        .or_else(|| {
                            if g.targets.len() < 2 {
                                return None;
                            }
                            let class = match infer_value_type(&g.iterable, ctx) {
                                IRType::List(e) | IRType::VarTuple(e) | IRType::Set(e) => {
                                    match *e {
                                        IRType::Class(c) if is_named_tuple(ctx, &c) => c,
                                        _ => return None,
                                    }
                                }
                                _ => return None,
                            };
                            let each = format!("__nt_{class}_{}", g.targets.join("_"));
                            Some(IRExpr::Comprehension {
                                kind: crate::ir::IRComprehensionKind::List,
                                element: Box::new(call(
                                    &IRExpr::Variable(each.clone()),
                                    crate::ir::VIEW_METHOD,
                                    Vec::new(),
                                )),
                                value: None,
                                generators: vec![crate::ir::IRGenerator {
                                    targets: vec![each],
                                    iterable: g.iterable.clone(),
                                    conditions: Vec::new(),
                                }],
                            })
                        })
                })
                .collect();
            if views.iter().all(Option::is_none) {
                return None;
            }
            Some(IRExpr::Comprehension {
                kind: *kind,
                element: element.clone(),
                value: value.clone(),
                generators: generators
                    .iter()
                    .zip(views)
                    .map(|(g, view)| crate::ir::IRGenerator {
                        targets: g.targets.clone(),
                        iterable: view.unwrap_or_else(|| g.iterable.clone()),
                        conditions: g.conditions.clone(),
                    })
                    .collect(),
            })
        }
        _ => None,
    }
}

/// `p._replace(x=1)`: a new instance with the named fields replaced and the
/// others read from `p`, which must be a plain path since it is read once per
/// field.
fn replace(
    object: &IRExpr,
    class: &str,
    arguments: &[IRExpr],
    ctx: &CompilationContext,
) -> Option<IRExpr> {
    let fields: Vec<String> = ctx
        .get_function_info(&format!("{class}::__init__"))
        .map(|_| ())
        .and_then(|_| named_tuple_fields(ctx, class))?;
    let mut given: Vec<(String, IRExpr)> = Vec::new();
    for a in arguments {
        match a {
            IRExpr::Keyword { name, value } => given.push((name.clone(), (**value).clone())),
            _ => {
                ctx.report(format!(
                    "{class}._replace() takes only keyword arguments, as CPython's does"
                ));
                return Some(IRExpr::Const(crate::ir::IRConstant::None));
            }
        }
    }
    if let Some((bad, _)) = given.iter().find(|(n, _)| !fields.contains(n)) {
        ctx.report(format!("Got unexpected field names: ['{bad}']"));
        return Some(IRExpr::Const(crate::ir::IRConstant::None));
    }
    if !matches!(object, IRExpr::Variable(_) | IRExpr::Param(_)) && given.len() < fields.len() {
        ctx.report(format!(
            "{class}._replace() on an expression is not supported. Hint: assign the instance to              a variable first"
        ));
        return Some(IRExpr::Const(crate::ir::IRConstant::None));
    }
    let arguments = fields
        .iter()
        .map(|f| match given.iter().find(|(n, _)| n == f) {
            Some((_, value)) => value.clone(),
            None => IRExpr::Attribute {
                object: Box::new(object.clone()),
                attribute: f.clone(),
            },
        })
        .collect();
    // Of the instance's own class, which may be one deriving from `class`.
    if ctx.classes_of(class).len() > 1 {
        let mut like = vec![object.clone()];
        like.extend::<Vec<IRExpr>>(arguments);
        return Some(IRExpr::FunctionCall {
            function_name: crate::ir::CONSTRUCT_LIKE_FN.to_string(),
            arguments: like,
        });
    }
    Some(IRExpr::FunctionCall {
        function_name: class.to_string(),
        arguments,
    })
}

/// A named tuple's fields, in order: its `_fields`.
pub(crate) fn named_tuple_fields(ctx: &CompilationContext, class: &str) -> Option<Vec<String>> {
    match ctx.get_class_info(class)?.class_var_values.get("_fields")? {
        IRExpr::TupleLiteral(items) => items
            .iter()
            .map(|i| match i {
                IRExpr::Const(crate::ir::IRConstant::String(s)) => Some(s.clone()),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

/// `right.reflected(left)`, which evaluates the right operand first, when that
/// order cannot be told apart from CPython's.
fn reflected(left: &IRExpr, right: &IRExpr, method: &str) -> Option<IRExpr> {
    (order_free(left) || order_free(right)).then(|| call(right, method, vec![left.clone()]))
}

/// The binary operator `left op right` as the method call it is, when either
/// operand is an instance whose class defines the method.
fn rewrite_binary(
    left: &IRExpr,
    right: &IRExpr,
    op: &IROp,
    ctx: &CompilationContext,
) -> Option<IRExpr> {
    let (own, refl, _) = binary_methods(op);
    // A method with variants by its argument's type is one too.
    let has = |ctx: &CompilationContext, class: &str, method: &str| {
        has(ctx, class, method) || has_variants(ctx, class, method)
    };
    let somewhere = |m: &str| {
        let prefix = format!("{m}<");
        ctx.class_map
            .values()
            .any(|ci| ci.methods.keys().any(|k| k == m || k.starts_with(&prefix)))
    };
    if !somewhere(own) && !somewhere(refl) {
        return None;
    }
    let lc = class_of(left, ctx);
    let rc = class_of(right, ctx);
    // A subclass's reflected method goes first when it overrides the left's.
    if let (Some(l), Some(r)) = (&lc, &rc) {
        if l != r && ctx.is_class_or_subclass(r, l) && has(ctx, r, refl) {
            let mine = ctx.get_class_info(r).and_then(|ci| ci.methods.get(refl));
            let theirs = ctx.get_class_info(l).and_then(|ci| ci.methods.get(refl));
            if mine != theirs {
                return reflected(left, right, refl);
            }
        }
    }
    if let Some(l) = &lc {
        if has(ctx, l, own) {
            return Some(call(left, own, vec![right.clone()]));
        }
    }
    if let Some(r) = &rc {
        if has(ctx, r, refl) {
            return reflected(left, right, refl);
        }
    }
    None
}

/// `expr` as the special-method call it means, when it is one.
pub(crate) fn rewrite(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    // An operation on a JavaScript value is the bridge's.
    if let Some(bridged) = crate::compiler::js::rewrite(expr, ctx) {
        return Some(bridged);
    }
    if let Some(copied) = rewrite_copy(expr, ctx) {
        return Some(copied);
    }
    // A builtin given a dynamic value is the runtime's (`ir::dynamic`).
    if let Some(dynamic) = rewrite_any_builtin(expr, ctx) {
        return Some(dynamic);
    }
    if let Some(logged) = rewrite_log_expr(expr, ctx) {
        return Some(logged);
    }
    if let Some(compared) = rewrite_optional_text_compare(expr, ctx) {
        return Some(compared);
    }
    if let Some(built) = rewrite_dict_call(expr, ctx)
        .or_else(|| rewrite_iter_seq(expr, ctx))
        .or_else(|| rewrite_walk(expr, ctx))
        .or_else(|| rewrite_str_method(expr, ctx))
    {
        return Some(built);
    }
    if let Some(unwrapped) = rewrite_optional_receiver(expr, ctx) {
        return Some(unwrapped);
    }
    if let Some(placed) = place_method_keywords(expr, ctx) {
        return Some(placed);
    }
    if let Some(filled) = fill_method_defaults(expr, ctx) {
        return Some(filled);
    }
    if let Some(walked) = rewrite_reversed_uses(expr, ctx) {
        return Some(walked);
    }
    // A method with variants by its argument's type, whichever class has it.
    if let IRExpr::MethodCall { method_name, .. } = expr {
        let prefix = format!("{method_name}<");
        let has_any = ctx
            .class_map
            .values()
            .any(|ci| ci.methods.keys().any(|k| k.starts_with(&prefix)));
        if has_any {
            if let Some(chosen) = rewrite_variant(expr, ctx) {
                return Some(chosen);
            }
        }
    }
    if any_view(ctx) {
        if let Some(chosen) = rewrite_variant(expr, ctx).or_else(|| place_last(expr, ctx)) {
            return Some(chosen);
        }
        if let Some(view) = rewrite_view(expr, ctx) {
            return Some(view);
        }
    }
    match expr {
        IRExpr::BinaryOp { left, right, op } => rewrite_binary(left, right, op, ctx),
        IRExpr::UnaryOp { operand, op } => {
            let method = match op {
                IRUnaryOp::Neg => "__neg__",
                IRUnaryOp::UAdd => "__pos__",
                IRUnaryOp::Invert => "__invert__",
                IRUnaryOp::Not => return None,
            };
            if !defined_anywhere(ctx, method) {
                return None;
            }
            let class = class_of(operand, ctx)?;
            has(ctx, &class, method).then(|| call(operand, method, Vec::new()))
        }
        IRExpr::CompareOp {
            left,
            right,
            op: op @ (IRCompareOp::In | IRCompareOp::NotIn),
        } => {
            if !defined_anywhere(ctx, "__contains__") {
                return None;
            }
            let class = class_of(right, ctx)?;
            if !has(ctx, &class, "__contains__") {
                return None;
            }
            let test = reflected(left, right, "__contains__")?;
            Some(match op {
                IRCompareOp::NotIn => IRExpr::UnaryOp {
                    operand: Box::new(test),
                    op: IRUnaryOp::Not,
                },
                _ => test,
            })
        }
        IRExpr::Indexing { container, index } => {
            let class = class_of(container, ctx)?;
            // A `__getitem__` of its own, or variants of one by key type.
            (has(ctx, &class, "__getitem__") || has_variants(ctx, &class, "__getitem__"))
                .then(|| call(container, "__getitem__", vec![(**index).clone()]))
        }
        IRExpr::FunctionCall {
            function_name,
            arguments,
        } => {
            // Calling an instance held in a variable is its `__call__`.
            if ctx.get_function_info(function_name).is_none() && defined_anywhere(ctx, "__call__") {
                let var = IRExpr::Variable(function_name.clone());
                if let Some(class) = class_of(&var, ctx) {
                    if has(ctx, &class, "__call__") {
                        return Some(call(&var, "__call__", arguments.clone()));
                    }
                }
            }
            // `format(x, spec)`, an f-string's `{x:spec}` too, is the
            // instance's `__format__(spec)`.
            if function_name == "format"
                && arguments.len() == 2
                && defined_anywhere(ctx, "__format__")
            {
                let class = class_of(&arguments[0], ctx)?;
                return has(ctx, &class, "__format__")
                    .then(|| call(&arguments[0], "__format__", vec![arguments[1].clone()]));
            }
            let method = match function_name.as_str() {
                "abs" => "__abs__",
                "int" => "__int__",
                "float" => "__float__",
                "hash" => "__hash__",
                "round" if arguments.len() == 1 => "__round__",
                _ => return None,
            };
            if arguments.len() != 1 || !defined_anywhere(ctx, method) {
                return None;
            }
            let class = class_of(&arguments[0], ctx)?;
            has(ctx, &class, method).then(|| call(&arguments[0], method, Vec::new()))
        }
        _ => None,
    }
}

/// A method called on, or a field read of, an optional instance: of the
/// instance, after CPython's AttributeError when it is None.
fn rewrite_optional_receiver(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    // `x[k]` of an optional instance: of the instance, after CPython's
    // TypeError when it is None.
    if let IRExpr::Indexing { container, index } = expr {
        let IRType::Optional(inner) = infer_value_type(container, ctx) else {
            return None;
        };
        if !matches!(*inner, IRType::Class(_)) {
            return None;
        }
        return Some(IRExpr::Indexing {
            container: Box::new(IRExpr::FunctionCall {
                function_name: crate::ir::SOME_FN.to_string(),
                arguments: vec![
                    (**container).clone(),
                    IRExpr::Const(crate::ir::IRConstant::String(
                        "'NoneType' object is not subscriptable".to_string(),
                    )),
                    IRExpr::Const(crate::ir::IRConstant::String("TypeError".to_string())),
                ],
            }),
            index: index.clone(),
        });
    }
    let (object, name) = match expr {
        IRExpr::MethodCall {
            object,
            method_name,
            ..
        } => (object, method_name),
        IRExpr::Attribute { object, attribute } => (object, attribute),
        _ => return None,
    };
    let IRType::Optional(inner) = infer_value_type(object, ctx) else {
        return None;
    };
    // An instance's attributes and methods, and a string's methods.
    let text_method = matches!(*inner, IRType::String | IRType::Bytes)
        && matches!(expr, IRExpr::MethodCall { .. });
    if !matches!(*inner, IRType::Class(_)) && !text_method {
        return None;
    }
    let some = IRExpr::FunctionCall {
        function_name: crate::ir::SOME_FN.to_string(),
        arguments: vec![
            (**object).clone(),
            IRExpr::Const(crate::ir::IRConstant::String(name.clone())),
        ],
    };
    Some(match expr {
        IRExpr::MethodCall {
            method_name,
            arguments,
            ..
        } => IRExpr::MethodCall {
            object: Box::new(some),
            method_name: method_name.clone(),
            arguments: arguments.clone(),
        },
        _ => IRExpr::Attribute {
            object: Box::new(some),
            attribute: name.clone(),
        },
    })
}

/// A method call with keyword arguments, each placed at its parameter (and
/// the parameters left out given their defaults), as CPython binds them. Only
/// the receiver's class says which method it is, so the IR cannot. A method
/// of a builtin value takes none here.
fn place_method_keywords(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let IRExpr::MethodCall {
        object,
        method_name,
        arguments,
    } = expr
    else {
        return None;
    };
    let keywords: Vec<(&String, &IRExpr)> = arguments
        .iter()
        .filter_map(|a| match a {
            IRExpr::Keyword { name, value } => Some((name, value.as_ref())),
            _ => None,
        })
        .collect();
    // `super().m(...)` is placed against the method it reaches, where its
    // call is emitted.
    let on_super = matches!(object.as_ref(),
        IRExpr::FunctionCall { function_name, arguments } if function_name == "super" && arguments.is_empty());
    if keywords.is_empty()
        || on_super
        || crate::compiler::expression::stdlib_call_name(ctx, object).is_some()
        || method_name == "format"
    {
        return None;
    }
    let (class, through_class) = match infer_value_type(object, ctx) {
        IRType::Class(c) => (c, false),
        IRType::ClassRef(c) => (c, true),
        _ => {
            // A builtin value's method: its keywords were refused by name.
            if matches!(method_name.as_str(), "_replace" | "popitem" | "move_to_end") {
                return None;
            }
            ctx.report(format!(
                "keyword argument '{}' is not supported on '{method_name}()'. Hint: pass the \
                 arguments positionally",
                keywords[0].0
            ));
            return Some(call(
                object,
                method_name,
                arguments
                    .iter()
                    .filter(|a| !matches!(a, IRExpr::Keyword { .. }))
                    .cloned()
                    .collect(),
            ));
        }
    };
    let info = ctx.get_class_info(&class)?;
    let owner = info.method_owner.get(method_name)?;
    let qualified = format!("{owner}::{method_name}");
    let names = ctx.method_params.get(&qualified)?;
    let defaults = ctx.method_defaults.get(&qualified)?;
    let implicit = match info.method_kinds.get(method_name) {
        Some(MethodKind::Static) => 0,
        Some(MethodKind::Class) => 1,
        _ if through_class => 0,
        _ => 1,
    };
    let positional: Vec<&IRExpr> = arguments
        .iter()
        .filter(|a| !matches!(a, IRExpr::Keyword { .. }))
        .collect();
    let params = names.get(implicit..)?;
    let defaults = defaults.get(implicit..)?;
    let shown = format!(
        "{}.{method_name}()",
        class.rsplit('.').next().unwrap_or(&class)
    );
    if let Some((bad, _)) = keywords.iter().find(|(k, _)| !params.contains(k)) {
        ctx.report(format!(
            "{shown} got an unexpected keyword argument '{bad}'"
        ));
        return None;
    }
    if let Some((dup, _)) = keywords
        .iter()
        .find(|(k, _)| params[..positional.len().min(params.len())].contains(k))
    {
        ctx.report(format!("{shown} got multiple values for argument '{dup}'"));
        return None;
    }
    let mut placed: Vec<IRExpr> = positional.iter().map(|e| (*e).clone()).collect();
    let mut order: Vec<usize> = Vec::new();
    for (i, name) in params.iter().enumerate().skip(positional.len()) {
        match keywords.iter().position(|(k, _)| *k == name) {
            Some(at) => {
                // The call may reach an override, which has to take the
                // keyword in the same place.
                let overrides = reachable(ctx, object, &class, method_name);
                if let Some(other) = overrides.iter().find(|o| {
                    ctx.method_params
                        .get(&format!("{o}::{method_name}"))
                        .and_then(|names| names.get(i + implicit))
                        != Some(name)
                }) {
                    ctx.report(format!(
                        "{shown} may reach '{other}.{method_name}', which does not take '{name}' \
                         in the same place. Hint: pass the argument positionally, or give the \
                         override the same parameters"
                    ));
                    return None;
                }
                placed.push(keywords[at].1.clone());
                order.push(at);
            }
            None => match &defaults[i] {
                Some(d) if constant_default(d) => placed.push(default_for(
                    ctx,
                    object,
                    &class,
                    method_name,
                    i,
                    i + implicit,
                    d,
                )?),
                Some(_) => {
                    ctx.report(format!(
                        "the default of '{name}' in {shown} is not a constant, and CPython \
                         evaluates it once, when the method is defined. Hint: pass it"
                    ));
                    return None;
                }
                None => {
                    ctx.report(format!("{shown} missing required argument: '{name}'"));
                    return None;
                }
            },
        }
    }
    // Keywords are evaluated in the order written; placed in another order,
    // they must be values that cannot tell.
    let reordered = order.windows(2).any(|w| w[0] > w[1]);
    if reordered && keywords.iter().any(|(_, v)| !order_free(v)) {
        ctx.report(format!(
            "the keyword arguments of {shown} are computed and written out of the parameters' \
             order, which would change the order they run in. Hint: write them in order, or \
             assign them to variables first"
        ));
        return None;
    }
    Some(call(object, method_name, placed))
}

/// A method call that leaves out parameters with defaults, given them. Only
/// the receiver's class says which method it is, so the IR's own call-site
/// defaults cannot. A default is evaluated once in CPython, when the `def`
/// runs, so only a constant one can be given again at each call.
fn fill_method_defaults(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let IRExpr::MethodCall {
        object,
        method_name,
        arguments,
    } = expr
    else {
        return None;
    };
    if arguments
        .iter()
        .any(|a| matches!(a, IRExpr::Keyword { .. }))
    {
        return None;
    }
    let (class, through_class) = match infer_value_type(object, ctx) {
        IRType::Class(c) => (c, false),
        IRType::ClassRef(c) => (c, true),
        _ => return None,
    };
    let info = ctx.get_class_info(&class)?;
    let owner = info.method_owner.get(method_name)?;
    let defaults = ctx
        .method_defaults
        .get(&format!("{owner}::{method_name}"))?;
    let implicit = match info.method_kinds.get(method_name) {
        Some(MethodKind::Static) => 0,
        Some(MethodKind::Class) => 1,
        // Through the class, an instance method takes `self` explicitly.
        _ if through_class => 0,
        _ => 1,
    };
    let rest = defaults.get(implicit..)?;
    if arguments.len() >= rest.len() {
        return None;
    }
    let mut filled = arguments.clone();
    for (i, default) in rest.iter().enumerate().skip(arguments.len()) {
        match default {
            Some(d) if constant_default(d) => filled.push(default_for(
                ctx,
                object,
                &class,
                method_name,
                i,
                i + implicit,
                d,
            )?),
            Some(_) => {
                ctx.report(format!(
                    "the default of a parameter of '{class}.{method_name}' is not a constant, \
                     and CPython evaluates it once, when the method is defined. Hint: pass \
                     the argument"
                ));
                return None;
            }
            None => return None,
        }
    }
    Some(call(object, method_name, filled))
}

/// The classes whose `method` a call on `object`, a `class`, may run. A class
/// named where the call is (`A.make()`) is that one, and no subclass of it.
fn reachable(ctx: &CompilationContext, object: &IRExpr, class: &str, method: &str) -> Vec<String> {
    let named = matches!(object, IRExpr::Variable(name)
        if ctx.get_local_info(name).is_none() && ctx.get_class_info(name).is_some());
    if named {
        let owner = ctx
            .get_class_info(class)
            .and_then(|c| c.method_owner.get(method).cloned());
        return owner.into_iter().collect();
    }
    ctx.implementations(class, method)
}

/// The default a call on a `class` gives the parameter at `position`
/// (`index` without the implicit first one): the constant, or where the
/// method is overridden with another default, a marker the call reads the
/// instance's class for (`expression::emit_method_default`). `None` once the
/// call is refused.
///
/// The default was the static class's, so `a: A = B()` and `a.f()` ran `B.f`
/// with `A.f`'s default.
#[allow(clippy::too_many_arguments)]
fn default_for(
    ctx: &CompilationContext,
    object: &IRExpr,
    class: &str,
    method: &str,
    index: usize,
    position: usize,
    default: &IRExpr,
) -> Option<IRExpr> {
    let given = format!("{default:?}");
    let mut differs = false;
    for owner in reachable(ctx, object, class, method) {
        let theirs = ctx
            .method_defaults
            .get(&format!("{owner}::{method}"))
            .and_then(|d| d.get(position));
        match theirs {
            Some(Some(d)) if constant_default(d) => differs |= format!("{d:?}") != given,
            _ => {
                ctx.report(format!(
                    "'{class}.{method}' is called without an argument that the override \
                     '{owner}.{method}' has no constant default for. Hint: pass it"
                ));
                return None;
            }
        }
    }
    Some(if differs {
        IRExpr::FunctionCall {
            function_name: crate::ir::METHOD_DEFAULT_FN.to_string(),
            arguments: vec![IRExpr::Const(crate::ir::IRConstant::Int(index as i32))],
        }
    } else {
        default.clone()
    })
}

pub(crate) fn constant_default(expr: &IRExpr) -> bool {
    match expr {
        IRExpr::Const(_) => true,
        IRExpr::UnaryOp { operand, .. } => constant_default(operand),
        IRExpr::TupleLiteral(items) => items.iter().all(constant_default),
        _ => false,
    }
}

/// An expression that reads the same value every time it is evaluated, with
/// nothing run on the way: a walk that indexes a sequence reads it once for its
/// length and again for each element.
fn plain_path(e: &IRExpr) -> bool {
    match e {
        IRExpr::Variable(_) | IRExpr::Param(_) | IRExpr::Const(_) => true,
        IRExpr::RangeCall { start, stop, step } => {
            plain_path(stop) && [start, step].into_iter().flatten().all(|p| plain_path(p))
        }
        IRExpr::UnaryOp { operand, .. } => plain_path(operand),
        IRExpr::Attribute { object, .. } => plain_path(object),
        IRExpr::MethodCall {
            object,
            method_name,
            arguments,
        } => {
            arguments.is_empty()
                && matches!(
                    method_name.as_str(),
                    crate::ir::DATA_METHOD | crate::ir::VIEW_METHOD | "keys"
                )
                && plain_path(object)
        }
        // A literal of constants builds the same values each time.
        IRExpr::ListLiteral(items) | IRExpr::TupleLiteral(items) => {
            items.iter().all(|i| matches!(i, IRExpr::Const(_)))
        }
        _ => false,
    }
}

/// A sequence `zip()` or `enumerate()` may index: a plain path, or a slice of
/// one with plain bounds (`zip(xs, xs[1:])`), which reads the same elements
/// each time and runs nothing on the way, at the cost of a copy per element.
fn pure_sequence(e: &IRExpr) -> bool {
    match e {
        IRExpr::Slicing {
            container,
            start,
            end,
            step,
        } => {
            plain_path(container)
                && [start, end, step]
                    .into_iter()
                    .flatten()
                    .all(|b| plain_path(b))
        }
        other => plain_path(other),
    }
}

/// A local name for a walk's index, the same wherever the walk is rewritten
/// (the scan reserves it, codegen reads it).
fn walk_index(prefix: &str, of: &[IRExpr]) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    format!("{of:?}").hash(&mut h);
    format!("{prefix}_{:x}", h.finish())
}

/// What a walk indexes for `arg`: the argument itself where indexing reads
/// what iterating yields (a list, tuple, str, bytes, or range), a dict's keys,
/// else nothing.
fn indexed_sequence(arg: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    match infer_value_type(arg, ctx) {
        IRType::List(_)
        | IRType::VarTuple(_)
        | IRType::Tuple(_)
        | IRType::String
        | IRType::Bytes
        | IRType::Range => Some(arg.clone()),
        IRType::Dict(..) => Some(call(arg, "keys", Vec::new())),
        _ => None,
    }
}

/// `zip(a, b, ...)` where it is walked: the tuples it yields, built by
/// indexing each sequence up to the shortest one's length. Anywhere else it is
/// CPython's iterator object, which is refused as a call of an unknown builtin.
/// It was refused wherever it was not a `for` statement's iterable, so
/// `sum(x * y for x, y in zip(xs, ys))` and `dict(zip(keys, values))` were.
fn zip_walk(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let IRExpr::FunctionCall {
        function_name,
        arguments,
    } = expr
    else {
        return None;
    };
    if function_name != "zip"
        || ctx.get_function_info(function_name).is_some()
        || arguments.is_empty()
        || arguments
            .iter()
            .any(|a| matches!(a, IRExpr::Keyword { .. }))
    {
        return None;
    }
    let seqs = arguments
        .iter()
        .map(|a| indexed_sequence(a, ctx))
        .collect::<Option<Vec<_>>>()?;
    if !seqs.iter().all(pure_sequence) {
        ctx.report(
            "zip() of an expression is not supported here. Hint: assign each sequence to a \
             variable first",
        );
        return None;
    }
    let i = walk_index("__zip", &seqs);
    let len = |s: &IRExpr| IRExpr::FunctionCall {
        function_name: "len".to_string(),
        arguments: vec![s.clone()],
    };
    let stop = match seqs.as_slice() {
        [one] => len(one),
        many => IRExpr::FunctionCall {
            function_name: "min".to_string(),
            arguments: many.iter().map(len).collect(),
        },
    };
    Some(IRExpr::Comprehension {
        kind: crate::ir::IRComprehensionKind::List,
        element: Box::new(IRExpr::TupleLiteral(
            seqs.iter()
                .map(|s| IRExpr::Indexing {
                    container: Box::new(s.clone()),
                    index: Box::new(IRExpr::Variable(i.clone())),
                })
                .collect(),
        )),
        value: None,
        generators: vec![crate::ir::IRGenerator {
            targets: vec![i],
            iterable: IRExpr::RangeCall {
                start: None,
                stop: Box::new(stop),
                step: None,
            },
            conditions: Vec::new(),
        }],
    })
}

/// `enumerate(xs[, start])` where it is walked: `(i + start, xs[i])` for each
/// position, as [`zip_walk`] builds its tuples.
fn enumerate_walk(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let IRExpr::FunctionCall {
        function_name,
        arguments,
    } = expr
    else {
        return None;
    };
    if function_name != "enumerate" || ctx.get_function_info(function_name).is_some() {
        return None;
    }
    let (arg, start) = match arguments.as_slice() {
        [arg] => (arg, None),
        [arg, IRExpr::Keyword { name, value }] if name == "start" => (arg, Some(&**value)),
        [arg, start] if !matches!(start, IRExpr::Keyword { .. }) => (arg, Some(start)),
        _ => return None,
    };
    let seq = indexed_sequence(arg, ctx)?;
    if !pure_sequence(&seq) || start.is_some_and(|s| !plain_path(s)) {
        ctx.report(
            "enumerate() of an expression is not supported here. Hint: assign the sequence (and \
             the start) to a variable first",
        );
        return None;
    }
    let i = walk_index("__enum", std::slice::from_ref(&seq));
    let position = match start {
        None => IRExpr::Variable(i.clone()),
        Some(s) => IRExpr::BinaryOp {
            left: Box::new(IRExpr::Variable(i.clone())),
            right: Box::new(s.clone()),
            op: IROp::Add,
        },
    };
    Some(IRExpr::Comprehension {
        kind: crate::ir::IRComprehensionKind::List,
        element: Box::new(IRExpr::TupleLiteral(vec![
            position,
            IRExpr::Indexing {
                container: Box::new(seq.clone()),
                index: Box::new(IRExpr::Variable(i.clone())),
            },
        ])),
        value: None,
        generators: vec![crate::ir::IRGenerator {
            targets: vec![i],
            iterable: IRExpr::RangeCall {
                start: None,
                stop: Box::new(IRExpr::FunctionCall {
                    function_name: "len".to_string(),
                    arguments: vec![seq],
                }),
                step: None,
            },
            conditions: Vec::new(),
        }],
    })
}

/// A walked iterator builtin as the list it yields: `reversed()`, `zip()`,
/// `enumerate()`, and a dynamic value's elements.
fn iterator_walk(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    reversed_walk(expr, ctx)
        .or_else(|| zip_walk(expr, ctx))
        .or_else(|| enumerate_walk(expr, ctx))
        .or_else(|| any_walk(expr, ctx))
}

/// A builtin given a dynamic value (`ir::dynamic`), as the runtime's
/// function: `sum()`, `int()`, `float()`, `abs()`, `format()` with a spec (an
/// f-string's `{x:>5}`), `isinstance()` against builtin types, and `is None`.
fn rewrite_any_builtin(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    use crate::ir::dynamic::is_any;
    let runtime_fn = |name: &str, arguments: Vec<IRExpr>| IRExpr::FunctionCall {
        function_name: name.to_string(),
        arguments,
    };
    match expr {
        IRExpr::FunctionCall {
            function_name,
            arguments,
        } if ctx.get_function_info(function_name).is_none() => {
            let first = arguments.first()?;
            let first_ty = infer_value_type(first, ctx);
            match (function_name.as_str(), arguments.as_slice()) {
                ("sum", [items, rest @ ..]) => {
                    let items_ty = infer_value_type(items, ctx);
                    let walked = match &items_ty {
                        IRType::List(e) if is_any(e) => items.clone(),
                        t if is_any(t) => call(items, "iter_items", Vec::new()),
                        _ => return None,
                    };
                    let start = match rest {
                        [] => IRExpr::Const(crate::ir::IRConstant::Int(0)),
                        [IRExpr::Keyword { name, value }] if name == "start" => (**value).clone(),
                        [value] if !matches!(value, IRExpr::Keyword { .. }) => value.clone(),
                        _ => return None,
                    };
                    Some(runtime_fn("__any_sum", vec![walked, start]))
                }
                // `max(xs)` of dynamic values, or `max(a, b)` with one among them.
                ("max" | "min", _)
                    if !arguments
                        .iter()
                        .any(|a| matches!(a, IRExpr::Keyword { .. })) =>
                {
                    let walked = match arguments.as_slice() {
                        [items] => match infer_value_type(items, ctx) {
                            IRType::List(e) if is_any(&e) => items.clone(),
                            t if is_any(&t) => call(items, "iter_items", Vec::new()),
                            _ => return None,
                        },
                        several if several.iter().any(|a| is_any(&infer_value_type(a, ctx))) => {
                            IRExpr::ListLiteral(several.to_vec())
                        }
                        _ => return None,
                    };
                    Some(runtime_fn(&format!("__any_{function_name}"), vec![walked]))
                }
                ("int", [value]) if is_any(&first_ty) => {
                    Some(runtime_fn("__any_int", vec![value.clone()]))
                }
                ("float", [value]) if is_any(&first_ty) => {
                    Some(runtime_fn("__any_float", vec![value.clone()]))
                }
                ("abs", [value]) if is_any(&first_ty) => Some(call(value, "__abs__", Vec::new())),
                ("format", [value, spec]) if is_any(&first_ty) => Some(runtime_fn(
                    "__any_format",
                    vec![value.clone(), spec.clone()],
                )),
                ("isinstance", [value, types]) if is_any(&first_ty) => {
                    let names: Vec<String> = match types {
                        IRExpr::Variable(name) => vec![name.clone()],
                        IRExpr::TupleLiteral(items) => items
                            .iter()
                            .map(|i| match i {
                                IRExpr::Variable(name) => Some(name.clone()),
                                _ => None,
                            })
                            .collect::<Option<Vec<_>>>()?,
                        _ => return None,
                    };
                    let builtin = |n: &str| {
                        matches!(
                            n,
                            "int" | "float" | "str" | "bool" | "list" | "dict" | "tuple"
                        )
                    };
                    if !names.iter().all(|n| builtin(n)) {
                        return None;
                    }
                    let test = |n: &String| {
                        runtime_fn(
                            "__any_isa",
                            vec![
                                value.clone(),
                                IRExpr::Const(crate::ir::IRConstant::String(n.clone())),
                            ],
                        )
                    };
                    let mut tests = names.iter().map(test);
                    let first = tests.next()?;
                    Some(tests.fold(first, |acc, t| IRExpr::BoolOp {
                        left: Box::new(acc),
                        right: Box::new(t),
                        op: crate::ir::IRBoolOp::Or,
                    }))
                }
                _ => None,
            }
        }
        // `x is None` of a dynamic value: whether it holds None.
        IRExpr::CompareOp { left, right, op }
            if matches!(op, IRCompareOp::Is | IRCompareOp::IsNot)
                && matches!(**right, IRExpr::Const(crate::ir::IRConstant::None))
                && is_any(&infer_value_type(left, ctx)) =>
        {
            let test = runtime_fn("__any_is_none", vec![(**left).clone()]);
            Some(match op {
                IRCompareOp::Is => test,
                _ => IRExpr::UnaryOp {
                    op: crate::ir::IRUnaryOp::Not,
                    operand: Box::new(test),
                },
            })
        }
        _ => None,
    }
}

/// A dynamic value (`ir::dynamic`) where it is walked: what iterating it
/// yields, as a list of dynamic values (a list's own elements, a dict's keys,
/// a str's characters).
fn any_walk(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    crate::ir::dynamic::is_any(&infer_value_type(expr, ctx))
        .then(|| call(expr, "iter_items", Vec::new()))
}

/// `reversed(x)` where it is walked (a loop, a comprehension, a builtin that
/// iterates its argument): the elements from the last, as a list built by
/// indexing from the end. Anywhere else it is CPython's iterator object,
/// which is refused as a call of an unknown builtin.
fn reversed_walk(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let IRExpr::FunctionCall {
        function_name,
        arguments,
    } = expr
    else {
        return None;
    };
    if function_name != "reversed" || ctx.get_function_info(function_name).is_some() {
        return None;
    }
    let [arg] = arguments.as_slice() else {
        return None;
    };
    let seq = match infer_value_type(arg, ctx) {
        IRType::List(_)
        | IRType::VarTuple(_)
        | IRType::Tuple(_)
        | IRType::String
        | IRType::Range => arg.clone(),
        IRType::Dict(..) => call(arg, "keys", Vec::new()),
        IRType::Class(c) => {
            if is_refused(ctx, &c, "__reversed__") {
                ctx.report(format!("'{c}' object is not reversible"));
            }
            let view = walk_of(arg, ctx)?;
            return reversed_walk(
                &IRExpr::FunctionCall {
                    function_name: function_name.clone(),
                    arguments: vec![view],
                },
                ctx,
            );
        }
        _ => return None,
    };
    // Read twice (its length, then each element), so it has to be a path.
    if !plain_path(&seq) {
        ctx.report(
            "reversed() of an expression is not supported here. Hint: assign the sequence to a \
             variable first",
        );
        return None;
    }
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    format!("{seq:?}").hash(&mut h);
    let i = format!("__rev_{:x}", h.finish());
    let int = |n: i32| IRExpr::Const(crate::ir::IRConstant::Int(n));
    Some(IRExpr::Comprehension {
        kind: crate::ir::IRComprehensionKind::List,
        element: Box::new(IRExpr::Indexing {
            container: Box::new(seq.clone()),
            index: Box::new(IRExpr::Variable(i.clone())),
        }),
        value: None,
        generators: vec![crate::ir::IRGenerator {
            targets: vec![i],
            iterable: IRExpr::RangeCall {
                start: Some(Box::new(IRExpr::BinaryOp {
                    left: Box::new(IRExpr::FunctionCall {
                        function_name: "len".to_string(),
                        arguments: vec![seq],
                    }),
                    right: Box::new(int(1)),
                    op: IROp::Sub,
                })),
                stop: Box::new(int(-1)),
                step: Some(Box::new(int(-1))),
            },
            conditions: Vec::new(),
        }],
    })
}

/// The places that walk a `reversed()`, `zip()`, or `enumerate()`: a
/// comprehension's iterables, and the arguments of the builtins and methods
/// that iterate theirs.
fn rewrite_reversed_uses(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let replaced = |items: &[IRExpr]| -> Option<Vec<IRExpr>> {
        let walks: Vec<Option<IRExpr>> = items.iter().map(|a| iterator_walk(a, ctx)).collect();
        if walks.iter().all(Option::is_none) {
            return None;
        }
        Some(
            walks
                .into_iter()
                .zip(items)
                .map(|(w, a)| w.unwrap_or_else(|| a.clone()))
                .collect(),
        )
    };
    match expr {
        // `any(x > y for x, y in zip(xs, ys))`: the comprehension `any()` and
        // `all()` decide on stands inside their wrapper.
        IRExpr::FunctionCall {
            function_name,
            arguments,
        } if matches!(
            function_name.as_str(),
            crate::ir::ANY_GEN_FN | crate::ir::ALL_GEN_FN
        ) =>
        {
            let [comprehension] = arguments.as_slice() else {
                return None;
            };
            Some(IRExpr::FunctionCall {
                function_name: function_name.clone(),
                arguments: vec![rewrite_reversed_uses(comprehension, ctx)?],
            })
        }
        IRExpr::FunctionCall {
            function_name,
            arguments,
        } if WALKING_BUILTINS.contains(&function_name.as_str())
            && ctx.get_function_info(function_name).is_none() =>
        {
            Some(IRExpr::FunctionCall {
                function_name: function_name.clone(),
                arguments: replaced(arguments)?,
            })
        }
        IRExpr::MethodCall {
            object,
            method_name,
            arguments,
        } if matches!(method_name.as_str(), "join" | "extend") => Some(IRExpr::MethodCall {
            object: object.clone(),
            method_name: method_name.clone(),
            arguments: replaced(arguments)?,
        }),
        IRExpr::Comprehension {
            kind,
            element,
            value,
            generators,
        } => {
            let iterables: Vec<IRExpr> = generators.iter().map(|g| g.iterable.clone()).collect();
            let walked = replaced(&iterables)?;
            Some(IRExpr::Comprehension {
                kind: *kind,
                element: element.clone(),
                value: value.clone(),
                generators: generators
                    .iter()
                    .zip(walked)
                    .map(|(g, iterable)| crate::ir::IRGenerator {
                        targets: g.targets.clone(),
                        iterable,
                        conditions: g.conditions.clone(),
                    })
                    .collect(),
            })
        }
        _ => None,
    }
}

/// `__iter_seq(x)`: `x`'s elements as a sequence a loop indexes.
fn rewrite_iter_seq(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let IRExpr::FunctionCall {
        function_name,
        arguments,
    } = expr
    else {
        return None;
    };
    if function_name != crate::ir::ITER_SEQ_FN {
        return None;
    }
    let [x] = arguments.as_slice() else {
        return None;
    };
    Some(match infer_value_type(x, ctx) {
        // A dict and a set are walked in place (`__walk_next`), so the loop
        // sees what is done to them while it is suspended, as CPython's does.
        IRType::Class(_) => match view_of(x, ctx) {
            Some(view) => IRExpr::FunctionCall {
                function_name: function_name.clone(),
                arguments: vec![view],
            },
            None => x.clone(),
        },
        _ => x.clone(),
    })
}

/// `__walk_next` / `__walk_at` over a list, tuple, str, bytes, or range, as
/// the indexing they mean (a list is walked to wherever its end is by then),
/// and `__walk_at` over a dict as its key. A dict's and a set's steps, which
/// check what the loop did to them, are code generation's.
fn rewrite_walk(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let IRExpr::FunctionCall {
        function_name,
        arguments,
    } = expr
    else {
        return None;
    };
    let next = function_name == crate::ir::WALK_NEXT_FN;
    if !next && function_name != crate::ir::WALK_AT_FN {
        return None;
    }
    let collection = arguments.first()?;
    // A deque's data walked by a step that checks it (see `WALK_NEXT_FN`).
    if next && matches!(arguments.get(5), Some(IRExpr::Const(IRConstant::Int(2)))) {
        return None;
    }
    let ty = infer_value_type(collection, ctx);
    match (&ty, next) {
        // A dict's and a set's steps, and a set's members, are code
        // generation's.
        (IRType::Dict(..) | IRType::Set(_), true) | (IRType::Set(_), false) => None,
        (IRType::Dict(..), false) => Some(IRExpr::FunctionCall {
            function_name: crate::ir::DICT_KEY_AT_FN.to_string(),
            arguments: arguments.clone(),
        }),
        // Anything else is walked by `len()` and indexing, as it was before
        // the walk was a step: a list, tuple, str, bytes, or range.
        (_, true) => {
            let after = IRExpr::BinaryOp {
                left: Box::new(arguments.get(1)?.clone()),
                right: Box::new(IRExpr::Const(IRConstant::Int(1))),
                op: IROp::Add,
            };
            Some(IRExpr::Conditional {
                condition: Box::new(IRExpr::CompareOp {
                    left: Box::new(after.clone()),
                    right: Box::new(IRExpr::FunctionCall {
                        function_name: "len".to_string(),
                        arguments: vec![collection.clone()],
                    }),
                    op: IRCompareOp::Lt,
                }),
                body: Box::new(after),
                orelse: Box::new(IRExpr::Const(IRConstant::Int(-1))),
            })
        }
        (_, false) => Some(IRExpr::Indexing {
            container: Box::new(collection.clone()),
            index: Box::new(arguments.get(1)?.clone()),
        }),
    }
}

/// A `str` method written in IR (`ir::str_methods`) on a str receiver, as the
/// call of its helper with every argument placed: positional, by keyword, or
/// its default. A call the helper cannot take is left to code generation,
/// which implements `replace(old, new)` and refuses the rest.
/// How `str.encode(encoding, errors)` encodes, from its constant arguments.
pub(crate) enum Encoding {
    /// UTF-8, which is how a str is held: its bytes, as they are.
    Utf8,
    /// An encoding of one byte a character: the first code point it cannot
    /// hold, its name in CPython's error, and what `errors` does with such a
    /// character (0 `strict`, 1 `ignore`, 2 `replace`).
    Narrow {
        limit: i32,
        name: &'static str,
        mode: i32,
    },
}

/// The encoding a call of `str.encode()` names, or why it is refused. Both
/// arguments are constants, by position or by name.
pub(crate) fn encoding_of(arguments: &[IRExpr]) -> Result<Encoding, String> {
    let mut slots: [Option<&IRExpr>; 2] = [None, None];
    let mut next = 0;
    for argument in arguments {
        let (at, value) = match argument {
            IRExpr::Keyword { name, value } => {
                let at = ["encoding", "errors"]
                    .iter()
                    .position(|n| n == name)
                    .ok_or_else(|| {
                        format!("str.encode() got an unexpected keyword argument '{name}'")
                    })?;
                (at, &**value)
            }
            positional => {
                next += 1;
                (next - 1, positional)
            }
        };
        if at >= 2 || slots[at].is_some() {
            return Err("str.encode() takes at most 2 arguments".to_string());
        }
        slots[at] = Some(value);
    }
    let constant = |slot: Option<&IRExpr>, what: &str, default: &str| match slot {
        None => Ok(default.to_string()),
        Some(IRExpr::Const(crate::ir::IRConstant::String(s))) => Ok(s.clone()),
        Some(_) => Err(format!(
            "str.encode()'s {what} is written as a string literal here, since the encoder is \
             chosen when the program is compiled"
        )),
    };
    let encoding = constant(slots[0], "encoding", "utf-8")?;
    let errors = constant(slots[1], "errors", "strict")?;
    // CPython's codec lookup lowers the name and reads `_` as `-`.
    let normal = encoding.to_ascii_lowercase().replace('_', "-");
    let narrow = |limit: i32, name: &'static str| {
        let mode = match errors.as_str() {
            "strict" => 0,
            "ignore" => 1,
            "replace" => 2,
            other => {
                return Err(format!(
                    "str.encode() with errors='{other}' is not supported. Hint: 'strict', \
                     'ignore', and 'replace' are"
                ))
            }
        };
        Ok(Encoding::Narrow { limit, name, mode })
    };
    match normal.as_str() {
        "utf-8" | "utf8" | "u8" | "utf" => Ok(Encoding::Utf8),
        "ascii" | "us-ascii" | "646" => narrow(128, "ascii"),
        "latin-1" | "latin1" | "iso-8859-1" | "iso8859-1" | "l1" | "8859" | "cp819" => {
            narrow(256, "latin-1")
        }
        _ => Err(format!(
            "str.encode() to '{encoding}' is not supported. Hint: 'utf-8', 'ascii', and \
             'latin-1' are"
        )),
    }
}

/// `s.translate(table)`, `str.maketrans(x, y)`, and `s.encode()` to a
/// one-byte encoding, as calls of the helpers `ir::str_methods` writes in
/// Python.
fn rewrite_python_str_method(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let IRExpr::MethodCall {
        object,
        method_name,
        arguments,
    } = expr
    else {
        return None;
    };
    let helper = |name: &str, arguments: Vec<IRExpr>| {
        let function_name = format!("{}{name}", crate::ir::STR_FN_PREFIX);
        ctx.get_function_info(&function_name)?;
        Some(IRExpr::FunctionCall {
            function_name,
            arguments,
        })
    };
    // `str.maketrans(x, y)`, on the builtin itself.
    if method_name == "maketrans" {
        let on_str = matches!(&**object, IRExpr::Variable(name) if name == "str")
            && ctx.get_local_info("str").is_none()
            && ctx.get_class_info("str").is_none();
        if !on_str || arguments.len() != 2 {
            return None;
        }
        return helper("maketrans", arguments.clone());
    }
    if !matches!(infer_value_type(object, ctx), IRType::String) {
        return None;
    }
    // `split(sep, maxsplit)`, and a search bounded by `start` and `end`: the
    // helpers in Python (`ir::str_methods`), with the arguments placed.
    let range = match method_name.as_str() {
        "split" => Some((
            "split_max",
            &["sep", "maxsplit"][..],
            vec![
                IRExpr::Const(IRConstant::None),
                IRExpr::Const(IRConstant::Int(-1)),
            ],
        )),
        "find" | "rfind" | "index" | "rindex" | "count" => Some((
            match method_name.as_str() {
                "find" => "find_range",
                "rfind" => "rfind_range",
                "index" => "index_range",
                "rindex" => "rindex_range",
                _ => "count_range",
            },
            &["sub", "start", "end"][..],
            vec![
                IRExpr::Const(IRConstant::String(String::new())),
                IRExpr::Const(IRConstant::Int(0)),
                IRExpr::Const(IRConstant::Int(i32::MAX)),
            ],
        )),
        _ => None,
    };
    if let Some((name, params, defaults)) = range {
        if arguments.len() < 2 {
            return None;
        }
        let mut slots: Vec<Option<IRExpr>> = vec![None; params.len()];
        let mut next = 0;
        for arg in arguments {
            match arg {
                IRExpr::Keyword { name: key, value } => {
                    let at = params.iter().position(|p| p == key)?;
                    slots[at] = Some((**value).clone());
                }
                other => {
                    if next >= slots.len() {
                        return None;
                    }
                    slots[next] = Some(other.clone());
                    next += 1;
                }
            }
        }
        let mut placed = vec![(**object).clone()];
        for (slot, default) in slots.into_iter().zip(defaults) {
            placed.push(slot.unwrap_or(default));
        }
        return helper(name, placed);
    }
    match method_name.as_str() {
        "translate" => {
            let [table] = arguments.as_slice() else {
                return None;
            };
            let kind = match infer_value_type(table, ctx) {
                IRType::Dict(key, value) if matches!(*key, IRType::Int) => match *value {
                    IRType::Int => "translate_int",
                    IRType::String => "translate_str",
                    _ => return None,
                },
                _ => return None,
            };
            helper(kind, vec![(**object).clone(), table.clone()])
        }
        "encode" => match encoding_of(arguments) {
            Ok(Encoding::Narrow { limit, name, mode }) => {
                let int = |i: i32| IRExpr::Const(crate::ir::IRConstant::Int(i));
                helper(
                    "encode",
                    vec![
                        (**object).clone(),
                        int(limit),
                        IRExpr::Const(crate::ir::IRConstant::String(name.to_string())),
                        int(mode),
                    ],
                )
            }
            _ => None,
        },
        _ => None,
    }
}

fn rewrite_str_method(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    if let Some(helped) = rewrite_python_str_method(expr, ctx) {
        return Some(helped);
    }
    let IRExpr::MethodCall {
        object,
        method_name,
        arguments,
    } = expr
    else {
        return None;
    };
    if !crate::ir::STR_METHODS.contains(&method_name.as_str()) {
        return None;
    }
    let helper = crate::ir::str_helper_name(method_name);
    ctx.get_function_info(&helper)?;
    if !matches!(infer_value_type(object, ctx), IRType::String) {
        return None;
    }
    let int = |i: i32| Some(IRExpr::Const(IRConstant::Int(i)));
    let (names, defaults): (&[&str], Vec<Option<IRExpr>>) = match method_name.as_str() {
        "removeprefix" => (&["prefix"], vec![None]),
        "removesuffix" => (&["suffix"], vec![None]),
        "rfind" | "rindex" => (&["sub"], vec![None]),
        "partition" | "rpartition" => (&["sep"], vec![None]),
        "zfill" => (&["width"], vec![None]),
        "expandtabs" => (&["tabsize"], vec![int(8)]),
        "splitlines" => (
            &["keepends"],
            vec![Some(IRExpr::Const(IRConstant::Bool(false)))],
        ),
        "rsplit" => (
            &["sep", "maxsplit"],
            vec![Some(IRExpr::Const(IRConstant::None)), int(-1)],
        ),
        "replace" => (&["old", "new", "count"], vec![None, None, None]),
        _ => return None,
    };
    let mut slots: Vec<Option<IRExpr>> = vec![None; names.len()];
    let mut next = 0;
    for argument in arguments {
        match argument {
            IRExpr::Keyword { name, value } => {
                let at = names.iter().position(|n| n == name)?;
                if slots[at].is_some() {
                    return None;
                }
                slots[at] = Some((**value).clone());
            }
            positional => {
                if next >= names.len() {
                    return None;
                }
                slots[next] = Some(positional.clone());
                next += 1;
            }
        }
    }
    let mut placed = vec![(**object).clone()];
    for (slot, default) in slots.into_iter().zip(defaults) {
        placed.push(slot.or(default)?);
    }
    Some(IRExpr::FunctionCall {
        function_name: helper,
        arguments: placed,
    })
}

/// `dict(x)`: a copy of a dict (or of the dict a `collections` class reads
/// as), a dict of a list of pairs, or of keyword arguments.
fn rewrite_dict_call(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let IRExpr::FunctionCall {
        function_name,
        arguments,
    } = expr
    else {
        return None;
    };
    if function_name != "dict"
        || ctx.get_function_info(function_name).is_some()
        || ctx.get_local_info(function_name).is_some()
    {
        return None;
    }
    if !arguments.is_empty()
        && arguments
            .iter()
            .all(|a| matches!(a, IRExpr::Keyword { .. }))
    {
        return Some(IRExpr::DictLiteral(
            arguments
                .iter()
                .filter_map(|a| match a {
                    IRExpr::Keyword { name, value } => Some((
                        IRExpr::Const(crate::ir::IRConstant::String(name.clone())),
                        (**value).clone(),
                    )),
                    _ => None,
                })
                .collect(),
        ));
    }
    let [arg] = arguments.as_slice() else {
        return None;
    };
    match infer_value_type(arg, ctx) {
        IRType::Dict(..) => Some(call(arg, "copy", Vec::new())),
        IRType::Class(c) if matches!(view_type(ctx, &c), Some(IRType::Dict(..))) => {
            if has(ctx, &c, crate::ir::MAPPING_METHOD) {
                return mapping_of(arg, ctx);
            }
            Some(call(&view_of(arg, ctx)?, "copy", Vec::new()))
        }
        IRType::List(e) | IRType::VarTuple(e) if matches!(&*e, IRType::Tuple(ms) if ms.len() == 2) =>
        {
            let pair = format!(
                "__dict_pair_{}",
                crate::ir::collections::spec::encode(&e).unwrap_or_default()
            );
            let at = |i: i32| IRExpr::Indexing {
                container: Box::new(IRExpr::Variable(pair.clone())),
                index: Box::new(IRExpr::Const(crate::ir::IRConstant::Int(i))),
            };
            Some(IRExpr::Comprehension {
                kind: crate::ir::IRComprehensionKind::Dict,
                element: Box::new(at(0)),
                value: Some(Box::new(at(1))),
                generators: vec![crate::ir::IRGenerator {
                    targets: vec![pair.clone()],
                    iterable: arg.clone(),
                    conditions: Vec::new(),
                }],
            })
        }
        _ => None,
    }
}

/// `stmt` with its special-method operations as calls, when it has one:
/// `c[k] = v` is `c.__setitem__(k, v)`, and `a += b` on an instance is
/// `a = a.__iadd__(b)`, or `a = a + b` without one.
pub(crate) fn rewrite_statement(
    stmt: &IRStatement,
    ctx: &CompilationContext,
) -> Option<IRStatement> {
    if let IRStatement::Expression(call) = stmt {
        if let Some(logged) = log_parts(call, ctx, true) {
            return Some(logged.statement());
        }
    }
    if let IRStatement::For {
        target,
        iterable,
        body,
        else_body,
    } = stmt
    {
        // A file's lines, from its `readlines()`.
        if matches!(infer_value_type(iterable, ctx), IRType::File)
            && ctx.get_function_info("__str_file_lines").is_some()
        {
            return Some(IRStatement::For {
                target: target.clone(),
                iterable: IRExpr::MethodCall {
                    object: Box::new(iterable.clone()),
                    method_name: "readlines".to_string(),
                    arguments: Vec::new(),
                },
                body: body.clone(),
                else_body: else_body.clone(),
            });
        }
        if let Some(walk) = reversed_walk(iterable, ctx).or_else(|| any_walk(iterable, ctx)) {
            return Some(IRStatement::For {
                target: target.clone(),
                iterable: walk,
                body: body.clone(),
                else_body: else_body.clone(),
            });
        }
    }
    // `a, b = value` of a dynamic value unpacks what iterating it yields.
    if let IRStatement::TupleUnpack {
        targets,
        value,
        starred,
    } = stmt
    {
        if let Some(walk) = any_walk(value, ctx) {
            return Some(IRStatement::TupleUnpack {
                targets: targets.clone(),
                value: walk,
                starred: *starred,
            });
        }
    }
    if any_view(ctx) {
        match stmt {
            IRStatement::For {
                target,
                iterable,
                body,
                else_body,
            } => {
                if let Some(view) = walk_of(iterable, ctx) {
                    return Some(IRStatement::For {
                        target: target.clone(),
                        iterable: view,
                        body: body.clone(),
                        else_body: else_body.clone(),
                    });
                }
            }
            IRStatement::TupleUnpack {
                targets,
                value,
                starred,
            } => {
                if let Some(view) = walk_of(value, ctx) {
                    return Some(IRStatement::TupleUnpack {
                        targets: targets.clone(),
                        value: view,
                        starred: *starred,
                    });
                }
            }
            // A store into an instance without `__setitem__` goes to the
            // container it holds.
            IRStatement::IndexAssign {
                container,
                index,
                value,
            } => {
                if let Some(class) = class_of(container, ctx) {
                    if !has(ctx, &class, "__setitem__") {
                        if let Some(view) = shared_view_of(container, ctx) {
                            return Some(IRStatement::IndexAssign {
                                container: view,
                                index: index.clone(),
                                value: value.clone(),
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }
    match stmt {
        IRStatement::IndexAssign {
            container,
            index,
            value,
        } => {
            if !defined_anywhere(ctx, "__setitem__") {
                return None;
            }
            let class = class_of(container, ctx)?;
            if !has(ctx, &class, "__setitem__") {
                return None;
            }
            // CPython evaluates the value first, then the container and key.
            // A field of a local (`self.counts[k] += 1`) reads the same
            // whichever comes first, unless it is a property.
            let container_free = order_free(container) || plain_field(container, ctx);
            if !(order_free(value) || (container_free && order_free_index(index, ctx))) {
                return None;
            }
            Some(IRStatement::Expression(call(
                container,
                "__setitem__",
                vec![index.clone(), value.clone()],
            )))
        }
        IRStatement::AugAssign { target, value, op } => {
            let var = IRExpr::Variable(target.clone());
            let class = class_of(&var, ctx)?;
            let (_, _, inplace) = binary_methods(op);
            let new = if has(ctx, &class, inplace) || has_variants(ctx, &class, inplace) {
                call(&var, inplace, vec![value.clone()])
            } else {
                rewrite_binary(&var, value, op, ctx)?
            };
            Some(IRStatement::Assign {
                target: target.clone(),
                value: new,
                var_type: None,
            })
        }
        IRStatement::AttributeAugAssign {
            object,
            attribute,
            value,
            op,
        } => {
            // The object is read twice, so it has to be a plain path.
            if !matches!(object, IRExpr::Variable(_) | IRExpr::Param(_)) {
                return None;
            }
            let field = IRExpr::Attribute {
                object: Box::new(object.clone()),
                attribute: attribute.clone(),
            };
            let class = class_of(&field, ctx)?;
            let (_, _, inplace) = binary_methods(op);
            let new = if has(ctx, &class, inplace) || has_variants(ctx, &class, inplace) {
                call(&field, inplace, vec![value.clone()])
            } else {
                rewrite_binary(&field, value, op, ctx)?
            };
            Some(IRStatement::AttributeAssign {
                object: object.clone(),
                attribute: attribute.clone(),
                value: new,
                annotation: None,
            })
        }
        _ => None,
    }
}

/// Call `method` of `class` on the instance on the stack, with no other
/// arguments, through the vtable when a subclass overrides it. Answers the
/// method's declared return type, or `None` when the class has no such
/// method.
pub(crate) fn emit_receiver_call(
    func: &mut Function,
    ctx: &CompilationContext,
    class: &str,
    method: &str,
) -> Option<IRType> {
    let info = ctx.get_class_info(class)?;
    let &index = info.methods.get(method)?;
    let owner = info
        .method_owner
        .get(method)
        .cloned()
        .unwrap_or_else(|| class.to_string());
    let ret = ctx
        .get_function_info(&format!("{owner}::{method}"))
        .map(|f| f.return_type.clone())
        .unwrap_or(IRType::Unknown);
    match ctx.virtual_call(class, method) {
        None => emit_user_call(func, ctx, index),
        Some((column, type_index)) => {
            let receiver = crate::compiler::equality::hold(ctx);
            func.instruction(&I::LocalTee(receiver));
            func.instruction(&I::LocalGet(receiver));
            func.instruction(&I::I32Load(MemArg {
                offset: 0,
                align: 2,
                memory_index: 0,
            }));
            func.instruction(&I::I32Const(1));
            func.instruction(&I::I32Sub);
            func.instruction(&I::I32Const(ctx.vtable_stride as i32));
            func.instruction(&I::I32Mul);
            func.instruction(&I::I32Const((ctx.vtable_base + column) as i32));
            func.instruction(&I::I32Add);
            let raises = ctx
                .virtual_implementations(column)
                .any(|f| ctx.can_raise.contains(&f));
            if raises {
                emit_call_depth_step(func, 1);
            }
            func.instruction(&I::CallIndirect {
                type_index,
                table_index: 0,
            });
            if raises {
                emit_call_depth_step(func, -1);
                emit_post_call_check(func, ctx);
            }
            crate::compiler::equality::release(ctx, 1);
        }
    }
    Some(ret)
}

/// `len()` of the instance on the stack: its `__len__`, which CPython
/// requires to be a non-negative int. `None` when the class has none.
pub(crate) fn emit_len(func: &mut Function, ctx: &CompilationContext, class: &str) -> Option<()> {
    let ret = emit_receiver_call(func, ctx, class, "__len__")?;
    check_len_result(func, ctx, &ret);
    Some(())
}

fn check_len_result(func: &mut Function, ctx: &CompilationContext, ret: &IRType) {
    if !matches!(ret, IRType::Int | IRType::Bool) {
        ctx.report(format!(
            "__len__ is declared to return '{}'; CPython requires an int. Hint: annotate it \
             '-> int'",
            crate::type_to_string(ret)
        ));
        if matches!(ret, IRType::String | IRType::Bytes) {
            func.instruction(&I::Drop);
        }
        if matches!(ret, IRType::Float) {
            func.instruction(&I::I32TruncF64S);
        }
        if matches!(ret, IRType::None) {
            func.instruction(&I::I32Const(0));
        }
        return;
    }
    let n = crate::compiler::equality::hold(ctx);
    func.instruction(&I::LocalTee(n));
    func.instruction(&I::I32Const(0));
    func.instruction(&I::I32LtS);
    func.instruction(&I::If(BlockType::Empty));
    emit_raise(
        func,
        ctx,
        "ValueError",
        ExcArg::Text("__len__() should return >= 0"),
        1,
    );
    func.instruction(&I::End);
    func.instruction(&I::LocalGet(n));
    crate::compiler::equality::release(ctx, 1);
}

/// Truth of the instance on the stack: its `__bool__`, else its `__len__`
/// (non-zero), else true. Leaves an i32.
pub(crate) fn emit_truth(func: &mut Function, ctx: &CompilationContext, class: &str) {
    if let Some(ret) = emit_receiver_call(func, ctx, class, "__bool__") {
        if !matches!(ret, IRType::Bool) {
            ctx.report(format!(
                "__bool__ is declared to return '{}'; CPython requires a bool. Hint: annotate \
                 it '-> bool'",
                crate::type_to_string(&ret)
            ));
            if matches!(ret, IRType::String | IRType::Bytes) {
                func.instruction(&I::Drop);
            }
            if matches!(ret, IRType::Float) {
                func.instruction(&I::I32TruncF64S);
            }
            if matches!(ret, IRType::None) {
                func.instruction(&I::I32Const(0));
            }
        }
        return;
    }
    if let Some(ret) = emit_receiver_call(func, ctx, class, "__len__") {
        check_len_result(func, ctx, &ret);
        func.instruction(&I::I32Const(0));
        func.instruction(&I::I32Ne);
        return;
    }
    func.instruction(&I::I32Const(0));
    func.instruction(&I::I32Ne);
}

/// Whether `class` is `logging.Logger` or below it.
fn is_logger(ctx: &CompilationContext, class: &str) -> bool {
    ctx.get_class_info("logging.Logger").is_some()
        && ctx.is_class_or_subclass(class, "logging.Logger")
}

fn is_log_keyword(e: &IRExpr) -> bool {
    matches!(e, IRExpr::Keyword { name, .. }
        if [
            crate::ir::LOG_LINE_ARG,
            crate::ir::LOG_FUNC_ARG,
            crate::ir::LOG_TEXT_ARG,
            crate::ir::LOG_TEXT_ERROR_ARG,
            crate::ir::LOG_EXTRA_ARG,
        ]
        .contains(&name.as_str()))
}

/// `text` with each argument placeholder the logging pass left in it
/// replaced by the argument.
fn substitute_arguments(text: &IRExpr, args: &[IRExpr]) -> IRExpr {
    let mut body = crate::ir::IRBody {
        statements: vec![IRStatement::Expression(text.clone())],
    };
    let _ = crate::ir::visit_body(&mut body, &mut |e: &mut IRExpr| {
        if let IRExpr::Variable(name) = e {
            if let Some(k) = name
                .strip_prefix(crate::ir::LOG_ARG_PREFIX)
                .and_then(|k| k.parse::<usize>().ok())
            {
                if let Some(arg) = args.get(k) {
                    *e = arg.clone();
                }
            }
        }
        Ok(())
    });
    match body.statements.pop() {
        Some(IRStatement::Expression(e)) => e,
        _ => text.clone(),
    }
}

/// A logging call, made: what is evaluated first, and the logger, level,
/// and `_log` arguments.
struct Logged {
    setup: Vec<IRStatement>,
    receiver: IRExpr,
    level: IRExpr,
    arguments: Vec<IRExpr>,
}

impl Logged {
    /// The statement: the arguments evaluated, then the record made and
    /// handled only when the logger is enabled for the level, so the
    /// message is formatted only then, as CPython formats it.
    fn statement(self) -> IRStatement {
        let mut statements = self.setup;
        let mut arguments = vec![self.level.clone()];
        arguments.extend(self.arguments);
        statements.push(IRStatement::If {
            condition: call(&self.receiver, "isEnabledFor", vec![self.level]),
            then_body: Box::new(crate::ir::IRBody {
                statements: vec![IRStatement::Expression(call(
                    &self.receiver,
                    crate::ir::LOG_METHOD,
                    arguments,
                ))],
            }),
            else_body: None,
        });
        IRStatement::If {
            condition: IRExpr::Const(crate::ir::IRConstant::Bool(true)),
            then_body: Box::new(crate::ir::IRBody { statements }),
            else_body: None,
        }
    }
}

/// `logger.info(msg, *args)` and its kin on a `logging.Logger`, as the
/// record it logs: `statement` says whether the call is a statement, where
/// its arguments can be evaluated into variables first.
fn log_parts(expr: &IRExpr, ctx: &CompilationContext, statement: bool) -> Option<Logged> {
    use crate::ir::IRConstant;
    let IRExpr::MethodCall {
        object,
        method_name,
        arguments,
    } = expr
    else {
        return None;
    };
    if !crate::ir::LOG_METHODS.contains(&method_name.as_str()) {
        return None;
    }
    let class = class_of(object, ctx)?;
    if !is_logger(ctx, &class) {
        return None;
    }
    let shown = format!("Logger.{method_name}()");
    // A refused call still compiles to something, so the walk goes on.
    let refused = |why: String| {
        ctx.report(why);
        Some(Logged {
            setup: Vec::new(),
            receiver: (**object).clone(),
            level: IRExpr::Const(IRConstant::Int(0)),
            arguments: vec![
                IRExpr::Const(IRConstant::String(String::new())),
                IRExpr::Const(IRConstant::String(String::new())),
                IRExpr::Const(IRConstant::Int(0)),
                IRExpr::Const(IRConstant::String(String::new())),
                IRExpr::Const(IRConstant::None),
                IRExpr::Const(IRConstant::None),
            ],
        })
    };
    if method_name == "warn" {
        return refused(format!(
            "{shown} is deprecated, and CPython prints a DeprecationWarning for it, which is \
             not supported. Hint: call warning()"
        ));
    }
    // `logger.exception()` is `error()` with `exc_info=True`.
    let caught = || IRExpr::FunctionCall {
        function_name: crate::ir::CAUGHT_EXC_FN.to_string(),
        arguments: Vec::new(),
    };
    let mut exc_of = (method_name == "exception").then(caught);
    let mut extra = None;
    let (mut line, mut func, mut formatted, mut unformattable) = (None, None, None, None);
    for a in arguments {
        let IRExpr::Keyword { name, value } = a else {
            continue;
        };
        match (name.as_str(), value.as_ref()) {
            (n, IRExpr::Const(IRConstant::Int(l))) if n == crate::ir::LOG_LINE_ARG => {
                line = Some(*l)
            }
            (n, IRExpr::Const(IRConstant::String(f))) if n == crate::ir::LOG_FUNC_ARG => {
                func = Some(f.clone())
            }
            (n, text) if n == crate::ir::LOG_TEXT_ARG => formatted = Some(text.clone()),
            (n, IRExpr::Const(IRConstant::String(why))) if n == crate::ir::LOG_TEXT_ERROR_ARG => {
                unformattable = Some(why.clone())
            }
            (n, made) if n == crate::ir::LOG_EXTRA_ARG => extra = Some(made.clone()),
            ("exc_info", IRExpr::Const(IRConstant::Bool(false) | IRConstant::None)) => {
                exc_of = None
            }
            ("stack_info", IRExpr::Const(IRConstant::Bool(false) | IRConstant::None)) => {}
            ("stacklevel", IRExpr::Const(IRConstant::Int(1))) => {}
            ("exc_info", IRExpr::Const(IRConstant::Bool(true))) => exc_of = Some(caught()),
            ("exc_info", e) => {
                let instance = matches!(infer_value_type(e, ctx),
                    IRType::Class(c) if crate::compiler::exceptions::is_exception_class(ctx, &c));
                if !instance {
                    return refused(format!(
                        "{shown}'s exc_info is True, False, or an exception here, not a \
                         value known only at run time or a tuple"
                    ));
                }
                exc_of = Some(e.clone());
            }
            ("stack_info", _) => {
                return refused(format!(
                    "{shown} with stack_info logs the stack, which is not supported"
                ))
            }
            ("stacklevel", _) => {
                return refused(format!(
                    "{shown} with a stacklevel other than 1 is not supported"
                ))
            }
            ("extra", IRExpr::Const(IRConstant::None)) => {}
            ("extra", IRExpr::DictLiteral(_)) => {}
            ("extra", _) => {
                return refused(format!(
                    "{shown}'s extra= is a dict written out in the call here, whose keys say \
                     which fields records have. Hint: write the dict in the call"
                ))
            }
            (other, _) => {
                return refused(format!(
                    "{shown} got an unexpected keyword argument '{other}'"
                ))
            }
        }
    }
    let (Some(line), Some(func)) = (line, func) else {
        return refused(format!(
            "the line of this {shown} call is not known, so its record cannot be made"
        ));
    };
    let mut positional: Vec<&IRExpr> = arguments
        .iter()
        .filter(|a| !matches!(a, IRExpr::Keyword { .. }))
        .collect();
    let level = match method_name.as_str() {
        "debug" => IRExpr::Const(IRConstant::Int(10)),
        "info" => IRExpr::Const(IRConstant::Int(20)),
        "warning" => IRExpr::Const(IRConstant::Int(30)),
        "error" | "exception" => IRExpr::Const(IRConstant::Int(40)),
        "critical" | "fatal" => IRExpr::Const(IRConstant::Int(50)),
        _ => {
            if positional.is_empty() {
                return refused(format!("{shown} missing required argument: 'level'"));
            }
            let level = positional.remove(0).clone();
            if !matches!(
                infer_value_type(&level, ctx),
                IRType::Int | IRType::Bool | IRType::Unknown
            ) {
                return refused(format!(
                    "{shown} raises TypeError: level must be an integer"
                ));
            }
            level
        }
    };
    if positional.is_empty() {
        return refused(format!("{shown} missing required argument: 'msg'"));
    }
    let msg = positional.remove(0).clone();
    let args: Vec<IRExpr> = positional.into_iter().cloned().collect();
    let module_root = matches!(object.as_ref(),
        IRExpr::FunctionCall { function_name, .. } if function_name == crate::ir::MODULE_ROOT_FN);

    // Evaluated once each, in the order written: the logger, then the
    // arguments (the module's own functions find the root logger after).
    let tag = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        format!("{expr:?}").hash(&mut h);
        h.finish() as u32
    };
    let mut setup = Vec::new();
    let held = |e: IRExpr, k: usize, setup: &mut Vec<IRStatement>| -> IRExpr {
        if !statement || order_free(&e) {
            return e;
        }
        let name = format!("__lg{tag:x}_{k}");
        setup.push(IRStatement::Assign {
            target: name.clone(),
            value: e,
            var_type: None,
        });
        IRExpr::Variable(name)
    };
    let mut receiver = (**object).clone();
    if !module_root {
        receiver = held(receiver, 0, &mut setup);
    }
    let level = held(level, 1, &mut setup);
    let constant = match &msg {
        IRExpr::Const(IRConstant::String(s)) => Some(s.clone()),
        _ => None,
    };
    if !statement && constant.is_none() && !order_free(&msg) {
        return refused(format!(
            "{shown} used as a value with a message computed in the call. Hint: call it as \
             a statement"
        ));
    }
    let msg = held(msg, 2, &mut setup);
    let args: Vec<IRExpr> = args
        .into_iter()
        .enumerate()
        .map(|(k, a)| held(a, k + 4, &mut setup))
        .collect();
    let extra = match extra {
        Some(made) => held(made, 3, &mut setup),
        None => IRExpr::Const(IRConstant::None),
    };
    let exc_text = match exc_of {
        Some(e) => IRExpr::FunctionCall {
            function_name: format!("{}exc_line", crate::ir::LOGGING_FN_PREFIX),
            arguments: vec![e],
        },
        None => IRExpr::Const(IRConstant::None),
    };
    if module_root {
        receiver = held(receiver, 0, &mut setup);
    }
    let record_msg = match &constant {
        Some(_) => msg.clone(),
        None => IRExpr::FunctionCall {
            function_name: "str".to_string(),
            arguments: vec![msg.clone()],
        },
    };
    let text = if args.is_empty() {
        record_msg.clone()
    } else {
        if let Some(why) = unformattable {
            return refused(format!("{shown}'s message cannot be formatted: {why}"));
        }
        match (&constant, &formatted) {
            (Some(_), Some(text)) => substitute_arguments(text, &args),
            _ => {
                return refused(format!(
                    "{shown}'s message is formatted with % and its arguments, which needs \
                     the message written as a literal here"
                ))
            }
        }
    };
    Some(Logged {
        setup,
        receiver,
        level,
        arguments: vec![
            record_msg,
            text,
            IRExpr::Const(IRConstant::Int(line)),
            IRExpr::Const(IRConstant::String(func)),
            exc_text,
            extra,
        ],
    })
}

/// A logging call used as a value (its message made whether or not it is
/// logged), or a call to another receiver's method of a logging name, which
/// sheds the line and function the converter gave it.
fn rewrite_log_expr(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let IRExpr::MethodCall {
        object,
        method_name,
        arguments,
    } = expr
    else {
        return None;
    };
    if !arguments.iter().any(is_log_keyword) {
        return None;
    }
    if let Some(logged) = log_parts(expr, ctx, false) {
        let mut arguments = vec![logged.level];
        arguments.extend(logged.arguments);
        return Some(call(&logged.receiver, crate::ir::LOG_NOW_METHOD, arguments));
    }
    Some(IRExpr::MethodCall {
        object: object.clone(),
        method_name: method_name.clone(),
        arguments: arguments
            .iter()
            .filter(|a| !is_log_keyword(a))
            .cloned()
            .collect(),
    })
}

/// A `super().method(...)` call's arguments, placed against the method it
/// reaches (`owner::method`): keywords by name, then the defaults of the
/// parameters left out, as a call through an instance gets them.
pub(crate) fn place_super_arguments(
    ctx: &CompilationContext,
    owner: &str,
    method: &str,
    arguments: &[IRExpr],
) -> Vec<IRExpr> {
    match place_against(
        ctx,
        owner,
        method,
        &format!("super().{method}()"),
        arguments,
    ) {
        Ok(placed) => placed,
        Err(Misplaced::TypeError(message) | Misplaced::Unsupported(message)) => {
            ctx.report(message);
            arguments.to_vec()
        }
    }
}

/// Why a call's arguments cannot be placed: CPython's `TypeError`, or
/// something this compiler does not do.
pub(crate) enum Misplaced {
    TypeError(String),
    Unsupported(String),
}

/// The arguments of a call of `owner::method`, one per parameter after the
/// first (`self` or `cls`), which the call supplies.
pub(crate) fn place_against(
    ctx: &CompilationContext,
    owner: &str,
    method: &str,
    shown: &str,
    arguments: &[IRExpr],
) -> Result<Vec<IRExpr>, Misplaced> {
    let qualified = format!("{owner}::{method}");
    let (Some(names), Some(defaults)) = (
        ctx.method_params.get(&qualified),
        ctx.method_defaults.get(&qualified),
    ) else {
        return Ok(arguments.to_vec());
    };
    let positional: Vec<&IRExpr> = arguments
        .iter()
        .filter(|a| !matches!(a, IRExpr::Keyword { .. }))
        .collect();
    let keywords: Vec<(&String, &IRExpr)> = arguments
        .iter()
        .filter_map(|a| match a {
            IRExpr::Keyword { name, value } => Some((name, value.as_ref())),
            _ => None,
        })
        .collect();
    let (names, defaults) = (&names[1..], &defaults[1..]);
    if positional.len() > names.len() {
        return Err(Misplaced::TypeError(format!(
            "{shown} takes {} positional argument(s) but {} were given",
            names.len(),
            positional.len()
        )));
    }
    if let Some((bad, _)) = keywords.iter().find(|(k, _)| !names.contains(k)) {
        return Err(Misplaced::TypeError(format!(
            "{shown} got an unexpected keyword argument '{bad}'"
        )));
    }
    if let Some((twice, _)) = keywords
        .iter()
        .find(|(k, _)| names[..positional.len()].contains(k))
    {
        return Err(Misplaced::TypeError(format!(
            "{shown} got multiple values for argument '{twice}'"
        )));
    }
    let mut placed: Vec<IRExpr> = positional.iter().map(|e| (*e).clone()).collect();
    let mut order = Vec::new();
    for (i, name) in names.iter().enumerate().skip(positional.len()) {
        match keywords.iter().position(|(k, _)| *k == name) {
            Some(at) => {
                placed.push(keywords[at].1.clone());
                order.push(at);
            }
            None => match &defaults[i] {
                Some(d) if constant_default(d) => placed.push(d.clone()),
                Some(_) => {
                    return Err(Misplaced::Unsupported(format!(
                        "the default of '{name}' in {shown} is not a constant. Hint: pass it"
                    )));
                }
                None => {
                    return Err(Misplaced::TypeError(format!(
                        "{shown} missing required argument: '{name}'"
                    )));
                }
            },
        }
    }
    if order.windows(2).any(|w| w[0] > w[1]) && keywords.iter().any(|(_, v)| !order_free(v)) {
        return Err(Misplaced::Unsupported(format!(
            "the keyword arguments of {shown} are computed and written out of the parameters' \
             order, which would change the order they run in. Hint: write them in order"
        )));
    }
    Ok(placed)
}

/// `x == s` and `x != s` for an optional string `x` and a string `s`: None
/// is unequal to every string, and a string compares by its text. Comparing
/// the optional's word with the string answered False for equal text.
fn rewrite_optional_text_compare(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let optional_text = |e: &IRExpr| {
        matches!(infer_value_type(e, ctx), IRType::Optional(inner)
            if matches!(*inner, IRType::String | IRType::Bytes))
    };
    let text = |e: &IRExpr| matches!(infer_value_type(e, ctx), IRType::String | IRType::Bytes);
    let some = |e: &IRExpr, message: &str, class: &str| IRExpr::FunctionCall {
        function_name: crate::ir::SOME_FN.to_string(),
        arguments: vec![
            e.clone(),
            IRExpr::Const(crate::ir::IRConstant::String(message.to_string())),
            IRExpr::Const(crate::ir::IRConstant::String(class.to_string())),
        ],
    };
    match expr {
        IRExpr::CompareOp { left, right, op }
            if matches!(op, IRCompareOp::Eq | IRCompareOp::NotEq) =>
        {
            let (optional, other, optional_left) = if optional_text(left) && text(right) {
                (left, right, true)
            } else if optional_text(right) && text(left) {
                (right, left, false)
            } else {
                return None;
            };
            let eq = IRExpr::FunctionCall {
                function_name: OPTIONAL_TEXT_EQ_FN.to_string(),
                arguments: vec![
                    (**optional).clone(),
                    (**other).clone(),
                    IRExpr::Const(crate::ir::IRConstant::Bool(optional_left)),
                ],
            };
            Some(match op {
                IRCompareOp::Eq => eq,
                _ => IRExpr::UnaryOp {
                    operand: Box::new(eq),
                    op: IRUnaryOp::Not,
                },
            })
        }
        // `x + s` and `s + x`: CPython's TypeError when x is None.
        IRExpr::BinaryOp {
            left,
            right,
            op: IROp::Add,
        } => {
            let bytes = |e: &IRExpr| matches!(infer_value_type(e, ctx), IRType::Bytes);
            if optional_text(left) && text(right) {
                let message = if bytes(right) {
                    "unsupported operand type(s) for +: 'NoneType' and 'bytes'"
                } else {
                    "unsupported operand type(s) for +: 'NoneType' and 'str'"
                };
                Some(IRExpr::BinaryOp {
                    left: Box::new(some(left, message, "TypeError")),
                    right: right.clone(),
                    op: IROp::Add,
                })
            } else if text(left) && optional_text(right) {
                let message = if bytes(left) {
                    "can't concat NoneType to bytes"
                } else {
                    "can only concatenate str (not \"NoneType\") to str"
                };
                Some(IRExpr::BinaryOp {
                    left: left.clone(),
                    right: Box::new(some(right, message, "TypeError")),
                    op: IROp::Add,
                })
            } else {
                None
            }
        }
        // `len(x)`, `int(x)`, `float(x)`: of the string, or CPython's
        // TypeError for None.
        IRExpr::FunctionCall {
            function_name,
            arguments,
        } if arguments.len() == 1
            && ctx.get_function_info(function_name).is_none()
            && optional_text(&arguments[0]) =>
        {
            let message = match function_name.as_str() {
                "len" => "object of type 'NoneType' has no len()",
                "int" => "int() argument must be a string, a bytes-like object or a real number, not 'NoneType'",
                "float" => "float() argument must be a string or a real number, not 'NoneType'",
                _ => return None,
            };
            Some(IRExpr::FunctionCall {
                function_name: function_name.clone(),
                arguments: vec![some(&arguments[0], message, "TypeError")],
            })
        }
        _ => None,
    }
}

/// `__optional_text_eq(x, s, x_first)`: an optional string equal to a
/// string, evaluated in the order written.
pub(crate) const OPTIONAL_TEXT_EQ_FN: &str = "__optional_text_eq";

/// `copy.copy(x)` and `copy.deepcopy(x)`, by the type of `x`: a list's slice,
/// a dict's or set's `copy()`, and for a deep copy a comprehension copying
/// each element that is itself mutable. An immutable value is itself, as in
/// CPython. An instance is refused (its class would need `__copy__`).
fn rewrite_copy(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let IRExpr::FunctionCall {
        function_name,
        arguments,
    } = expr
    else {
        return None;
    };
    let prefix = format!("{}copy_", crate::ir::PY_PREFIX);
    let kind = function_name.strip_prefix(&prefix)?;
    if !matches!(kind, "copy" | "deepcopy") || arguments.len() != 1 {
        return None;
    }
    let value = &arguments[0];
    let ty = infer_value_type(value, ctx);
    fn immutable(ty: &IRType) -> bool {
        match ty {
            IRType::Int
            | IRType::Float
            | IRType::Bool
            | IRType::String
            | IRType::Bytes
            | IRType::None => true,
            IRType::Tuple(ts) => ts.iter().all(immutable),
            IRType::VarTuple(t) => immutable(t),
            _ => false,
        }
    }
    fn shallow(value: &IRExpr, ty: &IRType) -> Option<IRExpr> {
        Some(match ty {
            t if immutable(t) => value.clone(),
            IRType::List(_) => IRExpr::Slicing {
                container: Box::new(value.clone()),
                start: None,
                end: None,
                step: None,
            },
            IRType::Dict(..) | IRType::Set(_) => IRExpr::MethodCall {
                object: Box::new(value.clone()),
                method_name: "copy".to_string(),
                arguments: Vec::new(),
            },
            _ => return None,
        })
    }
    fn deep(value: &IRExpr, ty: &IRType, depth: usize) -> Option<IRExpr> {
        let var = |n: &str| format!("__deepcopy_{n}{depth}");
        Some(match ty {
            t if immutable(t) => value.clone(),
            IRType::List(inner) if immutable(inner) => shallow(value, ty)?,
            IRType::List(inner) => IRExpr::Comprehension {
                kind: crate::ir::IRComprehensionKind::List,
                element: Box::new(deep(&IRExpr::Variable(var("v")), inner, depth + 1)?),
                value: None,
                generators: vec![crate::ir::IRGenerator {
                    targets: vec![var("v")],
                    iterable: value.clone(),
                    conditions: Vec::new(),
                }],
            },
            IRType::Set(_) => shallow(value, ty)?,
            IRType::Dict(_, v) if immutable(v) => shallow(value, ty)?,
            _ => return None,
        })
    }
    let made = if kind == "copy" {
        shallow(value, &ty)
    } else {
        deep(value, &ty, 0)
    };
    match made {
        Some(e) => Some(e),
        None => {
            if !ctx.scanning.get() && !matches!(ty, IRType::Unknown) {
                ctx.report(format!(
                    "copy.{kind}() of a '{}' is not supported: it copies lists (nested ones \
                     too), sets, dicts whose values are immutable, and immutable values",
                    crate::type_to_string(&ty)
                ));
            }
            None
        }
    }
}
