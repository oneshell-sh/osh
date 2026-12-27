#!/usr/bin/env python3
"""Black-box acceptance tests for native `osh mcp` stdio JSON-RPC 2.0 server."""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

EXPECTED_TOOLS: dict[str, dict[str, Any]] = {
    "inspect": {"required": ["command"], "props": {"command", "shell"}},
    "exec": {
        "required": ["command"],
        "props": {
            "command",
            "shell",
            "stdin",
            "max_output",
            "timeout_ms",
            "truncate",
            "cwd",
            "env",
            "background",
        },
    },
    "snapshot": {"required": ["name"], "props": {"name", "shell"}},
    "restore": {"required": ["name"], "props": {"name", "shell"}},
    "state": {"required": [], "props": {"include_env", "shell"}},
    "snapshots": {"required": [], "props": {"shell"}},
    "reset": {"required": [], "props": {"shell"}},
    "job": {
        "required": ["action"],
        "props": {
            "action",
            "job_id",
            "stdout_offset",
            "stderr_offset",
            "max_bytes",
            "wait_ms",
        },
    },
}


class McpClient:
    """Line-delimited JSON-RPC 2.0 test driver for native `osh mcp`."""

    def __init__(self, bin_path: str, *extra_args: str) -> None:
        self.cmd = [bin_path, "mcp", *extra_args]
        self.proc = subprocess.Popen(
            self.cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        self._next_id = 1

    def __enter__(self) -> McpClient:
        return self

    def __exit__(self, _exc_type: Any, _exc: Any, _tb: Any) -> None:
        self.close()

    def send_raw(self, line: str) -> None:
        assert self.proc.stdin is not None
        self.proc.stdin.write(line + "\n")
        self.proc.stdin.flush()

    def read_json(self) -> dict[str, Any]:
        assert self.proc.stdout is not None
        line = self.proc.stdout.readline()
        if not line:
            stderr = self.proc.stderr.read() if self.proc.stderr else ""
            raise AssertionError(
                f"MCP server closed stdout unexpectedly (rc={self.proc.poll()}): {stderr.strip()}"
            )
        return json.loads(line)

    def notify(self, method: str, params: Any = None) -> None:
        msg: dict[str, Any] = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        self.send_raw(json.dumps(msg))

    def request_raw(self, req_id: Any, method: str, params: Any = ...) -> dict[str, Any]:
        msg: dict[str, Any] = {"jsonrpc": "2.0", "id": req_id, "method": method}
        if params is not ...:
            msg["params"] = params
        self.send_raw(json.dumps(msg))
        resp = self.read_json()
        assert resp.get("jsonrpc") == "2.0", resp
        assert resp.get("id") == req_id, f"expected id={req_id!r}, got {resp.get('id')!r}: {resp}"
        return resp

    def request(self, method: str, params: Any = ...) -> dict[str, Any]:
        req_id = self._next_id
        self._next_id += 1
        resp = self.request_raw(req_id, method, params)
        assert "error" not in resp, f"unexpected JSON-RPC error for {method}: {resp}"
        assert "result" in resp, f"missing result for {method}: {resp}"
        return resp["result"]

    def initialize(self, protocol_version: str = "2025-03-26") -> dict[str, Any]:
        res = self.request(
            "initialize",
            {
                "protocolVersion": protocol_version,
                "capabilities": {},
                "clientInfo": {"name": "test_osh_mcp", "version": "0.1.0"},
            },
        )
        self.notify("notifications/initialized")
        return res

    def call_tool(self, name: str, arguments: dict[str, Any] | None = None) -> dict[str, Any]:
        params: dict[str, Any] = {"name": name}
        if arguments is not None:
            params["arguments"] = arguments
        return self.request("tools/call", params)

    def close(self, timeout: float = 5.0) -> int:
        if self.proc.poll() is None:
            if self.proc.stdin and not self.proc.stdin.closed:
                self.proc.stdin.close()
            try:
                self.proc.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
                raise AssertionError("MCP server did not exit cleanly on stdin EOF")
        return self.proc.returncode


def assert_tool_result(
    res: dict[str, Any],
    *,
    expect_error: bool,
) -> dict[str, Any]:
    assert res.get("isError") is expect_error, f"expected isError={expect_error}, got {res}"
    content = res.get("content")
    assert isinstance(content, list) and len(content) == 1, res
    assert content[0].get("type") == "text", res
    sc = res.get("structuredContent")
    assert isinstance(sc, dict), res
    for forbidden in ("schema", "id", "op"):
        assert forbidden not in sc, f"unexpected legacy key {forbidden!r} in {sc}"
    assert json.loads(content[0]["text"]) == sc, f"text/structuredContent mismatch: {res}"
    return sc


def exact_child_pids(parent_pid: int) -> list[int]:
    """Return exact OS child PIDs of `parent_pid` without name-based matching."""
    proc_dir = Path("/proc")
    if proc_dir.is_dir():
        children: list[int] = []
        for entry in proc_dir.iterdir():
            if not entry.name.isdigit():
                continue
            try:
                stat_text = (entry / "stat").read_text()
            except OSError:
                continue
            rparen = stat_text.rfind(")")
            if rparen == -1:
                continue
            fields = stat_text[rparen + 2 :].split()
            if len(fields) >= 2 and int(fields[1]) == parent_pid:
                children.append(int(entry.name))
        return children

    ps = subprocess.run(
        ["ps", "-eo", "pid=,ppid="],
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=True,
    )
    children = []
    for line in ps.stdout.splitlines():
        parts = line.split()
        if len(parts) == 2 and parts[0].isdigit() and parts[1].isdigit():
            if int(parts[1]) == parent_pid:
                children.append(int(parts[0]))
    return children


def is_pid_alive(pid: int) -> bool:
    proc_stat = Path(f"/proc/{pid}/stat")
    if Path("/proc").is_dir():
        try:
            stat_text = proc_stat.read_text()
        except OSError:
            return False
        rparen = stat_text.rfind(")")
        if rparen != -1:
            fields = stat_text[rparen + 2 :].split()
            if fields and fields[0] == "Z":
                return False
        return True
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


def test_handshake_and_tools_list(bin_path: str) -> None:
    with McpClient(bin_path) as client:
        init = client.initialize("2025-03-26")
        assert init.get("protocolVersion") in ("2025-03-26", "2024-11-05"), init
        assert "tools" in init.get("capabilities", {}), init
        assert init.get("serverInfo", {}).get("name") == "osh-mcp", init
        instr = init.get("instructions")
        assert isinstance(instr, str) and "job" in instr and "snapshot" in instr, init

        # `notifications/initialized` must emit no response; `ping` must be the next message.
        pong = client.request("ping")
        assert pong == {}, pong

        tools_res = client.request("tools/list")
        tools = tools_res.get("tools")
        assert isinstance(tools, list), tools_res
        by_name = {t["name"]: t for t in tools}
        assert set(by_name.keys()) == set(EXPECTED_TOOLS.keys()), by_name.keys()

        for name, spec in EXPECTED_TOOLS.items():
            schema = by_name[name].get("inputSchema")
            assert isinstance(schema, dict), by_name[name]
            assert schema.get("type") == "object", (name, schema)
            assert schema.get("additionalProperties") is False, (name, schema)
            assert schema.get("required") == spec["required"], (name, schema)
            props = schema.get("properties")
            assert isinstance(props, dict) and set(props.keys()) == spec["props"], (name, schema)

        for name in EXPECTED_TOOLS:
            if name == "job":
                continue
            assert by_name[name]["inputSchema"]["properties"]["shell"]["enum"] == [
                "zsh",
                "bash",
                "sh",
                "dash",
            ], (name, by_name[name])
        assert (
            by_name["state"]["description"]
            == "Return current shell, cwd, last exit code, functions, aliases, and optional env."
        )
        assert by_name["exec"]["inputSchema"]["properties"]["truncate"]["enum"] == [
            "head",
            "tail",
            "middle",
        ]
        assert by_name["snapshot"]["inputSchema"]["properties"]["name"]["minLength"] == 1
        assert by_name["restore"]["inputSchema"]["properties"]["name"]["minLength"] == 1
    print("PASS test_handshake_and_tools_list")


def test_inspect(bin_path: str) -> None:
    with McpClient(bin_path) as client:
        client.initialize()
        ok_res = client.call_tool("inspect", {"command": "echo $(ls -la)"})
        sc = assert_tool_result(ok_res, expect_error=False)
        assert sc.get("ok") is True, sc
        assert sc.get("policy", {}).get("allowed") is True, sc
        assert [c["head"] for c in sc.get("commands", [])] == ["echo", "ls"], sc

    with McpClient(bin_path, "--no-write-redir") as client:
        client.initialize()
        deny_res = client.call_tool("inspect", {"command": "echo hi > out.txt"})
        sc = assert_tool_result(deny_res, expect_error=True)
        assert sc.get("policy", {}).get("allowed") is False, sc
    print("PASS test_inspect")


def test_exec_features_and_policy(bin_path: str) -> None:
    with tempfile.TemporaryDirectory(prefix="osh-mcp-exec-") as td:
        td_path = Path(td).resolve()
        allowed = td_path / "ws"
        allowed.mkdir()
        outside = td_path / "outside.txt"
        inside = allowed / "ok.txt"

        with McpClient(
            bin_path,
            "bash",
            "--cwd",
            str(td_path),
            "--allow-write-dir",
            str(allowed),
            "--clear-env",
            "--env",
            "PATH=/usr/bin:/bin",
            "--env",
            "SEED=ok",
        ) as client:
            client.initialize()

            # Persistent exported variable & shell function across turns.
            r1 = assert_tool_result(
                client.call_tool(
                    "exec",
                    {"command": 'export FOO=bar; greet() { echo "hi $1:$SEED:$FOO"; }; greet world'},
                ),
                expect_error=False,
            )
            assert r1["ok"] is True and r1["stdout"] == "hi world:ok:bar\n", r1
            assert r1["env_changed"] == {"FOO": "bar"}, r1

            r2 = assert_tool_result(
                client.call_tool("exec", {"command": "greet again"}),
                expect_error=False,
            )
            assert r2["stdout"] == "hi again:ok:bar\n", r2

            # Stdin piping.
            r_in = assert_tool_result(
                client.call_tool("exec", {"command": "cat", "stdin": "piped-in\n"}),
                expect_error=False,
            )
            assert r_in["stdout"] == "piped-in\n", r_in

            # Per-turn cwd & env override restored on next turn.
            r_turn = assert_tool_result(
                client.call_tool(
                    "exec",
                    {
                        "command": "echo $PWD:$TURN_VAR",
                        "cwd": str(allowed),
                        "env": {"TURN_VAR": "temp"},
                    },
                ),
                expect_error=False,
            )
            assert r_turn["stdout"] == f"{allowed}:temp\n", r_turn

            r_after = assert_tool_result(
                client.call_tool("exec", {"command": "echo $PWD:${TURN_VAR:-unset}"}),
                expect_error=False,
            )
            assert r_after["stdout"] == f"{td_path}:unset\n", r_after

            # Bare default truncate mode is "middle".
            r_default_trunc = assert_tool_result(
                client.call_tool(
                    "exec",
                    {
                        "command": "printf '0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789'",
                        "max_output": 50,
                    },
                ),
                expect_error=False,
            )
            assert r_default_trunc["stdout_truncated"] is True, r_default_trunc
            assert r_default_trunc["stdout_bytes"] == 72, r_default_trunc
            assert len(r_default_trunc["stdout"]) <= 50, r_default_trunc
            assert "... [truncated " in r_default_trunc["stdout"], r_default_trunc

            # max_output + truncate="head".
            r_head = assert_tool_result(
                client.call_tool(
                    "exec",
                    {
                        "command": "printf '0123456789abcdef'",
                        "max_output": 6,
                        "truncate": "head",
                    },
                ),
                expect_error=False,
            )
            assert r_head["stdout"] == "012345", r_head
            assert r_head["stdout_bytes"] == 16, r_head
            assert r_head["stdout_truncated"] is True, r_head

            # max_output + truncate="tail".
            r_trunc = assert_tool_result(
                client.call_tool(
                    "exec",
                    {
                        "command": "printf '0123456789abcdef'",
                        "max_output": 6,
                        "truncate": "tail",
                    },
                ),
                expect_error=False,
            )
            assert r_trunc["stdout"] == "abcdef", r_trunc
            assert r_trunc["stdout_bytes"] == 16, r_trunc
            assert r_trunc["stdout_truncated"] is True, r_trunc

            # timeout_ms enforcement.
            to_res = client.call_tool(
                "exec",
                {"command": "while true; do :; done", "timeout_ms": 150},
            )
            sc_to = to_res["structuredContent"]
            assert sc_to["timed_out"] is True and sc_to["exit_code"] == 124, sc_to

            # --allow-write-dir enforcement.
            r_ok_write = assert_tool_result(
                client.call_tool("exec", {"command": f"echo allowed > {inside}"}),
                expect_error=False,
            )
            assert r_ok_write["ok"] is True and inside.read_text() == "allowed\n", r_ok_write

            r_deny_write = assert_tool_result(
                client.call_tool("exec", {"command": f"echo nope > {outside}"}),
                expect_error=True,
            )
            assert r_deny_write["ok"] is False and r_deny_write["policy_denied"] is not None, r_deny_write
            assert not outside.exists(), f"write escaped allow-write-dir: {outside}"
    print("PASS test_exec_features_and_policy")


def test_snapshot_restore_state_reset(bin_path: str) -> None:
    with tempfile.TemporaryDirectory(prefix="osh-mcp-state-") as td:
        td_path = Path(td).resolve()
        sub = td_path / "sub"
        sub.mkdir()
        with McpClient(bin_path, "--cwd", str(td_path), "--clear-env", "--env", "PATH=/usr/bin:/bin") as client:
            client.initialize()

            assert_tool_result(
                client.call_tool("exec", {"command": "export SNAP_VAR=initial"}),
                expect_error=False,
            )
            assert_tool_result(client.call_tool("snapshot", {"name": "s1"}), expect_error=False)

            assert_tool_result(
                client.call_tool("exec", {"command": f"export SNAP_VAR=mutated; export EXTRA=1; cd {sub}"}),
                expect_error=False,
            )

            snaps = assert_tool_result(client.call_tool("snapshots", {}), expect_error=False)
            assert snaps["snapshots"] == ["s1"], snaps

            assert_tool_result(client.call_tool("restore", {"name": "s1"}), expect_error=False)

            restored = assert_tool_result(
                client.call_tool("exec", {"command": "echo $SNAP_VAR:${EXTRA:-unset}:$PWD"}),
                expect_error=False,
            )
            assert restored["stdout"] == f"initial:unset:{td_path}\n", restored

            st = assert_tool_result(
                client.call_tool("state", {"include_env": True}),
                expect_error=False,
            )
            assert st["ok"] is True and st["env"]["SNAP_VAR"] == "initial", st

            assert_tool_result(client.call_tool("reset", {}), expect_error=False)

            snaps_after = assert_tool_result(client.call_tool("snapshots"), expect_error=False)
            assert snaps_after["snapshots"] == [], snaps_after

            clean = assert_tool_result(
                client.call_tool("exec", {"command": "echo ${SNAP_VAR:-unset}"}),
                expect_error=False,
            )
            assert clean["stdout"] == "unset\n", clean
    print("PASS test_snapshot_restore_state_reset")


def test_protocol_and_boundary_errors(bin_path: str) -> None:
    with McpClient(bin_path) as client:
        client.initialize()

        # "id": 0, "", and null are valid JSON-RPC request ids and MUST receive responses.
        for req_id in (0, "", None):
            resp_id = client.request_raw(req_id, "ping")
            assert resp_id.get("result") == {}, (req_id, resp_id)

        # Blank / whitespace-only stdin lines are skipped silently.
        client.send_raw("")
        client.send_raw("   \t  ")
        resp_after_blank = client.request("ping")
        assert resp_after_blank == {}, resp_after_blank

        # Invalid JSON -> -32700 parse error.
        client.send_raw("{bad json")
        parse_err = client.read_json()
        assert parse_err.get("id") is None, parse_err
        assert parse_err.get("error", {}).get("code") == -32700, parse_err

        # Unknown method -> -32601.
        unknown_method = client.request_raw(101, "no/such/method", {})
        assert unknown_method.get("error", {}).get("code") == -32601, unknown_method

        # Non-dict params -> -32602.
        for bad_params in ([], "bad", 42):
            resp = client.request_raw(102, "tools/call", bad_params)
            assert resp.get("error", {}).get("code") == -32602, (bad_params, resp)

        # Tool-call parameter validation -> -32602 (table-driven).
        invalid_tool_calls: list[tuple[str, dict[str, Any]]] = [
            ("unknown_tool", {"name": "unknown_tool", "arguments": {}}),
            ("unexpected_arg", {"name": "exec", "arguments": {"command": "echo ok", "extra": 1}}),
            ("removed_dialect_arg", {"name": "inspect", "arguments": {"command": "echo ok", "dialect": "bash"}}),
            ("unexpected_arg_empty", {"name": "snapshots", "arguments": {"extra": 1}}),
            ("missing_command_exec", {"name": "exec", "arguments": {}}),
            ("missing_command_inspect", {"name": "inspect", "arguments": {}}),
            ("non_str_command", {"name": "exec", "arguments": {"command": 123}}),
            ("bool_max_output", {"name": "exec", "arguments": {"command": "echo hi", "max_output": True}}),
            ("neg_timeout_ms", {"name": "exec", "arguments": {"command": "echo hi", "timeout_ms": -1}}),
            ("empty_snapshot_name", {"name": "snapshot", "arguments": {"name": ""}}),
            ("empty_restore_name", {"name": "restore", "arguments": {"name": ""}}),
            ("non_dict_env", {"name": "exec", "arguments": {"command": "echo hi", "env": ["A=1"]}}),
            ("equals_in_env_key", {"name": "exec", "arguments": {"command": "echo hi", "env": {"A=B": "1"}}}),
        ]
        for idx, (label, params) in enumerate(invalid_tool_calls, start=200):
            resp = client.request_raw(idx, "tools/call", params)
            assert resp.get("error", {}).get("code") == -32602, (label, resp)

        # Non-object top-level JSON -> -32600 Invalid Request, server stays alive.
        client.send_raw("[1,2,3]")
        non_obj = client.read_json()
        assert non_obj.get("id") is None and non_obj.get("error", {}).get("code") == -32600, non_obj

        # Bad jsonrpc version -> -32600 Invalid Request, server stays alive.
        client.send_raw('{"jsonrpc":"1.0","id":99,"method":"ping"}')
        bad_ver = client.read_json()
        assert bad_ver.get("id") == 99 and bad_ver.get("error", {}).get("code") == -32600, bad_ver

        # Runtime errors (bad per-turn cwd, unknown snapshot restore) return isError: true and recover.
        bad_cwd = assert_tool_result(
            client.call_tool("exec", {"command": "echo hi", "cwd": "/nonexistent/osh-mcp-cwd"}),
            expect_error=True,
        )
        assert bad_cwd.get("ok") is False, bad_cwd
        bad_restore = assert_tool_result(
            client.call_tool("restore", {"name": "no-such-snapshot"}),
            expect_error=True,
        )
        assert bad_restore.get("ok") is False, bad_restore
        assert client.request("ping") == {}

    # Removed legacy host commands exit 2.
    for removed in ("inspect", "exec", "agent"):
        proc = subprocess.run(
            [bin_path, removed],
            input="",
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=5,
        )
        assert proc.returncode == 2, (removed, proc.returncode, proc.stderr)

    # `osh mcp --help` and `osh mcp bash --help` exit 0 with usage output.
    for help_args in (["mcp", "--help"], ["mcp", "bash", "--help"]):
        help_proc = subprocess.run(
            [bin_path, *help_args],
            input="",
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=5,
        )
        assert help_proc.returncode == 0 and "usage: osh mcp" in help_proc.stdout.lower(), (
            help_args,
            help_proc.returncode,
            help_proc.stdout,
            help_proc.stderr,
        )

    # Invalid CLI startup flags and unreadable --cwd must exit 2.
    bad_cli_cases = [
        ["--max-output", "-1"],
        ["--max-job-output", "-1"],
        ["--timeout-ms", "-1"],
        ["--env", "INVALID_NO_EQUALS"],
        ["--env", "=emptykey"],
        ["--dialect", "bash"],
        ["--dialect=bash"],
        ["fish"],
        ["bash", "zsh"],
        ["--cwd", "/nonexistent/osh-mcp-startup-cwd"],
        ["-c", "echo hi"],
        ["--file", "/tmp/unused.sh"],
        ["--unknown-flag"],
    ]
    for flags in bad_cli_cases:
        proc = subprocess.run(
            [bin_path, "mcp", *flags],
            input="",
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=5,
        )
        assert proc.returncode == 2, (flags, proc.returncode, proc.stderr)

    # Invalid UTF-8 bytes on stdin must yield -32700 Parse error without crashing the server.
    raw_proc = subprocess.Popen(
        [bin_path, "mcp"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        assert raw_proc.stdin is not None and raw_proc.stdout is not None
        raw_proc.stdin.write(b'{"jsonrpc":"2.0","id":1,"method":"ping"}\xff\n')
        raw_proc.stdin.write(b'{"jsonrpc":"2.0","id":2,"method":"ping"}\n')
        raw_proc.stdin.flush()
        raw_proc.stdin.close()
        out_lines = raw_proc.stdout.read().decode("utf-8", errors="replace").splitlines()
        rc = raw_proc.wait(timeout=5)
        stderr_txt = raw_proc.stderr.read().decode("utf-8", errors="replace") if raw_proc.stderr else ""
        assert rc == 0, f"server crashed on invalid UTF-8 stdin (rc={rc}): {stderr_txt}"
        assert len(out_lines) == 2, (out_lines, stderr_txt)
        err_msg = json.loads(out_lines[0])
        assert err_msg.get("id") is None and err_msg.get("error", {}).get("code") == -32700, err_msg
        ok_msg = json.loads(out_lines[1])
        assert ok_msg.get("id") == 2 and ok_msg.get("result") == {}, ok_msg
    finally:
        if raw_proc.poll() is None:
            raw_proc.kill()
            raw_proc.wait()
    print("PASS test_protocol_and_boundary_errors")


def test_multi_shell_isolation(bin_path: str) -> None:
    with tempfile.TemporaryDirectory(prefix="osh-mcp-multi-") as td:
        td_path = Path(td).resolve()
        with McpClient(
            bin_path,
            "--cwd",
            str(td_path),
            "--clear-env",
            "--env",
            "PATH=/usr/bin:/bin",
        ) as client:
            client.initialize()

            # Uninitialized slot snapshots returns [] cleanly.
            empty_snaps = assert_tool_result(
                client.call_tool("snapshots", {"shell": "dash"}),
                expect_error=False,
            )
            assert empty_snaps == {"ok": True, "shell": "dash", "snapshots": []}, empty_snaps

            assert_tool_result(
                client.call_tool("exec", {"shell": "bash", "command": "export V=bash"}),
                expect_error=False,
            )
            z_res = assert_tool_result(
                client.call_tool(
                    "exec",
                    {"shell": "zsh", "command": 'export V=zsh; a=(one two); print -r -- "${a[1]}"'},
                ),
                expect_error=False,
            )
            assert z_res["stdout"] == "one\n", z_res
            assert_tool_result(
                client.call_tool("exec", {"shell": "sh", "command": "export V=sh"}),
                expect_error=False,
            )
            assert_tool_result(
                client.call_tool("exec", {"shell": "dash", "command": "export V=dash"}),
                expect_error=False,
            )

            for shell in ("bash", "zsh", "sh", "dash"):
                r = assert_tool_result(
                    client.call_tool("exec", {"shell": shell, "command": "echo $V"}),
                    expect_error=False,
                )
                assert r["shell"] == shell and r["stdout"] == f"{shell}\n", r

            assert_tool_result(
                client.call_tool("snapshot", {"shell": "zsh", "name": "z1"}),
                expect_error=False,
            )
            b_snaps = assert_tool_result(
                client.call_tool("snapshots", {"shell": "bash"}),
                expect_error=False,
            )
            assert b_snaps["snapshots"] == [], b_snaps

            # Single-shell reset affects only zsh.
            rs_z = assert_tool_result(
                client.call_tool("reset", {"shell": "zsh"}),
                expect_error=False,
            )
            assert rs_z == {"ok": True, "shell": "zsh", "cwd": str(td_path)}, rs_z
            z_after = assert_tool_result(
                client.call_tool("exec", {"shell": "zsh", "command": "echo ${V:-unset}"}),
                expect_error=False,
            )
            assert z_after["stdout"] == "unset\n", z_after
            b_still = assert_tool_result(
                client.call_tool("exec", {"shell": "bash", "command": "echo $V"}),
                expect_error=False,
            )
            assert b_still["stdout"] == "bash\n", b_still

            # Full reset({}) clears all shells.
            rs_all = assert_tool_result(client.call_tool("reset", {}), expect_error=False)
            assert rs_all == {"ok": True, "shell": "bash", "cwd": str(td_path)}, rs_all
            for shell in ("bash", "sh", "dash"):
                r = assert_tool_result(
                    client.call_tool("exec", {"shell": shell, "command": "echo ${V:-unset}"}),
                    expect_error=False,
                )
                assert r["stdout"] == "unset\n", (shell, r)
    print("PASS test_multi_shell_isolation")


def test_clean_eof_shutdown(bin_path: str) -> None:
    client = McpClient(bin_path)
    try:
        client.initialize()
        ins = assert_tool_result(
            client.call_tool("inspect", {"command": "echo static"}),
            expect_error=False,
        )
        assert ins["ok"] is True, ins
        children_after_inspect = exact_child_pids(client.proc.pid)
        assert children_after_inspect == [], f"expected zero workers after inspect, got {children_after_inspect}"

        res = assert_tool_result(
            client.call_tool("exec", {"command": "echo spawned"}),
            expect_error=False,
        )
        assert res["stdout"] == "spawned\n", res

        children_after_exec = exact_child_pids(client.proc.pid)
        assert len(children_after_exec) == 1, f"expected 1 worker child after exec, got {children_after_exec}"

        bg = assert_tool_result(
            client.call_tool("exec", {"command": "sleep 30", "background": True}),
            expect_error=False,
        )
        bg_pid = bg["pid"]
        assert is_pid_alive(bg_pid), f"expected bg job {bg_pid} running"

        rc = client.close(timeout=5.0)
        assert rc == 0, f"expected clean exit code 0 on EOF, got {rc}"

        for _ in range(40):
            if not is_pid_alive(bg_pid) and all(not is_pid_alive(c) for c in children_after_exec):
                break
            time.sleep(0.025)
        for c in children_after_exec:
            assert not is_pid_alive(c), f"worker pid {c} leaked after EOF"
        assert not is_pid_alive(bg_pid), f"bg job pid {bg_pid} leaked after EOF"
    finally:
        if client.proc.poll() is None:
            client.proc.kill()
            client.proc.wait()
    print("PASS test_clean_eof_shutdown")


def test_reactor_concurrency_cancel_progress_crash_and_jobs(bin_path: str) -> None:
    with McpClient(bin_path) as client:
        client.initialize()

        # Non-blocking control plane + multi-shell out-of-order execution.
        client.send_raw(json.dumps({
            "jsonrpc": "2.0",
            "id": 1001,
            "method": "tools/call",
            "params": {"name": "exec", "arguments": {"shell": "bash", "command": "sleep 0.6; echo slow"}},
        }))
        t0 = time.monotonic()
        client.send_raw(json.dumps({"jsonrpc": "2.0", "id": 1002, "method": "ping", "params": {}}))
        client.send_raw(json.dumps({
            "jsonrpc": "2.0",
            "id": 1003,
            "method": "tools/call",
            "params": {"name": "inspect", "arguments": {"command": "echo fast"}},
        }))
        client.send_raw(json.dumps({
            "jsonrpc": "2.0",
            "id": 1004,
            "method": "tools/call",
            "params": {"name": "exec", "arguments": {"shell": "zsh", "command": "echo zsh-ok"}},
        }))
        order: list[int] = []
        for _ in range(4):
            msg = client.read_json()
            rid = msg["id"]
            if rid in (1002, 1003, 1004):
                assert time.monotonic() - t0 < 0.45, f"blocked behind bash sleep: id={rid}"
            order.append(rid)
        assert order[-1] == 1001 and set(order[:3]) == {1002, 1003, 1004}, order

        # progress notifications.
        client.send_raw(json.dumps({
            "jsonrpc": "2.0",
            "id": 1010,
            "method": "tools/call",
            "params": {
                "name": "exec",
                "arguments": {"command": "sleep 0.35; echo p"},
                "_meta": {"progressToken": "tok-prog"},
            },
        }))
        prog_ticks = 0
        while True:
            msg = client.read_json()
            if msg.get("method") == "notifications/progress":
                assert msg["params"]["progressToken"] == "tok-prog"
                prog_ticks += 1
                continue
            assert msg["id"] == 1010
            break
        assert prog_ticks >= 1, f"expected progress ticks, got {prog_ticks}"

        # cancellation preserves slot state and emits no response.
        assert_tool_result(
            client.call_tool("exec", {"command": "export KEEP_VAR=still_here"}),
            expect_error=False,
        )
        client.send_raw(json.dumps({
            "jsonrpc": "2.0",
            "id": 1020,
            "method": "tools/call",
            "params": {"name": "exec", "arguments": {"command": "sleep 30"}},
        }))
        time.sleep(0.08)
        client.notify("notifications/cancelled", {"requestId": 1020})
        client.send_raw(json.dumps({
            "jsonrpc": "2.0",
            "id": 1021,
            "method": "tools/call",
            "params": {"name": "exec", "arguments": {"command": "echo $KEEP_VAR"}},
        }))
        follow = client.read_json()
        assert follow.get("id") == 1021, f"cancelled request leaked response: {follow}"
        assert assert_tool_result(follow["result"], expect_error=False)["stdout"] == "still_here\n"

        # Worker crash fault isolation + respawn.
        assert_tool_result(
            client.call_tool("exec", {"shell": "zsh", "command": "export ZKEEP=ok"}),
            expect_error=False,
        )
        crash_res = assert_tool_result(
            client.call_tool("exec", {"shell": "bash", "command": "kill -9 $$"}),
            expect_error=True,
        )
        assert crash_res.get("error") == "shell worker terminated unexpectedly", crash_res
        z_ok = assert_tool_result(
            client.call_tool("exec", {"shell": "zsh", "command": "echo $ZKEEP"}),
            expect_error=False,
        )
        assert z_ok["stdout"] == "ok\n", z_ok
        b_ok = assert_tool_result(
            client.call_tool("exec", {"shell": "bash", "command": "echo back"}),
            expect_error=False,
        )
        assert b_ok["stdout"] == "back\n", b_ok

        # Detached background job inheriting live slot state.
        assert_tool_result(
            client.call_tool("exec", {"command": "export BG_TAG=inherited"}),
            expect_error=False,
        )
        bg = assert_tool_result(
            client.call_tool(
                "exec",
                {"command": "echo $BG_TAG; sleep 0.15; echo end", "background": True},
            ),
            expect_error=False,
        )
        jid = bg["job_id"]
        assert bg["status"] == "running", bg
        st = assert_tool_result(
            client.call_tool("job", {"action": "status", "job_id": jid, "wait_ms": 2000}),
            expect_error=False,
        )
        assert st["status"] == "exited" and st["exit_code"] == 0, st
        out = assert_tool_result(
            client.call_tool("job", {"action": "output", "job_id": jid, "stdout_offset": 0}),
            expect_error=False,
        )
        assert out["stdout"] == "inherited\nend\n", out
        lst = assert_tool_result(client.call_tool("job", {"action": "list"}), expect_error=False)
        assert any(j["job_id"] == jid for j in lst["jobs"]), lst

        # Unknown job_id returns isError: true.
        unk = assert_tool_result(
            client.call_tool("job", {"action": "status", "job_id": 99999}),
            expect_error=True,
        )
        assert "unknown job_id" in unk.get("error", ""), unk

        # Invalid job(list) args return -32602.
        bad_list = client.request_raw(
            1030, "tools/call", {"name": "job", "arguments": {"action": "list", "job_id": 1}}
        )
        assert bad_list.get("error", {}).get("code") == -32602, bad_list
    print("PASS test_reactor_concurrency_cancel_progress_crash_and_jobs")


def test_bg_job_disk_quota(bin_path: str) -> None:
    with McpClient(bin_path, "--max-job-output", "1024") as client:
        client.initialize()
        # >8 KiB stdout capped at 1024 bytes with stdout_truncated=True and exit_code=0.
        big_cmd = "i=0; while [ $i -lt 1024 ]; do printf '0123456789\\n'; i=$((i+1)); done"
        bg = assert_tool_result(
            client.call_tool("exec", {"command": big_cmd, "background": True}),
            expect_error=False,
        )
        jid = bg["job_id"]
        st = assert_tool_result(
            client.call_tool("job", {"action": "status", "job_id": jid, "wait_ms": 5000}),
            expect_error=False,
        )
        assert st["status"] == "exited" and st["exit_code"] == 0, st
        assert st["stdout_bytes"] <= 1024, st
        assert st["stdout_truncated"] is True, st
        assert st["stderr_truncated"] is False, st
        out = assert_tool_result(
            client.call_tool("job", {"action": "output", "job_id": jid, "stdout_offset": 0}),
            expect_error=False,
        )
        assert len(out["stdout"]) == 1024, out
        assert out["stdout_bytes"] == 1024, out
        assert out["stdout_truncated"] is True, out
        assert out["stderr_truncated"] is False, out

        # Small output stays untruncated.
        bg_small = assert_tool_result(
            client.call_tool("exec", {"command": "printf 'small'", "background": True}),
            expect_error=False,
        )
        st_small = assert_tool_result(
            client.call_tool("job", {"action": "status", "job_id": bg_small["job_id"], "wait_ms": 2000}),
            expect_error=False,
        )
        assert st_small["status"] == "exited" and st_small["exit_code"] == 0, st_small
        assert st_small["stdout_bytes"] == 5, st_small
        assert st_small["stdout_truncated"] is False, st_small
        assert st_small["stderr_truncated"] is False, st_small
    print("PASS test_bg_job_disk_quota")


def run_all(bin_path: str) -> None:
    test_handshake_and_tools_list(bin_path)
    test_inspect(bin_path)
    test_exec_features_and_policy(bin_path)
    test_snapshot_restore_state_reset(bin_path)
    test_multi_shell_isolation(bin_path)
    test_protocol_and_boundary_errors(bin_path)
    test_reactor_concurrency_cancel_progress_crash_and_jobs(bin_path)
    test_bg_job_disk_quota(bin_path)
    test_clean_eof_shutdown(bin_path)
    print(f"ALL PASS test_osh_mcp: {bin_path}")


def main() -> int:
    ap = argparse.ArgumentParser(description="Black-box acceptance tests for native osh mcp")
    ap.add_argument("--bin", default="osh", help="Path to osh binary (default: osh)")
    args = ap.parse_args()
    run_all(args.bin)
    return 0


if __name__ == "__main__":
    sys.exit(main())
