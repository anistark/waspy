//! `sys.version_info` checks, decided when the program is compiled.
//!
//! A program that supports several versions of Python tests which one runs
//! it, and a library module written in Python marks what a later version
//! adds the same way, as typeshed does:
//!
//! ```python
//! if sys.version_info >= (3, 14):
//!     def heappush_max(heap, item): ...
//! ```
//!
//! The version is the program's target (`core::target`), so the answer is
//! known before anything is lowered. Each check becomes the constant it is,
//! and an `if` on one becomes the branch it takes, so the other branch may
//! hold what the target does not have: a definition, an import, or a
//! construct the compiler refuses.

use crate::core::ast::{self, fold::Fold, Expr, Ranged, Stmt, Suite, TextRange};
use crate::core::target::PythonVersion;
use std::collections::HashSet;
use std::convert::Infallible;

/// `ast` with its `sys.version_info` checks decided for `target`.
pub(crate) fn resolve(ast: Suite, target: PythonVersion) -> Suite {
    let mut names = Names::default();
    for stmt in &ast {
        done(names.fold_stmt(stmt.clone()));
    }
    // A name the program also gives another value is not read as the module.
    names.sys.retain(|n| !names.bound.contains(n));
    names.info.retain(|n| !names.bound.contains(n));
    if names.sys.is_empty() && names.info.is_empty() {
        return ast;
    }
    let mut resolver = Resolver {
        sys: names.sys,
        info: names.info,
        target,
    };
    let body = resolver.taken(ast);
    body.into_iter()
        .map(|s| done(resolver.fold_stmt(s)))
        .collect()
}

fn done<T>(result: Result<T, Infallible>) -> T {
    match result {
        Ok(value) => value,
        Err(never) => match never {},
    }
}

/// The names a module's imports bind to `sys` and to `sys.version_info`, and
/// every name bound to anything else.
#[derive(Default)]
struct Names {
    sys: HashSet<String>,
    info: HashSet<String>,
    bound: HashSet<String>,
    /// How deep in `def` and `class` bodies. An import there binds the name
    /// in that scope alone, so it says nothing of a read elsewhere.
    depth: usize,
}

impl Fold for Names {
    type Error = Infallible;
    fn fold_stmt(&mut self, stmt: Stmt) -> Result<Stmt, Infallible> {
        match &stmt {
            Stmt::Import(s) => {
                for alias in &s.names {
                    let name = alias.name.as_str();
                    let root = name.split('.').next().unwrap_or(name);
                    let bound = alias.asname.as_ref().map_or(root, |n| n.as_str());
                    if name != "sys" {
                        self.bound.insert(bound.to_string());
                    } else if self.depth == 0 {
                        self.sys.insert(bound.to_string());
                    }
                }
            }
            Stmt::ImportFrom(s) => {
                let sys = s.module.as_ref().is_some_and(|m| m.as_str() == "sys");
                for alias in &s.names {
                    let bound = alias.asname.as_ref().unwrap_or(&alias.name).to_string();
                    if !(sys && alias.name.as_str() == "version_info") {
                        self.bound.insert(bound);
                    } else if self.depth == 0 {
                        self.info.insert(bound);
                    }
                }
            }
            Stmt::FunctionDef(s) => {
                self.bound.insert(s.name.to_string());
            }
            Stmt::AsyncFunctionDef(s) => {
                self.bound.insert(s.name.to_string());
            }
            Stmt::ClassDef(s) => {
                self.bound.insert(s.name.to_string());
            }
            _ => {}
        }
        let scope = usize::from(matches!(
            stmt,
            Stmt::FunctionDef(_) | Stmt::AsyncFunctionDef(_) | Stmt::ClassDef(_)
        ));
        self.depth += scope;
        let folded = ast::fold::fold_stmt(self, stmt);
        self.depth -= scope;
        folded
    }
    fn fold_expr(&mut self, expr: Expr) -> Result<Expr, Infallible> {
        if let Expr::Name(name) = &expr {
            if !matches!(name.ctx, ast::ExprContext::Load) {
                self.bound.insert(name.id.to_string());
            }
        }
        ast::fold::fold_expr(self, expr)
    }
    fn fold_arg(&mut self, arg: ast::Arg) -> Result<ast::Arg, Infallible> {
        self.bound.insert(arg.arg.to_string());
        ast::fold::fold_arg(self, arg)
    }
    fn fold_excepthandler(
        &mut self,
        handler: ast::ExceptHandler,
    ) -> Result<ast::ExceptHandler, Infallible> {
        let ast::ExceptHandler::ExceptHandler(h) = &handler;
        if let Some(name) = &h.name {
            self.bound.insert(name.to_string());
        }
        ast::fold::fold_excepthandler(self, handler)
    }
}

