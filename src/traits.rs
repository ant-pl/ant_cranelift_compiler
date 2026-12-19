use ant_ty::Ty;

use crate::compiler::CompileState;

/// 判断类型是否需要 ARC 引用计数管理。
pub trait NeedGc {
    fn need_gc(&self) -> bool;
}

impl NeedGc for Ty {
    fn need_gc(&self) -> bool {
        match self {
            Ty::Trait { .. }
            | Ty::BigInt
            | Ty::AppliedGeneric(_, _)
            | Ty::Struct { .. }
            | Ty::Tuple { .. } => true,
            // 当前版本不需要 gc，但后面可能需要。
            Ty::Enum { .. } => false,
            Ty::Function { .. }
            | Ty::Ptr(_)
            | Ty::Infer(_)
            | Ty::InferInt(_)
            | Ty::Generic(_, _)
            | Ty::IntTy(_)
            | Ty::FloatTy(_)
            | Ty::Bool
            | Ty::Unit
            | Ty::Str
            | Ty::Unknown => false,
        }
    }
}

/// 将字面量表达式转换为编译期常量。
pub trait LiteralExprToConst {
    type ConstType;
    fn to_const<'a, 'b>(&self, state: &impl CompileState<'a, 'b>) -> Self::ConstType;
}

/// 将常量按小端序序列化，供数据段初始化使用。
pub trait ToLeBytes {
    fn to_le_bytes(&self) -> Vec<u8>;
}
