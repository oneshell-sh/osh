#![forbid(unsafe_code)]

//! Integration tests for TF-2 bounded func-to-func speculative inlining in Whole-Function JIT.

use std::process::Command;
use std::sync::Arc;

use osh_builtins::BuiltinRegistry;
use osh_core::{DialectId, ExitStatus, Fd, SmallBytes, SourceId};
use osh_hir::HirUnit;
use osh_parse::SyntaxView;
use osh_parse::zsh::{RUNTIME_PARSER, parse_zsh_all};
use osh_state::ShellState;
use osh_sys::{FdIo, MockWorld};
use osh_vm::{ControlFlow, EvalHost, ShellVm, VmError};

struct TestEvalHost;

impl EvalHost<MockWorld> for TestEvalHost {
    fn eval_bytes(
        &mut self,
        state: &mut ShellState,
        world: &mut MockWorld,
        dialect: DialectId,
        source: &[u8],
    ) -> Result<ExitStatus, VmError> {
        let syntax = state.syntax_view();
        let view = SyntaxView::with_options(&syntax);
        let units = parse_zsh_all(
            source,
            SourceId(0),
            &view,
            Arc::make_mut(&mut state.core.interner),
        )
        .map_err(|d| VmError::Runtime(d.message))?;
        let mut vm = ShellVm::new_lazy_jit(true);
        vm.set_runtime_parser(|_| RUNTIME_PARSER);
        let mut builtins = BuiltinRegistry::new();
        let mut status = ExitStatus::SUCCESS;
        for mut unit in units {
            unit.dialect = dialect;
            status = vm.exec_hir(state, world, &mut builtins, self, &unit)?;
        }
        Ok(status)
    }

    fn source_file(
        &mut self,
        _state: &mut ShellState,
        _world: &mut MockWorld,
        _path: &SmallBytes,
        _dialect: Option<DialectId>,
        _args: &[SmallBytes],
    ) -> Result<ExitStatus, VmError> {
        Ok(ExitStatus::FAILURE)
    }

    fn exec_hir_unit(
        &mut self,
        state: &mut ShellState,
        world: &mut MockWorld,
        unit: &HirUnit,
    ) -> Result<ExitStatus, VmError> {
        let mut vm = ShellVm::new_lazy_jit(true);
        vm.set_runtime_parser(|_| RUNTIME_PARSER);
        let mut builtins = BuiltinRegistry::new();
        vm.exec_hir(state, world, &mut builtins, self, unit)
    }
}

fn eval_on_vm(script: &str, jit_enabled: bool) -> (ShellVm, Vec<u8>, Vec<u8>, ExitStatus) {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();
    let mut vm = ShellVm::new_lazy_jit(jit_enabled);
    vm.set_runtime_parser(|_| RUNTIME_PARSER);
    let mut builtins = BuiltinRegistry::new();
    let mut host = TestEvalHost;
    let syntax = state.syntax_view();
    let view = SyntaxView::with_options(&syntax);
    let units = parse_zsh_all(
        script.as_bytes(),
        SourceId(0),
        &view,
        Arc::make_mut(&mut state.core.interner),
    )
    .expect("valid Zsh script");
    let mut st = ExitStatus::SUCCESS;
    for unit in &units {
        match vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, unit) {
            Ok(s) => st = s,
            Err(VmError::Exit(s))
            | Err(VmError::Control(ControlFlow::Exit(s) | ControlFlow::Return(s))) => {
                st = s;
                break;
            }
            Err(VmError::Runtime(msg) | VmError::Arith(msg)) => {
                let _ = world.write_fd(Fd::STDERR, format!("osh: {msg}\n").as_bytes());
                st = ExitStatus::FAILURE;
                break;
            }
            Err(e) => panic!("unexpected VM error: {e} in script:\n{script}"),
        }
    }
    let out = world.stdout_bytes().to_vec();
    let err = world.stderr_bytes().to_vec();
    (vm, out, err, st)
}

