#![no_main]

use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use osh_core::{DialectId, Interner, SourceId, SyntaxOptions};
use osh_frontend::SyntaxView;
use osh_hir::verify_hir;
use osh_parse_bash::parse_bash_all;
use osh_parse_zsh::parse_zsh_all;
use osh_vm::compile_hir;

fuzz_target!(|data: &[u8]| {
    if data.len() > 8192 {
        return;
    }

    let zsh_opts = SyntaxOptions::for_dialect(DialectId::Zsh, false);
    let zsh_view = SyntaxView::with_options(&zsh_opts);
    let mut zsh_interner = Interner::new();
    if let Ok(units) = parse_zsh_all(data, SourceId(0), &zsh_view, &mut zsh_interner) {
        for unit in units {
            let _ = verify_hir(&unit);
            let _ = compile_hir(Arc::new(unit));
        }
    }

    let bash_opts = SyntaxOptions::for_dialect(DialectId::Bash, false);
    let bash_view = SyntaxView::with_options(&bash_opts);
    let mut bash_interner = Interner::new();
    if let Ok(units) = parse_bash_all(data, SourceId(1), &bash_view, &mut bash_interner) {
        for unit in units {
            let _ = verify_hir(&unit);
            let _ = compile_hir(Arc::new(unit));
        }
    }
});
