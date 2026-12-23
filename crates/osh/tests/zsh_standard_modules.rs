#![forbid(unsafe_code)]

//! Wave 13 end-to-end integration tests for all 8 remaining Zsh standard modules:
//! `zsh/watch`, `zsh/attr`, `zsh/clone`, `zsh/net/tcp`, `zsh/net/socket`,
//! `zsh/zftp`, `zsh/curses`, and `zsh/db/gdbm`.

use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

const OSH_BIN: &str = env!("CARGO_BIN_EXE_osh");

fn make_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("osh-w13-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn run_zsh(script: &str) -> Output {
    Command::new(OSH_BIN)
        .args(["zsh", "-fc", script])
        .output()
        .expect("run osh zsh")
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("local_addr").port()
}

#[test]
fn zsh_watch_ties_and_log_loads_module() {
    let out = run_zsh(
        r#"
WATCH=all
echo "watch=${watch[*]}"
watch=(notme root)
echo "WATCH=$WATCH"
log
zmodload -e zsh/watch; echo "loaded=$?"
zmodload -lF zsh/watch
"#,
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("watch=all\n"), "stdout: {stdout}");
    assert!(stdout.contains("WATCH=notme:root\n"), "stdout: {stdout}");
    assert!(stdout.contains("loaded=0\n"), "stdout: {stdout}");
    assert!(stdout.contains("+b:log\n"), "stdout: {stdout}");
    assert!(stdout.contains("+p:WATCH\n"), "stdout: {stdout}");
    assert!(stdout.contains("+p:watch\n"), "stdout: {stdout}");
}

#[test]
fn zsh_attr_xattr_roundtrip() {
    let dir = make_temp_dir("attr");
    let file = dir.join("sample.txt");
    fs::write(&file, b"data").expect("write file");
    let script = format!(
        r#"
zmodload zsh/attr
f={file:?}
if ! zsetattr "$f" user.osh_k1 "val1" 2>/tmp/osh-attr-err; then
  echo "UNSUPPORTED"
  exit 0
fi
zsetattr "$f" user.osh_k2 "val2"
zgetattr "$f" user.osh_k1
zgetattr "$f" user.osh_k2 outv
echo "outv=$outv"
zlistattr "$f" attrs
echo "type=${{(t)attrs}} count=${{#attrs}}"
zdelattr "$f" user.osh_k1
zgetattr "$f" user.osh_k1 2>/dev/null; echo "after_del=$?"
"#,
    );
    let out = run_zsh(&script);
    let _ = fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    if stdout.trim() == "UNSUPPORTED" {
        return;
    }
    assert!(stdout.contains("val1\n"), "stdout: {stdout}");
    assert!(stdout.contains("outv=val2\n"), "stdout: {stdout}");
    assert!(stdout.contains("type=array count=2\n"), "stdout: {stdout}");
    assert!(stdout.contains("after_del=1\n"), "stdout: {stdout}");
}

#[test]
fn zsh_clone_errors_and_pty_spawn() {
    let out = run_zsh(
        r#"
zmodload zsh/clone
clone 2>&1; echo "noarg=$?"
clone /nonexistent/tty 2>&1; echo "bad=$?"
"#,
    );
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("noarg=1\n"), "stdout: {stdout}");
    assert!(stdout.contains("bad=1\n"), "stdout: {stdout}");

    let py = r#"
import os, pty, select, subprocess, sys, time
osh = sys.argv[1]
master, slave = pty.openpty()
slave_name = os.ttyname(slave)
script = f'''
zmodload zsh/clone
clone {slave_name}
if (( $? == 0 && $! == 0 )); then
  print "CLONED_OK"
  exit 0
fi
print "PARENT_PID=$!"
wait $! 2>/dev/null
'''
proc = subprocess.Popen(
    [osh, "zsh", "-fc", script],
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    text=True,
)
buf = b""
deadline = time.time() + 5.0
while time.time() < deadline and b"CLONED_OK" not in buf:
    r, _, _ = select.select([master], [], [], 0.2)
    if r:
        try:
            chunk = os.read(master, 4096)
            if not chunk:
                break
            buf += chunk
        except OSError:
            break
stdout, stderr = proc.communicate(timeout=10)
os.close(slave)
os.close(master)
print("PARENT_OUT=" + stdout.strip())
print("CHILD_OUT=" + buf.decode("utf-8", "replace").strip())
assert proc.returncode == 0, f"rc={proc.returncode} err={stderr}"
assert "PARENT_PID=" in stdout, stdout
assert "CLONED_OK" in buf.decode("utf-8", "replace"), buf
"#;
    let pty_out = Command::new("python3")
        .args(["-c", py, OSH_BIN])
        .output()
        .expect("run python pty clone test");
    assert!(
        pty_out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&pty_out.stdout),
        String::from_utf8_lossy(&pty_out.stderr)
    );
}

