//! The syntax tree the compiler reads.
//!
//! The nodes are Waspy's own, so the crate that parses Python is named in
//! one place: `core::parser::tree` turns its tree into this one, and nothing
//! after that knows which parser it was. They follow the abstract grammar of
//! Python's `ast` module, by its names, and each statement, expression,
//! pattern, argument, and the like carries where it stands in the source
//! ([`TextRange`]).
//!
//! [`nodes!`] writes each node with its walk ([`fold`]): a new one is a line
//! there and its conversion in `core::parser::tree`.

use std::fmt;

/// A module's statements.
pub type Suite = Vec<Stmt>;

/// Where a node stands in the source: byte offsets, its end excluded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct TextRange {
    start: usize,
    end: usize,
}

impl TextRange {
    /// The range from `start` up to `end`.
    pub fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    /// The offset of its first byte.
    pub fn start(&self) -> usize {
        self.start
    }

    /// The offset after its last byte.
    pub fn end(&self) -> usize {
        self.end
    }
}

/// A node that carries where it stands in the source.
pub trait Ranged {
    /// Where the node stands.
    fn range(&self) -> TextRange;

    /// The offset of its first byte.
    fn start(&self) -> usize {
        self.range().start()
    }

    /// The offset after its last byte.
    fn end(&self) -> usize {
        self.range().end()
    }
}

/// A name as the program writes it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Identifier(String);

impl Identifier {
    /// The name `name`.
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    /// Its text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::ops::Deref for Identifier {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Identifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl PartialEq<str> for Identifier {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl From<String> for Identifier {
    fn from(name: String) -> Self {
        Self(name)
    }
}

impl From<&str> for Identifier {
    fn from(name: &str) -> Self {
        Self(name.to_string())
    }
}

impl From<Identifier> for String {
    fn from(name: Identifier) -> Self {
        name.0
    }
}

/// The value of an int literal, which Python does not bound.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Integer {
    /// One that fits in 64 bits.
    Small(i64),
    /// Any other, as its decimal digits.
    Big(String),
}

impl Integer {
    /// The int as an `i64`, when it fits.
    pub fn to_i64(&self) -> Option<i64> {
        match self {
            Integer::Small(value) => Some(*value),
            Integer::Big(_) => None,
        }
    }
}

impl fmt::Display for Integer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Integer::Small(value) => value.fmt(f),
            Integer::Big(digits) => digits.fmt(f),
        }
    }
}

impl From<i64> for Integer {
    fn from(value: i64) -> Self {
        Integer::Small(value)
    }
}

/// The value of a literal.
#[derive(Clone, Debug, PartialEq)]
pub enum Constant {
    None,
    Bool(bool),
    Str(String),
    Bytes(Vec<u8>),
    Int(Integer),
    Tuple(Vec<Constant>),
    Float(f64),
    Complex { real: f64, imag: f64 },
    Ellipsis,
}

/// Whether a name or a target is read, stored, or deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExprContext {
    Load,
    Store,
    Del,
}

/// `and` and `or`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BoolOp {
    And,
    Or,
}

/// A binary operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Operator {
    Add,
    Sub,
    Mult,
    MatMult,
    Div,
    Mod,
    Pow,
    LShift,
    RShift,
    BitOr,
    BitXor,
    BitAnd,
    FloorDiv,
}

/// A unary operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnaryOp {
    Invert,
    Not,
    UAdd,
    USub,
}

/// A comparison operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CmpOp {
    Eq,
    NotEq,
    Lt,
    LtE,
    Gt,
    GtE,
    Is,
    IsNot,
    In,
    NotIn,
}

/// The conversion of an f-string's value (`!r`): its letter, or -1 for none,
/// as Python's `ast` has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(i8)]
pub enum ConversionFlag {
    None = -1,
    Str = b's' as i8,
    Ascii = b'a' as i8,
    Repr = b'r' as i8,
}

/// A node, or a part of one, folded by what it is made of.
pub trait Foldable: Sized {
    fn fold<F: fold::Fold + ?Sized>(self, folder: &mut F) -> Result<Self, F::Error>;
}

