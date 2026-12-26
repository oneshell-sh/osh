#!/usr/bin/env python3
"""Zero-dependency MCP stdio JSON-RPC 2.0 server wrapping `osh_agent_client.OshAgent`."""

from __future__ import annotations

import argparse
import json
import os
import sys
from pathlib import Path
from typing import Any

_SCRIPT_DIR = str(Path(__file__).resolve().parent)
if _SCRIPT_DIR not in sys.path:
    sys.path.insert(0, _SCRIPT_DIR)

from osh_agent_client import OshAgent, OshAgentError  # noqa: E402

PROTOCOL_VERSIONS = ("2025-03-26", "2024-11-05")
DEFAULT_PROTOCOL_VERSION = "2025-03-26"
SERVER_INFO = {"name": "osh-mcp", "version": "0.1.0"}

DIALECTS = ("zsh", "bash", "sh", "dash")
TRUNCATE_MODES = ("head", "tail", "middle")

TOOLS: list[dict[str, Any]] = [
    {
        "name": "inspect",
        "description": "Statically parse a shell command and evaluate ExecPolicy without executing it.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Shell command string to inspect."},
                "dialect": {
                    "type": "string",
                    "enum": list(DIALECTS),
                    "description": "Optional parser dialect override.",
                },
            },
            "required": ["command"],
            "additionalProperties": False,
        },
    },
    {
        "name": "exec",
        "description": "Execute a shell command in the persistent stateful osh agent session.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Shell command string to execute."},
                "stdin": {"type": "string", "description": "Optional standard input payload."},
                "max_output": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Maximum captured bytes per stream.",
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Per-turn timeout in milliseconds (0 disables).",
                },
                "truncate": {
                    "type": "string",
                    "enum": list(TRUNCATE_MODES),
                    "description": "Truncation strategy when output exceeds max_output.",
                },
                "cwd": {"type": "string", "description": "Temporary working directory for this turn."},
                "env": {
                    "type": "object",
                    "additionalProperties": {"type": "string"},
                    "description": "Temporary environment variables for this turn.",
                },
            },
            "required": ["command"],
            "additionalProperties": False,
        },
    },
    {
        "name": "snapshot",
        "description": "Save a named in-memory checkpoint of shell state, variables, and cwd.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "name": {"type": "string", "minLength": 1, "description": "Snapshot name."},
            },
            "required": ["name"],
            "additionalProperties": False,
        },
    },
    {
        "name": "restore",
        "description": "Restore shell state, variables, and cwd from a named snapshot.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "name": {"type": "string", "minLength": 1, "description": "Snapshot name."},
            },
            "required": ["name"],
            "additionalProperties": False,
        },
    },
    {
        "name": "state",
        "description": "Return current dialect, cwd, last exit code, functions, aliases, and optional env.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "include_env": {
                    "type": "boolean",
                    "description": "Whether to include exported environment variables.",
                },
            },
            "required": [],
            "additionalProperties": False,
        },
    },
    {
        "name": "snapshots",
        "description": "List saved snapshot names in sorted order.",
        "inputSchema": {
            "type": "object",
            "properties": {},
            "required": [],
            "additionalProperties": False,
        },
    },
    {
        "name": "reset",
        "description": "Reset shell state, cwd, and snapshots back to startup defaults.",
        "inputSchema": {
            "type": "object",
            "properties": {},
            "required": [],
            "additionalProperties": False,
        },
    },
]

_TOOL_ALLOWED_KEYS: dict[str, set[str]] = {
    "inspect": {"command", "dialect"},
    "exec": {"command", "stdin", "max_output", "timeout_ms", "truncate", "cwd", "env"},
    "snapshot": {"name"},
    "restore": {"name"},
    "state": {"include_env"},
    "snapshots": set(),
    "reset": set(),
}


class InvalidParamsError(ValueError):
    """Raised when JSON-RPC or tool parameters violate schema constraints."""


def _is_non_bool_nonneg_int(val: Any) -> bool:
    return isinstance(val, int) and not isinstance(val, bool) and val >= 0


