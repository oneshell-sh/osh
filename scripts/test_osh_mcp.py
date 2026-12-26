#!/usr/bin/env python3
"""Black-box acceptance tests for `osh_mcp_server.py` (SPEC §4.1 & §4.2)."""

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

SERVER_SCRIPT = Path(__file__).resolve().parent / "osh_mcp_server.py"

EXPECTED_TOOLS: dict[str, dict[str, Any]] = {
    "inspect": {"required": ["command"], "props": {"command", "dialect"}},
    "exec": {
        "required": ["command"],
        "props": {"command", "stdin", "max_output", "timeout_ms", "truncate", "cwd", "env"},
    },
    "snapshot": {"required": ["name"], "props": {"name"}},
    "restore": {"required": ["name"], "props": {"name"}},
    "state": {"required": [], "props": {"include_env"}},
    "snapshots": {"required": [], "props": set()},
    "reset": {"required": [], "props": set()},
}


class McpClient:
    """Line-delimited JSON-RPC 2.0 test driver for `osh_mcp_server.py`."""

    def __init__(self, bin_path: str, *extra_args: str) -> None:
        self.cmd = [sys.executable, str(SERVER_SCRIPT), "--bin", bin_path, *extra_args]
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

        assert by_name["inspect"]["inputSchema"]["properties"]["dialect"]["enum"] == [
            "zsh",
            "bash",
            "sh",
            "dash",
        ]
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
            "--dialect",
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

    # -32603 recovery when --bin points to a nonexistent binary.
    with McpClient("/nonexistent/osh-binary-does-not-exist") as bad_client:
        bad_client.initialize()
        err_resp = bad_client.request_raw(1, "tools/call", {"name": "exec", "arguments": {"command": "echo hi"}})
        assert err_resp.get("error", {}).get("code") == -32603, err_resp
        # Server must remain alive and recover after failed OshAgent creation.
        assert bad_client.request("ping") == {}
        err_resp2 = bad_client.request_raw(2, "tools/call", {"name": "inspect", "arguments": {"command": "echo hi"}})
        assert err_resp2.get("error", {}).get("code") == -32603, err_resp2

    # Invalid CLI startup flags must exit 2.
    bad_cli_cases = [
        ["--max-output", "-1"],
        ["--timeout-ms", "-1"],
        ["--env", "INVALID_NO_EQUALS"],
        ["--env", "=emptykey"],
        ["--dialect", "fish"],
    ]
    for flags in bad_cli_cases:
        proc = subprocess.run(
            [sys.executable, str(SERVER_SCRIPT), "--bin", bin_path, *flags],
            input="",
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=5,
        )
        assert proc.returncode == 2, (flags, proc.returncode, proc.stderr)

    # Invalid UTF-8 bytes on stdin must yield -32700 Parse error without crashing the server.
    raw_proc = subprocess.Popen(
        [sys.executable, str(SERVER_SCRIPT), "--bin", bin_path],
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


def test_clean_eof_shutdown(bin_path: str) -> None:
    client = McpClient(bin_path)
    try:
        client.initialize()
        res = assert_tool_result(
            client.call_tool("exec", {"command": "echo spawned"}),
            expect_error=False,
        )
        assert res["stdout"] == "spawned\n", res

        children = exact_child_pids(client.proc.pid)
        assert len(children) >= 1, f"expected spawned osh agent child under PID {client.proc.pid}"

        rc = client.close(timeout=5.0)
        assert rc == 0, f"expected clean exit code 0 on EOF, got {rc}"

        deadline = time.monotonic() + 2.0
        while time.monotonic() < deadline:
            alive = [pid for pid in children if is_pid_alive(pid)]
            if not alive:
                break
            time.sleep(0.05)
        else:
            raise AssertionError(f"lingering child PID(s) after MCP EOF shutdown: {alive}")
    finally:
        if client.proc.poll() is None:
            client.proc.kill()
            client.proc.wait()
    print("PASS test_clean_eof_shutdown")


def run_all(bin_path: str) -> None:
    test_handshake_and_tools_list(bin_path)
    test_inspect(bin_path)
    test_exec_features_and_policy(bin_path)
    test_snapshot_restore_state_reset(bin_path)
    test_protocol_and_boundary_errors(bin_path)
    test_clean_eof_shutdown(bin_path)
    print(f"ALL PASS test_osh_mcp: {bin_path}")


def main() -> int:
    ap = argparse.ArgumentParser(description="Black-box acceptance tests for osh_mcp_server.py")
    ap.add_argument("--bin", default="osh", help="Path to osh binary (default: osh)")
    args = ap.parse_args()
    run_all(args.bin)
    return 0


if __name__ == "__main__":
    sys.exit(main())
