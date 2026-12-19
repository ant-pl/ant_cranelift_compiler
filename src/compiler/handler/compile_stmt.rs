use ant_ty::Ty;
use ant_typed_ast::{GetType, typed_expr::TypedExpression, typed_stmt::TypedStatement};
use cranelift::prelude::{AbiParam, InstBuilder, Signature, Value};
use cranelift_frontend::Variable;
use cranelift_module::{Linkage, Module};

use crate::{
    compiler::{
        CompileResult, Compiler, FunctionState, compile_state_impl::PushGetGeneric,
        constants::CALL_CONV, convert_type::convert_type_to_cranelift_type, generic::GenericInfo,
        imm::platform_width_to_int_type,
    },
    traits::NeedGc,
};

impl Compiler<'_> {
    pub fn compile_stmt(state: &mut FunctionState, stmt: &TypedStatement) -> CompileResult<Value> {
        match stmt {
            TypedStatement::ExpressionStatement(_, expr, _) => {
                let expr = state.get_expr_ref(*expr).clone();
                Self::compile_expr(state, &expr)
            }

            TypedStatement::Let {
                name,
                value,
                var_ty,
                ..
            } => {
                let value = state.get_expr_ref(*value).clone();

                let val = Self::compile_expr(state, &value)?;

                // `var_ty` 才是变量的声明类型；`ty` 是整个 let 语句的类型（unit）。
                let obj_ty = state.resolve_concrete_ty(*var_ty, state.subst);

                // ARC: retain 新值
                state.retain_if_needed(val, &obj_ty);

                let symbol = state.table.borrow_mut().define(&name.value);

                let actual_ty = state.builder.func.dfg.value_type(val);
                // 当 `var_ty` 是无法实例化的泛型（例如 turbofish 返回原始 `T`）时，
                // 回退到初值表达式的实际类型，否则 convert 会 panic。
                let cranelift_ty = if matches!(obj_ty, Ty::Generic(..)) {
                    actual_ty
                } else {
                    convert_type_to_cranelift_type(&obj_ty)
                };
                if cranelift_ty != actual_ty {
                    return Err(format!(
                        "variable '{}' expects {cranelift_ty}, but initializer has {actual_ty}",
                        symbol.name
                    ));
                }
                let var = Variable::from_u32(symbol.var_index as u32);
                state
                    .builder
                    .try_declare_var(var, cranelift_ty)
                    .map_err(|it| format!("failed to declare variable '{}': {it}", symbol.name))?;
                state.builder.def_var(var, val);

                // unit
                Ok(state
                    .builder
                    .ins()
                    .iconst(convert_type_to_cranelift_type(&Ty::Unit), 0))
            }

            TypedStatement::Block {
                statements: it, ty, ..
            } => {
                let ty = state.resolve_concrete_ty(*ty, state.subst);

                let mut ret_val = state
                    .builder
                    .ins()
                    .iconst(convert_type_to_cranelift_type(&ty), 0);

                for stmt in it {
                    let stmt = state.get_stmt_ref(*stmt).clone();

                    ret_val = Self::compile_stmt(state, &stmt)?;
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

            TypedStatement::While {
                condition, block, ..
            } => {
                let condition = state.get_expr_ref(*condition).clone();
                let block = state.get_stmt_ref(*block).clone();

                let head = state.builder.create_block(); // while 头
                let body = state.builder.create_block(); // 循环体
                let exit = state.builder.create_block(); // 退出

                state.builder.ins().jump(head, &[]);

                state.builder.switch_to_block(head);
                let condition_val = Self::compile_expr(state, &condition)?;
                state
                    .builder
                    .ins()
                    .brif(condition_val, body, &[], exit, &[]);

                state.builder.switch_to_block(body);
                let _body_val = Self::compile_stmt(state, &block)?;
                state.builder.ins().jump(head, &[]);

                state.builder.seal_block(body);
                state.builder.seal_block(head);

                state.builder.switch_to_block(exit);
                state.builder.seal_block(exit);

                // unit
                Ok(state
                    .builder
                    .ins()
                    .iconst(convert_type_to_cranelift_type(&Ty::Unit), 0))
            }

            TypedStatement::Struct {
                ty, generics, name, ..
            } => {
                let name = &name.value;

                // 从 Type 中提取字段定义
                let Ty::Struct { fields, .. } = state.tcx_ref().get(*ty) else {
                    return Err(format!("not a struct"));
                };

                // 检查是否为泛型
                if generics.is_empty() {
                    let layout = Self::compile_struct_layout(
                        state,
                        name,
                        &fields
                            .iter()
                            .map(|(name, val_ty)| {
                                (name.clone(), state.tcx_ref().get(*val_ty).clone())
                            })
                            .collect::<Vec<_>>(),
                    )?;

                    state.table.borrow_mut().define_struct_type(name, layout);
                } else {
                    let generic_params = generics
                        .iter()
                        .map(|it| {
                            let it = state.get_expr_ref(*it);

                            let TypedExpression::Ident(it, ..) = it else {
                                todo!("todo generic expression")
                            };

                            it.value.clone()
                        })
                        .collect();

                    state.push_generic(
                        name.to_string(),
                        GenericInfo::Struct {
                            generic_params,
                            fields: fields.clone(),
                        },
                    );
                }

                // unit
                Ok(state
                    .builder
                    .ins()
                    .iconst(convert_type_to_cranelift_type(&Ty::Unit), 0))
            }

            TypedStatement::Extern {
                abi,
                extern_func_name,
                alias,
                ty,
                ..
            } => {
                // 检查 abi (目前只支持c)
                if abi.value.as_ref() != "C" {
                    return Err(format!("unsupported abi: {}", abi.value));
                }

                let Ty::Function {
                    params_type,
                    ret_type,
                    ..
                } = state.tcx_ref().get(*ty).clone()
                else {
                    return Err(format!("not a function: {ty}"));
                };

                let mut cranelift_params = params_type
                    .iter()
                    .map(|it| {
                        AbiParam::new(convert_type_to_cranelift_type(
                            &state.resolve_concrete_ty(*it, state.subst),
                        ))
                    })
                    .collect::<Vec<_>>();

                // 构造签名
                let mut extern_func_sig = Signature::new(CALL_CONV);

                extern_func_sig.params.append(&mut cranelift_params);

                let ret_type = state.resolve_concrete_ty(ret_type, state.subst);

                if ret_type != Ty::Unit {
                    extern_func_sig
                        .returns
                        .push(AbiParam::new(convert_type_to_cranelift_type(&ret_type)));
                }

                let extern_func_id = state
                    .module
                    .declare_function(&extern_func_name.value, Linkage::Import, &extern_func_sig)
                    .map_err(|e| format!("declare {extern_func_name} failed: {}", e))?;

                // 放进 function_map，方便后面 call
                state
                    .function_map
                    .insert(alias.value.to_string(), extern_func_id);

                // 登记进符号表后，立刻 declare
                let func_symbol = state.table.borrow_mut().define_func(&alias.value);
                state.builder.declare_var(
                    Variable::from_u32(func_symbol.var_index as u32),
                    platform_width_to_int_type(), // 函数指针类型
                );

                let func_ref = state
                    .module
                    .declare_func_in_func(extern_func_id, &mut state.builder.func);

                let func_addr_val = state
                    .builder
                    .ins()
                    .func_addr(platform_width_to_int_type(), func_ref);

                state.builder.def_var(
                    Variable::from_u32(func_symbol.var_index as u32),
                    func_addr_val,
                );

                // unit
                Ok(state
                    .builder
                    .ins()
                    .iconst(convert_type_to_cranelift_type(&Ty::Unit), 0))
            }

            TypedStatement::Return { expr, .. } => {
                if let Some(expr) = expr {
                    let expr = state.get_expr_ref(*expr).clone();

                    let val = Self::compile_expr(state, &expr)?;

                    let obj_ty = state.tcx().get(expr.get_type()).clone();

                    state.retain_if_needed(val, &obj_ty);
                }

                let symbols = state.table.borrow().map.clone();

                for (_, sym) in symbols {
                    if sym.is_val && sym.symbol_ty.need_gc() {
                        let var = Variable::from_u32(sym.var_index as u32);
                        let val = state.builder.use_var(var);
                        state.emit_release(val);
                    }
                }

                let val = state
                    .builder
                    .ins()
                    .iconst(convert_type_to_cranelift_type(&Ty::Unit), 0);

                state.builder.ins().return_(&[val]);

                state.terminated = true;

                // 这个值永远不会被使用
                Ok(val)
            }

            TypedStatement::Impl {
                impl_,
                for_,
                block,
                generics,
                ..
            } => {
                if state.table.borrow_mut().get(&impl_.value).is_none()
                    && state.generic_map.get(impl_.value.as_ref()).is_none()
                {
                    return Err(format!("cannot find type '{impl_}' in this scope"));
                }

                if let Some(for_) = for_
                    && state.table.borrow_mut().get(&for_.value).is_none()
                    && state.generic_map.get(for_.value.as_ref()).is_none()
                {
                    return Err(format!("cannot find type '{for_}' in this scope"));
                }

                let type_name = impl_.value.clone();

                let block = state.get_stmt_ref(*block).clone();

                let TypedStatement::Block { statements, .. } = block else {
                    unreachable!();
                };

                for stmt in statements {
                    let stmt = state.get_stmt_ref(stmt).clone();

                    let TypedStatement::ExpressionStatement(_, expr, _) = stmt else {
                        continue;
                    };

                    let expr = state.get_expr_ref(expr);

                    let TypedExpression::Function {
                        name: Some(fn_name),
                        token,
                        params,
                        generics_params,
                        block,
                        ret_ty,
                        ty,
                    } = expr.clone()
                    else {
                        continue;
                    };

                    // mangling
                    let mut new_name_token = fn_name.clone();
                    new_name_token.value = format!("{}__{}", type_name, &fn_name.value).into();

                    let mut combined_generics = generics.clone();
                    combined_generics.extend(generics_params);

                    Self::compile_expr(
                        state,
                        &TypedExpression::Function {
                            token,
                            name: Some(new_name_token),
                            params,
                            generics_params: combined_generics,
                            block,
                            ret_ty,
                            ty,
                        },
                    )?;
                }

                // unit
                Ok(state
                    .builder
                    .ins()
                    .iconst(convert_type_to_cranelift_type(&Ty::Unit), 0))
            }

            _ => todo!("impl function 'compile_stmt'"),
        }
    }
}