#[test]
fn zsh_net_tcp_loopback_roundtrip() {
    let port = free_port();
    let script = format!(
        r#"
zmodload zsh/net/tcp
ztcp -l 0 2>/dev/null; echo "zero_rc=$?"
ztcp -l {port}
lfd=$REPLY
ztcp -L
ztcp 127.0.0.1 {port}
cfd=$REPLY
ztcp -a "$lfd"
afd=$REPLY
print -u "$cfd" "hello_tcp"
read -r -u "$afd" line
echo "got=$line"
ztcp -c "$cfd"
ztcp -c "$afd"
ztcp -c "$lfd"
echo "after_close:"
ztcp -L
"#
    );
    let out = run_zsh(&script);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("zero_rc=1\n"), "stdout: {stdout}");
    assert!(
        stdout.contains(&format!(" L 0.0.0.0 {port} ")),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("got=hello_tcp\n"), "stdout: {stdout}");
    assert!(stdout.ends_with("after_close:\n"), "stdout: {stdout}");
}

#[test]
fn zsh_net_socket_unix_roundtrip() {
    let dir = make_temp_dir("sock");
    let sock = dir.join("test.sock");
    let script = format!(
        r#"
zmodload zsh/net/socket
sock={sock:?}
zsocket -l -d 15 "$sock"
lfd=$REPLY
zsocket -d 16 "$sock"
cfd=$REPLY
zsocket -a -d 17 "$lfd"
afd=$REPLY
print -u "$cfd" "hello_unix"
read -r -u "$afd" line
echo "lfd=$lfd cfd=$cfd afd=$afd got=$line"
exec 15>&- 16>&- 17>&-
"#
    );
    let out = run_zsh(&script);
    let _ = fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout, "lfd=15 cfd=16 afd=17 got=hello_unix\n");
}

