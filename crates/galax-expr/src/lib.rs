//! 统一 CEL 风格安全规则表达式引擎与预解析内建函数。
//!
//! # 设计原理（Why）
//! - 将词法分析、AST 编译、阶段校验以及正则/CIDR/时区/HMAC/Base64/JWT 内建函数
//!   从 `galax-model` 中独立抽离，避免纯领域模型承载重型表达式实现与加密/时区依赖；
//! - 单一导出 [`REGEX_SIZE_LIMIT`]，确保表达式正则与路由正则共享同一自动机内存上限。

pub mod builtins;
mod engine;

/// 正则表达式 NFA 状态机编译内存上限（1 MiB）；DFA 上限统一取其 2 倍。
pub const REGEX_SIZE_LIMIT: usize = 1 << 20;

pub use builtins::{
    CompiledCidr, CompiledExprRegex, CompiledTimeRange, constant_time_eq, eval_base64_decode,
    eval_hmac_sha256, eval_jwt_claim,
};
pub use engine::{
    BoolExpr, ExprContext, ExprPhase, ExprSpec, MAX_EXPR_DEPTH, MAX_EXPR_LEN, ValueExpr,
    compile_bool_expr, compile_bool_expr_for_phase, compile_value_expr,
    compile_value_expr_for_phase, eval_bool, eval_value,
};