fn run_zsh(script: &str) -> (Vec<u8>, i32) {
    let out = Command::new(if cfg!(target_os = "macos") {
        "/bin/zsh"
    } else {
        "/usr/bin/zsh"
    })
    .args(["-fc", script])
    .output()
    .expect("run /usr/bin/zsh");
    (out.stdout, out.status.code().unwrap_or(-1))
}

fn assert_parity_with_zsh(label: &str, script: &str) -> ShellVm {
    let (vm_jit, out_jit, err_jit, st_jit) = eval_on_vm(script, true);
    let (_vm_no, out_no, err_no, st_no) = eval_on_vm(script, false);
    let (zout, zrc) = run_zsh(script);
    assert_eq!(st_jit, st_no, "{label}: JIT rc != --no-jit rc");
    assert_eq!(st_jit.0, zrc, "{label}: JIT rc != zsh rc");
    assert_eq!(
        out_jit,
        out_no,
        "{label}: JIT stdout != --no-jit\nJIT: {:?}\nNO:  {:?}",
        String::from_utf8_lossy(&out_jit),
        String::from_utf8_lossy(&out_no)
    );
    assert_eq!(
        out_jit,
        zout,
        "{label}: JIT stdout != zsh\nJIT: {:?}\nZSH: {:?}",
        String::from_utf8_lossy(&out_jit),
        String::from_utf8_lossy(&zout)
    );
    assert_eq!(
        err_jit,
        err_no,
        "{label}: JIT stderr != --no-jit\nJIT: {:?}\nNO:  {:?}",
        String::from_utf8_lossy(&err_jit),
        String::from_utf8_lossy(&err_no)
    );
    vm_jit
}

#[test]
fn two_level_nested_inlining_compiles_single_outer_function() {
    // Call `outer` 25 times directly so `outer` hits FUNC_JIT_THRESHOLD=16 with `mid` and `leaf`
    // inlined; call `outer` via a dynamic name so the loop itself does not OSR-inline it.
    let script = r#"
leaf() {
  local x=$1
  (( acc += x * 3 + 1 ))
}
mid() {
  local v=$1
  leaf $(( v + 2 ))
}
outer() {
  mid "$1"
  (( acc += 7 ))
}
acc=0
i=0
fn=outer
while (( i < 40 )); do
  $fn "$i"
  (( i += 1 ))
done
print -r -- "$acc"
"#;
    let vm = assert_parity_with_zsh("two_level_nested", script);
    assert_eq!(
        vm.func_jit_compiled_count(),
        1,
        "expected only outer compiled (mid and leaf inlined into outer), got {}",
        vm.func_jit_compiled_count()
    );
}

#[test]
fn direct_and_mutual_recursion_rejected_without_compile_loop() {
    let direct = r#"
fact() {
  if (( $1 <= 1 )); then
    res=1
    return 0
  fi
  fact $(( $1 - 1 ))
  (( res *= $1 ))
}
res=0
sum=0
i=0
fn=fact
while (( i < 30 )); do
  n=$(( i % 6 + 1 ))
  $fn "$n"
  (( sum += res ))
  (( i += 1 ))
done
print -r -- "$sum"
"#;
    let _ = assert_parity_with_zsh("direct_recursion", direct);

    let mutual = r#"
ping() {
  if (( $1 <= 0 )); then
    out=0
    return 0
  fi
  pong $(( $1 - 1 ))
  (( out += 10 ))
}
pong() {
  if (( $1 <= 0 )); then
    out=1
    return 0
  fi
  ping $(( $1 - 1 ))
  (( out += 1 ))
}
out=0
sum=0
i=0
fn=ping
while (( i < 30 )); do
  n=$(( i % 6 ))
  $fn "$n"
  (( sum += out ))
  (( i += 1 ))
done
print -r -- "$sum"
"#;
    let _ = assert_parity_with_zsh("mutual_recursion", mutual);
}

