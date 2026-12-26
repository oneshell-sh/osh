#!/usr/bin/env python3
"""Zero-dependency Python client for the persistent `osh agent` NDJSON protocol."""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
import tempfile
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any


class OshAgentError(RuntimeError):
    """Raised when `osh agent` exits unexpectedly or returns a protocol error."""


class OshAgent:
    """Context-managed client for a persistent `osh agent` (Rust or Blood) session."""

    def __init__(
        self,
        binary: str = "osh",
        *,
        dialect: str = "bash",
        cwd: str | None = None,
        max_output: int | None = None,
        timeout_ms: int | None = None,
        truncate: str | None = None,
        no_jit: bool = False,
        no_external: bool = False,
        no_write_redir: bool = False,
        no_network: bool = False,
        allow_cmds: Sequence[str] = (),
        deny_cmds: Sequence[str] = (),
        allow_write_dirs: Sequence[str] = (),
        clear_env: bool = False,
        env_vars: Mapping[str, str] | None = None,
    ) -> None:
        cmd: list[str] = [binary, "agent", f"--dialect={dialect}"]
        if cwd is not None:
            cmd.append(f"--cwd={cwd}")
        if max_output is not None:
            cmd.append(f"--max-output={max_output}")
        if timeout_ms is not None:
            cmd.append(f"--timeout-ms={timeout_ms}")
        if truncate is not None:
            cmd.append(f"--truncate={truncate}")
        if no_jit:
            cmd.append("--no-jit")
        if no_external:
            cmd.append("--no-external")
        if no_write_redir:
            cmd.append("--no-write-redir")
        if no_network:
            cmd.append("--no-network")
        for name in allow_cmds:
            cmd.append(f"--allow-cmd={name}")
        for name in deny_cmds:
            cmd.append(f"--deny-cmd={name}")
        for d in allow_write_dirs:
            cmd.append(f"--allow-write-dir={d}")
        if clear_env:
            cmd.append("--clear-env")
        if env_vars:
            for k, v in env_vars.items():
                cmd.append(f"--env={k}={v}")

        self._proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        self._next_id = 1
        self._closed = False

    def __enter__(self) -> OshAgent:
        return self

    def __exit__(self, _exc_type: Any, _exc: Any, _tb: Any) -> None:
        self.close()

    def _call(self, op: str, **fields: Any) -> dict[str, Any]:
        if self._closed:
            raise OshAgentError("agent session is already closed")
        assert self._proc.stdin is not None and self._proc.stdout is not None
        req_id = self._next_id
        self._next_id += 1
        payload: dict[str, Any] = {"id": req_id, "op": op, **fields}
        self._proc.stdin.write(json.dumps(payload) + "\n")
        self._proc.stdin.flush()
        line = self._proc.stdout.readline()
        if not line:
            stderr = self._proc.stderr.read() if self._proc.stderr else ""
            raise OshAgentError(f"agent terminated unexpectedly (rc={self._proc.poll()}): {stderr.strip()}")
        resp: dict[str, Any] = json.loads(line)
        if resp.get("id") != req_id:
            raise OshAgentError(f"mismatched response id: got {resp.get('id')!r}, expected {req_id}")
        return resp

    def hello(self) -> dict[str, Any]:
        return self._call("hello")

    def ping(self) -> dict[str, Any]:
        return self._call("ping")

    def inspect(self, command: str, *, dialect: str | None = None) -> dict[str, Any]:
        fields: dict[str, Any] = {"command": command}
        if dialect is not None:
            fields["dialect"] = dialect
        return self._call("inspect", **fields)

    def exec(
        self,
        command: str,
        *,
        stdin: str | None = None,
        max_output: int | None = None,
        timeout_ms: int | None = None,
        truncate: str | None = None,
        cwd: str | None = None,
        env: Mapping[str, str] | None = None,
    ) -> dict[str, Any]:
        fields: dict[str, Any] = {"command": command}
        if stdin is not None:
            fields["stdin"] = stdin
        if max_output is not None:
            fields["max_output"] = max_output
        if timeout_ms is not None:
            fields["timeout_ms"] = timeout_ms
        if truncate is not None:
            fields["truncate"] = truncate
        if cwd is not None:
            fields["cwd"] = cwd
        if env is not None:
            fields["env"] = dict(env)
        return self._call("exec", **fields)

    def state(self, *, include_env: bool = False) -> dict[str, Any]:
        return self._call("state", include_env=include_env)

    def snapshot(self, name: str) -> dict[str, Any]:
        return self._call("snapshot", name=name)

    def restore(self, name: str) -> dict[str, Any]:
        return self._call("restore", name=name)

    def snapshots(self) -> dict[str, Any]:
        return self._call("snapshots")

    def reset(self) -> dict[str, Any]:
        return self._call("reset")

    def close(self) -> dict[str, Any] | None:
        if self._closed:
            return None
        try:
            resp = self._call("close")
        except Exception:
            resp = None
        finally:
            self._closed = True
            if self._proc.stdin:
                self._proc.stdin.close()
            try:
                self._proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self._proc.kill()
                self._proc.wait()
        return resp