#[test]
fn zsh_zftp_talks_to_local_ftp_server() {
    let py = r#"
import os, socket, subprocess, sys, threading

osh = sys.argv[1]
files = {"hello.txt": b"hello from ftp\n"}
cwd = "/"

srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", 0))
port = srv.getsockname()[1]
srv.listen(4)

def handle_client(conn):
    global cwd
    data_srv = None
    f = conn.makefile("r", encoding="utf-8", errors="replace", newline="\r\n")
    def send(msg):
        conn.sendall((msg + "\r\n").encode("utf-8"))
    send("220 osh-test-ftp ready")
    for raw in f:
        line = raw.strip()
        if not line:
            continue
        parts = line.split(" ", 1)
        cmd = parts[0].upper()
        arg = parts[1] if len(parts) > 1 else ""
        if cmd == "USER":
            send("331 password required")
        elif cmd == "PASS":
            send("230 logged in")
        elif cmd == "SYST":
            send("215 UNIX Type: L8")
        elif cmd == "PWD":
            send(f'257 "{cwd}" is current directory')
        elif cmd == "CWD":
            cwd = arg if arg.startswith("/") else "/" + arg
            send("250 directory changed")
        elif cmd == "NOOP":
            send("200 OK")
        elif cmd == "TYPE":
            send(f"200 Type set to {arg}")
        elif cmd == "SIZE":
            data = files.get(arg)
            if data is None:
                send("550 not found")
            else:
                send(f"213 {len(data)}")
        elif cmd == "PASV":
            data_srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            data_srv.bind(("127.0.0.1", 0))
            data_srv.listen(1)
            dp = data_srv.getsockname()[1]
            send(f"227 Entering Passive Mode (127,0,0,1,{dp >> 8},{dp & 255}).")
        elif cmd == "NLST":
            send("150 opening data")
            dconn, _ = data_srv.accept()
            dconn.sendall(("\n".join(sorted(files.keys())) + "\n").encode("utf-8"))
            dconn.close()
            data_srv.close()
            data_srv = None
            send("226 transfer complete")
        elif cmd == "RETR":
            data = files.get(arg, b"")
            send("150 opening data")
            dconn, _ = data_srv.accept()
            dconn.sendall(data)
            dconn.close()
            data_srv.close()
            data_srv = None
            send("226 transfer complete")
        elif cmd == "STOR":
            send("150 opening data")
            dconn, _ = data_srv.accept()
            chunks = []
            while True:
                c = dconn.recv(4096)
                if not c:
                    break
                chunks.append(c)
            files[arg] = b"".join(chunks)
            dconn.close()
            data_srv.close()
            data_srv = None
            send("226 transfer complete")
        elif cmd == "QUIT":
            send("221 bye")
            break
        else:
            send("500 unknown")
    conn.close()

def serve():
    conn, _ = srv.accept()
    handle_client(conn)
    srv.close()

t = threading.Thread(target=serve, daemon=True)
t.start()

script = f'''
zmodload zsh/zftp
echo "session=$(zftp session)"
zftp params 127.0.0.1:{port} u p
zftp params
zftp open
echo "host=$ZFTP_HOST user=$ZFTP_USER pwd=$ZFTP_PWD"
zftp test; echo "test_rc=$?"
zftp binary
echo "type=$ZFTP_TYPE"
echo "size=$(zftp size hello.txt)"
zftp get hello.txt
print -n "uploaded" | zftp put up.txt
zftp ls
zftp close
zftp test; echo "after_close_test=$?"
'''
proc = subprocess.run([osh, "zsh", "-fc", script], capture_output=True, text=True, timeout=10)
t.join(timeout=2)
print(proc.stdout)
assert proc.returncode == 0, f"rc={proc.returncode} err={proc.stderr}"
assert "session=default\n" in proc.stdout, proc.stdout
assert "****\n" in proc.stdout, proc.stdout
assert "host=127.0.0.1 user=u pwd=/\n" in proc.stdout, proc.stdout
assert "test_rc=0\n" in proc.stdout, proc.stdout
assert "type=I\n" in proc.stdout, proc.stdout
assert "size=15\n" in proc.stdout, proc.stdout
assert "hello from ftp\n" in proc.stdout, proc.stdout
assert "up.txt\n" in proc.stdout, proc.stdout
assert "after_close_test=1\n" in proc.stdout, proc.stdout
assert files["up.txt"] == b"uploaded", files
"#;
    let out = Command::new("python3")
        .args(["-c", py, OSH_BIN])
        .output()
        .expect("run python ftp test");
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn zsh_curses_windows_and_params() {
    let out = run_zsh(
        r#"
zmodload zsh/curses
echo "pre_colors=$ZCURSES_COLORS pre_pairs=$ZCURSES_COLOR_PAIRS"
zcurses version 2>&1; echo "bad_sub=$?"
zcurses init
echo "init_colors=$ZCURSES_COLORS init_pairs=$ZCURSES_COLOR_PAIRS"
zcurses addwin w1 5 10 0 0
echo "wins=${zcurses_windows[*]}"
zcurses move w1 1 2
zcurses attr w1 +bold green/black
zcurses string w1 "hi"
zcurses position w1 pos
echo "pos=${pos[*]}"
zcurses move w1 1 2
zcurses querychar w1 qc
echo "qc=${qc[*]}"
zcurses border w1
zcurses clear w1
zcurses delwin w1
zcurses end
echo "attrs=${zcurses_attrs[*]}"
echo "colors_cnt=${#zcurses_colors} keys_cnt=${#zcurses_keycodes}"
unset ZCURSES_COLORS 2>/dev/null; echo "unset_ro=$?"
"#,
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("pre_colors=0 pre_pairs=0\n"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("bad_sub=1\n"), "stdout: {stdout}");
    assert!(
        stdout.contains("init_colors=8 init_pairs=64\n"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("wins=stdscr w1\n"), "stdout: {stdout}");
    assert!(stdout.contains("pos=1 4 0 0 5 10\n"), "stdout: {stdout}");
    assert!(
        stdout.contains("qc=h green/black bold\n"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("unset_ro=1\n"), "stdout: {stdout}");
}

#[test]
fn zsh_db_gdbm_persistence_and_local_scope() {
    let dir = make_temp_dir("gdbm");
    let db = dir.join("test.gdbm");
    let script = format!(
        r#"
zmodload zsh/db/gdbm
f={db:?}
ztie -d db/gdbm -f "$f" myh
echo "type=${{(t)myh}} tied=${{zgdbm_tied[*]}}"
zgdbmpath myh; echo "path=$REPLY"
myh[k1]=v1
myh[漢字]=漢字
knull="a"$'\0'"b"
myh[$knull]=$knull
zuntie myh
ztie -r -d db/gdbm -f "$f" ro
echo "ro_k1=${{ro[k1]}} ro_uni=${{ro[漢字]}}"
[[ "${{ro[$knull]}}" = "$knull" ]] && echo "nul_ok"
zuntie ro 2>/dev/null; echo "untie_ro_no_u=$?"
zuntie -u ro
echo "tied_after=${{#zgdbm_tied}}"
unset zgdbm_tied 2>/dev/null; echo "unset_tied=$?"
"#
    );
    let out = run_zsh(&script);
    let _ = fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("type=association-special tied=myh\n"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("test.gdbm\n"), "stdout: {stdout}");
    assert!(
        stdout.contains("ro_k1=v1 ro_uni=漢字\n"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("nul_ok\n"), "stdout: {stdout}");
    assert!(stdout.contains("untie_ro_no_u=1\n"), "stdout: {stdout}");
    assert!(stdout.contains("tied_after=0\n"), "stdout: {stdout}");
    assert!(stdout.contains("unset_tied=1\n"), "stdout: {stdout}");
}
