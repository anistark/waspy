//! Private names: `__x` written in a class body is `_Class__x`.
//!
//! CPython renames them when it compiles a class, so a class and its subclass
//! each have their own `self.__x`. Done on the syntax tree, before anything
//! reads a name. The two were one field, and a method of the same private
//! name in a subclass replaced its base's.

use rustpython_parser::ast::{self, fold::Fold, text_size::TextRange, Stmt, Suite};
use std::convert::Infallible;

struct Mangle {
    /// The innermost class's name without its leading underscores, when the
    /// statement being read is in a class; a class named with nothing else
    /// renames nothing.
    class: Option<String>,
}

impl Mangle {
    fn identifier(&self, name: ast::Identifier) -> ast::Identifier {
        match &self.class {
            Some(class) if name.starts_with("__") && !name.ends_with("__") => {
                ast::Identifier::new(format!("_{class}{name}"))
            }
            _ => name,
        }
    }

    fn optional(&self, name: Option<ast::Identifier>) -> Option<ast::Identifier> {
        name.map(|n| self.identifier(n))
    }

    fn identifiers(&self, names: Vec<ast::Identifier>) -> Vec<ast::Identifier> {
        names.into_iter().map(|n| self.identifier(n)).collect()
    }
}

type Folded<T> = Result<T, Infallible>;

impl Fold<TextRange> for Mangle {
    type TargetU = TextRange;
    type Error = Infallible;
    type UserContext = ();

    fn will_map_user(&mut self, _user: &TextRange) {}

    fn map_user(&mut self, user: TextRange, _context: ()) -> Folded<TextRange> {
        Ok(user)
    }

    /// The class's own name, its bases, and its decorators are read where the
    /// statement stands; its body is what the new name applies to.
    fn fold_stmt_class_def(&mut self, mut node: ast::StmtClassDef) -> Folded<ast::StmtClassDef> {
        let body = std::mem::take(&mut node.body);
        let own = node.name.trim_start_matches('_').to_string();
        let mut node = ast::fold::fold_stmt_class_def(self, node)?;
        node.name = self.identifier(node.name);
        let outer = std::mem::replace(&mut self.class, (!own.is_empty()).then_some(own));
        node.body = body
            .into_iter()
            .map(|stmt| self.fold_stmt(stmt))
            .collect::<Folded<Vec<Stmt>>>()?;
        self.class = outer;
        Ok(node)
    }

    fn fold_stmt_function_def(
        &mut self,
        mut node: ast::StmtFunctionDef,
    ) -> Folded<ast::StmtFunctionDef> {
        node.name = self.identifier(node.name);
        ast::fold::fold_stmt_function_def(self, node)
    }

    fn fold_stmt_async_function_def(
        &mut self,
        mut node: ast::StmtAsyncFunctionDef,
    ) -> Folded<ast::StmtAsyncFunctionDef> {
        node.name = self.identifier(node.name);
        ast::fold::fold_stmt_async_function_def(self, node)
    }

    fn fold_stmt_global(&mut self, mut node: ast::StmtGlobal) -> Folded<ast::StmtGlobal> {
        node.names = self.identifiers(node.names);
        ast::fold::fold_stmt_global(self, node)
    }

    fn fold_stmt_nonlocal(&mut self, mut node: ast::StmtNonlocal) -> Folded<ast::StmtNonlocal> {
        node.names = self.identifiers(node.names);
        ast::fold::fold_stmt_nonlocal(self, node)
    }

    fn fold_excepthandler_except_handler(
        &mut self,
        mut node: ast::ExceptHandlerExceptHandler,
    ) -> Folded<ast::ExceptHandlerExceptHandler> {
        node.name = self.optional(node.name);
        ast::fold::fold_excepthandler_except_handler(self, node)
    }

    fn fold_expr_name(&mut self, mut node: ast::ExprName) -> Folded<ast::ExprName> {
        node.id = self.identifier(node.id);
        Ok(node)
    }

    fn fold_expr_attribute(&mut self, mut node: ast::ExprAttribute) -> Folded<ast::ExprAttribute> {
        node.attr = self.identifier(node.attr);
        ast::fold::fold_expr_attribute(self, node)
    }

    /// A parameter. A keyword in a call (`f(__k=1)`) is not renamed, as in
    /// CPython.
    fn fold_arg(&mut self, mut node: ast::Arg) -> Folded<ast::Arg> {
        node.arg = self.identifier(node.arg);
        ast::fold::fold_arg(self, node)
    }

    /// The name an import binds.
    fn fold_alias(&mut self, mut node: ast::Alias) -> Folded<ast::Alias> {
        node.asname = match node.asname {
            Some(name) => Some(self.identifier(name)),
            None => {
                let bound = self.identifier(node.name.clone());
                (bound != node.name).then_some(bound)
            }
        };
        Ok(node)
    }
}

/// The program with its private names as CPython compiles them, or `None`
/// when it has no class to have any.
pub(crate) fn mangle(body: &[Stmt]) -> Option<Suite> {
    fn has_class(body: &[Stmt]) -> bool {
        body.iter().any(|stmt| match stmt {
            Stmt::ClassDef(_) => true,
            Stmt::FunctionDef(f) => has_class(&f.body),
            Stmt::AsyncFunctionDef(f) => has_class(&f.body),
            Stmt::If(s) => has_class(&s.body) || has_class(&s.orelse),
            Stmt::Try(s) => has_class(&s.body) || has_class(&s.orelse),
            Stmt::With(s) => has_class(&s.body),
            Stmt::For(s) => has_class(&s.body),
            Stmt::While(s) => has_class(&s.body),
            _ => false,
        })
    }
    if !has_class(body) {
        return None;
    }
    let mut mangle = Mangle { class: None };
    let folded = body.iter().map(|stmt| {
        let folded: Folded<Stmt> = mangle.fold_stmt(stmt.clone());
        match folded {
            Ok(stmt) => stmt,
            Err(never) => match never {},
        }
    });
    Some(folded.collect())
}