impl<T: Foldable> Foldable for Vec<T> {
    fn fold<F: fold::Fold + ?Sized>(self, folder: &mut F) -> Result<Self, F::Error> {
        self.into_iter().map(|part| part.fold(folder)).collect()
    }
}

impl<T: Foldable> Foldable for Option<T> {
    fn fold<F: fold::Fold + ?Sized>(self, folder: &mut F) -> Result<Self, F::Error> {
        self.map(|part| part.fold(folder)).transpose()
    }
}

impl<T: Foldable> Foldable for Box<T> {
    fn fold<F: fold::Fold + ?Sized>(self, folder: &mut F) -> Result<Self, F::Error> {
        (*self).fold(folder).map(Box::new)
    }
}

/// The parts of a node that are not nodes, which a walk leaves as they are.
macro_rules! leaves {
    ($($leaf:ty),* $(,)?) => {
        $(
            impl Foldable for $leaf {
                fn fold<F: fold::Fold + ?Sized>(self, _: &mut F) -> Result<Self, F::Error> {
                    Ok(self)
                }
            }
        )*
    };
}
leaves!(
    bool,
    u32,
    Identifier,
    Constant,
    ExprContext,
    BoolOp,
    Operator,
    UnaryOp,
    CmpOp,
    ConversionFlag,
);