/// What one side of a comparison with the version is.
enum Side {
    /// `sys.version_info` itself: five long, its last two not numbers.
    Info,
    /// A tuple of numbers, and whether it came from the version.
    Tuple(Vec<i64>, bool),
    /// A number, and whether it came from the version.
    Number(i64, bool),
}

struct Resolver {
    sys: HashSet<String>,
    info: HashSet<String>,
    target: PythonVersion,
}

fn number(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Constant(c) => match &c.value {
            ast::Constant::Int(i) => i.to_string().parse().ok(),
            _ => None,
        },
        _ => None,
    }
}

fn constant(value: ast::Constant, range: TextRange) -> Expr {
    Expr::Constant(ast::ExprConstant { value, range })
}

impl Resolver {
    /// The version's numbers, as `sys.version_info` starts.
    fn numbers(&self) -> [i64; 3] {
        [3, i64::from(self.target.minor()), 0]
    }

    fn is_info(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Name(n) => self.info.contains(n.id.as_str()),
            Expr::Attribute(a) => {
                a.attr.as_str() == "version_info"
                    && matches!(&*a.value, Expr::Name(n) if self.sys.contains(n.id.as_str()))
            }
            _ => false,
        }
    }

    /// A read of part of the version: `.minor`, `[1]`, `[:2]`.
    fn part(&self, expr: &Expr) -> Option<Side> {
        let numbers = self.numbers();
        match expr {
            Expr::Attribute(a) if self.is_info(&a.value) => {
                let at = ["major", "minor", "micro"]
                    .iter()
                    .position(|n| *n == a.attr.as_str())?;
                Some(Side::Number(numbers[at], true))
            }
            Expr::Subscript(s) if self.is_info(&s.value) => match &*s.slice {
                Expr::Slice(slice) => {
                    if slice.step.is_some()
                        || slice
                            .lower
                            .as_deref()
                            .map_or(0, |l| number(l).unwrap_or(-1))
                            != 0
                    {
                        return None;
                    }
                    let upper = usize::try_from(number(slice.upper.as_deref()?)?).ok()?;
                    Some(Side::Tuple(numbers.get(..upper)?.to_vec(), true))
                }
                index => {
                    let at = usize::try_from(number(index)?).ok()?;
                    Some(Side::Number(*numbers.get(at)?, true))
                }
            },
            _ => None,
        }
    }

    fn side(&self, expr: &Expr) -> Option<Side> {
        if self.is_info(expr) {
            return Some(Side::Info);
        }
        if let Some(part) = self.part(expr) {
            return Some(part);
        }
        match expr {
            Expr::Tuple(t) => {
                let numbers: Option<Vec<i64>> = t.elts.iter().map(number).collect();
                Some(Side::Tuple(numbers?, false))
            }
            _ => Some(Side::Number(number(expr)?, false)),
        }
    }

    /// A comparison with the version, when its answer is known.
    fn comparison(&self, compare: &ast::ExprCompare) -> Option<bool> {
        use std::cmp::Ordering;
        let ([op], [right]) = (compare.ops.as_slice(), compare.comparators.as_slice()) else {
            return None;
        };
        // The version's fourth element is a str, so what is compared with
        // all of it may have three: one that agrees is the shorter.
        let order = match (self.side(&compare.left)?, self.side(right)?) {
            (Side::Info, Side::Tuple(t, _)) if t.len() <= 3 => {
                self.numbers()[..t.len()].cmp(&t).then(Ordering::Greater)
            }
            (Side::Tuple(t, _), Side::Info) if t.len() <= 3 => t
                .as_slice()
                .cmp(&self.numbers()[..t.len()])
                .then(Ordering::Less),
            (Side::Tuple(a, version), Side::Tuple(b, other)) if version || other => a.cmp(&b),
            (Side::Number(a, version), Side::Number(b, other)) if version || other => a.cmp(&b),
            _ => return None,
        };
        Some(match op {
            ast::CmpOp::Eq => order.is_eq(),
            ast::CmpOp::NotEq => order.is_ne(),
            ast::CmpOp::Lt => order.is_lt(),
            ast::CmpOp::LtE => order.is_le(),
            ast::CmpOp::Gt => order.is_gt(),
            ast::CmpOp::GtE => order.is_ge(),
            _ => return None,
        })
    }

    /// The answer of a test that is decided by the version alone.
    fn known(&self, test: &Expr) -> Option<bool> {
        match test {
            Expr::Compare(c) => self.comparison(c),
            Expr::UnaryOp(u) if matches!(u.op, ast::UnaryOp::Not) => {
                self.known(&u.operand).map(|k| !k)
            }
            // The operands in order, up to the one that decides it.
            Expr::BoolOp(b) => {
                let decides = matches!(b.op, ast::BoolOp::Or);
                for value in &b.values {
                    if self.known(value)? == decides {
                        return Some(decides);
                    }
                }
                Some(!decides)
            }
            _ => None,
        }
    }

    /// A body with each `if` on the version replaced by the branch it takes.
    fn taken(&self, body: Vec<Stmt>) -> Vec<Stmt> {
        let mut out = Vec::with_capacity(body.len());
        for stmt in body {
            match stmt {
                Stmt::If(s) => match self.known(&s.test) {
                    Some(true) => out.extend(self.taken(s.body)),
                    Some(false) => out.extend(self.taken(s.orelse)),
                    None => out.push(Stmt::If(s)),
                },
                other => out.push(other),
            }
        }
        out
    }

    /// The same for a body that cannot be empty.
    fn block(&self, body: Vec<Stmt>) -> Vec<Stmt> {
        let range = body.first().map(Ranged::range);
        let mut out = self.taken(body);
        if let (true, Some(range)) = (out.is_empty(), range) {
            out.push(Stmt::Pass(ast::StmtPass { range }));
        }
        out
    }
}

