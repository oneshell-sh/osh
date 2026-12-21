//! Built-in Zsh standard module builtins (`zsh/stat`, `zsh/datetime`, `zsh/system`,
//! `zsh/files`) plus remaining Zsh 5.9.2 builtins (`fc`, `history`, `functions`, `disable`,
//! `enable`, `getopts`, `ulimit`, `times`, `disown`, `bg`, `fg`, `vared`).

mod attr;
mod bash_fc;
mod bash_history;
mod bash_jobs;
mod clone;
mod datetime;
mod files;
mod getopts;
mod history;
mod limit;
mod net_socket;
mod net_tcp;
mod pcre;
mod sched;
mod stat;
mod sys;
mod sys_extra;
mod terminfo;
mod zcurses;
mod zftp;
mod zftp_proto;
mod zgdbm;
mod zprof;
mod zpty;
mod zsh_misc;

pub(crate) use attr::{builtin_zdelattr, builtin_zgetattr, builtin_zlistattr, builtin_zsetattr};
pub use bash_history::{
    bash_histchars, load_bash_histfile_bytes, load_bash_histfile_on_startup,
    record_bash_history_entry, register_bash_hist_expander, save_bash_histfile_on_exit,
};
pub(crate) use bash_jobs::builtin_suspend;
pub(crate) use clone::builtin_clone;
pub(crate) use datetime::builtin_strftime;
pub(crate) use files::{
    builtin_zf_chgrp, builtin_zf_chmod, builtin_zf_chown, builtin_zf_ln, builtin_zf_mkdir,
    builtin_zf_mv, builtin_zf_rm, builtin_zf_rmdir, builtin_zf_sync,
};
pub(crate) use getopts::builtin_getopts;
pub(crate) use history::{builtin_fc, builtin_history, builtin_r};
pub(crate) use limit::{builtin_limit, builtin_ulimit, builtin_unlimit};
pub(crate) use net_socket::builtin_zsocket;
pub(crate) use net_tcp::builtin_ztcp;
pub(crate) use pcre::{builtin_pcre_compile, builtin_pcre_match, builtin_pcre_study};
pub(crate) use sched::builtin_sched;
pub(crate) use stat::builtin_zstat;
pub(crate) use sys::{
    builtin_sysopen, builtin_sysread, builtin_syswrite, builtin_zselect, builtin_zsystem,
};
pub(crate) use sys_extra::{builtin_syserror, builtin_sysseek};
pub(crate) use terminfo::{
    build_termcap_assoc, build_terminfo_assoc, builtin_echotc, builtin_echoti,
};
pub(crate) use zcurses::builtin_zcurses;
pub(crate) use zftp::{builtin_zftp, cleanup_zftp_on_unload, init_zftp_params};
pub(crate) use zgdbm::{builtin_zgdbmpath, builtin_ztie, builtin_zuntie, cleanup_zgdbm_on_unload};
pub(crate) use zprof::builtin_zprof;
pub(crate) use zpty::builtin_zpty;
pub(crate) use zsh_misc::{
    builtin_bg, builtin_disable, builtin_disown, builtin_enable, builtin_fg, builtin_functions,
    builtin_log, builtin_times, builtin_ttyctl, builtin_vared,
};