def _validate_tool_args(name: str, raw_args: Any) -> dict[str, Any]:
    if name not in _TOOL_ALLOWED_KEYS:
        raise InvalidParamsError(f"unknown tool: {name}")
    if raw_args is None:
        args: dict[str, Any] = {}
    elif isinstance(raw_args, dict):
        args = raw_args
    else:
        raise InvalidParamsError("tool arguments must be an object")

    allowed = _TOOL_ALLOWED_KEYS[name]
    extra = set(args.keys()) - allowed
    if extra:
        raise InvalidParamsError(f"unexpected argument(s) for {name}: {', '.join(sorted(extra))}")

    if name == "inspect":
        cmd = args.get("command")
        if not isinstance(cmd, str):
            raise InvalidParamsError("inspect.command must be a string")
        if "dialect" in args:
            dialect = args["dialect"]
            if not isinstance(dialect, str) or dialect not in DIALECTS:
                raise InvalidParamsError("inspect.dialect must be one of zsh, bash, sh, dash")
        return args

    if name == "exec":
        cmd = args.get("command")
        if not isinstance(cmd, str):
            raise InvalidParamsError("exec.command must be a string")
        if "stdin" in args and not isinstance(args["stdin"], str):
            raise InvalidParamsError("exec.stdin must be a string")
        if "cwd" in args and not isinstance(args["cwd"], str):
            raise InvalidParamsError("exec.cwd must be a string")
        if "max_output" in args and not _is_non_bool_nonneg_int(args["max_output"]):
            raise InvalidParamsError("exec.max_output must be a non-negative integer")
        if "timeout_ms" in args and not _is_non_bool_nonneg_int(args["timeout_ms"]):
            raise InvalidParamsError("exec.timeout_ms must be a non-negative integer")
        if "truncate" in args:
            trunc = args["truncate"]
            if not isinstance(trunc, str) or trunc not in TRUNCATE_MODES:
                raise InvalidParamsError("exec.truncate must be one of head, tail, middle")
        if "env" in args:
            env = args["env"]
            if not isinstance(env, dict):
                raise InvalidParamsError("exec.env must be an object")
            for k, v in env.items():
                if not isinstance(k, str) or not k or "=" in k:
                    raise InvalidParamsError("exec.env keys must be non-empty strings without '='")
                if not isinstance(v, str):
                    raise InvalidParamsError("exec.env values must be strings")
        return args

    if name in ("snapshot", "restore"):
        snap_name = args.get("name")
        if not isinstance(snap_name, str) or not snap_name:
            raise InvalidParamsError(f"{name}.name must be a non-empty string")
        return args

    if name == "state":
        if "include_env" in args and not isinstance(args["include_env"], bool):
            raise InvalidParamsError("state.include_env must be a boolean")
        return args

    return args


def _jsonrpc_result(req_id: Any, result: dict[str, Any]) -> dict[str, Any]:
    return {"jsonrpc": "2.0", "id": req_id, "result": result}


def _jsonrpc_error(req_id: Any, code: int, message: str) -> dict[str, Any]:
    return {"jsonrpc": "2.0", "id": req_id, "error": {"code": code, "message": message}}


def _silence_broken_stdout() -> None:
    try:
        devnull_fd = os.open(os.devnull, os.O_WRONLY)
        try:
            os.dup2(devnull_fd, sys.stdout.fileno())
        finally:
            os.close(devnull_fd)
    except Exception:
        pass


def _write_message(payload: dict[str, Any]) -> bool:
    try:
        sys.stdout.write(json.dumps(payload, separators=(",", ":")) + "\n")
        sys.stdout.flush()
        return True
    except BrokenPipeError:
        _silence_broken_stdout()
        return False


