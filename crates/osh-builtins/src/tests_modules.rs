//! Behavioral unit tests for `zstat`, `strftime`, `sysopen`/`sysread`/`syswrite`/`zsystem`,
//! `fc`/`history`, `functions`, `disable`/`enable`, `getopts`, `vared`, `bg`, `disown`, `times`.

use osh_core::{DialectId, ExitStatus, Pgid, Pid, Signal, SmallBytes};
use osh_state::{JobState, ShellState, Value};
use osh_sys::MockWorld;
use osh_vm::{BuiltinDispatcher, NoopEvalHost};

use crate::BuiltinRegistry;

fn sb(list: &[&str]) -> Vec<SmallBytes> {
    list.iter().map(|&s| SmallBytes::from(s)).collect()
}

fn run(
    reg: &mut BuiltinRegistry,
    name: &[u8],
    args: &[&str],
    state: &mut ShellState,
    world: &mut MockWorld,
) -> ExitStatus {
    let mut host = NoopEvalHost;
    reg.run_builtin(name, &sb(args), state, world, &mut host)
        .expect("builtin should not return VmError")
}

fn get_var(state: &ShellState, name: &str) -> Option<Value> {
    let sym = state.core.interner.lookup(name.as_bytes())?;
    state.core.scopes.get(sym)?.value.clone()
}