impl Fold for Resolver {
    type Error = Infallible;
    fn fold_stmt(&mut self, mut stmt: Stmt) -> Result<Stmt, Infallible> {
        let take = std::mem::take::<Vec<Stmt>>;
        match &mut stmt {
            Stmt::FunctionDef(s) => s.body = self.block(take(&mut s.body)),
            Stmt::AsyncFunctionDef(s) => s.body = self.block(take(&mut s.body)),
            Stmt::ClassDef(s) => s.body = self.block(take(&mut s.body)),
            Stmt::If(s) => {
                s.body = self.block(take(&mut s.body));
                s.orelse = self.taken(take(&mut s.orelse));
            }
            Stmt::For(s) => {
                s.body = self.block(take(&mut s.body));
                s.orelse = self.taken(take(&mut s.orelse));
            }
            Stmt::AsyncFor(s) => {
                s.body = self.block(take(&mut s.body));
                s.orelse = self.taken(take(&mut s.orelse));
            }
            Stmt::While(s) => {
                s.body = self.block(take(&mut s.body));
                s.orelse = self.taken(take(&mut s.orelse));
            }
            Stmt::With(s) => s.body = self.block(take(&mut s.body)),
            Stmt::AsyncWith(s) => s.body = self.block(take(&mut s.body)),
            Stmt::Try(s) => {
                s.body = self.block(take(&mut s.body));
                s.orelse = self.taken(take(&mut s.orelse));
                s.finalbody = self.block(take(&mut s.finalbody));
            }
            _ => {}
        }
        ast::fold::fold_stmt(self, stmt)
    }

    fn fold_excepthandler(
        &mut self,
        handler: ast::ExceptHandler,
    ) -> Result<ast::ExceptHandler, Infallible> {
        let ast::ExceptHandler::ExceptHandler(mut h) = handler;
        h.body = self.block(std::mem::take(&mut h.body));
        ast::fold::fold_excepthandler(self, ast::ExceptHandler::ExceptHandler(h))
    }

    fn fold_expr(&mut self, expr: Expr) -> Result<Expr, Infallible> {
        let range = expr.range();
        if let Some(known) = self.known(&expr) {
            return Ok(constant(ast::Constant::Bool(known), range));
        }
        match self.part(&expr) {
            Some(Side::Number(n, _)) => return Ok(constant(ast::Constant::Int(n.into()), range)),
            Some(Side::Tuple(numbers, _)) => {
                return Ok(Expr::Tuple(ast::ExprTuple {
                    elts: numbers
                        .into_iter()
                        .map(|n| constant(ast::Constant::Int(n.into()), range))
                        .collect(),
                    ctx: ast::ExprContext::Load,
                    range,
                }))
            }
            _ => {}
        }
        match expr {
            Expr::IfExp(e) => match self.known(&e.test) {
                Some(true) => self.fold_expr(*e.body),
                Some(false) => self.fold_expr(*e.orelse),
                None => ast::fold::fold_expr(self, Expr::IfExp(e)),
            },
            // `version_info >= (3, 14) and x`: what is left is `x`.
            Expr::BoolOp(mut b) => {
                while b.values.len() > 1 && self.known(&b.values[0]).is_some() {
                    b.values.remove(0);
                }
                if b.values.len() == 1 {
                    let only = b.values.remove(0);
                    return self.fold_expr(only);
                }
                ast::fold::fold_expr(self, Expr::BoolOp(b))
            }
            other => ast::fold::fold_expr(self, other),
        }
    }
}