#[test]
fn return_inside_nested_inlined_callees_preserves_status_and_caller() {
    let script = r#"
leaf_ret() {
  case $1 in
    a) res=10; return 7;;
    b) res=20; return 0;;
    *) res=30; return 3;;
  esac
}
mid_ret() {
  leaf_ret "$1"
  local rc=$?
  (( rc_sum += rc ))
  if (( rc == 7 )); then
    return 5
  fi
  return "$rc"
}
outer_ret() {
  mid_ret "$1"
  local mrc=$?
  (( outer_sum += mrc + 100 ))
  leaf_ret "b" && (( ok_count += 1 ))
  res_log="${res_log}${res}:${mrc},"
}
res=""
res_log=""
rc_sum=0
outer_sum=0
ok_count=0
i=0
fn=outer_ret
while (( i < 30 )); do
  case $(( i % 3 )) in
    0) key=a;;
    1) key=b;;
    *) key=c;;
  esac
  $fn "$key"
  (( i += 1 ))
done
print -r -- "$rc_sum:$outer_sum:$ok_count:$res_log"
"#;
    let vm = assert_parity_with_zsh("nested_return", script);
    assert!(
        vm.func_jit_compiled_count() >= 1,
        "expected outer_ret to be JIT-compiled"
    );
}

#[test]
fn funcnest_enforced_for_nested_inlined_functions_and_loops() {
    let make_script = |nest: i32| {
        format!(
            r#"
leaf() {{ (( acc += $1 )); }}
mid() {{ leaf "$1"; }}
outer() {{ mid "$1"; }}
acc=0
i=0
fn=outer
while (( i < 20 )); do
  $fn "$i"
  (( i += 1 ))
done
FUNCNEST={nest}
$fn 5
print -r -- "$acc:$?"
"#
        )
    };

    // FUNCNEST=3 allows outer(1) -> mid(2) -> leaf(3).
    let vm_ok = assert_parity_with_zsh("funcnest_3_ok", &make_script(3));
    assert_eq!(vm_ok.func_jit_compiled_count(), 1);

    // FUNCNEST=1 and FUNCNEST=2 must bail out of native code and raise the FUNCNEST error.
    for nest in [1, 2] {
        let script = make_script(nest);
        let (vm_jit, out_jit, err_jit, st_jit) = eval_on_vm(&script, true);
        let (_vm_no, out_no, err_no, st_no) = eval_on_vm(&script, false);
        assert!(
            vm_jit.func_jit_compiled_count() >= 1,
            "FUNCNEST={nest}: expected outer compiled"
        );
        assert_eq!(st_jit, st_no, "FUNCNEST={nest} rc mismatch");
        assert_eq!(out_jit, out_no, "FUNCNEST={nest} stdout mismatch");
        assert_eq!(err_jit, err_no, "FUNCNEST={nest} stderr mismatch");
        assert!(
            !err_jit.is_empty() || st_jit.0 != 0,
            "FUNCNEST={nest} should report error (out={:?}, err={:?}, st={:?})",
            String::from_utf8_lossy(&out_jit),
            String::from_utf8_lossy(&err_jit),
            st_jit
        );
    }

    // Loop inlining 2 levels (`mid -> leaf`) with FUNCNEST=1 must also bail out.
    let loop_script = r#"
leaf() { (( acc += $1 )); }
mid() { leaf "$1"; }
acc=0
i=0
while (( i < 20 )); do
  mid "$i"
  (( i += 1 ))
done
FUNCNEST=1
i=0
while (( i < 5 )); do
  mid "$i"
  (( i += 1 ))
done
print -r -- "$acc"
"#;
    let (_vm_jit, out_jit, err_jit, st_jit) = eval_on_vm(loop_script, true);
    let (_vm_no, out_no, err_no, st_no) = eval_on_vm(loop_script, false);
    assert_eq!(st_jit, st_no, "loop FUNCNEST=1 rc mismatch");
    assert_eq!(out_jit, out_no, "loop FUNCNEST=1 stdout mismatch");
    assert_eq!(err_jit, err_no, "loop FUNCNEST=1 stderr mismatch");
    assert!(
        !err_jit.is_empty() || st_jit.0 != 0,
        "loop FUNCNEST=1 should report error (out={:?}, err={:?}, st={:?})",
        String::from_utf8_lossy(&out_jit),
        String::from_utf8_lossy(&err_jit),
        st_jit
    );
}

