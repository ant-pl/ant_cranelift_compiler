mod args;
mod compiler;
mod link_utils;
mod traits;
mod value;

use std::{
    cell::RefCell, error::Error, fs, path::PathBuf, rc::Rc, sync::Arc,
};

use crate::{
    args::{Args, CrateType, parse_module_map, set_arg},
    compiler::{
        Compiler, compile_to_executable, compile_to_static_library, create_target_isa,
        table::SymbolTable,
    },
    link_utils::{TargetTriple, get_target_triple_or_default},
};

use ant_id::ModuleId;
use ant_lexer::Lexer;
use ant_name_resolver::NameResolver;
use ant_parser::{Parser, error::display_err};

use ant_type_checker::{
    TypeChecker,
    type_infer::{TypeInfer, infer_context::InferContext},
};

use ant_typed_module::{module::TypedModule, ty_context::TypeContext};
use clap::Parser as ClapParser;

type CliResult<T> = Result<T, Box<dyn Error>>;

fn compile(arg: Args) -> CliResult<()> {
    let file_arc: Arc<str> = arg.file.clone().into();
    let file = PathBuf::from(&arg.file);

    if !file.exists() {
        return Err(format!("file does not exist: {}", file.display()).into());
    }

    let file_content = fs::read_to_string(&file)
        .map_err(|err| format!("failed to read {}: {err}", file.display()))?;

    let mut lexer = Lexer::new(file_content, file_arc.clone());
    let tokens = lexer.get_tokens();
    if lexer.contains_error() {
        lexer.print_errors();
        return Err("lexer error".into());
    }

    let mut parser = Parser::new(tokens);
    let program = parser.parse_program().map_err(|err| {
        display_err(&err);
        "parser error".to_string()
    })?;

    let module_map = parse_module_map(&arg.module_map)?;
    let mut name_resolver = if !arg.extern_crates.is_empty() || !module_map.is_empty() {
        NameResolver::new_with(
            ModuleId(0),
            file_arc.clone(),
            arg.extern_crates.iter().map(PathBuf::from).collect(),
            module_map,
        )
    } else {
        NameResolver::new(ModuleId(0), file_arc.clone())
    };
    name_resolver.resolve(program.clone()).map_err(|err| {
        eprintln!("{err:#?}");
        "name resolver error".to_string()
    })?;

    let mut type_context = TypeContext::new();
    let mut typed_module = TypedModule::new(&mut type_context);
    let mut checker = TypeChecker::new(&mut typed_module, &mut name_resolver);

    let typed_program = checker.check_all(program, None).map_err(|err| {
        eprintln!("{err:#?}");
        "type checker error".to_string()
    })?;

    let constraints = checker.get_constraints().to_vec();
    let mut infer_ctx = InferContext::new(&mut typed_module);
    let mut type_infer = TypeInfer::new(&mut infer_ctx, &name_resolver);

    type_infer.unify_all(constraints).map_err(|err| {
        eprintln!("{err:#?}");
        "type inference error".to_string()
    })?;
    type_infer.infer().map_err(|err| {
        eprintln!("{err:#?}");
        "type inference error".to_string()
    })?;

    let krate = name_resolver.krate;
    let target_triple = TargetTriple::new(get_target_triple_or_default(&Some(arg.clone())));
    let is_pic = target_triple.os == "macos" || target_triple.vendor == "apple";
    let opt_level = arg
        .cranelift_opt_level
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_else(|| "none".to_string());

    let compiler = Compiler::new(
        create_target_isa(is_pic, &opt_level).map_err(|err| err.to_string())?,
        file_arc,
        Rc::new(RefCell::new(SymbolTable::new())),
        krate,
        typed_module,
    );

    let code = compiler
        .compile_program(typed_program)
        .map_err(|err| format!("compiler error: {err}"))?;

    #[cfg(windows)]
    let output_suffix = ".exe";
    #[cfg(not(windows))]
    let output_suffix = "";

    let output_path = match arg.output {
        Some(path) => PathBuf::from(path),
        None => file
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join(format!(
                "{}{}",
                file.file_stem()
                    .ok_or("input file has no name")?
                    .to_string_lossy(),
                output_suffix
            )),
    };

    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create {}: {err}", parent.display()))?;
    }

    match arg.crate_type {
        CrateType::Bin => compile_to_executable(&code, &output_path)?,
        CrateType::Lib => compile_to_static_library(&code, &output_path)?,
    }
    Ok(())
}

fn main() {
    let args = Args::parse();
    set_arg(args.clone());

    if let Err(err) = compile(args) {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}
