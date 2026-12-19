use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::{Arc, atomic::AtomicUsize},
};

use ant_crate_def::{Crate, definition::Def};
use ant_id::DefId;
use ant_ty::{FloatTy, IntTy, Ty, TyId};
use ant_typed_ast::{
    typed_expr::TypedExpression, typed_node::TypedNode, typed_stmt::TypedStatement,
};
use ant_typed_module::{display_ty, module::TypedModule, ty_context::TypeContext};
use cranelift::prelude::{AbiParam, InstBuilder, Signature, types};
use cranelift_codegen::{
    ir::{Function, UserFuncName},
    isa::TargetIsa,
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_module::{Linkage, Module, default_libcall_names};
use cranelift_object::{ObjectBuilder, ObjectModule};
use indexmap::IndexMap;

use crate::{
    args::read_arg,
    compiler::{
        CompileResult, CompileState, Compiler, FunctionState, GlobalState,
        compile_state_impl::PushGetGeneric,
        constants::CALL_CONV,
        convert_type::convert_type_to_cranelift_type,
        function::make_signature,
        generic::{GenericInfo, mangle_generic, mangle_method, mangle_module_symbol},
        reachability::collect_reachable_defs,
        imm::platform_width_to_int_type,
        table::{StructLayout, SymbolTable, SymbolTy},
    },
    traits::{LiteralExprToConst, NeedGc, ToLeBytes},
};

pub static STR_COUNTER: AtomicUsize = AtomicUsize::new(1);

impl<'a> Compiler<'a> {
    pub fn new(
        target_isa: Arc<dyn TargetIsa>,
        file: Arc<str>,
        table: Rc<RefCell<SymbolTable>>,
        krate: Crate<'a>,
        typed_module: TypedModule<'a>,
    ) -> Compiler<'a> {
        // 创建 ObjectModule
        let builder =
            ObjectBuilder::new(target_isa.clone(), file.as_bytes(), default_libcall_names())
                .expect("Failed to create ObjectBuilder");

        let mut module = ObjectModule::new(builder);

        let ptr_ty = platform_width_to_int_type();

        // void* __obj_alloc(size_t)
        let mut alloc_sig = Signature::new(CALL_CONV);
        alloc_sig.params.push(AbiParam::new(ptr_ty));
        alloc_sig.returns.push(AbiParam::new(ptr_ty));

        let arc_alloc = module
            .declare_function("__obj_alloc", Linkage::Import, &alloc_sig)
            .map_err(|e| e.to_string())
            .expect("cannot declare function '__obj_alloc'");

        // void __obj_retain(void*)
        let mut retain_sig = Signature::new(CALL_CONV);
        retain_sig.params.push(AbiParam::new(ptr_ty));

        let arc_retain = module
            .declare_function("__obj_retain", Linkage::Import, &retain_sig)
            .map_err(|e| e.to_string())
            .expect("cannot declare function '__obj_retain'");

        // void __obj_release(void*)
        let mut release_sig = Signature::new(CALL_CONV);
        release_sig.params.push(AbiParam::new(ptr_ty));

        let arc_release = module
            .declare_function("__obj_release", Linkage::Import, &release_sig)
            .map_err(|e| e.to_string())
            .expect("cannot declare function '__obj_release'");

        Self {
            module,
            context: cranelift_codegen::Context::new(),
            function_map: HashMap::new(),
            data_map: HashMap::new(),
            generic_map: HashMap::new(),
            def_functions: HashMap::new(),
            def_datas: HashMap::new(),
            compiled_generic_map: IndexMap::new(),
            ptr_type: target_isa.pointer_type(),
            target_isa,

            table,
            typed_module,
            krate,

            arc_alloc,
            arc_release,
            arc_retain,
        }
    }

    /// 编译时把类型里的泛型参数按 mapping 替换为具体类型。
    /// mapping: 泛型参数名 -> 具体类型 TyId。返回替换后的 Ty（不写 tcx）。
    /// 目前只处理"顶层即泛型参数"的情况（泛型 struct 的字段多为 T 或具体类型）；
    /// 嵌套泛型（如 *T、Outer<T>）会在后续 layout 解析时按需递归处理。
    fn substitute_ty(
        tcx: &TypeContext,
        ty: &Ty,
        mapping: &IndexMap<Arc<str>, TyId>,
    ) -> Ty {
        match ty {
            Ty::Generic(name, _) => {
                if let Some(&real) = mapping.get(name) {
                    tcx.get(real).clone()
                } else {
                    ty.clone()
                }
            }
            _ => ty.clone(),
        }
    }

    /// 确保泛型 struct 实例化布局已注册到符号表。若缺失，根据 generic_map 中的
    /// GenericInfo::Struct 用具体类型实参生成布局并注册，返回布局。
    fn ensure_generic_struct_layout<'aa, 'b>(
        state: &impl CompileState<'aa, 'b>,
        name: &Arc<str>,
        args: &[TyId],
    ) -> Result<StructLayout, String> {
        let mangled_name: Arc<str> = mangle_generic(
            name,
            &args
                .iter()
                .map(|id| state.get_typed_module_ref().tcx_ref().get(*id).clone())
                .collect::<Vec<_>>(),
        )
        .into();

        // 已实例化过则直接返回
        {
            let table = state.get_table();
            let mut table = table.borrow_mut();
            if let Some(SymbolTy::Struct(layout)) = table.get(&mangled_name).map(|s| s.symbol_ty) {
                return Ok(layout);
            }
        }

        let Some(GenericInfo::Struct { generic_params, fields }) = state.get_generic_info(name)
        else {
            return Err(format!("undefine generic struct: {name}"));
        };

        // 泛型参数名 -> 实参 TyId
        let mut mapping: IndexMap<Arc<str>, TyId> = IndexMap::new();
        for (param, arg) in generic_params.iter().zip(args.iter()) {
            mapping.insert(param.clone(), *arg);
        }

        let tcx = state.get_typed_module_ref().tcx_ref();

        // 替换 field 类型里的泛型参数，得到具体 Ty 列表
        let concrete_fields = fields
            .iter()
            .map(|(fname, ftyid)| {
                let fty = tcx.get(*ftyid).clone();
                let resolved = Self::substitute_ty(&tcx, &fty, &mapping);
                (fname.clone(), resolved)
            })
            .collect::<Vec<_>>();

        let layout = Self::compile_struct_layout(state, &mangled_name, &concrete_fields)?;

        let table = state.get_table();
        table.borrow_mut().define_struct_type(&mangled_name, layout.clone());

        Ok(layout)
    }

    /// 在编译阶段计算 struct 布局（目标平台相关）
    pub fn compile_struct_layout<'aa, 'b>(
        state: &impl CompileState<'aa, 'b>,
        name: &Arc<str>,
        fields: &[(Arc<str>, Ty)],
    ) -> Result<StructLayout, String> {
        let pointer_width = state.get_target_isa().pointer_bytes() as u32;

        let mut new_fields: Vec<(Arc<str>, Ty)> = Vec::with_capacity(fields.len() + 1);

        // 判断是否需要插入 __ref_count__ 字段
        if fields.is_empty() || fields[0].0.as_ref() != "__ref_count__" {
            new_fields.push((Arc::from("__ref_count__"), Ty::IntTy(IntTy::USize)));
        }

        new_fields.extend_from_slice(&fields);

        let mut offsets = Vec::with_capacity(new_fields.len());
        let mut current_offset = 0u32;
        let mut max_align = 1u32;

        for (_, ty) in &new_fields {
            let field_align = Self::get_type_align(state, ty, pointer_width)?;
            let field_size = Self::get_type_size(state, ty, pointer_width)?;

            // 对齐当前偏移
            if current_offset % field_align != 0 {
                current_offset += field_align - (current_offset % field_align);
            }

            offsets.push(current_offset);
            current_offset += field_size;
            max_align = max_align.max(field_align);
        }

        // 对齐总大小
        let size = if current_offset % max_align != 0 {
            current_offset + max_align - (current_offset % max_align)
        } else {
            current_offset
        };

        Ok(StructLayout {
            name: name.clone(),
            fields: new_fields,
            offsets,
            size,
            align: max_align,
        })
    }

    pub fn get_type_size<'aa, 'b>(
        state: &impl CompileState<'aa, 'b>,
        ty: &Ty,
        pointer_width: u32,
    ) -> Result<u32, String> {
        match ty {
            Ty::IntTy(it) => Ok(it.get_bytes_size() as u32),
            Ty::FloatTy(it) => Ok(match it {
                FloatTy::F32 => 4,
                FloatTy::F64 => 8,
            }),
            Ty::Bool => Ok(1),
            Ty::Str => Ok(pointer_width / 8),
            Ty::Function { .. } => Ok(pointer_width / 8),
            Ty::Ptr(_) => Ok(pointer_width / 8),
            Ty::Struct { name, .. } => {
                let SymbolTy::Struct(layout) =
                    state.get_table().borrow_mut().get(name).map_or_else(
                        || Err(format!("undefine struct: {name}")),
                        |it| Ok(it.symbol_ty),
                    )?
                else {
                    Err(format!("not a struct: {name}"))?
                };

                Ok(layout.size)
            }

            Ty::AppliedGeneric(name, args) => {
                let layout = Self::ensure_generic_struct_layout(state, name, args)?;
                Ok(layout.size)
            }

            _ => todo!(
                "todo ty {}",
                display_ty(ty, state.get_typed_module_ref().tcx_ref())
            ),
        }
    }

    fn get_type_align<'aa, 'b>(
        state: &impl CompileState<'aa, 'b>,
        ty: &Ty,
        pointer_width: u32,
    ) -> Result<u32, String> {
        match ty {
            Ty::IntTy(it) => Ok(it.get_bytes_size() as u32),
            Ty::Bool => Ok(1),
            Ty::Ptr(_) => Ok(pointer_width),
            Ty::Str => Ok(pointer_width),
            Ty::Function { .. } => Ok(pointer_width),
            Ty::Struct { name, .. } => {
                let SymbolTy::Struct(layout) =
                    state.get_table().borrow_mut().get(name).map_or_else(
                        || Err(format!("undefine struct: {name}")),
                        |it| Ok(it.symbol_ty),
                    )?
                else {
                    Err(format!("not a struct: {name}"))?
                };

                Ok(layout.align)
            }
            Ty::AppliedGeneric(name, args) => {
                let layout = Self::ensure_generic_struct_layout(state, name, args)?;
                Ok(layout.align)
            }
            _ => todo!("impl ty: {ty}"),
        }
    }

    pub fn is_top_level_stmt_with_typed_module(
        typed_module: &TypedModule<'_>,
        stmt: &TypedStatement,
    ) -> bool {
        if matches!(
            stmt,
            TypedStatement::Const { .. }
                | TypedStatement::Struct { .. }
                | TypedStatement::Extern { .. }
                | TypedStatement::Use { .. }
                | TypedStatement::Impl { .. }
        ) {
            return true;
        } else if let TypedStatement::ExpressionStatement(_, id, _) = stmt {
            return matches!(
                typed_module.get_expr(*id).unwrap(),
                TypedExpression::Function { .. }
            );
        }

        false
    }

    pub fn is_top_level_stmt(state: &GlobalState, stmt: &TypedStatement) -> bool {
        Self::is_top_level_stmt_with_typed_module(state.typed_module, stmt)
    }

    pub fn compile_top_level_stmt(
        state: &mut GlobalState,
        stmt: &TypedStatement,
        module_path: &[Arc<str>],
    ) -> Result<(), String> {
        match stmt {
            TypedStatement::Const { name, value, .. } => {
                let value = state.get_expr_ref(*value);

                let const_val = value.to_const(state).map_or_else(
                    || Err(format!("the expression is not a constant")),
                    |it| Ok(it),
                )?;

                let data_id = state
                    .module
                    .declare_data(&name.value, Linkage::Export, false, false) // Declare as Local
                    .unwrap();

                let mut data_desc = cranelift_module::DataDescription::new();
                data_desc.init = cranelift_module::Init::Bytes {
                    contents: const_val.to_le_bytes().into_boxed_slice(),
                };

                state.data_map.insert(name.value.to_string(), data_id);

                state.module.define_data(data_id, &data_desc).unwrap();

                Ok(())
            }

            TypedStatement::ExpressionStatement(_, id, _) => {
                if let TypedExpression::Function {
                    name,
                    params,
                    block: block_ast,
                    generics_params: generics,
                    ty: tyid,
                    ..
                } = state.get_expr_ref(*id).clone()
                {
                    let Ty::Function {
                        params_type,
                        ret_type,
                        ..
                    } = state.tcx_ref().get(tyid)
                    else {
                        unreachable!()
                    };

                    if let Some(name) = name.as_ref() {
                        let name = &name.value;
                        let symbol_name = mangle_module_symbol(module_path, name);

                        // 1. 检查是否为泛型
                        if !generics.is_empty() {
                            let Ty::Function { params_type, .. } =
                                state.tcx_ref().get(tyid).clone()
                            else {
                                unreachable!()
                            };

                            let param_names = params.iter().map(|it| {
                                let it = state.get_expr_ref(*it);

                                let TypedExpression::TypeHint(it, _, _) = it else {
                                    unreachable!()
                                };
                                it.value.clone()
                            });

                            let all_params = param_names
                                .zip(params_type)
                                .map(|(name, id)| (name.clone(), id))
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
                                    block: Box::new(state.get_expr_cloned(block_ast)),
                                    ret_ty: *ret_type,
                                },
                            );

                            return Ok(());
                        }

                        let signature = make_signature(
                            &params_type
                                .iter()
                                .map(|it| state.tcx_ref().get(*it).clone())
                                .collect::<Vec<_>>(),
                            state.tcx_ref().get(*ret_type),
                        );

                        // 以函数声明的返回类型为基准决定返回语句（详见编译函数体后的注释）。
                        let declared_ret_ty = state.tcx_ref().get(*ret_type).clone();

                        let mut ctx = state.module.make_context();
                        ctx.func.signature = signature.clone();

                        // 2. 首先声明函数
                        let func_id =
                            match state
                                .module
                                .declare_function(&symbol_name, Linkage::Export, &signature)
                            {
                                Ok(it) => it,
                                Err(it) => Err(it.to_string())?,
                            };

                        // 3. 立即将函数ID注册到function_map中（按源码名，调用点用 DefId 精确定位）
                        state.function_map.insert(name.to_string(), func_id);

                        // 4. 定义外部作用域的符号
                        let _func_symbol = state.table.borrow_mut().define_func(&name);

                        // 5. 创建新的编译上下文
                        let mut func_builder_ctx = FunctionBuilderContext::new();
                        let mut func_builder =
                            FunctionBuilder::new(&mut ctx.func, &mut func_builder_ctx);

                        let entry_block = func_builder.create_block();
                        func_builder.append_block_params_for_function_params(entry_block);
                        func_builder.switch_to_block(entry_block);
                        func_builder.seal_block(entry_block);

                        // 6. 创建函数内部的符号表
                        let func_symbol_table =
                            Rc::new(RefCell::new(SymbolTable::from_outer(state.table.clone())));

                        // 7. 在函数内部符号表中也定义这个函数
                        let inner_func_symbol = func_symbol_table.borrow_mut().define_func(&name);
                        func_builder.declare_var(
                            Variable::from_u32(inner_func_symbol.var_index as u32),
                            platform_width_to_int_type(),
                        );

                        // 8. 在函数内部重新创建FuncRef和对应的Value
                        let inner_func_ref = state
                            .module
                            .declare_func_in_func(func_id, &mut func_builder.func);
                        let inner_ref_val = func_builder
                            .ins()
                            .func_addr(platform_width_to_int_type(), inner_func_ref);
                        func_builder.def_var(
                            Variable::from_u32(inner_func_symbol.var_index as u32),
                            inner_ref_val, // 使用内部创建的Value
                        );

                        // 9. 声明参数变量
                        for (i, param) in params.iter().enumerate() {
                            let param = state.get_expr_ref(*param);

                            if let TypedExpression::TypeHint(param_name, _, ty) = param {
                                let symbol =
                                    func_symbol_table.borrow_mut().define(&param_name.value);
                                let cranelift_ty =
                                    convert_type_to_cranelift_type(state.tcx_ref().get(*ty));

                                func_builder.declare_var(
                                    Variable::from_u32(symbol.var_index as u32),
                                    cranelift_ty,
                                );

                                let param_value = func_builder.block_params(entry_block)[i];
                                func_builder.def_var(
                                    Variable::from_u32(symbol.var_index as u32),
                                    param_value,
                                );
                            }
                        }

                        let block = state.get_expr_ref(block_ast).clone();

                        // 10. 编译函数体
                        let mut func_state = FunctionState {
                            builder: func_builder,
                            module: state.module,
                            table: func_symbol_table,
                            typed_module: state.typed_module,
                            krate: state.krate,
                            function_map: state.function_map,
                            data_map: state.data_map,
                            generic_map: state.generic_map,
                            compiled_generic_map: state.compiled_generic_map,
                            def_datas: state.def_datas,
                            def_functions: state.def_functions,
                            subst: &IndexMap::new(),

                            target_isa: state.target_isa.clone(),

                            arc_alloc: state.arc_alloc,
                            arc_release: state.arc_release,
                            arc_retain: state.arc_retain,

                            terminated: false,
                            ptr_type: state.ptr_type,
                        };

                        let result = Self::compile_expr(&mut func_state, &block)?;

                        if !func_state.terminated {
                            let symbols = state.table.borrow().map.clone();

                            for (_, sym) in symbols {
                                if sym.is_val && sym.symbol_ty.need_gc() {
                                    let var = Variable::from_u32(sym.var_index as u32);
                                    let val = func_state.builder.use_var(var);
                                    func_state.emit_release(val);
                                }
                            }

                            // 以函数声明的返回类型为基准决定返回语句，而不是以函数体最后一条
                            // 语句的推断类型为准。函数体可能以 `let`/赋值（unit）或其它类型结尾，
                            // 直接返回会与签名不匹配。当实体的 Cranelift 类型与声明返回类型不一致时，
                            // 回退为声明返回类型的零值，保证返回值与签名一致。
                            if declared_ret_ty != Ty::Unit {
                                let actual_ty = func_state.builder.func.dfg.value_type(result);
                                let expected_ty =
                                    convert_type_to_cranelift_type(&declared_ret_ty);
                                let ret_val = if actual_ty == expected_ty {
                                    result
                                } else {
                                    func_state
                                        .builder
                                        .ins()
                                        .iconst(convert_type_to_cranelift_type(&declared_ret_ty), 0)
                                };
                                func_state.builder.ins().return_(&[ret_val]);
                            } else {
                                func_state.builder.ins().return_(&[]);
                            }
                        }

                        #[cfg(feature = "debug")]
                        {
                            let func_ref = &func_state.builder.func;
                            println!("=== before finalize:\n{}", {
                                let mut s = String::new();
                                cranelift::codegen::write_function(&mut s, func_ref).unwrap();
                                s
                            });
                        }

                        func_state.builder.finalize();

                        match cranelift_codegen::verify_function(&ctx.func, &*state.target_isa) {
                            Ok(_) => {}
                            Err(errors) => {
                                let mut msg = String::new();
                                for e in errors.0.iter() {
                                    use std::fmt::Write;
                                    writeln!(msg, "verifier: {}", e).unwrap();
                                }
                                return Err(format!("verifier errors:\n{}", msg));
                            }
                        }

                        state
                            .module
                            .define_function(func_id, &mut ctx)
                            .map_or_else(|err| Err(err.to_string()), |_| Ok(()))?;
                        state.module.clear_context(&mut ctx);

                        return Ok(());
                    }

                    todo!()
                } else {
                    todo!()
                };
            }

            TypedStatement::Struct {
                ty, name, generics, ..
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

                Ok(())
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
                } = state.tcx_ref().get(*ty)
                else {
                    return Err(format!("not a function: {ty}"));
                };

                let mut cranelift_params = params_type
                    .iter()
                    .map(|it| {
                        AbiParam::new(convert_type_to_cranelift_type(state.tcx_ref().get(*it)))
                    })
                    .collect::<Vec<_>>();

                // 构造签名
                let mut extern_func_sig = Signature::new(CALL_CONV);

                extern_func_sig.params.append(&mut cranelift_params);

                let ret_type = state.tcx_ref().get(*ret_type);

                if *ret_type != Ty::Unit {
                    extern_func_sig
                        .returns
                        .push(AbiParam::new(convert_type_to_cranelift_type(ret_type)));
                }
                let extern_func_id = state
                    .module
                    .declare_function(&extern_func_name.value, Linkage::Import, &extern_func_sig)
                    .map_err(|e| format!("declare {extern_func_name} failed: {}", e))?;

                // 放进 function_map，方便后面 call
                state
                    .function_map
                    .insert(alias.value.to_string(), extern_func_id);

                state.table.borrow_mut().define_func(&alias.value);

                Ok(())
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

                    let stmt = TypedStatement::ExpressionStatement(
                        token.clone(),
                        state.typed_module.alloc_expr(TypedExpression::Function {
                            token,
                            name: Some(new_name_token),
                            params,
                            generics_params: combined_generics,
                            block,
                            ret_ty,
                            ty,
                        }),
                        ty,
                    );

                    Self::compile_top_level_stmt(state, &stmt, module_path)?;
                }

                Ok(())
            }

            TypedStatement::Use { .. } => Ok(()),

            _ => todo!("impl function 'compile_stmt'"),
        }
    }

    /// `reachable` 为 `None` 时声明所有定义（脚本模式）；为 `Some` 时只声明可达的函数和常量。
    pub fn collect_declare<'aa, 'b>(
        state: &mut impl CompileState<'aa, 'b>,
        reachable: Option<&HashSet<DefId>>,
    ) -> CompileResult<()> {
        let defs = state
            .get_krate_ref()
            .definitions
            .clone()
            .into_iter()
            .enumerate();

        for (id_idx, def) in defs {
            let def_id = DefId(id_idx);
            let is_reachable = reachable.is_none_or(|set| set.contains(&def_id));

            match def {
                Def::Function(data) if is_reachable => {
                    // 注意：extern "C" 函数声明（body == None）在下方
                    // generics.is_empty() 分支里以原始符号名作为 Linkage::Import
                    // 声明，供链接到 libc 等原生库，不参与按模块的符号 mangling。

                    let ty = state
                        .get_typed_module_ref()
                        .tcx_ref()
                        .get(data.ty.get())
                        .clone();
                    let Ty::Function {
                        generics,
                        params_type,
                        ret_type,
                        ..
                    } = ty
                    else {
                        return Err(format!(
                            "{} is not a function: {}",
                            data.name,
                            display_ty(&ty, state.get_typed_module_ref().tcx_ref())
                        ));
                    };

                    if generics.is_empty() {
                        let params_type = params_type
                            .iter()
                            .map(|it| state.get_typed_module_ref().tcx_ref().get(*it).clone())
                            .collect::<Vec<_>>();

                        let sig = make_signature(
                            params_type.as_slice(),
                            state.get_typed_module_ref().tcx_ref().get(ret_type),
                        );

                        // extern C 函数（无函数体）以原始名称作为 Import 声明，供链接到 libc
                        // 等原生库，不参与按模块的符号 mangling。
                        if data.body.is_none() {
                            let func_id = state
                                .get_module()
                                .declare_function(&data.name, Linkage::Import, &sig)
                                .map_err(|it| it.to_string())?;
                            state.get_def_functions().insert(def_id, func_id);
                            // 让调用点按原始名称找到该 extern C 函数，并把它登记进符号表。
                            state
                                .get_function_map()
                                .insert(data.name.to_string(), func_id);
                            state.get_table().borrow_mut().define_func(&data.name);
                            continue;
                        }

                        let base_symbol = if data.name.as_ref() == "main" {
                            "main".to_string()
                        } else if let Some(parent) = data.parent
                            && let Def::Impl(impl_data) = state.get_krate_ref().get_def(parent)
                            && let Def::Struct(struct_data) =
                                state.get_krate_ref().get_def(impl_data.target_def)
                        {
                            mangle_method(&data.name, &struct_data.name)
                        } else {
                            data.name.to_string()
                        };

                        let module_path = state
                            .get_krate_ref()
                            .modules
                            .get(data.module_id.0)
                            .map(|node| node.path.clone())
                            .unwrap_or_default();
                        let symbol_name = mangle_module_symbol(&module_path, &base_symbol);

                        let func_id = state
                            .get_module()
                            .declare_function(&symbol_name, Linkage::Export, &sig)
                            .map_err(|it| it.to_string())?;

                        state.get_def_functions().insert(def_id, func_id);

                        continue;
                    }

                    let block = state
                        .get_typed_module_ref()
                        .get_expr(data.body.unwrap())
                        .unwrap()
                        .clone();

                    state.get_generic_map().insert(
                        data.name.to_string(),
                        GenericInfo::Function {
                            generic: generics,
                            all_params: data.params,
                            block: Box::new(block),
                            ret_ty: ret_type,
                        },
                    );
                }

                Def::Constant(data) if is_reachable => {
                    let data_id = state
                        .get_module()
                        .declare_data(&data.name, Linkage::Export, false, false)
                        .map_err(|it| it.to_string())?;
                    state.get_def_datas().insert(def_id, data_id);
                }

                Def::Struct(data) => {
                    if data.generics.is_empty() {
                        let layout = Self::compile_struct_layout(
                            state,
                            &data.name,
                            data.fields
                                .iter()
                                .map(|(name, ty)| {
                                    (
                                        name.clone(),
                                        state.get_typed_module_ref().tcx_ref().get(*ty).clone(),
                                    )
                                })
                                .collect::<Vec<_>>()
                                .as_slice(),
                        )?;

                        state
                            .get_table()
                            .borrow_mut()
                            .define_struct_type(&data.name, layout);
                        continue;
                    }

                    state.get_generic_map().insert(
                        data.name.to_string(),
                        GenericInfo::Struct {
                            generic_params: data.generics,
                            fields: data.fields.clone(),
                        },
                    );
                }

                // 结构体布局与泛型信息不产生代码，始终登记，供可达函数按需使用。
                Def::Constant(_) | Def::Function(_) => {}
                _ => {}
            }
        }

        Ok(())
    }

    pub fn compile_program(mut self, program: TypedNode) -> Result<Vec<u8>, String> {
        let statements = match program {
            TypedNode::Program { statements, .. } => statements,
        };

        let mut sig = Signature::new(CALL_CONV);
        sig.returns.push(AbiParam::new(types::I32));

        let is_script_mode = read_arg().map_or(false, |it| it.script_mode);
        if is_script_mode {
            let func_id = self
                .module
                .declare_function("main", Linkage::Export, &sig)
                .map_err(|e| format!("declare main failed: {}", e))?;

            self.context.func = Function::with_name_signature(UserFuncName::user(0, 0), sig);
            {
                let mut builder_ctx = FunctionBuilderContext::new();
                let mut builder = FunctionBuilder::new(&mut self.context.func, &mut builder_ctx);

                let entry = builder.create_block();
                builder.append_block_params_for_function_params(entry);
                builder.switch_to_block(entry);
                builder.seal_block(entry);

                let mut ret_val = builder.ins().iconst(types::I32, 0);

                let mut state = FunctionState {
                    builder,
                    target_isa: self.target_isa.clone(),
                    module: &mut self.module,
                    function_map: &mut self.function_map,
                    data_map: &mut self.data_map,
                    generic_map: &mut self.generic_map,
                    compiled_generic_map: &mut self.compiled_generic_map,
                    def_datas: &mut self.def_datas,
                    def_functions: &mut self.def_functions,
                    subst: &IndexMap::new(),

                    table: Rc::new(RefCell::new(SymbolTable::from_outer(self.table))),
                    typed_module: &mut self.typed_module,
                    krate: &mut self.krate,

                    arc_alloc: self.arc_alloc,
                    arc_retain: self.arc_retain,
                    arc_release: self.arc_release,

                    terminated: false,
                    ptr_type: self.ptr_type,
                };

                Self::collect_declare(&mut state, None)?;

                for stmt in statements {
                    let stmt = state.typed_module.get_stmt(stmt).unwrap().clone();

                    ret_val = Self::compile_stmt(&mut state, &stmt)?;

                    if state.terminated {
                        break;
                    }
                }

                if !state.terminated {
                    state.builder.ins().return_(&[ret_val]);
                }

                #[cfg(debug_assertions)]
                {
                    let func_ref = &state.builder.func;
                    println!("=== before finalize:\n{}", {
                        let mut s = String::new();
                        cranelift::codegen::write_function(&mut s, func_ref).unwrap();
                        s
                    });
                }

                state.builder.finalize();
            }

            self.module
                .define_function(func_id, &mut self.context)
                .map_err(|e| format!("define main failed: {}", e))?;
            self.context.clear();
        } else {
            let reachable = collect_reachable_defs(&self.krate, &self.typed_module);

            // 只声明一次：收集所有定义的可达符号，避免未使用的 std 函数进入产物。
            {
                let mut state = GlobalState {
                    target_isa: self.target_isa.clone(),
                    module: &mut self.module,
                    function_map: &mut self.function_map,
                    data_map: &mut self.data_map,
                    generic_map: &mut self.generic_map,
                    compiled_generic_map: &mut self.compiled_generic_map,
                    def_datas: &mut self.def_datas,
                    def_functions: &mut self.def_functions,
                    table: self.table.clone(),
                    krate: &mut self.krate,
                    typed_module: &mut self.typed_module,
                    arc_alloc: self.arc_alloc,
                    arc_retain: self.arc_retain,
                    arc_release: self.arc_release,
                    ptr_type: self.ptr_type,
                };
                Self::collect_declare(&mut state, Some(&reachable))?;
            }

            let mod_ids: Vec<usize> = (0..self.krate.modules.len()).collect();

            for mid in mod_ids {
                let module_node = &self.krate.modules[mid];

                // 确保这个模块已经被 TypeCheck 过了
                let Some(ant_crate_def::NodeOrTyped::Typed(TypedNode::Program {
                    statements, ..
                })) = module_node.ast.clone()
                else {
                    continue;
                };
                let module_path = module_node.path.clone();

                let mut state = GlobalState {
                    target_isa: self.target_isa.clone(),
                    module: &mut self.module, // 共享唯一的二进制生成器
                    function_map: &mut self.function_map,
                    data_map: &mut self.data_map,
                    generic_map: &mut self.generic_map,
                    compiled_generic_map: &mut self.compiled_generic_map,
                    def_datas: &mut self.def_datas,
                    def_functions: &mut self.def_functions,

                    table: self.table.clone(),
                    krate: &mut self.krate,
                    typed_module: &mut self.typed_module,

                    arc_alloc: self.arc_alloc,
                    arc_retain: self.arc_retain,
                    arc_release: self.arc_release,
                    ptr_type: self.ptr_type,
                };

                for (stmt_index, stmt_id) in statements.iter().enumerate() {
                    let stmt = state.typed_module.get_stmt(*stmt_id).unwrap().clone();

                    if !Self::is_top_level_stmt(&state, &stmt) {
                        continue;
                    }

                    // 顶层函数定义按 (module_id, ast_index) 与 Def 对应；只编译可达的定义。
                    if let TypedStatement::ExpressionStatement(_, expr, _) = &stmt
                        && matches!(
                            state.typed_module.get_expr(*expr),
                            Some(TypedExpression::Function { name: Some(_), .. })
                        )
                        && !state.krate.definitions.iter().enumerate().any(|(index, def)| {
                            matches!(def, Def::Function(data)
                                if data.module_id.0 == mid
                                    && data.ast_index.0 == stmt_index
                                    && reachable.contains(&DefId(index)))
                        })
                    {
                        continue;
                    }

                    // impl 块同理：块内方法全部不可达时跳过整个块。
                    if matches!(stmt, TypedStatement::Impl { .. })
                        && !state.krate.definitions.iter().any(|def| {
                            matches!(def, Def::Impl(data)
                                if data.module_id.0 == mid
                                    && data.ast_index.0 == stmt_index
                                    && data.methods.values().any(|method| reachable.contains(method)))
                        })
                    {
                        continue;
                    }

                    Self::compile_top_level_stmt(&mut state, &stmt, &module_path)?;
                }
            }

            match self.context.verify(self.target_isa.as_ref()) {
                Ok(_) => {}
                Err(errors) => {
                    let mut msg = String::new();
                    for e in errors.0.iter() {
                        use std::fmt::Write;
                        writeln!(msg, "verifier: {}", e).unwrap();
                    }
                    return Err(format!("verifier errors:\n{}", msg));
                }
            }
        }

        let obj = self.module.finish();
        Ok(obj.emit().unwrap().to_vec())
    }
}