class OshMcpSession:
    """Lazy persistent `OshAgent` wrapper for MCP tool dispatch."""

    def __init__(self, agent_kwargs: dict[str, Any]) -> None:
        self._agent_kwargs = agent_kwargs
        self._agent: OshAgent | None = None

    def _ensure_agent(self) -> OshAgent:
        if self._agent is None:
            self._agent = OshAgent(**self._agent_kwargs)
        return self._agent

    def close(self) -> None:
        if self._agent is not None:
            agent = self._agent
            self._agent = None
            try:
                agent.close()
            except Exception:
                pass

    def call_tool(self, name: str, args: dict[str, Any]) -> dict[str, Any]:
        agent = self._ensure_agent()
        if name == "inspect":
            resp = agent.inspect(args["command"], dialect=args.get("dialect"))
        elif name == "exec":
            resp = agent.exec(
                args["command"],
                stdin=args.get("stdin"),
                max_output=args.get("max_output"),
                timeout_ms=args.get("timeout_ms"),
                truncate=args.get("truncate"),
                cwd=args.get("cwd"),
                env=args.get("env"),
            )
        elif name == "snapshot":
            resp = agent.snapshot(args["name"])
        elif name == "restore":
            resp = agent.restore(args["name"])
        elif name == "state":
            resp = agent.state(include_env=args.get("include_env", False))
        elif name == "snapshots":
            resp = agent.snapshots()
        elif name == "reset":
            resp = agent.reset()
        else:
            raise InvalidParamsError(f"unknown tool: {name}")

        if name == "inspect":
            is_error = (not bool(resp.get("ok", False))) or (
                not bool((resp.get("policy") or {}).get("allowed", True))
            )
        else:
            is_error = not bool(resp.get("ok", False))

        return {
            "content": [{"type": "text", "text": json.dumps(resp)}],
            "structuredContent": resp,
            "isError": is_error,
        }


def _handle_request(msg: dict[str, Any], session: OshMcpSession) -> dict[str, Any] | None:
    has_id = "id" in msg
    req_id = msg.get("id")

    if "jsonrpc" in msg and msg["jsonrpc"] != "2.0":
        return _jsonrpc_error(req_id if has_id else None, -32600, "Invalid Request: jsonrpc must be '2.0'")

    method = msg.get("method")
    if not isinstance(method, str) or not method:
        return _jsonrpc_error(req_id if has_id else None, -32600, "Invalid Request: missing string method")

    has_params = "params" in msg and msg["params"] is not None
    params = msg.get("params")
    if has_params and not isinstance(params, dict):
        if has_id:
            return _jsonrpc_error(req_id, -32602, "Invalid params: params must be an object")
        return None

    if not has_id:
        # JSON-RPC 2.0 notifications (including notifications/initialized) receive no response.
        return None

    if method == "initialize":
        req_ver = params.get("protocolVersion") if isinstance(params, dict) else None
        if req_ver is not None and not isinstance(req_ver, str):
            return _jsonrpc_error(req_id, -32602, "Invalid params: protocolVersion must be a string")
        negotiated = req_ver if req_ver in PROTOCOL_VERSIONS else DEFAULT_PROTOCOL_VERSION
        return _jsonrpc_result(
            req_id,
            {
                "protocolVersion": negotiated,
                "capabilities": {"tools": {"listChanged": False}},
                "serverInfo": SERVER_INFO,
            },
        )

    if method == "ping":
        return _jsonrpc_result(req_id, {})

    if method == "tools/list":
        return _jsonrpc_result(req_id, {"tools": TOOLS})

    if method == "tools/call":
        if not isinstance(params, dict):
            return _jsonrpc_error(req_id, -32602, "Invalid params: tools/call requires params object")
        tool_name = params.get("name")
        if not isinstance(tool_name, str) or not tool_name:
            return _jsonrpc_error(req_id, -32602, "Invalid params: tools/call requires string name")
        try:
            validated_args = _validate_tool_args(tool_name, params.get("arguments"))
        except InvalidParamsError as exc:
            return _jsonrpc_error(req_id, -32602, f"Invalid params: {exc}")

        try:
            result = session.call_tool(tool_name, validated_args)
        except (OshAgentError, OSError, ValueError) as exc:
            session.close()
            return _jsonrpc_error(req_id, -32603, f"Internal error: {exc}")

        return _jsonrpc_result(req_id, result)

    return _jsonrpc_error(req_id, -32601, f"Method not found: {method}")


