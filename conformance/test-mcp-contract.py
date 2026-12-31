#!/usr/bin/env python3
"""Standalone CI-safe MCP contract and semantic regression suite for osh-blood."""

import argparse
import json
import os
import stat
import subprocess
import sys
import tempfile


def call_tool(req_id: int, name: str, arguments: dict | None = None) -> str:
    params: dict = {"name": name}
    if arguments is not None:
        params["arguments"] = arguments
    return json.dumps({"jsonrpc": "2.0", "id": req_id, "method": "tools/call", "params": params}) + "\n"


def init_handshake(req_id: int = 0) -> str:
    return (
        json.dumps({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "test-mcp-contract", "version": "0.1"},
            },
        })
        + "\n"
        + json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"})
        + "\n"
    )


def run_mcp(osh_bin: str, args: list[str], payload: str, timeout: int = 20) -> tuple[list[dict], str, int]:
    proc = subprocess.run(
        [osh_bin, "mcp", *args],
        input=init_handshake(0) + payload,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=timeout,
    )
    msgs = [json.loads(line) for line in proc.stdout.splitlines() if line.strip() and json.loads(line).get("id") != 0]
    return msgs, proc.stderr, proc.returncode


def check_write_policy(osh_bin: str) -> None:
    with tempfile.TemporaryDirectory(prefix="osh_mcp_pol_") as td:
        allowed = os.path.join(td, "allowed")
        blocked = os.path.join(td, "blocked")
        os.makedirs(allowed)
        os.makedirs(blocked)
        target_a = os.path.join(blocked, "a.txt")
        target_b = os.path.join(blocked, "b.txt")
        victim = os.path.join(blocked, "victim.txt")
        with open(victim, "w", encoding="utf-8") as f:
            f.write("keep")

        # 1. Zsh multios under --allow-write-dir
        payload = call_tool(1, "exec", {"shell": "zsh", "command": f"print x >{target_a} >{target_b}"})
        msgs, _, rc = run_mcp(osh_bin, ["zsh", f"--allow-write-dir={allowed}"], payload)
        assert rc == 0 and len(msgs) == 1, f"multios rc={rc} msgs={msgs}"
        sc = msgs[0]["result"]["structuredContent"]
        assert sc.get("policy_denied") or sc.get("exit_code", 0) != 0, f"multios bypassed: {sc}"
        assert not os.path.exists(target_a) and not os.path.exists(target_b), "multios created blocked file"

        # 2. sysopen -w under --no-write-redir
        so_path = os.path.join(blocked, "sysopen.txt")
        payload = call_tool(1, "exec", {"shell": "zsh", "command": f"zmodload zsh/system; sysopen -w -c -u fd {so_path}"})
        msgs, _, rc = run_mcp(osh_bin, ["zsh", "--no-write-redir"], payload)
        assert rc == 0 and len(msgs) == 1
        sc = msgs[0]["result"]["structuredContent"]
        assert sc.get("policy_denied") and not os.path.exists(so_path), f"sysopen bypassed: {sc}"

        # 3. history -w under --no-write-redir
        hist_path = os.path.join(blocked, "hist.txt")
        payload = call_tool(1, "exec", {"shell": "bash", "command": f"history -w {hist_path}"})
        msgs, _, rc = run_mcp(osh_bin, ["bash", "--no-write-redir"], payload)
        assert rc == 0 and len(msgs) == 1
        sc = msgs[0]["result"]["structuredContent"]
        assert sc.get("policy_denied") and not os.path.exists(hist_path), f"history -w bypassed: {sc}"

        # 4. zf_rm under --no-write-redir
        payload = call_tool(1, "exec", {"shell": "zsh", "command": f"zmodload zsh/files; zf_rm {victim}"})
        msgs, _, rc = run_mcp(osh_bin, ["zsh", "--no-write-redir"], payload)
        assert rc == 0 and len(msgs) == 1
        sc = msgs[0]["result"]["structuredContent"]
        assert sc.get("policy_denied") and os.path.exists(victim), f"zf_rm bypassed: {sc}"
    print("  [PASS] write_policy (multios, sysopen -w, history -w, zf_rm)")


def check_max_response_bytes(osh_bin: str) -> None:
    cmd = "python3 -c 'print(\"x\" * 1048576)'"
    payload = call_tool(1, "exec", {"shell": "bash", "command": cmd})
    proc = subprocess.run(
        [osh_bin, "mcp", "bash", "--max-response-bytes=2000"],
        input=init_handshake(0) + payload,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=20,
    )
    assert proc.returncode == 0, f"cap rc={proc.returncode} err={proc.stderr}"
    lines = [l for l in proc.stdout.splitlines() if l.strip() and json.loads(l).get("id") == 1]
    assert len(lines) == 1, f"expected 1 response line, got {len(lines)}"
    raw_len = len(lines[0].encode("utf-8")) + 1
    assert raw_len <= 2000, f"response line exceeded cap: {raw_len} > 2000"
    msg = json.loads(lines[0])
    assert msg["id"] == 1
    sc = msg["result"]["structuredContent"]
    assert sc.get("stdout_truncated") or sc.get("truncated"), f"missing truncated flag: {sc}"
    print(f"  [PASS] max_response_bytes (1MiB stdout -> {raw_len}B <= 2000B)")


