//! The current directory as the user reached it.

use osh_core::{NulFreeBytes, SmallBytes};
use osh_sys::OsWorld;

use crate::shell_state::ShellState;

/// Returns `$PWD` while it names the current directory, and the path without symbolic links
/// otherwise.
pub fn logical_cwd<W: OsWorld + ?Sized>(state: &ShellState, world: &W) -> SmallBytes {
    let pwd = state
        .core
        .interner
        .lookup(b"PWD")
        .and_then(|sym| state.core.scopes.get(sym))
        .and_then(|slot| slot.value.as_ref())
        .map(|value| value.to_scalar_bytes(b' '))
        .filter(|pwd| pwd.as_bytes().starts_with(b"/"));
    let cwd = world.getcwd();
    if let Some(pwd) = pwd {
        // Without symbolic links in it, `$PWD` can be compared as text.
        if cwd
            .as_ref()
            .is_ok_and(|cwd| cwd.as_bytes() == pwd.as_bytes())
        {
            return pwd;
        }
        if let Ok(path) = NulFreeBytes::new(pwd.as_bytes())
            && let Ok(dot) = NulFreeBytes::new(b".")
            && let (Ok(named), Ok(here)) = (world.stat(&path), world.stat(&dot))
            && (named.dev, named.ino) == (here.dev, here.ino)
        {
            return pwd;
        }
        if cwd.is_err() {
            return pwd;
        }
    }
    cwd.map_or_else(
        |_| SmallBytes::from("/"),
        |cwd| SmallBytes::from_slice(cwd.as_bytes()),
    )
}