#[test]
fn callee_redefinition_and_trace_flag_immediately_invalidate_caller() {
    let redef_inlineable = r#"
leaf() { (( acc += $1 )); }
mid() { leaf "$1"; }
outer() { mid "$1"; }
acc=0
i=0
fn=outer
while (( i < 25 )); do
  $fn 1
  (( i += 1 ))
done
before=$acc
leaf() { (( acc += $1 * 100 )); }
$fn 1
$fn 2
after=$acc
print -r -- "$before:$after"
"#;
    let vm = assert_parity_with_zsh("callee_redef_inlineable", redef_inlineable);
    assert!(vm.func_jit_compiled_count() >= 1);

    // Redefining a nested callee to a non-inlineable command must take effect immediately.
    let redef_external = r#"
leaf() { (( acc += $1 )); }
mid() { leaf "$1"; }
outer() { mid "$1"; }
acc=0
i=0
fn=outer
while (( i < 25 )); do
  $fn 1
  (( i += 1 ))
done
leaf() { print -r -- "redef:$1"; }
$fn 42
print -r -- "$acc"
"#;
    let _ = assert_parity_with_zsh("callee_redef_non_inlineable", redef_external);

    // Tracing a nested callee must disable native fast path while traced.
    let traced_script = r#"
leaf() { (( acc += $1 )); }
mid() { leaf "$1"; }
outer() { mid "$1"; }
acc=0
i=0
fn=outer
while (( i < 25 )); do
  $fn 1
  (( i += 1 ))
done
functions -t leaf
$fn 5 2>/dev/null
functions +t leaf
$fn 7
print -r -- "$acc"
"#;
    let (vm_jit, out_jit, err_jit, st_jit) = eval_on_vm(traced_script, true);
    let (_vm_no, out_no, err_no, st_no) = eval_on_vm(traced_script, false);
    assert_eq!(vm_jit.func_jit_compiled_count(), 1);
    assert_eq!(st_jit, st_no);
    assert_eq!(out_jit, out_no);
    assert_eq!(err_jit, err_no);
}

#[test]
fn positional_params_and_nested_local_scoping_preserved() {
    // Stresses:
    // - outer `$1`, `$2`, `$#` untouched by inlined `mid` and `leaf`
    // - same-named `local tmp` byte slots in `outer`, `mid`, and `leaf` (including unstable concat
    //   forcing `bytes_copy` into `Lent` slots propagated across 2 levels!)
    // - dynamic scoping: `mid` modifies `outer`'s `local dyn` without leaking to global `dyn`
    let script = r#"
leaf() {
  local tmp
  tmp="${1}_L"
  local lc=$#
  res="${tmp}:${lc}"
}
mid() {
  local tmp
  tmp="${1}_M"
  (( dyn += 10 ))
  leaf "$tmp"
  mid_out="${tmp}|${res}|$#"
}
outer() {
  local tmp="OUT"
  local dyn=5
  mid "$1"
  local p1
  p1="[$1,$2,$#"
  local p2
  p2="|$tmp|$dyn"
  acc_log="${acc_log}${p1}${p2}|${mid_out}]"
}
tmp="GLOBAL_TMP"
dyn=999
acc_log=""
i=0
fn=outer
while (( i < 25 )); do
  $fn "k$i" "v$i"
  (( i += 1 ))
done
print -r -- "$tmp:$dyn:$acc_log"
"#;
    let vm = assert_parity_with_zsh("positional_and_nested_locals", script);
    assert_eq!(vm.func_jit_compiled_count(), 1);
}