/// Writes the nodes: a struct each, with its range when it is listed under
/// `ranged`, an enum for each kind that has several, and for all of them the
/// walk in [`fold`], whose function for a node is the name after its own.
macro_rules! nodes {
    (
        kinds { $($(#[$kind_doc:meta])* $kind:ident $fold_kind:ident {
            $($variant:ident($of:ident)),* $(,)?
        })* }
        ranged { $($(#[$doc:meta])* $node:ident $fold_node:ident {
            $($field:ident: $ty:ty),* $(,)?
        })* }
        plain { $($(#[$plain_doc:meta])* $plain:ident $fold_plain:ident {
            $($plain_field:ident: $plain_ty:ty),* $(,)?
        })* }
    ) => {
        $(
            $(#[$kind_doc])*
            #[derive(Clone, Debug, PartialEq)]
            pub enum $kind { $($variant($of)),* }

            impl Ranged for $kind {
                fn range(&self) -> TextRange {
                    match self { $($kind::$variant(node) => node.range),* }
                }
            }
        )*
        $(
            $(#[$doc])*
            #[derive(Clone, Debug, PartialEq)]
            pub struct $node { $(pub $field: $ty,)* pub range: TextRange }

            impl Ranged for $node {
                fn range(&self) -> TextRange {
                    self.range
                }
            }
        )*
        $(
            $(#[$plain_doc])*
            #[derive(Clone, Debug, PartialEq)]
            pub struct $plain { $(pub $plain_field: $plain_ty),* }
        )*

        /// Walking a tree, rewriting it.
        ///
        /// A [`Fold`](fold::Fold) takes each node and answers the one to put
        /// in its place. What it does not override rebuilds the node from
        /// its folded parts, which is the function of the same name here: an
        /// override calls it to go on into the node's parts.
        pub mod fold {
            use super::*;

            /// A walk over a tree that rewrites it, or stops with an error.
            pub trait Fold {
                /// What stops the walk; `Infallible` for one nothing stops.
                type Error;

                /// Folds any part of a node: a list of statements, a name
                /// that may be missing, and the like.
                fn fold<T: Foldable>(&mut self, part: T) -> Result<T, Self::Error> {
                    part.fold(self)
                }
                $(
                    fn $fold_kind(&mut self, node: $kind) -> Result<$kind, Self::Error> {
                        $fold_kind(self, node)
                    }
                )*
                $(
                    fn $fold_node(&mut self, node: $node) -> Result<$node, Self::Error> {
                        $fold_node(self, node)
                    }
                )*
                $(
                    fn $fold_plain(&mut self, node: $plain) -> Result<$plain, Self::Error> {
                        $fold_plain(self, node)
                    }
                )*
            }

            $(
                /// Folds the node's own kind.
                pub fn $fold_kind<F: Fold + ?Sized>(
                    folder: &mut F,
                    node: $kind,
                ) -> Result<$kind, F::Error> {
                    Ok(match node {
                        $($kind::$variant(node) => $kind::$variant(node.fold(folder)?)),*
                    })
                }

                impl Foldable for $kind {
                    fn fold<F: Fold + ?Sized>(self, folder: &mut F) -> Result<Self, F::Error> {
                        folder.$fold_kind(self)
                    }
                }
            )*
            $(
                /// Folds the node's parts, in the order they are declared.
                pub fn $fold_node<F: Fold + ?Sized>(
                    #[allow(unused)] folder: &mut F,
                    node: $node,
                ) -> Result<$node, F::Error> {
                    Ok($node {
                        $($field: node.$field.fold(folder)?,)*
                        range: node.range,
                    })
                }

                impl Foldable for $node {
                    fn fold<F: Fold + ?Sized>(self, folder: &mut F) -> Result<Self, F::Error> {
                        folder.$fold_node(self)
                    }
                }
            )*
            $(
                /// Folds the node's parts, in the order they are declared.
                pub fn $fold_plain<F: Fold + ?Sized>(
                    folder: &mut F,
                    node: $plain,
                ) -> Result<$plain, F::Error> {
                    Ok($plain { $($plain_field: node.$plain_field.fold(folder)?),* })
                }

                impl Foldable for $plain {
                    fn fold<F: Fold + ?Sized>(self, folder: &mut F) -> Result<Self, F::Error> {
                        folder.$fold_plain(self)
                    }
                }
            )*
        }
    };
}

nodes! {
    kinds {
        /// A statement.
        Stmt fold_stmt {
            FunctionDef(StmtFunctionDef),
            AsyncFunctionDef(StmtAsyncFunctionDef),
            ClassDef(StmtClassDef),
            Return(StmtReturn),
            Delete(StmtDelete),
            Assign(StmtAssign),
            TypeAlias(StmtTypeAlias),
            AugAssign(StmtAugAssign),
            AnnAssign(StmtAnnAssign),
            For(StmtFor),
            AsyncFor(StmtAsyncFor),
            While(StmtWhile),
            If(StmtIf),
            With(StmtWith),
            AsyncWith(StmtAsyncWith),
            Match(StmtMatch),
            Raise(StmtRaise),
            Try(StmtTry),
            TryStar(StmtTryStar),
            Assert(StmtAssert),
            Import(StmtImport),
            ImportFrom(StmtImportFrom),
            Global(StmtGlobal),
            Nonlocal(StmtNonlocal),
            Expr(StmtExpr),
            Pass(StmtPass),
            Break(StmtBreak),
            Continue(StmtContinue),
        }
        /// An expression.
        Expr fold_expr {
            BoolOp(ExprBoolOp),
            NamedExpr(ExprNamedExpr),
            BinOp(ExprBinOp),
            UnaryOp(ExprUnaryOp),
            Lambda(ExprLambda),
            IfExp(ExprIfExp),
            Dict(ExprDict),
            Set(ExprSet),
            ListComp(ExprListComp),
            SetComp(ExprSetComp),
            DictComp(ExprDictComp),
            GeneratorExp(ExprGeneratorExp),
            Await(ExprAwait),
            Yield(ExprYield),
            YieldFrom(ExprYieldFrom),
            Compare(ExprCompare),
            Call(ExprCall),
            FormattedValue(ExprFormattedValue),
            JoinedStr(ExprJoinedStr),
            Constant(ExprConstant),
            Attribute(ExprAttribute),
            Subscript(ExprSubscript),
            Starred(ExprStarred),
            Name(ExprName),
            List(ExprList),
            Tuple(ExprTuple),
            Slice(ExprSlice),
        }
        /// An `except` clause.
        ExceptHandler fold_excepthandler {
            ExceptHandler(ExceptHandlerExceptHandler),
        }
        /// A `case` pattern.
        Pattern fold_pattern {
            MatchValue(PatternMatchValue),
            MatchSingleton(PatternMatchSingleton),
            MatchSequence(PatternMatchSequence),
            MatchMapping(PatternMatchMapping),
            MatchClass(PatternMatchClass),
            MatchStar(PatternMatchStar),
            MatchAs(PatternMatchAs),
            MatchOr(PatternMatchOr),
        }
        /// A type parameter (`def f[T](x: T)`).
        TypeParam fold_type_param {
            TypeVar(TypeParamTypeVar),
            ParamSpec(TypeParamParamSpec),
            TypeVarTuple(TypeParamTypeVarTuple),
        }
    }
    ranged {
        /// `def name(args) -> returns: body`
        StmtFunctionDef fold_stmt_function_def {
            name: Identifier,
            args: Box<Arguments>,
            body: Vec<Stmt>,
            decorator_list: Vec<Expr>,
            returns: Option<Box<Expr>>,
            type_params: Vec<TypeParam>,
        }
        /// `async def name(args) -> returns: body`
        StmtAsyncFunctionDef fold_stmt_async_function_def {
            name: Identifier,
            args: Box<Arguments>,
            body: Vec<Stmt>,
            decorator_list: Vec<Expr>,
            returns: Option<Box<Expr>>,
            type_params: Vec<TypeParam>,
        }
        /// `class name(bases, keywords): body`
        StmtClassDef fold_stmt_class_def {
            name: Identifier,
            bases: Vec<Expr>,
            keywords: Vec<Keyword>,
            body: Vec<Stmt>,
            decorator_list: Vec<Expr>,
            type_params: Vec<TypeParam>,
        }
        /// `return value`
        StmtReturn fold_stmt_return { value: Option<Box<Expr>> }
        /// `del targets`
        StmtDelete fold_stmt_delete { targets: Vec<Expr> }
        /// `targets = value`, a target for each `=`
        StmtAssign fold_stmt_assign { targets: Vec<Expr>, value: Box<Expr> }
        /// `type name = value`
        StmtTypeAlias fold_stmt_type_alias {
            name: Box<Expr>,
            type_params: Vec<TypeParam>,
            value: Box<Expr>,
        }
        /// `target op= value`
        StmtAugAssign fold_stmt_aug_assign { target: Box<Expr>, op: Operator, value: Box<Expr> }
        /// `target: annotation = value`
        StmtAnnAssign fold_stmt_ann_assign {
            target: Box<Expr>,
            annotation: Box<Expr>,
            value: Option<Box<Expr>>,
            simple: bool,
        }
        /// `for target in iter: body`
        StmtFor fold_stmt_for {
            target: Box<Expr>,
            iter: Box<Expr>,
            body: Vec<Stmt>,
            orelse: Vec<Stmt>,
        }
        /// `async for target in iter: body`
        StmtAsyncFor fold_stmt_async_for {
            target: Box<Expr>,
            iter: Box<Expr>,
            body: Vec<Stmt>,
            orelse: Vec<Stmt>,
        }
        /// `while test: body`
        StmtWhile fold_stmt_while { test: Box<Expr>, body: Vec<Stmt>, orelse: Vec<Stmt> }
        /// `if test: body`, an `elif` being an `if` alone in `orelse`
        StmtIf fold_stmt_if { test: Box<Expr>, body: Vec<Stmt>, orelse: Vec<Stmt> }
        /// `with items: body`
        StmtWith fold_stmt_with { items: Vec<WithItem>, body: Vec<Stmt> }
        /// `async with items: body`
        StmtAsyncWith fold_stmt_async_with { items: Vec<WithItem>, body: Vec<Stmt> }
        /// `match subject: cases`
        StmtMatch fold_stmt_match { subject: Box<Expr>, cases: Vec<MatchCase> }
        /// `raise exc from cause`
        StmtRaise fold_stmt_raise { exc: Option<Box<Expr>>, cause: Option<Box<Expr>> }
        /// `try: body`
        StmtTry fold_stmt_try {
            body: Vec<Stmt>,
            handlers: Vec<ExceptHandler>,
            orelse: Vec<Stmt>,
            finalbody: Vec<Stmt>,
        }
        /// A `try` whose handlers are `except*`
        StmtTryStar fold_stmt_try_star {
            body: Vec<Stmt>,
            handlers: Vec<ExceptHandler>,
            orelse: Vec<Stmt>,
            finalbody: Vec<Stmt>,
        }
        /// `assert test, msg`
        StmtAssert fold_stmt_assert { test: Box<Expr>, msg: Option<Box<Expr>> }
        /// `import names`
        StmtImport fold_stmt_import { names: Vec<Alias> }
        /// `from module import names`, `level` being its leading dots
        StmtImportFrom fold_stmt_import_from {
            module: Option<Identifier>,
            names: Vec<Alias>,
            level: u32,
        }
        /// `global names`
        StmtGlobal fold_stmt_global { names: Vec<Identifier> }
        /// `nonlocal names`
        StmtNonlocal fold_stmt_nonlocal { names: Vec<Identifier> }
        /// An expression as a statement
        StmtExpr fold_stmt_expr { value: Box<Expr> }
        /// `pass`
        StmtPass fold_stmt_pass {}
        /// `break`
        StmtBreak fold_stmt_break {}
        /// `continue`
        StmtContinue fold_stmt_continue {}

        /// `a and b`, `a or b`, and longer runs of one of them
        ExprBoolOp fold_expr_bool_op { op: BoolOp, values: Vec<Expr> }
        /// `(target := value)`
        ExprNamedExpr fold_expr_named_expr { target: Box<Expr>, value: Box<Expr> }
        /// `left op right`
        ExprBinOp fold_expr_bin_op { left: Box<Expr>, op: Operator, right: Box<Expr> }
        /// `op operand`
        ExprUnaryOp fold_expr_unary_op { op: UnaryOp, operand: Box<Expr> }
        /// `lambda args: body`
        ExprLambda fold_expr_lambda { args: Box<Arguments>, body: Box<Expr> }
        /// `body if test else orelse`
        ExprIfExp fold_expr_if_exp { test: Box<Expr>, body: Box<Expr>, orelse: Box<Expr> }
        /// `{key: value}`, the key of a `**value` being None
        ExprDict fold_expr_dict { keys: Vec<Option<Expr>>, values: Vec<Expr> }
        /// `{a, b}`
        ExprSet fold_expr_set { elts: Vec<Expr> }
        /// `[elt for ...]`
        ExprListComp fold_expr_list_comp { elt: Box<Expr>, generators: Vec<Comprehension> }
        /// `{elt for ...}`
        ExprSetComp fold_expr_set_comp { elt: Box<Expr>, generators: Vec<Comprehension> }
        /// `{key: value for ...}`
        ExprDictComp fold_expr_dict_comp {
            key: Box<Expr>,
            value: Box<Expr>,
            generators: Vec<Comprehension>,
        }
        /// `(elt for ...)`
        ExprGeneratorExp fold_expr_generator_exp {
            elt: Box<Expr>,
            generators: Vec<Comprehension>,
        }
        /// `await value`
        ExprAwait fold_expr_await { value: Box<Expr> }
        /// `yield value`
        ExprYield fold_expr_yield { value: Option<Box<Expr>> }
        /// `yield from value`
        ExprYieldFrom fold_expr_yield_from { value: Box<Expr> }
        /// `left op comparator`, and a chain of them
        ExprCompare fold_expr_compare {
            left: Box<Expr>,
            ops: Vec<CmpOp>,
            comparators: Vec<Expr>,
        }
        /// `func(args, keywords)`
        ExprCall fold_expr_call { func: Box<Expr>, args: Vec<Expr>, keywords: Vec<Keyword> }
        /// `{value!conversion:format_spec}` in an f-string
        ExprFormattedValue fold_expr_formatted_value {
            value: Box<Expr>,
            conversion: ConversionFlag,
            format_spec: Option<Box<Expr>>,
        }
        /// An f-string
        ExprJoinedStr fold_expr_joined_str { values: Vec<Expr> }
        /// A literal
        ExprConstant fold_expr_constant { value: Constant }
        /// `value.attr`
        ExprAttribute fold_expr_attribute {
            value: Box<Expr>,
            attr: Identifier,
            ctx: ExprContext,
        }
        /// `value[slice]`
        ExprSubscript fold_expr_subscript {
            value: Box<Expr>,
            slice: Box<Expr>,
            ctx: ExprContext,
        }
        /// `*value`
        ExprStarred fold_expr_starred { value: Box<Expr>, ctx: ExprContext }
        /// A name
        ExprName fold_expr_name { id: Identifier, ctx: ExprContext }
        /// `[a, b]`
        ExprList fold_expr_list { elts: Vec<Expr>, ctx: ExprContext }
        /// `(a, b)`
        ExprTuple fold_expr_tuple { elts: Vec<Expr>, ctx: ExprContext }
        /// `lower:upper:step` in a subscript
        ExprSlice fold_expr_slice {
            lower: Option<Box<Expr>>,
            upper: Option<Box<Expr>>,
            step: Option<Box<Expr>>,
        }

        /// `except type_ as name: body`
        ExceptHandlerExceptHandler fold_excepthandler_except_handler {
            type_: Option<Box<Expr>>,
            name: Option<Identifier>,
            body: Vec<Stmt>,
        }
        /// A parameter
        Arg fold_arg { arg: Identifier, annotation: Option<Box<Expr>> }
        /// `arg=value` in a call, `**value` having no `arg`
        Keyword fold_keyword { arg: Option<Identifier>, value: Expr }
        /// `name as asname` in an import
        Alias fold_alias { name: Identifier, asname: Option<Identifier> }

        /// A value to compare with
        PatternMatchValue fold_pattern_match_value { value: Box<Expr> }
        /// `None`, `True`, or `False`
        PatternMatchSingleton fold_pattern_match_singleton { value: Constant }
        /// `[a, b]`
        PatternMatchSequence fold_pattern_match_sequence { patterns: Vec<Pattern> }
        /// `{key: pattern, **rest}`
        PatternMatchMapping fold_pattern_match_mapping {
            keys: Vec<Expr>,
            patterns: Vec<Pattern>,
            rest: Option<Identifier>,
        }
        /// `cls(patterns, kwd_attrs=kwd_patterns)`
        PatternMatchClass fold_pattern_match_class {
            cls: Box<Expr>,
            patterns: Vec<Pattern>,
            kwd_attrs: Vec<Identifier>,
            kwd_patterns: Vec<Pattern>,
        }
        /// `*name` in a sequence
        PatternMatchStar fold_pattern_match_star { name: Option<Identifier> }
        /// `pattern as name`, a name alone, or `_`
        PatternMatchAs fold_pattern_match_as {
            pattern: Option<Box<Pattern>>,
            name: Option<Identifier>,
        }
        /// `a | b`
        PatternMatchOr fold_pattern_match_or { patterns: Vec<Pattern> }

        /// `T` or `T: bound`
        TypeParamTypeVar fold_type_param_type_var {
            name: Identifier,
            bound: Option<Box<Expr>>,
        }
        /// `**P`
        TypeParamParamSpec fold_type_param_param_spec { name: Identifier }
        /// `*Ts`
        TypeParamTypeVarTuple fold_type_param_type_var_tuple { name: Identifier }
    }
    plain {
        /// `for target in iter if ifs` in a comprehension
        Comprehension fold_comprehension {
            target: Expr,
            iter: Expr,
            ifs: Vec<Expr>,
            is_async: bool,
        }
        /// A function's parameters, each with its default
        Arguments fold_arguments {
            posonlyargs: Vec<ArgWithDefault>,
            args: Vec<ArgWithDefault>,
            vararg: Option<Box<Arg>>,
            kwonlyargs: Vec<ArgWithDefault>,
            kwarg: Option<Box<Arg>>,
        }
        /// A parameter and its default
        ArgWithDefault fold_arg_with_default { def: Arg, default: Option<Box<Expr>> }
        /// `context_expr as optional_vars` in a `with`
        WithItem fold_with_item { context_expr: Expr, optional_vars: Option<Box<Expr>> }
        /// `case pattern if guard: body`
        MatchCase fold_match_case {
            pattern: Pattern,
            guard: Option<Box<Expr>>,
            body: Vec<Stmt>,
        }
    }
}
