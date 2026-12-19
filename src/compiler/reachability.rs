//! 从入口函数出发计算 Definitions 的可达集合。
//!
//! 编译多模块程序时，name resolver 会把 `use` 到的外部模块全部加载并类型检查。
//! 若不加区分地编译所有模块的函数，未使用的 std 代码也会进入产物。这里从根
//! 模块的函数出发，沿 TypedAST 中的 DefId 引用做传递闭包，得到真正需要的定义。

use std::collections::{HashSet, VecDeque};

use ant_crate_def::{Crate, definition::Def};
use ant_id::{DefId, ExprId, StmtId};
use ant_typed_ast::{typed_expr::TypedExpression, typed_stmt::TypedStatement};
use ant_typed_module::module::TypedModule;

/// 返回从根模块函数出发可达的所有 DefId（包含根函数自身）。
pub fn collect_reachable_defs(krate: &Crate<'_>, typed_module: &TypedModule<'_>) -> HashSet<DefId> {
    let mut reachable = HashSet::new();
    let mut queue = VecDeque::new();

    for (index, def) in krate.definitions.iter().enumerate() {
        if let Def::Function(data) = def
            && data.module_id == krate.root_id
            && data.body.is_some()
        {
            let def_id = DefId(index);
            reachable.insert(def_id);
            queue.push_back(def_id);
        }
    }

    while let Some(def_id) = queue.pop_front() {
        let Some(Def::Function(data)) = krate.definitions.get(def_id.0) else {
            continue;
        };
        let Some(body) = data.body else {
            continue;
        };

        let mut visitor = DefRefVisitor {
            typed_module,
            refs: HashSet::new(),
            visited_exprs: HashSet::new(),
            visited_stmts: HashSet::new(),
        };
        visitor.visit_expr(body);

        for found in visitor.refs {
            if reachable.insert(found) {
                queue.push_back(found);
            }
        }
    }

    reachable
}

struct DefRefVisitor<'a> {
    typed_module: &'a TypedModule<'a>,
    refs: HashSet<DefId>,
    visited_exprs: HashSet<usize>,
    visited_stmts: HashSet<usize>,
}

impl DefRefVisitor<'_> {
    fn visit_expr(&mut self, id: ExprId) {
        if !self.visited_exprs.insert(id.0) {
            return;
        }
        let Some(expr) = self.typed_module.get_expr(id).cloned() else {
            return;
        };

        match expr {
            TypedExpression::Ident(_, _, Some(def_id)) => {
                self.refs.insert(def_id);
            }
            TypedExpression::Block(_, stmts, _) => {
                for stmt in stmts {
                    self.visit_stmt(stmt);
                }
            }
            TypedExpression::Tuple(_, exprs, _) | TypedExpression::TypePath { paths: exprs, .. } => {
                for expr in exprs {
                    self.visit_expr(expr);
                }
            }
            TypedExpression::GenericInstance { left, paths, .. } => {
                self.visit_expr(left);
                for expr in paths {
                    self.visit_expr(expr);
                }
            }
            TypedExpression::BuildStruct(_, _, fields, _) => {
                for (_, expr) in fields {
                    self.visit_expr(expr);
                }
            }
            TypedExpression::FieldAccess(_, object, _, _)
            | TypedExpression::SizeOf(_, object, _)
            | TypedExpression::TypeHint(_, object, _) => self.visit_expr(object),
            TypedExpression::StaticMemberAccess { left, .. } => self.visit_expr(left),
            TypedExpression::Cast { val, .. } | TypedExpression::Prefix { right: val, .. } => {
                self.visit_expr(val)
            }
            TypedExpression::Infix { left, right, .. }
            | TypedExpression::BoolAnd { left, right, .. }
            | TypedExpression::BoolOr { left, right, .. }
            | TypedExpression::Assign { left, right, .. } => {
                self.visit_expr(left);
                self.visit_expr(right);
            }
            TypedExpression::Function {
                params, block, ..
            } => {
                for param in params {
                    self.visit_expr(param);
                }
                self.visit_expr(block);
            }
            TypedExpression::Call { func, args, .. } => {
                self.visit_expr(func);
                for arg in args {
                    self.visit_expr(arg);
                }
            }
            TypedExpression::If {
                condition,
                consequence,
                else_block,
                ..
            }
            | TypedExpression::IfLet {
                scrutinee: condition,
                consequence,
                else_block,
                ..
            } => {
                self.visit_expr(condition);
                self.visit_expr(consequence);
                if let Some(else_block) = else_block {
                    self.visit_expr(else_block);
                }
            }
            TypedExpression::UnknownTypeInt { .. }
            | TypedExpression::Bool { .. }
            | TypedExpression::Int { .. }
            | TypedExpression::Float { .. }
            | TypedExpression::Unit(..)
            | TypedExpression::StrLiteral { .. }
            | TypedExpression::Ident(..) => {}
        }
    }

    fn visit_stmt(&mut self, id: StmtId) {
        if !self.visited_stmts.insert(id.0) {
            return;
        }
        let Some(stmt) = self.typed_module.get_stmt(id).cloned() else {
            return;
        };

        match stmt {
            TypedStatement::ExpressionStatement(_, expr, _)
            | TypedStatement::Let { value: expr, .. }
            | TypedStatement::Const { value: expr, .. } => self.visit_expr(expr),
            TypedStatement::Return { expr, .. } => {
                if let Some(expr) = expr {
                    self.visit_expr(expr);
                }
            }
            TypedStatement::Block { statements, .. } => {
                for stmt in statements {
                    self.visit_stmt(stmt);
                }
            }
            TypedStatement::While {
                condition, block, ..
            } => {
                self.visit_expr(condition);
                self.visit_stmt(block);
            }
            TypedStatement::Struct { fields, generics, .. }
            | TypedStatement::Enum { variants: fields, generics, .. } => {
                for expr in fields.into_iter().chain(generics) {
                    self.visit_expr(expr);
                }
            }
            TypedStatement::Trait { block, .. } | TypedStatement::Impl { block, .. } => {
                self.visit_stmt(block)
            }
            TypedStatement::Extern {
                params, ret_ty, ..
            }
            | TypedStatement::FuncDecl { params, ret_ty, .. } => {
                for expr in params {
                    self.visit_expr(expr);
                }
                if let Some(ret_ty) = ret_ty {
                    self.visit_expr(ret_ty);
                }
            }
            TypedStatement::Use { .. } => {}
        }
    }
}
