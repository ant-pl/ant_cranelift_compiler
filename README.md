# ant_cranelift_compiler

基于 Cranelift 的 TypedAnt 可执行文件编译器：将类型检查后的 AST 编译为机器码，并链接为平台可执行文件。

## 项目结构

```
src/
├── args.rs                     # 命令行参数（clap）与全局参数访问
├── link_utils.rs               # 静态库打包与链接器调用
├── traits.rs                   # NeedGc / 常量转换等公共 trait
├── value.rs                    # 常量值表示与小端序列化
├── compiler/
│   ├── mod.rs                  # Compiler / GlobalState / FunctionState 定义与目标 ISA
│   ├── compiler_impl.rs        # 编译流程、顶层语句与类型布局
│   ├── compile_state_impl.rs   # 编译状态上的通用操作
│   ├── compiler_impl.rs        # 编译入口：collect_declare / compile_program
│   ├── convert_type.rs         # TypedAnt 类型到 Cranelift 类型的映射
│   ├── table.rs                # 符号表与作用域
│   ├── function.rs / generic.rs / imm.rs / constants.rs
│   ├── arc/                    # ARC 引用计数辅助
│   └── handler/
│       ├── compile_stmt.rs     # 函数内语句编译
│       ├── compile_expr.rs     # 表达式编译
│       ├── compile_call.rs / compile_cast.rs / compile_infix.rs / compile_build_struct.rs
└── main.rs                     # CLI 入口：词法 → 语法 → 名称解析 → 类型检查 → 代码生成 → 链接
```

## 构建与运行

```bash
# 构建
cargo build

# 编译示例（默认输出到同目录的 test_program.exe / test_program）
cargo run -- -f test_program.ant

# 只生成目标文件，不链接
cargo run -- -f test_program.ant -c --keep-cache

# 运行测试
cargo test
```

`include/clib` 中提供了 ARC 运行时源码与预编译库。修改 `arc.c` 后需重新生成静态库；MacOS 下编译时需要 `-fPIC`。

## 错误处理约定

- 库内编译阶段统一返回 `CompileResult<T> = Result<T, String>` 或 `Result<T, Box<dyn Error>>`，不使用 `panic!` 报告用户输入错误。
- CLI 在 `main` 中统一打印错误并以非零退出码结束。
- 命令行参数通过 `OnceLock` 安全共享，不使用 `static mut`。
