use std::sync::{Arc, atomic::Ordering};

use ant_ast::expr::FloatValue;
use ant_ty::{IntTy, Ty};
use ant_typed_ast::{GetType, typed_expr::TypedExpression};
use ant_typed_module::display_ty;
use bigdecimal::{BigDecimal, ToPrimitive};
use cranelift::prelude::{InstBuilder, IntCC, MemFlags, Value, types};
use cranelift_frontend::Variable;
use cranelift_module::{Linkage, Module};
use indexmap::IndexMap;

use crate::{
    compiler::compiler_impl::STR_COUNTER,
    compiler::{
        CompileResult, Compiler, FunctionState,
        compile_state_impl::PushGetGeneric,
        convert_type::convert_type_to_cranelift_type,
        function::{compile_function, make_signature},
        generic::{GenericInfo, mangle_generic},
        get_platform_width,
        handler::{
            compile_build_struct::{compile_build_struct, instantiate_struct},
            compile_call::compile_call,
            compile_cast::compile_cast,
            compile_infix::compile_infix,
        },
        imm::{int_value_to_imm, platform_width_to_int_type},
        table::{SymbolScope, SymbolTy},
    },
    traits::NeedGc,
};

impl Compiler<'_> {
    pub fn compile_expr(state: &mut FunctionState, expr: &TypedExpression) -> CompileResult<Value> {
        match expr {
            TypedExpression::UnknownTypeInt { value, ty, .. } => Ok({
                let ty = state.tcx_ref().get(*ty).clone();

                use bigdecimal::ToPrimitive;

                // 根据目标类型检查范围
                let (min, max): (BigDecimal, BigDecimal) = match ty {
                    Ty::IntTy(IntTy::I8) => (i8::MIN.into(), i8::MAX.into()),
                    Ty::IntTy(IntTy::I16) => (i16::MIN.into(), i16::MAX.into()),
                    Ty::IntTy(IntTy::I32) => (i32::MIN.into(), i32::MAX.into()),
                    Ty::IntTy(IntTy::I64) => (i64::MIN.into(), i64::MAX.into()),
                    Ty::IntTy(IntTy::ISize) => {
                        ((isize::MIN as i128).into(), (isize::MAX as i128).into())
                    }
                    Ty::IntTy(IntTy::U8) => (0.into(), u8::MAX.into()),
                    Ty::IntTy(IntTy::U16) => (0.into(), u16::MAX.into()),
                    Ty::IntTy(IntTy::U32) => (0.into(), u32::MAX.into()),
                    Ty::IntTy(IntTy::U64) => (0.into(), u64::MAX.into()),
                    Ty::IntTy(IntTy::USize) => (0.into(), (usize::MAX as u128).into()),
                    _ => (i64::MIN.into(), i64::MAX.into()),
                };

                if *value < min || *value > max {
                    return Err(format!("integer `{value}` overflow, min {min} max {max}"));
                }

                let val = value
                    .to_i64()
                    .ok_or_else(|| format!("invalid integer `{value}`"))?;

                state
                    .builder
                    .ins()
                    .iconst(convert_type_to_cranelift_type(&ty), val)
            }),

            TypedExpression::Float { value, .. } => Ok({
                match value {
                    FloatValue::F32(it) => state.builder.ins().f32const(it.to_f32().unwrap()),
                    FloatValue::F64(it) => state.builder.ins().f64const(it.to_f64().unwrap()),
                }
            }),

            TypedExpression::Int { value, ty, .. } => Ok({
                let ty = state.tcx_ref().get(*ty).clone();

                state
                    .builder
                    .ins()
                    .iconst(convert_type_to_cranelift_type(&ty), int_value_to_imm(value))
            }),

            TypedExpression::Bool { value, ty, .. } => Ok({
                let ty = state.tcx_ref().get(*ty).clone();

                state
                    .builder
                    .ins()
                    .iconst(convert_type_to_cranelift_type(&ty), *value as i64)
            }),

            TypedExpression::SizeOf(_, it, ty) => {
                let val_ty = state.get_expr_ref(*it).get_type();
                let val_ty = &state.resolve_concrete_ty(val_ty, state.subst);

                let ty_size =
                    Self::get_type_size(state, val_ty, get_platform_width() as u32)? as i64;

                let ty = state.tcx_ref().get(*ty).clone();

                Ok(state
                    .builder
                    .ins()
                    .iconst(convert_type_to_cranelift_type(&ty), ty_size))
            }

            TypedExpression::Ident(it, ty, def_id) => {
                let sym = state.table.borrow_mut().get(&it.value);

                if let Some(var) = &sym
                    && var.scope == SymbolScope::Local
                {
                    let v = Variable::from_u32(var.var_index as u32);

                    return Ok(state.builder.use_var(v));
                } else if let Some(var) = sym
                    && var.scope == SymbolScope::Global
                {
                    if let Some(&func_id) = state.function_map.get(&it.value.to_string()) {
                        let func_ref = state
                            .module
                            .declare_func_in_func(func_id, &mut state.builder.func);
                        return Ok(state
                            .builder
                            .ins()
                            .func_addr(platform_width_to_int_type(), func_ref));
                    }

                    // 获取 DataId
                    let data_id = state
                        .data_map
                        .get(&var.name.to_string())
                        .map(|it| it.clone())
                        .map_or(
                            Err(format!("variable `{}` not in data map", var.name)),
                            |it| Ok(it),
                        )?;

                    let global_var = state
                        .module
                        .declare_data_in_func(data_id, state.builder.func);

                    let val_ptr = state
                        .builder
                        .ins()
                        .global_value(platform_width_to_int_type(), global_var);

                    if state.tcx().get(*ty) == &Ty::Str {
                        return Ok(val_ptr);
                    }

                    let ty = state.resolve_concrete_ty(*ty, state.subst);

                    return Ok(state.builder.ins().load(
                        convert_type_to_cranelift_type(&ty),
                        MemFlags::new(),
                        val_ptr,
                        0,
                    ));
                }

                if let Some(def_id) = *def_id {
                    let ty = state.tcx_ref().get(*ty).clone();

                    if let Some(&func_id) = state.def_functions.get(&def_id) {
                        // 获取函数地址并返回
                        let local_ref = state
                            .module
                            .declare_func_in_func(func_id, &mut state.builder.func);
                        return Ok(state
                            .builder
                            .ins()
                            .func_addr(platform_width_to_int_type(), local_ref));
                    }

                    if let Some(&data_id) = state.def_datas.get(&def_id) {
                        // 获取全局变量并加载
                        let local_ref = state
                            .module
                            .declare_data_in_func(data_id, &mut state.builder.func);
                        let ptr = state
                            .builder
                            .ins()
                            .global_value(platform_width_to_int_type(), local_ref);

                        return Ok(state.builder.ins().load(
                            convert_type_to_cranelift_type(&ty),
                            MemFlags::new(),
                            ptr,
                            0,
                        ));
                    }
                }

                Err(format!("undefined variable: {}", it.value))
            }

            TypedExpression::StrLiteral { value, .. } => {
                let content = value.to_string() + "\0";

                // 获取当前是第几个字符串 (从一开始计数)
                let str_count = STR_COUNTER.load(Ordering::Relaxed);
                STR_COUNTER.fetch_add(1, Ordering::Relaxed);

                let data_id = *state.data_map.entry(content.clone()).or_insert_with(|| {
                    let name = format!("str_{}_{str_count}", content.len());
                    let id = state
                        .module
                        .declare_data(&name, Linkage::Local, true, false)
                        .unwrap();
                    let mut desc = cranelift_module::DataDescription::new();

                    // 使用 Init::Bytes
                    desc.init = cranelift_module::Init::Bytes {
                        contents: content.into_bytes().into_boxed_slice(),
                    };
                    state.module.define_data(id, &desc).unwrap();
                    id
                });

                let gv = state
                    .module
                    .declare_data_in_func(data_id, &mut state.builder.func);
                Ok(state
                    .builder
                    .ins()
                    .global_value(platform_width_to_int_type(), gv))
            }

            TypedExpression::FieldAccess(_, obj, field, _) => {
                let obj = state.get_expr_ref(*obj).clone();

                // 编译对象表达式
                let obj_ptr = Self::compile_expr(state, &obj)?;

                // 获取对象类型，确保是 struct
                let obj_ty = state.resolve_concrete_ty(obj.get_type(), state.subst);

                let name = if let Ty::Struct { name, .. } = &obj_ty {
                    name
                } else if let Ty::AppliedGeneric(it, _) = &obj_ty {
                    it
                } else {
                    return Err(format!(
                        "field access on `{}` type",
                        display_ty(&obj_ty, state.tcx_ref())
                    ));
                };

                let concrete_name = match &obj_ty {
                    Ty::Struct { name, .. } => name.clone(), // 普通结构体，直接用原名
                    Ty::AppliedGeneric(base_name, type_args) => {
                        instantiate_struct(state, base_name, type_args)?
                    }

                    _ => {
                        return Err(format!(
                            "field access on `{}` type",
                            display_ty(&obj_ty, state.tcx_ref())
                        ));
                    }
                };

                // 从符号表获取结构体布局
                let SymbolTy::Struct(layout) = state
                    .table
                    .borrow_mut()
                    .get(&concrete_name)
                    .ok_or_else(|| format!("undefined struct layout: {}", name))?
                    .symbol_ty
                else {
                    Err(format!("not a struct type"))?
                };

                // 查找字段索引
                let field_idx = layout
                    .fields
                    .iter()
                    .position(|(n, _)| n == &field.value)
                    .ok_or_else(|| format!("field '{}' not found in struct '{}'", field, name))?; // 类型检查已保证存在，这里只是安全断言

                let offset = layout.offsets[field_idx];

                // 计算字段地址
                let field_ptr = if offset == 0 {
                    obj_ptr
                } else {
                    state.builder.ins().iadd_imm(obj_ptr, offset as i64)
                };

                // 加载字段值
                let field_ty = &layout.fields[field_idx].1;
                let cranelift_ty = convert_type_to_cranelift_type(field_ty);
                Ok(state
                    .builder
                    .ins()
                    .load(cranelift_ty, MemFlags::new(), field_ptr, 0))
            }

            TypedExpression::BuildStruct(_, struct_name, fields, _) => {
                let fields = fields
                    .iter()
                    .map(|(name, val_id)| (name.clone(), state.get_expr_cloned(*val_id)))
                    .collect();

                compile_build_struct(state, struct_name, &fields)
            }

            TypedExpression::Assign { left, right, .. } => {
                let left = state.get_expr_ref(*left).clone();
                let right = state.get_expr_ref(*right).clone();

                if let TypedExpression::Ident(ident, ..) = &left {
                    if left.get_type() != right.get_type() {
                        return Err(format!(
                            "expected: `{}`, got: `{}`",
                            left.get_type(),
                            right.get_type()
                        ));
                    }

                    let new_val = Self::compile_expr(state, &right)?;

                    let var_symbol = state
                        .table
                        .borrow_mut()
                        .get(&ident.value)
                        .ok_or_else(|| format!("undefined variable `{}`", ident.value))?;

                    if !var_symbol.is_val {
                        return Err(format!("assign to a type: `{}`", ident.value));
                    }

                    let old_var_ty = state.resolve_concrete_ty(left.get_type(), state.subst);

                    let var = Variable::from_u32(var_symbol.var_index as u32);

                    if old_var_ty.need_gc() {
                        let old_val = state.builder.use_var(var);

                        state.update_ptr(new_val, old_val);
                    }

                    state.builder.def_var(var, new_val);

                    // unit
                    return Ok(state
                        .builder
                        .ins()
                        .iconst(convert_type_to_cranelift_type(&Ty::Unit), 0));
                } else if let TypedExpression::FieldAccess(_, obj, field, _) = left {
                    let obj = state.get_expr_ref(obj).clone();

                    let new_val = Self::compile_expr(state, &right)?;

                    // 编译对象表达式
                    let obj_ptr = Self::compile_expr(state, &obj)?;

                    // 获取对象类型，确保是 struct
                    let obj_ty = state.resolve_concrete_ty(obj.get_type(), state.subst);

                    let name = if let Ty::Struct { name, .. } = &obj_ty {
                        name
                    } else if let Ty::AppliedGeneric(it, _) = &obj_ty {
                        it
                    } else {
                        return Err(format!(
                            "field access on `{}` type",
                            display_ty(&obj_ty, state.tcx_ref())
                        ));
                    };

                    let concrete_name = match &obj_ty {
                        Ty::Struct { name, .. } => name.clone(), // 普通结构体，直接用原名
                        Ty::AppliedGeneric(base_name, type_args) => {
                            instantiate_struct(state, base_name, type_args)?
                        }

                        _ => {
                            return Err(format!(
                                "field access on `{}` type",
                                display_ty(&obj_ty, state.tcx_ref())
                            ));
                        }
                    };

                    // 从符号表获取结构体布局
                    let sym = state
                        .table
                        .borrow_mut()
                        .get(&concrete_name)
                        .ok_or_else(|| format!("undefined struct layout: `{}`", name))?;

                    let SymbolTy::Struct(layout) = sym.symbol_ty else {
                        Err(format!("not a struct"))?
                    };

                    // 查找字段索引
                    let field_idx = layout
                        .fields
                        .iter()
                        .position(|(n, _)| n == &field.value)
                        .ok_or_else(|| {
                            format!("field `{}` not found in struct `{}`", field, name)
                        })?; // 类型检查已保证存在，这里只是安全断言

                    // 计算字段地址
                    let offset = layout.offsets[field_idx];
                    let field_ptr = if offset == 0 {
                        obj_ptr
                    } else {
                        state.builder.ins().iadd_imm(obj_ptr, offset as i64)
                    };

                    // 先 load 旧值（如果字段需要 GC）
                    let field_ty = &layout.fields[field_idx].1;

                    let old_val = if field_ty.need_gc() {
                        Some(state.builder.ins().load(
                            convert_type_to_cranelift_type(field_ty),
                            MemFlags::new(),
                            field_ptr,
                            0,
                        ))
                    } else {
                        None
                    };

                    // retain 新值
                    state.retain_if_needed(new_val, field_ty);

                    // store 新值
                    state
                        .builder
                        .ins()
                        .store(MemFlags::new(), new_val, field_ptr, 0);

                    // release 旧值
                    if let Some(old) = old_val {
                        state.release_if_needed(old, field_ty);
                    }

                    // unit
                    return Ok(state
                        .builder
                        .ins()
                        .iconst(convert_type_to_cranelift_type(&Ty::Unit), 0));
                } else if let TypedExpression::Prefix {
                    op,
                    right: ptr_expr_id,
                    ..
                } = left
                {
                    if op.as_ref() == "*" {
                        // 编译指针所在的表达式, 得到内存地址
                        let ptr_val = state.get_expr_ref(ptr_expr_id).clone();
                        let addr_val = Self::compile_expr(state, &ptr_val)?;

                        // 获取新值的类型, 以便正确 retain/release
                        let val_ty = state
                            .resolve_concrete_ty(right.get_type(), state.subst)
                            .clone();

                        let new_val = Self::compile_expr(state, &right)?;

                        // 处理引用计数
                        if val_ty.need_gc() {
                            // 加载旧值用于 release
                            let cranelift_ty = convert_type_to_cranelift_type(&val_ty);
                            let old_val = state.builder.ins().load(
                                cranelift_ty,
                                MemFlags::new(),
                                addr_val,
                                0,
                            );

                            state.retain_if_needed(new_val, &val_ty);
                            state
                                .builder
                                .ins()
                                .store(MemFlags::new(), new_val, addr_val, 0);
                            state.release_if_needed(old_val, &val_ty);
                        } else {
                            // 普通类型直接 store
                            state
                                .builder
                                .ins()
                                .store(MemFlags::new(), new_val, addr_val, 0);
                        }

                        // unit
                        return Ok(state
                            .builder
                            .ins()
                            .iconst(convert_type_to_cranelift_type(&Ty::Unit), 0));
                    }

                    todo!()
                } else {
                    return Err("assign target must be ident or field or ptr".into());
                };
            }

            TypedExpression::Function {
                name,
                params,
                block: block_ast,
                generics_params: generics,
                ty: tyid,
                ..
            } => {
                let Ty::Function {
                    params_type,
                    ret_type,
                    ..
                } = state.tcx_ref().get(*tyid)
                else {
                    unreachable!()
                };

                if let Some(name) = name.as_ref() {
                    let name = &name.value;

                    // 1. 检查是否为泛型
                    if !generics.is_empty() {
                        let param_names = params.iter().map(|it| {
                            let it = state.get_expr_ref(*it);

                            let TypedExpression::TypeHint(it, _, _) = it else {
                                unreachable!()
                            };
                            it.value.clone()
                        });

                        let all_params = param_names
                            .zip(params_type)
                            .map(|(name, id)| (name.clone(), *id))
                            .collect();

                        state.push_generic(
                            name.to_string(),
                            GenericInfo::Function {
                                generic: generics
                                    .iter()
                                    .filter(|it| {
                                        matches!(
                                            state.get_expr_ref(**it),
                                            TypedExpression::Ident(..)
                                        )
                                    })
                                    .map(|it| {
                                        let it = state.get_expr_ref(*it);

                                        let TypedExpression::Ident(s, ..) = it else {
                                            unreachable!()
                                        };
                                        s.value.clone()
                                    })
                                    .collect::<Vec<Arc<str>>>(),
                                all_params,
                                block: Box::new(state.get_expr_cloned(*block_ast)),
                                ret_ty: *ret_type,
                            },
                        );

                        return Ok(state.builder.ins().iconst(platform_width_to_int_type(), 0));
                    }

                    let signature = make_signature(
                        &params_type
                            .iter()
                            .map(|it| state.tcx_ref().get(*it).clone())
                            .collect::<Vec<_>>(),
                        state.tcx_ref().get(*ret_type),
                    );

                    // 2. 首先声明函数
                    let func_id =
                        match state
                            .module
                            .declare_function(&name, Linkage::Export, &signature)
                        {
                            Ok(it) => it,
                            Err(it) => Err(it.to_string())?,
                        };

                    // 3. 立即将函数ID注册到function_map中
                    state.function_map.insert(name.to_string(), func_id);

                    let block_ast = state.get_expr_ref(*block_ast).clone();

                    return compile_function(
                        state,
                        signature,
                        &params
                            .iter()
                            .filter(|it| {
                                matches!(state.get_expr_ref(**it), TypedExpression::TypeHint(..))
                            })
                            .map(|it| {
                                let it = state.get_expr_ref(*it);

                                if let TypedExpression::TypeHint(it, _, id) = it {
                                    (it.value.clone(), *id)
                                } else {
                                    unreachable!()
                                }
                            })
                            .collect::<Vec<_>>()
                            .as_slice(),
                        block_ast.get_type(),
                        &block_ast,
                        name,
                        state.subst,
                    );
                }

                todo!()
            }

            TypedExpression::Call {
                func,
                args,
                func_ty,
                ..
            } => {
                let func = state.get_expr_ref(*func).clone();

                compile_call(state, &func, &args, func_ty)
            }

            TypedExpression::If {
                condition,
                consequence,
                else_block,
                ty,
                ..
            } => {
                let condition = state.get_expr_ref(*condition).clone();
                let consequence = state.get_expr_ref(*consequence).clone();

                let then_block = state.builder.create_block();
                let end_block = state.builder.create_block();

                let ty = state.resolve_concrete_ty(*ty, state.subst).clone();

                state
                    .builder
                    .append_block_param(end_block, convert_type_to_cranelift_type(&ty));

                let else_block_label = match else_block {
                    Some(_) => Some(state.builder.create_block()),
                    None => None,
                };

                let else_args = if else_block_label.is_none() {
                    vec![
                        state
                            .builder
                            .ins()
                            .iconst(convert_type_to_cranelift_type(&ty), 0),
                    ]
                } else {
                    vec![]
                };

                let cond_val = Self::compile_expr(state, &condition)?;
                state.builder.ins().brif(
                    cond_val,
                    then_block,
                    &[],
                    if let Some(it) = else_block_label {
                        it
                    } else {
                        end_block
                    },
                    &else_args,
                );

                state.builder.switch_to_block(then_block);
                let val = Self::compile_expr(state, &consequence)?;
                state.builder.ins().jump(end_block, &[val]);
                state.builder.seal_block(then_block);

                if let Some(else_block_label) = else_block_label {
                    state.builder.switch_to_block(else_block_label);
                    let expr = state.get_expr_ref(else_block.unwrap()).clone();
                    let else_val = Self::compile_expr(state, &expr)?;
                    state.builder.ins().jump(end_block, &[else_val]);
                    state.builder.seal_block(else_block_label);
                }

                state.builder.switch_to_block(end_block);
                state.builder.seal_block(end_block);
                let end_val = state.builder.block_params(end_block)[0];

                Ok(end_val)
            }

            TypedExpression::Infix {
                op, left, right, ..
            } => {
                let left = state.get_expr_ref(*left).clone();
                let right = state.get_expr_ref(*right).clone();

                compile_infix(state, op.clone(), &left, &right)
            }

            TypedExpression::Block(_, it, ty) => {
                let ty = state.resolve_concrete_ty(*ty, state.subst);

                let mut ret_val = state
                    .builder
                    .ins()
                    .iconst(convert_type_to_cranelift_type(&ty), 0);

                for stmt in it {
                    let stmt = state.get_stmt_ref(*stmt).clone();

                    ret_val = Self::compile_stmt(state, &stmt)?;

                    if state.terminated {
                        break;
                    }
                }

                if ty == Ty::Unit {
                    Ok(state
                        .builder
                        .ins()
                        .iconst(convert_type_to_cranelift_type(&ty), 0))
                } else {
                    Ok(ret_val)
                }
            }

            TypedExpression::BoolAnd { left, right, .. } => {
                let left = state.get_expr_ref(*left).clone();
                let right = state.get_expr_ref(*right).clone();

                let true_block = state.builder.create_block();
                let false_block = state.builder.create_block();
                let merge_block = state.builder.create_block();

                state.builder.append_block_param(merge_block, types::I8);

                let lval = Self::compile_expr(state, &left)?;
                let zero = state.builder.ins().iconst(types::I8, 0);

                let cond = state.builder.ins().icmp(IntCC::NotEqual, lval, zero);

                // if left != 0 -> true_block else false_block
                state
                    .builder
                    .ins()
                    .brif(cond, true_block, &[], false_block, &[]);

                // true: 继续算 right
                state.builder.switch_to_block(true_block);
                let rval = Self::compile_expr(state, &right)?;
                state.builder.ins().jump(merge_block, &[rval]);
                state.builder.seal_block(true_block);

                // false: 直接 0
                state.builder.switch_to_block(false_block);
                state.builder.ins().jump(merge_block, &[zero]);
                state.builder.seal_block(false_block);

                state.builder.switch_to_block(merge_block);
                state.builder.seal_block(merge_block);

                Ok(state.builder.block_params(merge_block)[0])
            }

            TypedExpression::BoolOr { left, right, .. } => {
                let left = state.get_expr_ref(*left).clone();
                let right = state.get_expr_ref(*right).clone();

                let true_block = state.builder.create_block();
                let false_block = state.builder.create_block();
                let merge_block = state.builder.create_block();

                state.builder.append_block_param(merge_block, types::I8);

                let lval = Self::compile_expr(state, &left)?;
                let zero = state.builder.ins().iconst(types::I8, 0);

                let cond = state.builder.ins().icmp(IntCC::NotEqual, lval, zero);

                // if left != 0 -> true_block else false_block
                state
                    .builder
                    .ins()
                    .brif(cond, true_block, &[], false_block, &[]);

                // true: 直接 1
                state.builder.switch_to_block(true_block);
                let one = state.builder.ins().iconst(types::I8, 1);
                state.builder.ins().jump(merge_block, &[one]);
                state.builder.seal_block(true_block);

                // false: 才算 right
                state.builder.switch_to_block(false_block);
                let rval = Self::compile_expr(state, &right)?;
                state.builder.ins().jump(merge_block, &[rval]);
                state.builder.seal_block(false_block);

                state.builder.switch_to_block(merge_block);
                state.builder.seal_block(merge_block);

                Ok(state.builder.block_params(merge_block)[0])
            }

            TypedExpression::Prefix { op, right, ty, .. } => {
                if op.as_ref() == "*" {
                    // 编译右侧表达式，得到指针的地址值
                    let ptr_val = Self::compile_expr(state, &state.get_expr_ref(*right).clone())?;

                    // 获取目标类型 (即指针指向的类型)
                    // 注: 这里的 ty 应该是解引用后的类型（例如从 *i32 变成 i32）
                    let target_ty = state.resolve_concrete_ty(*ty, state.subst);
                    let cranelift_ty = convert_type_to_cranelift_type(&target_ty);

                    // 执行 load 操作
                    return Ok(state.builder.ins().load(
                        cranelift_ty,    // 读取出来的数据类型
                        MemFlags::new(), // 内存标记
                        ptr_val,         // 地址 Value
                        0,               // 偏移量（通常为 0）
                    ));
                } else if op.as_ref() == "!" {
                    let val = Self::compile_expr(state, &state.get_expr_ref(*right).clone())?;

                    // 我们假定在 TypeChecker 阶段已检查取反对象为布尔值
                    // 并且在 convert_type_to_cranelift_type 函数我们将布尔值类型设定为 i8
                    // 故 false_val 为 0i8
                    let false_val = state.builder.ins().iconst(types::I8, 0);

                    return Ok(state.builder.ins().icmp(IntCC::Equal, val, false_val));
                }

                todo!("todo op {op}")
            }

            TypedExpression::Cast { val, ty, .. } => {
                let val_expr = state.get_expr_cloned(*val);
                let val = Self::compile_expr(state, &val_expr)?;
                compile_cast(state, val, val_expr.get_type(), *ty)
            }

            TypedExpression::GenericInstance {
                left,
                ty: func_ty_id,
                ..
            } => {
                let base_name = match state.get_expr_ref(*left) {
                    TypedExpression::Ident(id, ..) => id.value.to_string(),
                    _ => return Err(format!("turbofish left side must be an identifier")),
                };

                let func_ty = state.tcx_ref().get(*func_ty_id).clone();
                let (params_type, func_ret_type) = match &func_ty {
                    Ty::Function {
                        params_type,
                        ret_type,
                        ..
                    } => (params_type.clone(), *ret_type),
                    _ => unreachable!(),
                };

                let subst = state.subst.clone();
                let mut arg_tys: Vec<Ty> = Vec::with_capacity(params_type.len());
                for id in &params_type {
                    arg_tys.push(state.resolve_concrete_ty(*id, &subst));
                }

                let mangled_name = mangle_generic(&base_name, &arg_tys);

                let func_id = if let Some(&id) = state.function_map.get(&mangled_name) {
                    id
                } else {
                    let info = state.generic_map.get(&base_name).cloned().ok_or_else(|| {
                        format!("generic function `{base_name}` not in generic map")
                    })?;

                    let GenericInfo::Function {
                        all_params,
                        ret_ty,
                        block,
                        ..
                    } = info
                    else {
                        return Err(format!("`{base_name}` is not a generic function"));
                    };

                    let mut generic_param_to_real_types = IndexMap::new();

                    let temp_func_ty_id = state.tcx().alloc(Ty::Function {
                        generics: vec![],
                        params_type: all_params.iter().map(|(_, id)| *id).collect(),
                        ret_type: ret_ty,
                        is_variadic: false,
                    });

                    Compiler::substitute(
                        state.tcx_ref(),
                        state.tcx_ref().get(temp_func_ty_id),
                        *func_ty_id,
                        &mut generic_param_to_real_types,
                    );

                    let signature = make_signature(
                        &arg_tys,
                        &state.resolve_concrete_ty(ret_ty, &generic_param_to_real_types),
                    );

                    let func_id = state
                        .module
                        .declare_function(&mangled_name, Linkage::Export, &signature)
                        .map_err(|e| e.to_string())?;
                    state.function_map.insert(mangled_name.clone(), func_id);

                    compile_function(
                        state,
                        signature,
                        &all_params
                            .iter()
                            .map(|(n, id)| (n.clone(), *id))
                            .collect::<Vec<_>>()
                            .as_slice(), // 这里可能需要根据 Subst 转换后的 ID
                        func_ret_type,
                        &block,
                        &mangled_name,
                        &generic_param_to_real_types,
                    )?;

                    func_id
                };

                let func_ref = state
                    .module
                    .declare_func_in_func(func_id, &mut state.builder.func);
                Ok(state
                    .builder
                    .ins()
                    .func_addr(platform_width_to_int_type(), func_ref))
            }

            _ => todo!("impl function 'compile_expr'"),
        }
    }
}
