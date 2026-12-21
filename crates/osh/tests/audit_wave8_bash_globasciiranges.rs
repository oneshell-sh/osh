//! Wave 8 Bash `shopt -u globasciiranges` integration tests across `[[ == ]]`,
//! `case`, parameter trim/substitution, case modification, and pathname globbing.

use std::process::Command;

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

#[test]
fn bash_globasciiranges_controls_utf8_and_c_locale_ranges() {
    let base = std::env::temp_dir().join(format!("osh-wave8-globascii-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).expect("mkdir");
    for name in ["a1", "A2", "b1", "B2", "z1", "Z2"] {
        std::fs::write(base.join(name), b"").expect("touch");
    }

    let script = format!(
        r#"
export LC_ALL=en_US.UTF-8
cd '{dir}'
shopt -u globasciiranges
for ch in a A b B y Y z Z; do
  [[ $ch == [A-Z] ]] && printf '%s:1 ' "$ch" || printf '%s:0 ' "$ch"
done
echo
case b in [A-Z]) echo case_off:1;; *) echo case_off:0;; esac
x=bfoo
echo "trim_off:${{x#[A-Z]}} sub_off:${{x/[A-Z]/_}}"
y=b
echo "up_off:${{y^^[A-Z]}}"
echo "glob_off:$(echo [A-Z]?)"

shopt -s globasciiranges
for ch in a A b B y Y z Z; do
  [[ $ch == [A-Z] ]] && printf '%s:1 ' "$ch" || printf '%s:0 ' "$ch"
done
echo
case b in [A-Z]) echo case_on:1;; *) echo case_on:0;; esac
echo "trim_on:${{x#[A-Z]}} sub_on:${{x/[A-Z]/_}}"
echo "up_on:${{y^^[A-Z]}}"
echo "glob_on:$(echo [A-Z]?)"

export LC_ALL=C
shopt -u globasciiranges
[[ b == [A-Z] ]] && echo c_loc:1 || echo c_loc:0
"#,
        dir = base.display()
    );
    let out = Command::new(OSH_BIN)
        .args(["bash", "-c", &script])
        .output()
        .expect("run osh bash globasciiranges");
    let _ = std::fs::remove_dir_all(&base);
    assert!(out.status.success(), "{:?}", out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines[0], "a:0 A:1 b:1 B:1 y:1 Y:1 z:1 Z:1 ");
    assert_eq!(lines[1], "case_off:1");
    assert_eq!(lines[2], "trim_off:foo sub_off:_foo");
    assert_eq!(lines[3], "up_off:B");
    assert_eq!(lines[4], "glob_off:A2 b1 B2 z1 Z2");
    assert_eq!(lines[5], "a:0 A:1 b:0 B:1 y:0 Y:1 z:0 Z:1 ");
    assert_eq!(lines[6], "case_on:0");
    assert_eq!(lines[7], "trim_on:bfoo sub_on:bfoo");
    assert_eq!(lines[8], "up_on:b");
    assert_eq!(lines[9], "glob_on:A2 B2 Z2");
    assert_eq!(lines[10], "c_loc:0");
}
