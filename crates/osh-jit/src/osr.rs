//! Pure HIR-to-MIR On-Stack Replacement (OSR) analysis and lowering for hot loops and functions.

pub mod analyze;
pub mod analyze_cond;
mod analyze_expr;
mod analyze_helpers;
mod analyze_stmt;
pub mod array_access;
mod counted;
mod def_writes;
mod expanded_text;
pub mod feedback;
pub mod func_lower;
pub mod inline_args;
pub mod inline_call;
pub mod int_text;
pub mod layout;
pub mod lower;
mod lower_arith;
mod lower_ctx;
mod lower_expr;
mod lower_flow;
mod lower_stmt;
pub mod plan;
mod prescan;
mod simple_cmd;
mod visit;
