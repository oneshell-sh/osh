use std::process::Command;

pub const ZSH_BIN: &str = if cfg!(target_os = "macos") {
    "/bin/zsh"
} else {
    "/usr/bin/zsh"
};
pub const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

pub fn run_cmd(bin: &str, args: &[&str]) -> (Vec<u8>, Vec<u8>, i32) {
    let out = Command::new(bin)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed to execute {bin} {args:?}: {e}"));
    (out.stdout, out.stderr, out.status.code().unwrap_or(-1))
}

fn parse_blocks(output: &str) -> Vec<(String, String)> {
    let mut blocks = Vec::new();
    let mut current_name: Option<String> = None;
    let mut current_body = String::new();
    for line in output.split_inclusive('\n') {
        if let Some(rest) = line.strip_prefix("@@CASE:")
            && let Some(name) = rest.strip_suffix("@@\n")
        {
            if let Some(prev) = current_name.replace(name.to_string()) {
                blocks.push((prev, std::mem::take(&mut current_body)));
            }
            continue;
        }
        current_body.push_str(line);
    }
    if let Some(prev) = current_name {
        blocks.push((prev, current_body));
    }
    blocks
}

fn format_block_diffs(z_str: &str, o_str: &str, cases: &[(&str, &str)]) -> String {
    let zb = parse_blocks(z_str);
    let ob = parse_blocks(o_str);
    let mut out = String::new();
    for idx in 0..zb.len().max(ob.len()) {
        let z_entry = zb.get(idx);
        let o_entry = ob.get(idx);
        if z_entry != o_entry {
            let name = z_entry
                .or(o_entry)
                .map(|(n, _)| n.as_str())
                .unwrap_or("<unknown>");
            let snippet = cases
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, s)| *s)
                .unwrap_or("<not found>");
            out.push_str(&format!(
                "  CASE [{name}]\n    script: {snippet:?}\n    zsh: {:?}\n    osh: {:?}\n",
                z_entry.map(|(_, b)| b.as_str()),
                o_entry.map(|(_, b)| b.as_str()),
            ));
        }
    }
    if out.is_empty() {
        out.push_str(&format!("  raw zsh: {z_str:?}\n  raw osh: {o_str:?}\n"));
    }
    out
}

pub fn assert_batched_parity(category: &str, cases: &[(&str, &str)]) {
    let mut script = String::new();
    for &(name, snippet) in cases {
        script.push_str(&format!("print -r -- '@@CASE:{name}@@'\n"));
        script.push_str("() {\n");
        script.push_str(snippet);
        if !snippet.ends_with('\n') {
            script.push('\n');
        }
        script.push_str("}\nprint -r -- \"@@RC:$?@@\"\n");
    }
    let (z_out, z_err, z_code) = run_cmd(ZSH_BIN, &["-fc", &script]);
    let (o_out, o_err, o_code) = run_cmd(OSH_BIN, &["zsh", "-fc", &script]);
    let (n_out, n_err, n_code) = run_cmd(OSH_BIN, &["--no-jit", "zsh", "-fc", &script]);

    assert_eq!(
        (o_out.as_slice(), o_err.as_slice(), o_code),
        (n_out.as_slice(), n_err.as_slice(), n_code),
        "[{category}] JIT vs --no-jit mismatch!\n  jit: rc={o_code} out={:?} err={:?}\n  nj : rc={n_code} out={:?} err={:?}",
        String::from_utf8_lossy(&o_out),
        String::from_utf8_lossy(&o_err),
        String::from_utf8_lossy(&n_out),
        String::from_utf8_lossy(&n_err),
    );

    if z_out != o_out || z_err != o_err || z_code != o_code {
        let z_str = String::from_utf8_lossy(&z_out);
        let o_str = String::from_utf8_lossy(&o_out);
        let diffs = format_block_diffs(&z_str, &o_str, cases);
        panic!(
            "[{category}] zsh 5.9.2 parity mismatch (zsh rc={z_code}, osh rc={o_code}):\n  zsh stderr: {:?}\n  osh stderr: {:?}\n{diffs}",
            String::from_utf8_lossy(&z_err),
            String::from_utf8_lossy(&o_err),
        );
    }
}

pub fn assert_single_parity(name: &str, script: &str) {
    let (z_out, z_err, z_code) = run_cmd(ZSH_BIN, &["-fc", script]);
    let (o_out, o_err, o_code) = run_cmd(OSH_BIN, &["zsh", "-fc", script]);
    let (n_out, n_err, n_code) = run_cmd(OSH_BIN, &["--no-jit", "zsh", "-fc", script]);

    assert_eq!(
        (o_out.as_slice(), o_err.as_slice(), o_code),
        (n_out.as_slice(), n_err.as_slice(), n_code),
        "[{name}] JIT vs --no-jit mismatch",
    );
    assert_eq!(
        (o_out.as_slice(), o_err.as_slice(), o_code),
        (z_out.as_slice(), z_err.as_slice(), z_code),
        "[{name}] zsh 5.9.2 parity mismatch:\n  zsh: rc={z_code} out={:?} err={:?}\n  osh: rc={o_code} out={:?} err={:?}",
        String::from_utf8_lossy(&z_out),
        String::from_utf8_lossy(&z_err),
        String::from_utf8_lossy(&o_out),
        String::from_utf8_lossy(&o_err),
    );
}
