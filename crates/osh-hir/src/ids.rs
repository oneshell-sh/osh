use std::fmt;

macro_rules! define_arena_id {
    ($(#[$meta:meta])* $name:ident, $prefix:literal) => {
        $(#[$meta])*
        #[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Debug)]
        #[repr(transparent)]
        pub struct $name(pub u32);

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

define_arena_id!(
    /// Arena handle into [`crate::HirUnit::stmts`].
    StmtId,
    "stmt"
);

define_arena_id!(
    /// Arena handle into [`crate::HirUnit::words`].
    WordId,
    "word"
);

define_arena_id!(
    /// Arena handle into [`crate::HirUnit::redirs`].
    RedirId,
    "redir"
);

define_arena_id!(
    /// Arena handle into [`crate::HirUnit::ariths`].
    ArithId,
    "arith"
);

define_arena_id!(
    /// Arena handle into [`crate::HirUnit::conds`].
    CondId,
    "cond"
);