impl<'a> Compiler<'a> {
    pub fn substitute(
        tcx: &TypeContext,
        param_ty: &Ty,
        arg_tyid: TyId,
        mapping: &mut indexmap::IndexMap<std::sync::Arc<str>, TyId>,
    ) {
        // 获取实参的真实类型
        let arg_ty = tcx.get(arg_tyid);

        match (param_ty, arg_ty) {
            (Ty::Generic(..), Ty::Generic(..)) if param_ty == arg_ty => {
                // 给给(Generic, Generic)列车, 不许发车!
            }

            (Ty::Generic(name, _), _) => {
                mapping.insert(name.clone(), arg_tyid);
            }

            (Ty::Ptr(p_inner), Ty::Ptr(a_inner)) => {
                Self::substitute(tcx, tcx.get(*p_inner), *a_inner, mapping);
            }

            (
                Ty::AppliedGeneric(param_name, param_args),
                Ty::AppliedGeneric(applied_name, applied_args),
            ) => {
                if param_name == applied_name {
                    for (param, arg) in param_args.iter().zip(applied_args.iter()) {
                        Self::substitute(tcx, tcx.get(*param), *arg, mapping);
                    }
                }
            }

            (
                Ty::Function {
                    params_type: p_params,
                    ret_type: p_ret,
                    ..
                },
                Ty::Function {
                    params_type: a_params,
                    ret_type: a_ret,
                    ..
                },
            ) => {
                // 泛型函数类型：分别对参数与返回类型做替换，
                // 否则 turbofish 路径无法从 T 推导出实参类型。
                for (p, a) in p_params.iter().zip(a_params.iter()) {
                    Self::substitute(tcx, tcx.get(*p), *a, mapping);
                }
                Self::substitute(tcx, tcx.get(*p_ret), *a_ret, mapping);
            }

            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use ant_id::ModuleId;
    use ant_lexer::Lexer;
    use ant_name_resolver::NameResolver;
    use ant_parser::Parser;

    use ant_type_checker::{
        TypeChecker,
        type_infer::{TypeInfer, infer_context::InferContext},
    };
    use ant_typed_module::{module::TypedModule, ty_context::TypeContext};

    use crate::{
        compiler::{Compiler, create_target_isa, table::SymbolTable},
        link_utils::{TargetTriple, get_target_triple_or_default},
    };

    #[test]
    fn simple_program() {
        let file: std::sync::Arc<str> = "__simple_program__".into();

        let target_triple = TargetTriple::new(get_target_triple_or_default(&None));

        // 创建目标 ISA
        let target_isa = create_target_isa(
            target_triple.os == "macos" || target_triple.vendor == "apple",
            "none",
        )
        .expect("failed to create target ISA");

        // 解析ast
        let tokens = (&mut Lexer::new(
            r#"
            func main() -> i32 {
                extern "C" func printf(s: str, ...) -> i32;
            
                struct A {}
                
                impl A {
                    func f() -> i64 {
                        917813i64
                    }
                }
                    
                let o = new A {};
                    
                printf("%lld\n", o.f())
                    
                printf("end\n");
            }
            "#
            .into(),
            file.clone(),
        ))
            .get_tokens();

        let node = (&mut Parser::new(tokens)).parse_program().unwrap();

        let mut name_resolver = NameResolver::new(ModuleId(0), file);
        name_resolver.resolve(node.clone()).unwrap();

        let mut tcx = TypeContext::new();

        let mut module = TypedModule::new(&mut tcx);

        let checker = &mut TypeChecker::new(&mut module, &mut name_resolver);

        let typed_node = checker.check_all(node, None).unwrap();

        let constraints = checker.get_constraints().to_vec();

        let mut infer_ctx = InferContext::new(&mut module);

        let mut type_infer = TypeInfer::new(&mut infer_ctx, &name_resolver);

        type_infer.unify_all(constraints).unwrap();
        type_infer.infer().unwrap();

        // 创建编译器实例
        let table = SymbolTable::new();

        let compiler = Compiler::new(
            target_isa,
            "__simple_program__".into(),
            Rc::new(RefCell::new(table)),
            name_resolver.krate,
            module,
        );

        // 编译程序：单元测试只验证对象代码生成，不写可执行文件、不依赖宿主链接器。
        let object_code = compiler
            .compile_program(typed_node)
            .expect("compilation should succeed");
        assert!(!object_code.is_empty(), "object code must not be empty");
    }
}
