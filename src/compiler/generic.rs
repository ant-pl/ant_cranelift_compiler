use std::sync::Arc;

use ant_ty::{Ty, TyId};
use ant_typed_ast::typed_expr::TypedExpression;
use indexmap::IndexMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GenericInfo {
    Struct {
        /// T, K, V ...
        generic_params: Vec<Arc<str>>,

        /// field, field_ty
        fields: IndexMap<Arc<str>, TyId>,
    },

    Function {
        /// T, K, V
        generic: Vec<Arc<str>>,

        all_params: IndexMap<Arc<str>, TyId>,

        block: Box<TypedExpression>,

        ret_ty: TyId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompiledGenericInfo {
    Function {
        new_name: String,

        new_params: IndexMap<Arc<str>, TyId>,

        new_ret_ty: TyId,
    },
}

pub fn mangle_generic(name: &str, args: &[Ty]) -> String {
    if args.is_empty() {
        return name.to_string();
    }

    let mut res = name.to_string();
    res.push_str("__");

    for arg in args {
        res.push_str(&format!("_{}", arg));
    }

    res
}

pub fn mangle_method(name: &str, parent_ty: &str) -> String {
    if parent_ty.is_empty() {
        return name.to_string();
    }

    format!("{parent_ty}__{name}")
}

fn sanitize_symbol_part(part: &str) -> String {
    part.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// 非根模块的符号按模块路径加前缀，避免不同 std 模块的函数同名冲突。
/// 根模块保持原名，确保 `main` 与 lib crate 的公开 API 可被外部直接链接。
pub fn mangle_module_symbol(module_path: &[Arc<str>], name: &str) -> String {
    if module_path.is_empty() {
        return name.to_string();
    }

    let mut result = String::from("__ant");
    for part in module_path {
        result.push('_');
        result.push_str(&sanitize_symbol_part(part));
    }
    result.push('_');
    result.push_str(&sanitize_symbol_part(name));
    result
}
