use std::{collections::HashMap, fmt::Display, path::PathBuf, sync::Arc};

use clap::{Parser, ValueEnum};

#[derive(Parser, Debug, Clone)]
#[command(
    name = "TypedAntCompiler",
    version = "0.1.0",
    about = "TypedAnt Compiler",
    long_about = None
)]

pub struct Args {
    /// 输入文件路径
    #[arg(short, long)]
    pub file: String,

    /// 输出路径
    #[arg(short, long)]
    pub output: Option<String>,

    /// Cranelift 优化等级
    #[arg(long = "cranelift-opt-level")]
    pub cranelift_opt_level: Option<CraneliftOptLevel>,

    /// 优化级别 (0-3, s, z)
    #[arg(short = 'O', default_value = "0")]
    pub opt_level: OptLevelArg,

    /// 包含调试信息
    #[arg(short = 'g', long = "debuginfo")]
    pub debug_info: bool,

    /// 欲链接的静态库文件
    #[arg(short = 'l', long = "link")]
    pub link_with: Vec<String>,

    /// 欲导入的包
    #[arg(long = "extern-crate")]
    pub extern_crates: Vec<String>,

    /// 模块名到源码根目录的映射，格式为 `name=path`（可重复）。
    /// 用于把 `use name::item` 解析到指定目录下的 `name/` 子目录。
    #[arg(long = "module-map", value_name = "NAME=PATH")]
    pub module_map: Vec<String>,

    /// 构建产物类型：bin 生成可执行文件，lib 生成静态库
    #[arg(long = "crate-type", value_enum, default_value_t = CrateType::Bin)]
    pub crate_type: CrateType,

    /// 是否保留临时.o
    #[arg(long = "keep-cache")]
    pub keep_cache: bool,

    /// 目标工具链
    #[arg(short = 'T', long = "target-triple", default_value = "")]
    pub target_triple: String,

    /// 是否仅编译，不链接
    #[arg(short = 'c', long = "compile-only")]
    pub compile_only: bool,

    /// 脚本模式开关
    #[arg(long)]
    pub script_mode: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CrateType {
    /// 可执行文件（默认）
    Bin,
    /// 静态库，供 lib crate 发布
    Lib,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CraneliftOptLevel {
    None,
    Speed,
    SpeedAndSize,
}

impl std::str::FromStr for CraneliftOptLevel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "none" => Ok(Self::None),
            "speed" => Ok(Self::Speed),
            "speed_and_size" => Ok(Self::SpeedAndSize),

            _ => Err(format!(
                "Invalid opt level: {}. Options: none, speed, speed_and_size",
                s
            )),
        }
    }
}

impl Display for CraneliftOptLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            CraneliftOptLevel::None => "none",
            CraneliftOptLevel::Speed => "speed",
            CraneliftOptLevel::SpeedAndSize => "speed_and_size",
        };

        write!(f, "{s}")
    }
}

#[derive(Debug, Clone)]
pub struct OptLevelArg(pub String);

impl std::str::FromStr for OptLevelArg {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "0" | "1" | "2" | "3" | "s" | "z" => Ok(OptLevelArg(s.to_string())),
            _ => Err(format!(
                "Invalid opt level: {}. Options: 0, 1, 2, 3, s, z",
                s
            )),
        }
    }
}

impl Display for OptLevelArg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "O{}", self.0)
    }
}

use std::sync::OnceLock;

/// 全局命令行参数。使用 `OnceLock` 避免 `static mut` 带来的未定义行为。
static ARG: OnceLock<Args> = OnceLock::new();

/// 初始化全局参数；重复调用会忽略后续参数。
pub fn set_arg(arg: Args) {
    let _ = ARG.set(arg);
}

/// 读取已初始化的命令行参数的克隆。
pub fn read_arg() -> Option<Args> {
    ARG.get().cloned()
}

/// 把 `--module-map name=path` 解析为名称到目录的映射。
/// 非法条目会被跳过并返回错误，避免静默丢失路径配置。
pub fn parse_module_map(entries: &[String]) -> Result<HashMap<Arc<str>, PathBuf>, String> {
    let mut map = HashMap::new();
    for entry in entries {
        let (name, path) = entry.split_once('=').ok_or_else(|| {
            format!("invalid --module-map `{entry}`: expected NAME=PATH")
        })?;
        let name = name.trim();
        if name.is_empty() {
            return Err(format!("invalid --module-map `{entry}`: module name is empty"));
        }
        map.insert(Arc::from(name), PathBuf::from(path.trim()));
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::{CraneliftOptLevel, OptLevelArg, parse_module_map};

    #[test]
    fn parses_valid_optimization_levels() {
        for level in ["0", "1", "2", "3", "s", "z"] {
            assert_eq!(level.parse::<OptLevelArg>().unwrap().0, level);
        }
        assert!("9".parse::<OptLevelArg>().is_err());
    }

    #[test]
    fn parses_cranelift_optimization_levels() {
        assert_eq!(
            "none".parse::<CraneliftOptLevel>().unwrap(),
            CraneliftOptLevel::None
        );
        assert_eq!(
            "speed".parse::<CraneliftOptLevel>().unwrap(),
            CraneliftOptLevel::Speed
        );
        assert!("invalid".parse::<CraneliftOptLevel>().is_err());
    }

    #[test]
    fn parses_module_map() {
        let entries = vec!["std=/tmp/std/src".to_string(), "foo=C:\\libs\\foo".to_string()];
        let map = parse_module_map(&entries).unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(map["std"], std::path::PathBuf::from("/tmp/std/src"));
        assert!(parse_module_map(&["broken".to_string()]).is_err());
    }
}
