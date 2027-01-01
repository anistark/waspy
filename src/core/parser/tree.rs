//! The parser crate's syntax tree turned into the compiler's own
//! (`core::ast`).
//!
//! This and the call in `core::parser` are the only places that know the
//! crate: another parser, or another version of this one, changes them and
//! nothing else. Each node is listed with its parts, so a part left out, or
//! one the crate does not have, does not compile.

use crate::core::ast;
use rustpython_parser::ast as crate_ast;
use rustpython_parser::{Parse, ParseError};

/// What is not valid Python, and where.
#[derive(Debug)]
pub(crate) struct SyntaxError {
    pub(crate) message: String,
    /// The byte offset of what was not expected.
    pub(crate) offset: usize,
}

impl std::fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} at byte offset {}", self.message, self.offset)
    }
}

impl std::error::Error for SyntaxError {}

impl From<ParseError> for SyntaxError {
    fn from(error: ParseError) -> Self {
        Self {
            message: error.error.to_string(),
            offset: error.offset.into(),
        }
    }
}

/// Parse a module's source; `name` is its file's.
pub(super) fn parse(source: &str, name: &str) -> Result<ast::Suite, SyntaxError> {
    Ok(crate_ast::Suite::parse(source, name)?.own())
}

/// A node, or a part of one, as the compiler's own.
trait Own {
    type Owned;
    fn own(self) -> Self::Owned;
}

impl<T: Own> Own for Vec<T> {
    type Owned = Vec<T::Owned>;
    fn own(self) -> Self::Owned {
        self.into_iter().map(Own::own).collect()
    }
}

impl<T: Own> Own for Option<T> {
    type Owned = Option<T::Owned>;
    fn own(self) -> Self::Owned {
        self.map(Own::own)
    }
}

impl<T: Own> Own for Box<T> {
    type Owned = Box<T::Owned>;
    fn own(self) -> Self::Owned {
        Box::new((*self).own())
    }
}

impl Own for bool {
    type Owned = bool;
    fn own(self) -> bool {
        self
    }
}

impl Own for crate_ast::Identifier {
    type Owned = ast::Identifier;
    fn own(self) -> ast::Identifier {
        String::from(self).into()
    }
}

impl Own for crate_ast::text_size::TextRange {
    type Owned = ast::TextRange;
    fn own(self) -> ast::TextRange {
        ast::TextRange::new(self.start().into(), self.end().into())
    }
}

impl Own for crate_ast::Constant {
    type Owned = ast::Constant;
    fn own(self) -> ast::Constant {
        match self {
            crate_ast::Constant::None => ast::Constant::None,
            crate_ast::Constant::Bool(value) => ast::Constant::Bool(value),
            crate_ast::Constant::Str(value) => ast::Constant::Str(value),
            crate_ast::Constant::Bytes(value) => ast::Constant::Bytes(value),
            crate_ast::Constant::Int(value) => ast::Constant::Int(match i64::try_from(&value) {
                Ok(small) => ast::Integer::Small(small),
                Err(_) => ast::Integer::Big(value.to_string()),
            }),
            crate_ast::Constant::Tuple(items) => ast::Constant::Tuple(items.own()),
            crate_ast::Constant::Float(value) => ast::Constant::Float(value),
            crate_ast::Constant::Complex { real, imag } => ast::Constant::Complex { real, imag },
            crate_ast::Constant::Ellipsis => ast::Constant::Ellipsis,
        }
    }
}

impl Own for crate_ast::StmtImportFrom {
    type Owned = ast::StmtImportFrom;
    fn own(self) -> ast::StmtImportFrom {
        ast::StmtImportFrom {
            module: self.module.own(),
            names: self.names.own(),
            level: self.level.map_or(0, |level| level.to_u32()),
            range: self.range.own(),
        }
    }
}

/// Enums whose variants have nothing in them.
macro_rules! names {
    ($($name:ident { $($variant:ident),* $(,)? })*) => {
        $(
            impl Own for crate_ast::$name {
                type Owned = ast::$name;
                fn own(self) -> ast::$name {
                    match self { $(crate_ast::$name::$variant => ast::$name::$variant),* }
                }
            }
        )*
    };
}

/// The kinds of node that have several, each variant holding its node.
macro_rules! kinds {
    ($($name:ident { $($variant:ident),* $(,)? })*) => {
        $(
            impl Own for crate_ast::$name {
                type Owned = ast::$name;
                fn own(self) -> ast::$name {
                    match self {
                        $(crate_ast::$name::$variant(node) => ast::$name::$variant(node.own())),*
                    }
                }
            }
        )*
    };
}

/// Nodes that carry where they stand, by their parts.
macro_rules! ranged {
    ($($name:ident { $($field:ident),* $(,)? })*) => {
        $(
            impl Own for crate_ast::$name {
                type Owned = ast::$name;
                fn own(self) -> ast::$name {
                    ast::$name { $($field: self.$field.own(),)* range: self.range.own() }
                }
            }
        )*
    };
}

/// Nodes the crate gives no range, by their parts.
macro_rules! plain {
    ($($name:ident { $($field:ident),* $(,)? })*) => {
        $(
            impl Own for crate_ast::$name {
                type Owned = ast::$name;
                fn own(self) -> ast::$name {
                    ast::$name { $($field: self.$field.own()),* }
                }
            }
        )*
    };
}

