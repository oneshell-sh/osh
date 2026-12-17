use std::fmt;

macro_rules! impl_arena_id {
    ($name:ident, $prefix:literal) => {
        impl $name {
            /// Returns the raw `u32` handle value.
            #[inline]
            #[must_use]
            pub const fn as_u32(self) -> u32 {
                self.0
            }

            /// Returns the arena vector index for this handle.
            #[inline]
            #[must_use]
            pub const fn index(self) -> usize {
                self.0 as usize
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}#{}", $prefix, self.0)
            }
        }
    };
}

/// Arena handle into [`crate::HirUnit::stmts`].
#[derive(
    Copy,
    Clone,
    Eq,
    PartialEq,
    Hash,
    Ord,
    PartialOrd,
    Debug,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
#[repr(transparent)]
pub struct StmtId(pub u32);
impl_arena_id!(StmtId, "stmt");

/// Arena handle into [`crate::HirUnit::words`].
#[derive(
    Copy,
    Clone,
    Eq,
    PartialEq,
    Hash,
    Ord,
    PartialOrd,
    Debug,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
#[repr(transparent)]
pub struct WordId(pub u32);
impl_arena_id!(WordId, "word");

/// Arena handle into [`crate::HirUnit::redirs`].
#[derive(
    Copy,
    Clone,
    Eq,
    PartialEq,
    Hash,
    Ord,
    PartialOrd,
    Debug,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
#[repr(transparent)]
pub struct RedirId(pub u32);
impl_arena_id!(RedirId, "redir");

/// Arena handle into [`crate::HirUnit::ariths`].
#[derive(
    Copy,
    Clone,
    Eq,
    PartialEq,
    Hash,
    Ord,
    PartialOrd,
    Debug,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
#[repr(transparent)]
pub struct ArithId(pub u32);
impl_arena_id!(ArithId, "arith");

/// Arena handle into [`crate::HirUnit::conds`].
#[derive(
    Copy,
    Clone,
    Eq,
    PartialEq,
    Hash,
    Ord,
    PartialOrd,
    Debug,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
#[repr(transparent)]
pub struct CondId(pub u32);
impl_arena_id!(CondId, "cond");
