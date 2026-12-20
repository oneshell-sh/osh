#![no_main]

use std::fmt::Write as _;

use libfuzzer_sys::fuzz_target;
use osh::ShellSession;
use osh_core::DialectId;
use osh_sys::MockWorld;

fn byte_at(data: &[u8], idx: usize) -> u8 {
    data.get(idx).copied().unwrap_or(0)
}

fn build_script(data: &[u8]) -> String {
    let a = (byte_at(data, 0) as i32) - 64;
    let b = ((byte_at(data, 1) % 31) as i32) + 1;
    let c = (byte_at(data, 2) % 7) as i32;
    let mode = byte_at(data, 3) % 4;
    let op = match byte_at(data, 4) % 5 {
        0 => "+",
        1 => "-",
        2 => "*",
        3 => "^",
        _ => "|",
    };
    let cmp = match byte_at(data, 5) % 4 {
        0 => "<",
        1 => "<=",
        2 => ">",
        _ => "==",
    };
    let prefix = match byte_at(data, 6) % 4 {
        0 => "foo",
        1 => "pre_",
        2 => "ab",
        _ => "",
    };
    let suffix = match byte_at(data, 7) % 4 {
        0 => "bar",
        1 => "_end",
        2 => "yz",
        _ => "",
    };

    let mut s = String::with_capacity(512);
    let _ = writeln!(s, "integer x={a} y={b} acc=0");
    let _ = writeln!(s, "s=\"pre_foo_middle_bar_end\"");
    let _ = writeln!(s, "out=\"\"");
    let _ = writeln!(s, "hot_fn() {{");
    let _ = writeln!(s, "  local p=\"${{s#{prefix}}}\"");
    let _ = writeln!(s, "  if (( $1 {cmp} {c} )); then");
    let _ = writeln!(s, "    (( acc = acc {op} ($1 + {b}) ))");
    let _ = writeln!(s, "    out=\"${{p%{suffix}}}\"");
    let _ = writeln!(s, "  else");
    let _ = writeln!(s, "    case \"$1\" in");
    let _ = writeln!(s, "      0|2|4) (( acc += 3 ));;");
    let _ = writeln!(s, "      *) (( acc -= 1 ));;");
    let _ = writeln!(s, "    esac");
    let _ = writeln!(s, "  fi");
    let _ = writeln!(s, "}}");

    match mode {
        0 => {
            let _ = writeln!(s, "integer i=0");
            let _ = writeln!(s, "while (( i < 40 )); do");
            let _ = writeln!(s, "  (( i += 1 ))");
            let _ = writeln!(s, "  (( x = (x {op} i) % 1000 ))");
            let _ = writeln!(s, "  y=\"${{s#{prefix}}}\"");
            let _ = writeln!(s, "  out=\"${{y%{suffix}}}\"");
            let _ = writeln!(s, "done");
        }
        1 => {
            let _ = writeln!(s, "integer i=0");
            let _ = writeln!(s, "while (( i < 24 )); do");
            let _ = writeln!(s, "  (( i += 1 ))");
            let _ = writeln!(s, "  fn=hot_fn; $fn \"$i\"");
            let _ = writeln!(s, "done");
        }
        2 => {
            let _ = writeln!(s, "integer i=0");
            let _ = writeln!(s, "while (( i < 36 )); do");
            let _ = writeln!(s, "  (( i += 1 ))");
            let _ = writeln!(s, "  if (( (i & 1) == 0 )); then (( acc += x )); else (( acc -= y )); fi");
            let _ = writeln!(s, "done");
        }
        _ => {
            let _ = writeln!(s, "integer i=0");
            let _ = writeln!(s, "while (( i < 22 )); do");
            let _ = writeln!(s, "  (( i += 1 ))");
            let _ = writeln!(s, "  hot_fn \"$(( i % 6 ))\"");
            let _ = writeln!(s, "done");
        }
    }
    let _ = writeln!(s, "print -r -- \"$x|$y|$acc|$out\"");
    s
}

fn run(script: &[u8], jit: bool) -> (i32, Vec<u8>, Vec<u8>) {
    let mut sess = ShellSession::new_fast(MockWorld::new(), DialectId::Zsh, false);
    sess.set_jit_enabled(jit);
    let st = sess.eval_source(script);
    (
        st.0,
        sess.world.stdout_bytes().to_vec(),
        sess.world.stderr_bytes().to_vec(),
    )
}

fuzz_target!(|data: &[u8]| {
    let script = build_script(data);
    let jit_res = run(script.as_bytes(), true);
    let vm_res = run(script.as_bytes(), false);
    assert_eq!(jit_res, vm_res, "JIT vs --no-jit mismatch for:\n{script}");
});
