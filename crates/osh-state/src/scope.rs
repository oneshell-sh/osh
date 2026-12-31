//! Dense lexical/dynamic variable scopes, values, attributes, and the [`VarStore`] facade.

pub(crate) mod scope_export_diff;
pub(crate) mod scope_frame;
pub(crate) mod scope_nameref;
pub(crate) mod scope_ops;
pub(crate) mod special_vars;
pub mod stack;
pub mod value;
pub(crate) mod var_attrs;
pub mod var_store;

pub use stack::*;
pub use var_store::{VarStore, VarStoreRef};