#[test]
fn zstat_strftime_and_sys_builtins_on_mock_world() {
    let mut reg = BuiltinRegistry::new();
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();

    world.set_realtime(1_700_000_000, 0);
    world.add_file("/data.bin", b"0123456789".to_vec());
    world.set_file_mtime("/data.bin", 1_700_000_123, 0);
    world.set_file_dev_ino("/data.bin", 42, 999);
    world.set_file_owner("/data.bin", 1001, 1002);
    world.set_file_nlink("/data.bin", 3);

    assert_eq!(
        run(
            &mut reg,
            b"zstat",
            &["-H", "st", "/data.bin"],
            &mut state,
            &mut world
        ),
        ExitStatus::SUCCESS
    );
    let Some(Value::AssocArray(map)) = get_var(&state, "st") else {
        panic!("expected AssocArray for st");
    };
    assert_eq!(map.get(b"size".as_slice()), Some(&SmallBytes::from("10")));
    assert_eq!(
        map.get(b"mtime".as_slice()),
        Some(&SmallBytes::from("1700000123"))
    );
    assert_eq!(map.get(b"device".as_slice()), Some(&SmallBytes::from("42")));
    assert_eq!(map.get(b"inode".as_slice()), Some(&SmallBytes::from("999")));
    assert_eq!(map.get(b"uid".as_slice()), Some(&SmallBytes::from("1001")));
    assert_eq!(map.get(b"gid".as_slice()), Some(&SmallBytes::from("1002")));
    assert_eq!(map.get(b"nlink".as_slice()), Some(&SmallBytes::from("3")));

    assert_eq!(
        run(
            &mut reg,
            b"zstat",
            &["+size", "/data.bin"],
            &mut state,
            &mut world
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(world.stdout_bytes(), b"10\n");

    assert_eq!(
        run(&mut reg, b"export", &["TZ=UTC"], &mut state, &mut world),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        run(
            &mut reg,
            b"strftime",
            &["-s", "now_fmt", "%F %T %a %b %Z"],
            &mut state,
            &mut world
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        get_var(&state, "now_fmt"),
        Some(Value::Scalar(SmallBytes::from(
            "2023-11-14 22:13:20 Tue Nov UTC"
        )))
    );

    assert_eq!(
        run(
            &mut reg,
            b"export",
            &["TZ=Asia/Tokyo"],
            &mut state,
            &mut world
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        run(
            &mut reg,
            b"strftime",
            &["-s", "tokyo_fmt", "%F %T %z %Z", "0"],
            &mut state,
            &mut world
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        get_var(&state, "tokyo_fmt"),
        Some(Value::Scalar(SmallBytes::from(
            "1970-01-01 09:00:00 +0900 JST"
        )))
    );

    assert_eq!(
        run(
            &mut reg,
            b"strftime",
            &["-r", "-s", "parsed_ts", "%F %T", "2023-11-14 22:13:20"],
            &mut state,
            &mut world
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        get_var(&state, "parsed_ts"),
        Some(Value::Scalar(SmallBytes::from("1700000000")))
    );

    assert_eq!(
        run(
            &mut reg,
            b"sysopen",
            &["-r", "-u", "rfd", "/data.bin"],
            &mut state,
            &mut world
        ),
        ExitStatus::SUCCESS
    );
    let Some(Value::Scalar(fd_sb)) = get_var(&state, "rfd") else {
        panic!("expected scalar fd");
    };
    let fd_str = String::from_utf8_lossy(fd_sb.as_bytes()).into_owned();
    assert_eq!(
        run(
            &mut reg,
            b"sysread",
            &["-i", &fd_str, "-c", "nread", "buf"],
            &mut state,
            &mut world
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        get_var(&state, "buf"),
        Some(Value::Scalar(SmallBytes::from("0123456789")))
    );
    assert_eq!(get_var(&state, "nread"), Some(Value::Integer(10)));
    assert_eq!(
        run(
            &mut reg,
            b"zsystem",
            &["supports", "flock"],
            &mut state,
            &mut world
        ),
        ExitStatus::SUCCESS
    );
}

#[test]
fn fc_history_functions_getopts_disable_and_job_builtins() {
    let mut reg = BuiltinRegistry::new();
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = MockWorld::new();

    state.session.history.push(1_700_000_000, "echo first");
    state.session.history.push(1_700_000_010, "echo second");
    assert_eq!(
        run(
            &mut reg,
            b"history",
            &["-nr", "1", "2"],
            &mut state,
            &mut world
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(world.stdout_bytes(), b"echo second\necho first\n");

    assert_eq!(
        run(
            &mut reg,
            b"fc",
            &["-W", "/hist.txt"],
            &mut state,
            &mut world
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        world.virtual_file("/hist.txt"),
        Some(b"echo first\necho second\n".as_slice())
    );

    assert_eq!(
        run(
            &mut reg,
            b"functions",
            &["-Uz", "alpha_fn", "beta_fn"],
            &mut state,
            &mut world
        ),
        ExitStatus::SUCCESS
    );
    let mut w_fn = MockWorld::new();
    assert_eq!(
        run(
            &mut reg,
            b"functions",
            &["+", "-m", "alpha*"],
            &mut state,
            &mut w_fn
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(w_fn.stdout_bytes(), b"alpha_fn\n");

    assert_eq!(
        run(&mut reg, b"disable", &["echo"], &mut state, &mut world),
        ExitStatus::SUCCESS
    );
    assert!(state.core.disabled_builtins.contains(b"echo".as_slice()));
    assert_eq!(
        run(&mut reg, b"enable", &["echo"], &mut state, &mut world),
        ExitStatus::SUCCESS
    );
    assert!(!state.core.disabled_builtins.contains(b"echo".as_slice()));

    let mut parsed = Vec::new();
    while run(
        &mut reg,
        b"getopts",
        &[":ab:", "opt", "-ab", "hello", "tail"],
        &mut state,
        &mut world,
    )
    .is_success()
    {
        let opt = match get_var(&state, "opt") {
            Some(Value::Scalar(s)) => String::from_utf8_lossy(s.as_bytes()).into_owned(),
            _ => String::new(),
        };
        let arg = match get_var(&state, "OPTARG") {
            Some(Value::Scalar(s)) => String::from_utf8_lossy(s.as_bytes()).into_owned(),
            _ => String::new(),
        };
        parsed.push((opt, arg));
    }
    assert_eq!(
        parsed,
        vec![
            ("a".to_owned(), String::new()),
            ("b".to_owned(), "hello".to_owned()),
        ]
    );

    let mut w_vared = MockWorld::new();
    w_vared.set_stdin(b"edited_value\n");
    assert_eq!(
        run(
            &mut reg,
            b"vared",
            &["-c", "my_line"],
            &mut state,
            &mut w_vared
        ),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        get_var(&state, "my_line"),
        Some(Value::Scalar(SmallBytes::from("edited_value")))
    );

    let jid = state
        .session
        .jobs
        .insert(Pgid(55), vec![Pid(55)], SmallBytes::from("sleep 1"), true);
    state
        .session
        .jobs
        .update_state(jid, JobState::Stopped(Signal::TSTP));
    assert_eq!(
        run(&mut reg, b"bg", &["%1"], &mut state, &mut world),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        state.session.jobs.get(jid).unwrap().state,
        JobState::Running
    );
    assert_eq!(
        run(&mut reg, b"disown", &["%1"], &mut state, &mut world),
        ExitStatus::SUCCESS
    );
    assert!(state.session.jobs.is_empty());

    let mut w_misc = MockWorld::new();
    assert_eq!(
        run(&mut reg, b"times", &[], &mut state, &mut w_misc),
        ExitStatus::SUCCESS
    );
    assert_eq!(w_misc.stdout_bytes(), b"0m0.00s 0m0.00s\n0m0.00s 0m0.00s\n");
}