def check_overlapping_resets(osh_bin: str) -> None:
    payload = (
        call_tool(1, "exec", {"shell": "bash", "command": "sleep 0.3; echo done"})
        + call_tool(2, "reset", {})
        + call_tool(3, "reset", {})
    )
    msgs, stderr, rc = run_mcp(osh_bin, ["bash"], payload, timeout=20)
    assert rc == 0, f"reset rc={rc} stderr={stderr}"
    ids = sorted(m["id"] for m in msgs if "id" in m)
    assert ids == [1, 2, 3], f"overlapping resets dropped response: ids={ids}"
    print("  [PASS] overlapping_resets (ids=[1, 2, 3])")


EDITION_CAPS: dict[str, set[str]] = {
    "blood": {"audit_truncated_post_cap", "zsh_sysopen_numeric_fd", "modern_mcp_tasks"},
    "rust": set(),
}

CAP_REASONS: dict[str, str] = {
    "audit_truncated_post_cap": "audit entry 'truncated: true' post-cap is currently implemented in osh-blood only",
    "zsh_sysopen_numeric_fd": "sysopen -w -u <numeric_fd> is currently implemented in osh-blood only",
    "modern_mcp_tasks": "MCP 2026-07-28 server/discover and io.modelcontextprotocol/tasks are currently implemented in osh-blood only",
}


def has_cap(edition: str, cap: str) -> bool:
    return cap in EDITION_CAPS.get(edition, set())


def note_cap_skip(cap: str) -> None:
    print(f"  [CAP:blood-only] {cap}: {CAP_REASONS[cap]}")


def check_audit_log(osh_bin: str, edition: str) -> None:
    with tempfile.TemporaryDirectory(prefix="osh_mcp_aud_") as td:
        log_path = os.path.join(td, "audit.jsonl")
        payload = (
            call_tool(1, "exec", {"shell": "bash", "command": "python3 -c 'print(\"a\" * 8192)'"})
            + call_tool(2, "exec", {"shell": "bash", "command": "true", "background": True})
        )
        msgs, stderr, rc = run_mcp(
            osh_bin,
            ["bash", f"--audit-log={log_path}", "--max-response-bytes=2000"],
            payload,
        )
        assert rc == 0 and len(msgs) == 2, f"audit rc={rc} msgs={len(msgs)} err={stderr}"
        mode = stat.S_IMODE(os.stat(log_path).st_mode)
        assert mode == 0o600, f"audit log mode expected 0600, got {oct(mode)}"
        with open(log_path, encoding="utf-8") as f:
            entries = [json.loads(line) for line in f if line.strip()]
        tools = {e.get("tool") for e in entries}
        assert "exec" in tools and "exec_bg" in tools, f"audit missing tools: {entries}"
        exec_entries = [e for e in entries if e.get("tool") == "exec"]
        if has_cap(edition, "audit_truncated_post_cap"):
            assert any(e.get("truncated") is True for e in exec_entries), f"audit truncated not updated post-cap: {exec_entries}"
        else:
            note_cap_skip("audit_truncated_post_cap")

        bad_path = os.path.join(td, "nonexistent_dir", "audit.jsonl")
        msgs2, stderr2, rc2 = run_mcp(osh_bin, ["bash", f"--audit-log={bad_path}"], call_tool(1, "exec", {"command": "echo hi"}))
        assert rc2 == 0 and len(msgs2) == 1
        assert "warning:" in stderr2.lower() and "audit" in stderr2.lower(), f"expected audit warning on stderr, got: {stderr2!r}"
    suffix = " (0600, exec truncated post-cap, exec_bg, stderr warning)" if has_cap(edition, "audit_truncated_post_cap") else " (0600, exec, exec_bg, stderr warning)"
    print(f"  [PASS] audit_log{suffix}")


