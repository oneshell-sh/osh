#!/usr/bin/env python3
"""Stdlib-only verification driver for osh (Rust) (CLI, PTY, MCP, doctor, cleanup)."""

import argparse
import codecs
import fcntl
import json
import os
import pty
import select
import shutil
import signal
import struct
import subprocess
import sys
import termios
import time
from pathlib import Path

SCRATCH_PREFIX = "/var/tmp/osh-verify-scratch-"


def isolated_env(scratch: Path) -> dict[str, str]:
    home = scratch / "home"
    tmp = scratch / "tmp"
    cache = scratch / "cache"
    for d in (home, tmp, cache):
        d.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    env.update(
        {
            "HOME": str(home),
            "ZDOTDIR": str(home),
            "TMPDIR": str(tmp),
            "XDG_CACHE_HOME": str(cache),
            "TERM": "xterm-256color",
        }
    )
    return env


def ensure_scratch(path_str: str | None) -> Path:
    if path_str:
        p = Path(path_str).resolve()
    else:
        p = Path(f"{SCRATCH_PREFIX}{os.getpid()}-{int(time.time() * 1000)}")
    if not str(p).startswith(SCRATCH_PREFIX):
        raise SystemExit(f"refusing scratch path outside {SCRATCH_PREFIX}*: {p}")
    p.mkdir(parents=True, exist_ok=True)
    return p


def mcp_exchange(bin_path: str, env: dict[str, str], requests: list[dict], flags: list[str], timeout: float) -> tuple[list[dict], str, int]:
    payload = "\n".join(json.dumps(r) for r in requests) + "\n"
    proc = subprocess.run(
        [bin_path, "mcp", *flags],
        input=payload,
        text=True,
        capture_output=True,
        env=env,
        timeout=timeout,
    )
    responses = []
    for line in proc.stdout.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            responses.append(json.loads(line))
        except json.JSONDecodeError:
            pass
    return responses, proc.stderr, proc.returncode


def cmd_doctor(args: argparse.Namespace) -> int:
    bin_path = os.path.abspath(args.bin)
    if not os.path.isfile(bin_path) or not os.access(bin_path, os.X_OK):
        print(json.dumps({"ok": False, "check": "executable", "bin": bin_path}))
        return 1
    scratch = ensure_scratch(args.scratch)
    env = isolated_env(scratch)
    checks: dict[str, dict] = {}

    def record(name: str, ok: bool, detail: str) -> bool:
        checks[name] = {"ok": ok, "detail": detail.strip()[:300]}
        return ok

    ok = True
    try:
        v = subprocess.run([bin_path, "--version"], text=True, capture_output=True, env=env, timeout=10)
        ok &= record("version", v.returncode == 0 and bool(v.stdout.strip()), v.stdout or v.stderr)
        d = subprocess.run([bin_path, "doctor"], text=True, capture_output=True, env=env, timeout=10)
        ok &= record("doctor", d.returncode == 0, d.stdout or d.stderr)
        z = subprocess.run([bin_path, "zsh", "-c", "echo ok"], text=True, capture_output=True, env=env, timeout=10)
        ok &= record("zsh_echo", z.returncode == 0 and z.stdout.strip() == "ok", z.stdout or z.stderr)
        resps, err, rc = mcp_exchange(
            bin_path,
            env,
            [
                {
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2024-11-05",
                        "capabilities": {},
                        "clientInfo": {"name": "verify-osh", "version": "1"},
                    },
                }
            ],
            [],
            10.0,
        )
        init_ok = rc == 0 and any(
            r.get("id") == 1 and "protocolVersion" in r.get("result", {}) for r in resps
        )
        ok &= record("mcp_initialize", init_ok, json.dumps(resps)[:300] if resps else err)
    finally:
        if not args.scratch:
            shutil.rmtree(scratch, ignore_errors=True)

    print(json.dumps({"ok": bool(ok), "bin": bin_path, "checks": checks}, indent=2))
    return 0 if ok else 1