names! {
    ExprContext { Load, Store, Del }
    BoolOp { And, Or }
    Operator { Add, Sub, Mult, MatMult, Div, Mod, Pow, LShift, RShift, BitOr, BitXor, BitAnd, FloorDiv }
    UnaryOp { Invert, Not, UAdd, USub }
    CmpOp { Eq, NotEq, Lt, LtE, Gt, GtE, Is, IsNot, In, NotIn }
}

impl Own for rustpython_parser::ast::ConversionFlag {
    type Owned = ast::ConversionFlag;
    fn own(self) -> ast::ConversionFlag {
        match self {
            Self::None => ast::ConversionFlag::None,
            Self::Str => ast::ConversionFlag::Str,
            Self::Ascii => ast::ConversionFlag::Ascii,
            Self::Repr => ast::ConversionFlag::Repr,
        }
    }
}

kinds! {
    Stmt { FunctionDef, AsyncFunctionDef, ClassDef, Return, Delete, Assign, TypeAlias, AugAssign, AnnAssign, For, AsyncFor, While, If, With, AsyncWith, Match, Raise, Try, TryStar, Assert, Import, ImportFrom, Global, Nonlocal, Expr, Pass, Break, Continue }
    Expr { BoolOp, NamedExpr, BinOp, UnaryOp, Lambda, IfExp, Dict, Set, ListComp, SetComp, DictComp, GeneratorExp, Await, Yield, YieldFrom, Compare, Call, FormattedValue, JoinedStr, Constant, Attribute, Subscript, Starred, Name, List, Tuple, Slice }
    ExceptHandler { ExceptHandler }
    Pattern { MatchValue, MatchSingleton, MatchSequence, MatchMapping, MatchClass, MatchStar, MatchAs, MatchOr }
    TypeParam { TypeVar, ParamSpec, TypeVarTuple }
}

ranged! {
    StmtFunctionDef { name, args, body, decorator_list, returns, type_params }
    StmtAsyncFunctionDef { name, args, body, decorator_list, returns, type_params }
    StmtClassDef { name, bases, keywords, body, decorator_list, type_params }
    StmtReturn { value }
    StmtDelete { targets }
    StmtAssign { targets, value }
    StmtTypeAlias { name, type_params, value }
    StmtAugAssign { target, op, value }
    StmtAnnAssign { target, annotation, value, simple }
    StmtFor { target, iter, body, orelse }
    StmtAsyncFor { target, iter, body, orelse }
    StmtWhile { test, body, orelse }
    StmtIf { test, body, orelse }
    StmtWith { items, body }
    StmtAsyncWith { items, body }
    StmtMatch { subject, cases }
    StmtRaise { exc, cause }
    StmtTry { body, handlers, orelse, finalbody }
    StmtTryStar { body, handlers, orelse, finalbody }
    StmtAssert { test, msg }
    StmtImport { names }
    StmtGlobal { names }
    StmtNonlocal { names }
    StmtExpr { value }
    StmtPass {}
    StmtBreak {}
    StmtContinue {}
    ExprBoolOp { op, values }
    ExprNamedExpr { target, value }
    ExprBinOp { left, op, right }
    ExprUnaryOp { op, operand }
    ExprLambda { args, body }
    ExprIfExp { test, body, orelse }
    ExprDict { keys, values }
    ExprSet { elts }
    ExprListComp { elt, generators }
    ExprSetComp { elt, generators }
    ExprDictComp { key, value, generators }
    ExprGeneratorExp { elt, generators }
    ExprAwait { value }
    ExprYield { value }
    ExprYieldFrom { value }
    ExprCompare { left, ops, comparators }
    ExprCall { func, args, keywords }
    ExprFormattedValue { value, conversion, format_spec }
    ExprJoinedStr { values }
    ExprConstant { value }
    ExprAttribute { value, attr, ctx }
    ExprSubscript { value, slice, ctx }
    ExprStarred { value, ctx }
    ExprName { id, ctx }
    ExprList { elts, ctx }
    ExprTuple { elts, ctx }
    ExprSlice { lower, upper, step }
    ExceptHandlerExceptHandler { type_, name, body }
    Arg { arg, annotation }
    Keyword { arg, value }
    Alias { name, asname }
    PatternMatchValue { value }
    PatternMatchSingleton { value }
    PatternMatchSequence { patterns }
    PatternMatchMapping { keys, patterns, rest }
    PatternMatchClass { cls, patterns, kwd_attrs, kwd_patterns }
    PatternMatchStar { name }
    PatternMatchAs { pattern, name }
    PatternMatchOr { patterns }
    TypeParamTypeVar { name, bound }
    TypeParamParamSpec { name }
    TypeParamTypeVarTuple { name }
}

plain! {
    Comprehension { target, iter, ifs, is_async }
    Arguments { posonlyargs, args, vararg, kwonlyargs, kwarg }
    ArgWithDefault { def, default }
    WithItem { context_expr, optional_vars }
    MatchCase { pattern, guard, body }
}
