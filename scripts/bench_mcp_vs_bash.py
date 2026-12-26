#!/usr/bin/env python3
"""End-to-end benchmark comparing `osh_mcp_server.py` (Rust & Blood) against `/usr/bin/bash -c`."""

from __future__ import annotations

import argparse
import json
import os
import statistics
import subprocess
import sys
import time
from pathlib import Path
from typing import Any, Callable

MCP_SERVER_PATH = Path(__file__).resolve().parent / "osh_mcp_server.py"
BASH_BIN = "/usr/bin/bash"


def make_env(n_vars: int = 0) -> dict[str, str]:
    env = {"PATH": "/usr/bin:/bin", "HOME": os.environ.get("HOME", "/tmp"), "TERM": "dumb"}
    for i in range(n_vars):
        env[f"BENCH_ENV_{i:03d}"] = f"value_{i:03d}_payload_data"
    return env


def bench_mcp_turns(
    bin_path: str,
    reqs: list[dict[str, Any]],
    env: dict[str, str],
    check_fn: Callable[[dict[str, Any]], None],
) -> float:
    proc = subprocess.Popen(
        [sys.executable, str(MCP_SERVER_PATH), "--bin", bin_path, "--dialect", "bash"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
    )
    assert proc.stdin is not None and proc.stdout is not None
    try:
        # Handshake outside the timed window.
        init_req = {
            "jsonrpc": "2.0",
            "id": -1,
            "method": "initialize",
            "params": {"protocolVersion": "2025-03-26"},
        }
        proc.stdin.write(json.dumps(init_req) + "\n")
        proc.stdin.flush()
        init_line = proc.stdout.readline()
        if not init_line:
            stderr = proc.stderr.read() if proc.stderr else ""
            raise RuntimeError(f"MCP initialize failed for {bin_path}: {stderr.strip()}")
        init_resp = json.loads(init_line)
        assert init_resp.get("id") == -1 and "result" in init_resp, init_resp

        proc.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
        proc.stdin.flush()

        t0 = time.perf_counter()
        for req in reqs:
            proc.stdin.write(json.dumps(req) + "\n")
            proc.stdin.flush()
            raw = proc.stdout.readline()
            if not raw:
                stderr = proc.stderr.read() if proc.stderr else ""
                raise RuntimeError(f"MCP server exited mid-run for {bin_path}: {stderr.strip()}")
            resp = json.loads(raw)
            assert resp.get("id") == req["id"] and "result" in resp, resp
            check_fn(resp["result"])
        return (time.perf_counter() - t0) * 1000.0
    finally:
        if proc.stdin and not proc.stdin.closed:
            proc.stdin.close()
        try:
            rc = proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
            raise RuntimeError(f"MCP server timed out on shutdown for {bin_path}")
        if rc != 0:
            stderr = proc.stderr.read() if proc.stderr else ""
            raise RuntimeError(f"MCP server exited {rc} for {bin_path}: {stderr.strip()}")


def bench_bash_spawns(cmd: str, count: int, env: dict[str, str], want_stdout: str) -> float:
    t0 = time.perf_counter()
    for _ in range(count):
        out = subprocess.check_output([BASH_BIN, "-c", cmd], env=env, text=True)
        assert out == want_stdout, f"unexpected stdout: {out!r} != {want_stdout!r}"
    return (time.perf_counter() - t0) * 1000.0


def _tool_call(req_id: int, name: str, arguments: dict[str, Any]) -> dict[str, Any]:
    return {
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "tools/call",
        "params": {"name": name, "arguments": arguments},
    }


def _assert_tool_ok(result: dict[str, Any]) -> dict[str, Any]:
    assert result.get("isError") is False, result
    sc = result["structuredContent"]
    assert sc["ok"] is True, sc
    return sc


def main() -> int:
    ap = argparse.ArgumentParser(description="Benchmark MCP server (Rust & Blood) vs bash -c.")
    ap.add_argument("--rust", required=True, help="Path to Rust osh binary")
    ap.add_argument("--blood", required=True, help="Path to Blood osh binary")
    ap.add_argument("--rounds", type=int, default=7, help="Measured rounds per workload (default: 7)")
    ap.add_argument("--turns", type=int, default=50, help="Turns per round (default: 50)")
    args = ap.parse_args()

    if args.rounds < 1:
        ap.error("--rounds must be >= 1")
    if args.turns < 1:
        ap.error("--turns must be >= 1")

    warmups = 2
    rounds = args.rounds
    turns = args.turns
    clean_env = make_env(0)
    rich_env = make_env(100)

    print(f"Benchmarking MCP vs bash -c (rounds={rounds}, warmups={warmups}, turns={turns}, median ms / per-op us)")
    print(f"{'Workload':<34} {'Rust MCP':>14} {'Blood MCP':>14} {'bash -c':>16} {'Notes':>16}")
    print("-" * 98)

    def row_vs_bash(
        label: str,
        rust_fn: Callable[[], float],
        blood_fn: Callable[[], float],
        bash_fn: Callable[[], float],
        per_div: int,
    ) -> None:
        for _ in range(warmups):
            rust_fn()
            blood_fn()
            bash_fn()
        samples: list[list[float]] = [[], [], []]
        runners = [rust_fn, blood_fn, bash_fn]
        for i in range(rounds):
            offset = i % 3
            for j in range(3):
                idx = (offset + j) % 3
                samples[idx].append(runners[idx]())
        rm = statistics.median(samples[0])
        bm = statistics.median(samples[1])
        sm = statistics.median(samples[2])
        speedup = sm / min(rm, bm)
        print(
            f"{label:<34} {rm:6.2f} ({rm / per_div * 1000:5.1f}u) "
            f"{bm:6.2f} ({bm / per_div * 1000:5.1f}u) "
            f"{sm:6.2f} ({sm / per_div * 1000:6.1f}u) "
            f"{f'vs bash {speedup:.1f}x':>16}"
        )

    def row_mcp_pair(
        label: str,
        rust_fn: Callable[[], float],
        blood_fn: Callable[[], float],
        per_div: int,
    ) -> None:
        for _ in range(warmups):
            rust_fn()
            blood_fn()
        r_samples: list[float] = []
        b_samples: list[float] = []
        for i in range(rounds):
            if i % 2 == 0:
                r_samples.append(rust_fn())
                b_samples.append(blood_fn())
            else:
                b_samples.append(blood_fn())
                r_samples.append(rust_fn())
        rm = statistics.median(r_samples)
        bm = statistics.median(b_samples)
        print(
            f"{label:<34} {rm:6.2f} ({rm / per_div * 1000:5.1f}u) "
            f"{bm:6.2f} ({bm / per_div * 1000:5.1f}u) "
            f"{'-':>16} "
            f"{f'ratio {bm / rm:.2f}x':>16}"
        )

    # 1. mcp exec echo hi vs bash -c 'echo hi'
    hi_reqs = [_tool_call(i, "exec", {"command": "echo hi"}) for i in range(turns)]

    def check_hi(res: dict[str, Any]) -> None:
        sc = _assert_tool_ok(res)
        assert sc["stdout"] == "hi\n", sc

    row_vs_bash(
        f"mcp exec echo hi (x{turns})",
        lambda: bench_mcp_turns(args.rust, hi_reqs, clean_env, check_hi),
        lambda: bench_mcp_turns(args.blood, hi_reqs, clean_env, check_hi),
        lambda: bench_bash_spawns("echo hi", turns, clean_env, "hi\n"),
        turns,
    )

    # 2. mcp exec 4KB echo vs bash -c
    payload_4k = "x" * 4000
    cmd_4k = f"echo {payload_4k}"
    want_4k = payload_4k + "\n"
    reqs_4k = [_tool_call(i, "exec", {"command": cmd_4k}) for i in range(turns)]

    def check_4k(res: dict[str, Any]) -> None:
        sc = _assert_tool_ok(res)
        assert sc["stdout"] == want_4k, len(sc.get("stdout", ""))

    row_vs_bash(
        f"mcp exec 4KB echo (x{turns})",
        lambda: bench_mcp_turns(args.rust, reqs_4k, clean_env, check_4k),
        lambda: bench_mcp_turns(args.blood, reqs_4k, clean_env, check_4k),
        lambda: bench_bash_spawns(cmd_4k, turns, clean_env, want_4k),
        turns,
    )

    # 3. mcp snap+mut+restore
    snap_reqs: list[dict[str, Any]] = []
    for i in range(turns):
        snap_reqs.append(_tool_call(i * 3, "snapshot", {"name": "cp"}))
        snap_reqs.append(_tool_call(i * 3 + 1, "exec", {"command": "export TMP_X=1; echo $TMP_X"}))
        snap_reqs.append(_tool_call(i * 3 + 2, "restore", {"name": "cp"}))

    def check_snap(res: dict[str, Any]) -> None:
        sc = _assert_tool_ok(res)
        if "stdout" in sc:
            assert sc["stdout"] == "1\n", sc

    row_mcp_pair(
        f"mcp snap+mut+restore (x{turns})",
        lambda: bench_mcp_turns(args.rust, snap_reqs, rich_env, check_snap),
        lambda: bench_mcp_turns(args.blood, snap_reqs, rich_env, check_snap),
        turns,
    )

    # 4. mcp inspect+exec
    ins_exec_reqs: list[dict[str, Any]] = []
    for i in range(turns):
        ins_exec_reqs.append(_tool_call(i * 2, "inspect", {"command": "FOO=1 echo $(ls -la) | cat > out.txt"}))
        ins_exec_reqs.append(_tool_call(i * 2 + 1, "exec", {"command": "echo ok"}))

    def check_ins_exec(res: dict[str, Any]) -> None:
        sc = _assert_tool_ok(res)
        if "commands" in sc:
            assert len(sc["commands"]) == 3, sc
        else:
            assert sc["stdout"] == "ok\n", sc

    row_mcp_pair(
        f"mcp inspect+exec (x{turns})",
        lambda: bench_mcp_turns(args.rust, ins_exec_reqs, clean_env, check_ins_exec),
        lambda: bench_mcp_turns(args.blood, ins_exec_reqs, clean_env, check_ins_exec),
        turns,
    )

    return 0


if __name__ == "__main__":
    sys.exit(main())