def parse_args(argv: list[str] | None = None) -> dict[str, Any]:
    ap = argparse.ArgumentParser(description="MCP stdio server for persistent osh agent sessions.")
    ap.add_argument("--bin", default="osh", help="Path to osh binary (default: osh)")
    ap.add_argument("--dialect", default="bash", choices=DIALECTS, help="Default shell dialect")
    ap.add_argument("--cwd", default=None, help="Initial working directory")
    ap.add_argument("--max-output", type=int, default=None, help="Default max output bytes per stream (>= 0)")
    ap.add_argument("--timeout-ms", type=int, default=None, help="Default per-turn timeout in ms (>= 0)")
    ap.add_argument("--truncate", default=None, choices=TRUNCATE_MODES, help="Default output truncation mode")
    ap.add_argument("--no-jit", action="store_true", help="Disable JIT execution")
    ap.add_argument("--no-external", action="store_true", help="Disallow external command dispatch")
    ap.add_argument("--no-write-redir", action="store_true", help="Disallow write redirections")
    ap.add_argument("--no-network", action="store_true", help="Disallow network pseudo-devices/modules")
    ap.add_argument("--allow-cmd", action="append", default=[], dest="allow_cmds", help="Allowed external command")
    ap.add_argument("--deny-cmd", action="append", default=[], dest="deny_cmds", help="Denied external command")
    ap.add_argument("--allow-write-dir", action="append", default=[], dest="allow_write_dirs", help="Allowed write dir")
    ap.add_argument("--clear-env", action="store_true", help="Start with cleared environment")
    ap.add_argument("--env", action="append", default=[], dest="env_entries", help="Set KEY=VAL in initial env")

    args = ap.parse_args(argv)
    if args.max_output is not None and args.max_output < 0:
        ap.error("--max-output must be >= 0")
    if args.timeout_ms is not None and args.timeout_ms < 0:
        ap.error("--timeout-ms must be >= 0")

    env_vars: dict[str, str] = {}
    for entry in args.env_entries:
        if "=" not in entry:
            ap.error(f"invalid --env {entry!r}: expected KEY=VAL")
        key, val = entry.split("=", 1)
        if not key:
            ap.error(f"invalid --env {entry!r}: KEY must be non-empty")
        env_vars[key] = val

    return {
        "binary": args.bin,
        "dialect": args.dialect,
        "cwd": args.cwd,
        "max_output": args.max_output,
        "timeout_ms": args.timeout_ms,
        "truncate": args.truncate,
        "no_jit": args.no_jit,
        "no_external": args.no_external,
        "no_write_redir": args.no_write_redir,
        "no_network": args.no_network,
        "allow_cmds": tuple(args.allow_cmds),
        "deny_cmds": tuple(args.deny_cmds),
        "allow_write_dirs": tuple(args.allow_write_dirs),
        "clear_env": args.clear_env,
        "env_vars": env_vars or None,
    }


def _read_stdin_line() -> tuple[bool, str]:
    raw_in = getattr(sys.stdin, "buffer", None)
    if raw_in is not None:
        raw_line = raw_in.readline()
        if not raw_line:
            return False, ""
        return True, raw_line.decode("utf-8")
    line = sys.stdin.readline()
    if not line:
        return False, ""
    return True, line


def main(argv: list[str] | None = None) -> int:
    agent_kwargs = parse_args(argv)
    session = OshMcpSession(agent_kwargs)
    try:
        while True:
            try:
                has_line, line = _read_stdin_line()
            except UnicodeDecodeError:
                if not _write_message(_jsonrpc_error(None, -32700, "Parse error: invalid UTF-8")):
                    break
                continue

            if not has_line:
                break
            if not line.strip():
                continue

            try:
                msg = json.loads(line)
            except json.JSONDecodeError as exc:
                if not _write_message(_jsonrpc_error(None, -32700, f"Parse error: {exc.msg}")):
                    break
                continue

            if not isinstance(msg, dict):
                if not _write_message(_jsonrpc_error(None, -32600, "Invalid Request: expected JSON object")):
                    break
                continue

            resp = _handle_request(msg, session)
            if resp is not None and not _write_message(resp):
                break
    except KeyboardInterrupt:
        pass
    finally:
        session.close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