def cmd_cli(args: argparse.Namespace) -> int:
    bin_path = os.path.abspath(args.bin)
    scratch = ensure_scratch(args.scratch)
    env = isolated_env(scratch)
    ev_dir = Path(args.evidence) / args.feature
    ev_dir.mkdir(parents=True, exist_ok=True)
    ts = int(time.time() * 1000)
    cmd = [bin_path, args.dialect, "-c", args.cmd]
    proc = subprocess.run(cmd, text=True, capture_output=True, env=env, cwd=str(scratch), timeout=args.timeout)
    record = {
        "feature": args.feature,
        "command": cmd,
        "dialect": args.dialect,
        "exit_code": proc.returncode,
        "stdout": proc.stdout,
        "stderr": proc.stderr,
    }
    json_path = ev_dir / f"cli-{ts}.json"
    txt_path = ev_dir / f"cli-{ts}.txt"
    json_path.write_text(json.dumps(record, indent=2) + "\n")
    txt_path.write_text(f"$ {' '.join(cmd)}\nexit={proc.returncode}\n--- stdout ---\n{proc.stdout}\n--- stderr ---\n{proc.stderr}\n")
    print(json.dumps({"evidence": str(json_path), "exit_code": proc.returncode, "stdout": proc.stdout[:300], "stderr": proc.stderr[:300]}))
    return proc.returncode


def cmd_pty(args: argparse.Namespace) -> int:
    bin_path = os.path.abspath(args.bin)
    scratch = ensure_scratch(args.scratch)
    env = isolated_env(scratch)
    ev_dir = Path(args.evidence) / args.feature
    ev_dir.mkdir(parents=True, exist_ok=True)
    ts = int(time.time() * 1000)
    send_bytes = codecs.escape_decode(args.send.encode("utf-8"))[0]

    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(str(scratch))
        os.execve(bin_path, [args.dialect, "-i"], env)

    output = bytearray()
    try:
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 120, 0, 0))

        def drain(max_wait: float, quiet: float = 0.35) -> None:
            end = time.time() + max_wait
            while time.time() < end:
                ready, _, _ = select.select([fd], [], [], 0.1)
                if not ready:
                    if output:
                        break
                    continue
                try:
                    chunk = os.read(fd, 8192)
                except OSError:
                    break
                if not chunk:
                    break
                output.extend(chunk)
                end = time.time() + quiet

        drain(2.5)
        start_len = len(output)
        if send_bytes:
            os.write(fd, send_bytes)
            drain(args.timeout, quiet=0.5)
        try:
            os.write(fd, b"\x03exit\r")
        except OSError:
            pass
        drain(0.5, quiet=0.2)
    finally:
        try:
            os.close(fd)
        except OSError:
            pass
        try:
            wpid, _ = os.waitpid(pid, os.WNOHANG)
            if wpid == 0:
                os.kill(pid, signal.SIGTERM)
                time.sleep(0.15)
                wpid, _ = os.waitpid(pid, os.WNOHANG)
            if wpid == 0:
                os.kill(pid, signal.SIGKILL)
                os.waitpid(pid, 0)
        except ChildProcessError:
            pass

    after_send = output[start_len:].decode("utf-8", errors="replace")
    matched = True if not args.expect else (args.expect in after_send)
    log_path = ev_dir / f"pty-{ts}.log"
    json_path = ev_dir / f"pty-{ts}.json"
    log_path.write_bytes(bytes(output))
    json_path.write_text(
        json.dumps(
            {
                "feature": args.feature,
                "dialect": args.dialect,
                "send": args.send,
                "expect": args.expect,
                "matched": matched,
                "bytes_captured": len(output),
                "after_send_preview": after_send[:400],
            },
            indent=2,
        )
        + "\n"
    )
    print(json.dumps({"evidence": str(json_path), "log": str(log_path), "matched": matched, "bytes_captured": len(output)}))
    return 0 if matched else 1


