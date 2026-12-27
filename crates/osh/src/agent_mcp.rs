//! Native built-in multi-shell MCP stdio JSON-RPC 2.0 server (`osh mcp`).

mod audit;
mod jobs;
mod reactor;
mod reactor_dispatch;
mod reactor_reset;
mod request;
mod request_validate;
mod response_cap;
mod schema;
mod wire;
mod worker;
mod worker_bg;

use crate::agent_exec::AgentSessionConfig;

/// Runs the native persistent MCP stdio JSON-RPC 2.0 server (`osh mcp`).
#[must_use]
pub fn run_mcp_server(cfg: &AgentSessionConfig) -> i32 {
    reactor::run_mcp_reactor(cfg)
}

/// Runs the native persistent MCP stdio JSON-RPC 2.0 server and exits cleanly.
pub fn run_mcp_server_and_exit(cfg: &AgentSessionConfig) -> ! {
    let code = reactor::run_mcp_reactor(cfg);
    std::process::exit(code);
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_reactor;