def check_semantic_regressions(osh_bin: str, edition: str) -> None:
    with tempfile.TemporaryDirectory(prefix="osh_sem_") as td:
        sym = os.path.join(td, "osh")
        os.symlink(os.path.realpath(osh_bin), sym)
        r_dash = subprocess.run([sym, "dash", "-c", "x=abc; echo ${x: -2}"], text=True, capture_output=True)
        assert r_dash.returncode != 0, f"dash substr should fail, got rc=0 out={r_dash.stdout!r}"

        if has_cap(edition, "zsh_sysopen_numeric_fd"):
            r_so = subprocess.run([sym, "zsh", "-c", "zmodload zsh/system; sysopen -w -u 9 /dev/null"], text=True, capture_output=True)
            assert r_so.returncode == 0, f"zsh sysopen -u 9 failed: rc={r_so.returncode} err={r_so.stderr!r}"
        else:
            note_cap_skip("zsh_sysopen_numeric_fd")

        r_src = subprocess.run([sym, "bash", "-c", 'set --; . /dev/null arg; echo "$#"'], text=True, capture_output=True)
        assert r_src.returncode == 0 and r_src.stdout.strip() == "0", f"bash source empty params leaked: rc={r_src.returncode} out={r_src.stdout!r}"
    suffix = " (dash substr, zsh sysopen -u 9, bash source empty params)" if has_cap(edition, "zsh_sysopen_numeric_fd") else " (dash substr, bash source empty params)"
    print(f"  [PASS] semantic_regressions{suffix}")


def check_modern_mcp_and_tasks(osh_bin: str) -> None:
    import select
    import time

    meta = {
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {
            "extensions": {"io.modelcontextprotocol/tasks": {}},
        },
        "io.modelcontextprotocol/clientInfo": {"name": "contract", "version": "0.1"},
    }
    proc = subprocess.Popen(
        [osh_bin, "mcp", "bash"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        bufsize=0,
    )
    buf = bytearray()

    def send(obj: dict) -> None:
        assert proc.stdin is not None
        proc.stdin.write((json.dumps(obj) + "\n").encode("utf-8"))
        proc.stdin.flush()

    def recv_id(target_id: int, timeout: float = 5.0) -> dict:
        assert proc.stdout is not None
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            while b"\n" in buf:
                nl = buf.index(b"\n")
                raw = bytes(buf[:nl])
                del buf[: nl + 1]
                if not raw.strip():
                    continue
                msg = json.loads(raw.decode("utf-8"))
                if msg.get("id") == target_id:
                    return msg
            rlist, _, _ = select.select([proc.stdout.fileno()], [], [], max(0.05, deadline - time.monotonic()))
            if not rlist:
                continue
            chunk = os.read(proc.stdout.fileno(), 65536)
            if not chunk:
                raise AssertionError(f"EOF waiting for id={target_id}")
            buf.extend(chunk)
        raise AssertionError(f"timeout waiting for id={target_id}")

    try:
        send({"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {"_meta": meta}})
        disc = recv_id(1)
        assert "io.modelcontextprotocol/tasks" in disc["result"]["capabilities"].get("extensions", {}), disc

        send({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "exec", "arguments": {"command": "echo task_ok", "background": True}, "_meta": meta},
        })
        created = recv_id(2)["result"]
        assert created.get("resultType") == "task", created
        tid = created["taskId"]
        status = created["status"]
        for poll_i in range(30):
            if status == "completed":
                break
            time.sleep(0.05)
            send({"jsonrpc": "2.0", "id": 100 + poll_i, "method": "tasks/get", "params": {"taskId": tid, "_meta": meta}})
            res = recv_id(100 + poll_i)["result"]
            status = res["status"]
        assert status == "completed", f"task did not complete: {status}"

        send({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "exec", "arguments": {"command": "sleep 30", "background": True}, "_meta": meta},
        })
        tid2 = recv_id(3)["result"]["taskId"]
        send({"jsonrpc": "2.0", "id": 4, "method": "tasks/cancel", "params": {"taskId": tid2, "_meta": meta}})
        cancelled = recv_id(4)["result"]
        assert cancelled["status"] == "cancelled", cancelled

        assert proc.stdin is not None
        proc.stdin.close()
        assert proc.wait(timeout=5) == 0
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
    print("  [PASS] modern_mcp_and_tasks (2026-07-28 server/discover, task create/get/complete/cancel)")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--osh", required=True, help="Path to osh binary")
    parser.add_argument(
        "--edition",
        choices=("blood", "rust"),
        default="blood",
        help="Target osh edition (default: blood)",
    )
    args = parser.parse_args()
    print(f"MCP Contract & Regression Suite (edition={args.edition}, osh={args.osh})")
    passed = 0
    total = 0
    check_write_policy(args.osh)
    passed += 1
    total += 1
    check_max_response_bytes(args.osh)
    passed += 1
    total += 1
    check_overlapping_resets(args.osh)
    passed += 1
    total += 1
    check_audit_log(args.osh, args.edition)
    passed += 1
    total += 1
    check_semantic_regressions(args.osh, args.edition)
    passed += 1
    total += 1
    total += 1
    if has_cap(args.edition, "modern_mcp_tasks"):
        check_modern_mcp_and_tasks(args.osh)
        passed += 1
    else:
        note_cap_skip("modern_mcp_tasks")
    print(f"Total: {passed}/{total} contract checks passed (edition={args.edition})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