#[test]
fn depth_cap_and_stmt_budget_reject_cleanly() {
    // 3-level nesting (`outer -> d1 -> d2 -> d3`): `d3` is beyond MAX_INLINE_DEPTH=2, so `outer`
    // compiles without infinite expansion or hangs and matches zsh/no-jit exactly.
    let deep = r#"
d3() { (( acc += $1 )); }
d2() { d3 "$1"; }
d1() { d2 "$1"; }
outer() { d1 "$1"; }
acc=0
i=0
fn=outer
while (( i < 25 )); do
  $fn 1
  (( i += 1 ))
done
print -r -- "$acc"
"#;
    let _ = assert_parity_with_zsh("depth_cap_3", deep);

    // Callee with >48 statements exceeds MAX_INLINE_STMTS=48; must stay exact.
    let mut big = String::from("big() {\n");
    for k in 1..=52 {
        big.push_str(&format!("  (( acc += {k} ))\n"));
    }
    big.push_str(
        r#"}
outer() { big; }
acc=0
i=0
fn=outer
while (( i < 25 )); do
  $fn
  (( i += 1 ))
done
print -r -- "$acc"
"#,
    );
    let _ = assert_parity_with_zsh("stmt_budget_cap", &big);
}

#[test]
fn highlight_style_dispatcher_inlines_helpers_200x() {
    let script = r#"
typeset -A _cache
_classify() {
  case $1 in
    if|then|fi|while|do|done|for|case|esac) reply=reserved-word;;
    echo|print|typeset|local|return) reply=builtin;;
    *) reply=unknown-token;;
  esac
}
_lookup_type() {
  local w=$1
  if (( ${+_cache} )); then
    reply=${_cache[(e)$w]}
    if [[ -n "$reply" ]]; then
      return 0
    fi
  fi
  _classify "$w"
  _cache[$w]=$reply
}
_dispatch_type() {
  _lookup_type "$1"
  (( total += ${#reply} ))
}
total=0
reply=""
i=0
fn=_dispatch_type
typeset -a toks
toks=(if echo while unknown print done foo)
while (( i < 200 )); do
  idx=$(( i % 7 + 1 ))
  $fn "${toks[idx]}"
  (( i += 1 ))
done
print -r -- "$total:${#reply}"
"#;
    let vm = assert_parity_with_zsh("highlight_dispatcher_200x", script);
    assert_eq!(
        vm.func_jit_compiled_count(),
        1,
        "expected _dispatch_type compiled with _lookup_type and _classify inlined"
    );
}

#[test]
fn multi_call_case_helper_stays_within_total_inline_budget() {
    let script = r#"
classify() {
  case "$1" in
    alpha) ret=1 ;; bravo) ret=2 ;; charlie) ret=3 ;; delta) ret=4 ;; echo) ret=5 ;;
    foxtrot) ret=6 ;; golf) ret=7 ;; hotel) ret=8 ;; india) ret=9 ;; juliett) ret=10 ;;
    kilo) ret=11 ;; lima) ret=12 ;; mike) ret=13 ;; november) ret=14 ;; oscar) ret=15 ;;
    papa) ret=16 ;; quebec) ret=17 ;; romeo) ret=18 ;; sierra) ret=19 ;; tango) ret=20 ;;
    *) ret=0 ;;
  esac
}
ret=0; sum=0; i=0
while (( i < 200 )); do
  case $(( i % 4 )) in
    0) classify alpha ;; 1) classify juliett ;; 2) classify oscar ;; *) classify tango ;;
  esac
  (( sum += ret ))
  (( i += 1 ))
done
print -r -- "$sum"
"#;
    let vm = assert_parity_with_zsh("multi_call_case_helper_budget", script);
    assert_eq!(
        vm.osr_compiled_count(),
        1,
        "expected hot loop with 4 calls to a 20-arm case helper to stay OSR-compiled"
    );
}