def run_selftest(binary: str) -> None:
    with tempfile.TemporaryDirectory(prefix="osh-client-selftest-") as td:
        allowed = Path(td) / "ws"
        allowed.mkdir()
        outside = Path(td) / "outside.txt"
        with OshAgent(
            binary,
            dialect="bash",
            cwd=td,
            allow_write_dirs=[str(allowed)],
            clear_env=True,
            env_vars={"PATH": "/usr/bin:/bin", "SEED": "ok"},
        ) as agent:
            hi = agent.hello()
            assert hi["ok"] and "snapshot" in hi["capabilities"] and "timeout" in hi["capabilities"], hi
            assert agent.ping()["ok"]
            ins = agent.inspect("echo $(ls -la)")
            assert ins["ok"] and [c["head"] for c in ins["commands"]] == ["echo", "ls"], ins
            r1 = agent.exec("export FOO=bar; echo $SEED:$FOO")
            assert r1["ok"] and r1["stdout"] == "ok:bar\n" and r1["env_changed"] == {"FOO": "bar"}, r1
            r2 = agent.exec("cat", stdin="piped-in\n")
            assert r2["ok"] and r2["stdout"] == "piped-in\n", r2
            assert agent.snapshot("s1")["ok"]
            assert agent.snapshots()["snapshots"] == ["s1"]
            assert agent.exec("export FOO=changed")["ok"]
            assert agent.restore("s1")["ok"]
            r3 = agent.exec("echo $FOO")
            assert r3["stdout"] == "bar\n", r3
            r_deny = agent.exec(f"echo nope > {outside}")
            assert not r_deny["ok"] and r_deny["policy_denied"] is not None, r_deny
            assert not outside.exists()
            r_to = agent.exec("while true; do :; done", timeout_ms=150)
            assert r_to["timed_out"] and r_to["exit_code"] == 124, r_to
            r_trunc = agent.exec("printf '0123456789abcdef'", max_output=6, truncate="tail")
            assert r_trunc["stdout"] == "abcdef" and r_trunc["stdout_bytes"] == 16 and r_trunc["stdout_truncated"], r_trunc
            st = agent.state(include_env=True)
            assert st["ok"] and st["env"]["FOO"] == "bar", st
            assert agent.reset()["ok"]
            assert agent.snapshots()["snapshots"] == []
            assert agent.exec("echo ${FOO:-unset}")["stdout"] == "unset\n"
    print(f"PASS osh_agent_client selftest: {binary}")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--selftest", action="store_true")
    ap.add_argument("--bin", default="osh")
    args = ap.parse_args()
    if args.selftest:
        run_selftest(args.bin)
        return 0
    ap.error("pass --selftest --bin <path>")
    return 2


if __name__ == "__main__":
    sys.exit(main())