def cmd_mcp(args: argparse.Namespace) -> int:
    bin_path = os.path.abspath(args.bin)
    scratch = ensure_scratch(args.scratch)
    env = isolated_env(scratch)
    ev_dir = Path(args.evidence) / args.feature
    ev_dir.mkdir(parents=True, exist_ok=True)
    ts = int(time.time() * 1000)
    tool_args = json.loads(args.args)
    requests = [
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "verify-osh", "version": "1"},
            },
        },
        {
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": args.tool, "arguments": tool_args},
        },
    ]
    resps, stderr, rc = mcp_exchange(bin_path, env, requests, args.flag, args.timeout)
    call_resp = next((r for r in resps if r.get("id") == 2), None)
    json_path = ev_dir / f"mcp-{ts}.json"
    json_path.write_text(
        json.dumps(
            {
                "feature": args.feature,
                "flags": args.flag,
                "requests": requests,
                "responses": resps,
                "stderr": stderr,
                "exit_code": rc,
            },
            indent=2,
        )
        + "\n"
    )
    print(json.dumps({"evidence": str(json_path), "exit_code": rc, "response": call_resp}))
    return 0 if (rc == 0 and call_resp is not None) else 1


def cmd_cleanup(args: argparse.Namespace) -> int:
    p = Path(args.scratch).resolve()
    if not str(p).startswith(SCRATCH_PREFIX):
        print(json.dumps({"ok": False, "error": f"refusing path outside {SCRATCH_PREFIX}*: {p}"}))
        return 1
    if p.exists():
        shutil.rmtree(p)
    print(json.dumps({"ok": True, "removed": str(p)}))
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="Verification driver for osh (Rust)")
    sub = parser.add_subparsers(dest="subcmd", required=True)

    p_doc = sub.add_parser("doctor")
    p_doc.add_argument("--bin", required=True)
    p_doc.add_argument("--scratch")
    p_doc.set_defaults(func=cmd_doctor)

    p_cli = sub.add_parser("cli")
    p_cli.add_argument("--bin", required=True)
    p_cli.add_argument("--dialect", required=True, choices=["zsh", "bash", "rbash", "sh", "dash", "ksh"])
    p_cli.add_argument("--cmd", required=True)
    p_cli.add_argument("--evidence", required=True)
    p_cli.add_argument("--feature", required=True)
    p_cli.add_argument("--scratch")
    p_cli.add_argument("--timeout", type=float, default=15.0)
    p_cli.set_defaults(func=cmd_cli)

    p_pty = sub.add_parser("pty")
    p_pty.add_argument("--bin", required=True)
    p_pty.add_argument("--dialect", required=True, choices=["zsh", "bash"])
    p_pty.add_argument("--send", required=True)
    p_pty.add_argument("--expect", default="")
    p_pty.add_argument("--evidence", required=True)
    p_pty.add_argument("--feature", required=True)
    p_pty.add_argument("--scratch")
    p_pty.add_argument("--timeout", type=float, default=5.0)
    p_pty.set_defaults(func=cmd_pty)

    p_mcp = sub.add_parser("mcp")
    p_mcp.add_argument("--bin", required=True)
    p_mcp.add_argument("--tool", required=True, choices=["exec", "inspect", "job", "state", "snapshot", "restore", "snapshots", "reset"])
    p_mcp.add_argument("--args", required=True)
    p_mcp.add_argument("--flag", action="append", default=[])
    p_mcp.add_argument("--evidence", required=True)
    p_mcp.add_argument("--feature", required=True)
    p_mcp.add_argument("--scratch")
    p_mcp.add_argument("--timeout", type=float, default=15.0)
    p_mcp.set_defaults(func=cmd_mcp)

    p_cln = sub.add_parser("cleanup")
    p_cln.add_argument("--scratch", required=True)
    p_cln.set_defaults(func=cmd_cleanup)

    args = parser.parse_args()
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
