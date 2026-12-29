//! Detection and idempotent MCP client configuration for `osh setup`.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::agent_json::{JsonValue, JsonWriter, parse_json};

use super::rc::{RcEditOutcome, write_file_atomic};

/// Recommended arguments passed to `osh mcp`.
pub const DEFAULT_MCP_ARGS: [&str; 7] = [
    "mcp",
    "--timeout-ms",
    "60000",
    "--max-output",
    "32768",
    "--truncate",
    "middle",
];

const CODEX_START: &str = "# >>> osh-mcp >>>";
const CODEX_END: &str = "# <<< osh-mcp <<<";

/// Supported AI coding clients for `osh mcp` configuration.
#[derive(Copy, Clone, Eq, PartialEq, Debug, Ord, PartialOrd)]
pub enum McpClient {
    Claude,
    Codex,
    Cursor,
    Antigravity,
    OpenCode,
}

/// All supported MCP clients in deterministic display order.
pub const ALL_MCP_CLIENTS: [McpClient; 5] = [
    McpClient::Claude,
    McpClient::Codex,
    McpClient::Cursor,
    McpClient::Antigravity,
    McpClient::OpenCode,
];

/// Status of an `osh` MCP server entry in a client's configuration file.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum McpConfigStatus {
    Configured,
    NotConfigured,
    ParseError,
}

impl McpClient {
    /// Parses a CLI client name (case-insensitive, with common aliases).
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "cursor" => Some(Self::Cursor),
            "antigravity" | "agy" => Some(Self::Antigravity),
            "opencode" => Some(Self::OpenCode),
            _ => None,
        }
    }

    /// Canonical CLI identifier for this client.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::Antigravity => "antigravity",
            Self::OpenCode => "opencode",
        }
    }

    /// Display name for this client.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex CLI",
            Self::Cursor => "Cursor",
            Self::Antigravity => "Antigravity",
            Self::OpenCode => "OpenCode",
        }
    }

    fn binary_name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::Antigravity => "agy",
            Self::OpenCode => "opencode",
        }
    }

    /// Returns the global configuration file path for this client.
    #[must_use]
    pub fn config_path(self, home: &Path, xdg_config: Option<&Path>) -> PathBuf {
        match self {
            Self::Claude => home.join(".claude.json"),
            Self::Codex => home.join(".codex").join("config.toml"),
            Self::Cursor => home.join(".cursor").join("mcp.json"),
            Self::Antigravity => home.join(".gemini").join("config").join("mcp_config.json"),
            Self::OpenCode => xdg_config
                .map_or_else(|| home.join(".config"), Path::to_path_buf)
                .join("opencode")
                .join("opencode.json"),
        }
    }

    fn tool_dir(self, home: &Path, xdg_config: Option<&Path>) -> PathBuf {
        match self {
            Self::Claude => home.join(".claude"),
            Self::Codex => home.join(".codex"),
            Self::Cursor => home.join(".cursor"),
            Self::Antigravity => home.join(".gemini").join("config"),
            Self::OpenCode => xdg_config
                .map_or_else(|| home.join(".config"), Path::to_path_buf)
                .join("opencode"),
        }
    }

    /// Returns `true` when the client config, tool directory, or binary on `PATH` exists.
    #[must_use]
    pub fn is_detected(
        self,
        home: &Path,
        xdg_config: Option<&Path>,
        path_env: Option<&OsStr>,
    ) -> bool {
        if self.config_path(home, xdg_config).exists() || self.tool_dir(home, xdg_config).exists() {
            return true;
        }
        let bin = self.binary_name();
        path_env.is_some_and(|p| {
            std::env::split_paths(p)
                .any(|dir| !dir.as_os_str().is_empty() && dir.join(bin).exists())
        })
    }
}

/// Formats a [`JsonValue`] with 2-space indentation and a trailing newline.
#[must_use]
pub fn format_json_pretty(value: &JsonValue) -> String {
    let mut out = String::with_capacity(256);
    write_json_pretty(&mut out, value, 0);
    out.push('\n');
    out
}

fn push_json_str(out: &mut String, s: &str) {
    let mut w = JsonWriter::with_capacity(s.len() + 2);
    w.write_str(s);
    out.push_str(&w.finish());
}

fn is_scalar_json(value: &JsonValue) -> bool {
    matches!(
        value,
        JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Int(_)
            | JsonValue::Float(_)
            | JsonValue::Str(_)
    )
}

fn try_format_inline_array(items: &[JsonValue]) -> Option<String> {
    if !items.iter().all(is_scalar_json) {
        return None;
    }
    let mut inline = String::with_capacity(64);
    inline.push('[');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            inline.push_str(", ");
        }
        write_json_pretty(&mut inline, item, 0);
        if inline.len() > 88 {
            return None;
        }
    }
    inline.push(']');
    (inline.len() <= 88).then_some(inline)
}

fn ordered_object_entries(map: &BTreeMap<String, JsonValue>) -> Vec<(&String, &JsonValue)> {
    const PRIORITY_KEYS: [&str; 4] = ["type", "command", "args", "enabled"];
    let mut ordered = Vec::with_capacity(map.len());
    for key in PRIORITY_KEYS {
        if let Some((k, v)) = map.get_key_value(key) {
            ordered.push((k, v));
        }
    }
    for (k, v) in map {
        if !PRIORITY_KEYS.contains(&k.as_str()) {
            ordered.push((k, v));
        }
    }
    ordered
}

fn write_json_pretty(out: &mut String, value: &JsonValue, indent: usize) {
    match value {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JsonValue::Int(n) => out.push_str(&n.to_string()),
        JsonValue::Float(f) if f.is_finite() => out.push_str(&f.to_string()),
        JsonValue::Float(_) => out.push_str("null"),
        JsonValue::Str(s) => push_json_str(out, s),
        JsonValue::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            if let Some(inline) = try_format_inline_array(items) {
                out.push_str(&inline);
                return;
            }
            out.push_str("[\n");
            for (i, item) in items.iter().enumerate() {
                for _ in 0..indent + 2 {
                    out.push(' ');
                }
                write_json_pretty(out, item, indent + 2);
                if i + 1 < items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            for _ in 0..indent {
                out.push(' ');
            }
            out.push(']');
        }
        JsonValue::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            let entries = ordered_object_entries(map);
            for (i, (k, v)) in entries.iter().enumerate() {
                for _ in 0..indent + 2 {
                    out.push(' ');
                }
                push_json_str(out, k);
                out.push_str(": ");
                write_json_pretty(out, v, indent + 2);
                if i + 1 < entries.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            for _ in 0..indent {
                out.push(' ');
            }
            out.push('}');
        }
    }
}

fn json_container_key(client: McpClient) -> &'static str {
    if client == McpClient::OpenCode {
        "mcp"
    } else {
        "mcpServers"
    }
}

fn build_json_entry(client: McpClient, command: &str) -> JsonValue {
    let mut entry = BTreeMap::new();
    if client == McpClient::OpenCode {
        let mut cmd_arr = Vec::with_capacity(1 + DEFAULT_MCP_ARGS.len());
        cmd_arr.push(JsonValue::Str(command.to_owned()));
        for arg in DEFAULT_MCP_ARGS {
            cmd_arr.push(JsonValue::Str(arg.to_owned()));
        }
        entry.insert("type".to_owned(), JsonValue::Str("local".to_owned()));
        entry.insert("command".to_owned(), JsonValue::Array(cmd_arr));
        entry.insert("enabled".to_owned(), JsonValue::Bool(true));
    } else {
        let args = DEFAULT_MCP_ARGS
            .iter()
            .map(|a| JsonValue::Str((*a).to_owned()))
            .collect();
        entry.insert("command".to_owned(), JsonValue::Str(command.to_owned()));
        entry.insert("args".to_owned(), JsonValue::Array(args));
    }
    JsonValue::Object(entry)
}

fn toml_mcp_block(command: &str) -> String {
    let mut out = String::new();
    out.push_str(CODEX_START);
    out.push('\n');
    out.push_str("[mcp_servers.osh]\n");
    out.push_str("command = ");
    push_json_str(&mut out, command);
    out.push_str("\nargs = [");
    for (i, arg) in DEFAULT_MCP_ARGS.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        push_json_str(&mut out, arg);
    }
    out.push_str("]\n");
    out.push_str(CODEX_END);
    out.push('\n');
    out
}

fn find_marker_range(
    content: &str,
    start_m: &str,
    end_m: &str,
) -> Result<Option<(usize, usize)>, String> {
    let mut start: Option<usize> = None;
    let mut end: Option<usize> = None;
    let mut offset = 0usize;
    for chunk in content.split_inclusive('\n') {
        let trimmed = chunk.trim_end_matches(['\r', '\n']);
        if trimmed == start_m {
            if start.is_some() {
                return Err(format!("duplicate '{start_m}' marker"));
            }
            start = Some(offset);
        } else if trimmed == end_m {
            if start.is_none() || end.is_some() {
                return Err(format!("unmatched '{end_m}' marker"));
            }
            end = Some(offset + chunk.len());
        }
        offset += chunk.len();
    }
    match (start, end) {
        (Some(s), Some(e)) => Ok(Some((s, e))),
        (Some(_), None) => Err(format!("unclosed '{start_m}' marker")),
        (None, Some(_)) => Err(format!("unmatched '{end_m}' marker")),
        (None, None) => Ok(None),
    }
}

fn toml_has_manual_osh_section(content: &str) -> bool {
    content.lines().any(|line| {
        let t = line.trim();
        t == "[mcp_servers.osh]" || t == "[mcp_servers.oneshell]"
    })
}

/// Inspects whether `client` already has an `osh` or `oneshell` MCP entry.
#[must_use]
pub fn inspect_client(
    client: McpClient,
    home: &Path,
    xdg_config: Option<&Path>,
) -> McpConfigStatus {
    let path = client.config_path(home, xdg_config);
    let content = match std::fs::read_to_string(&path) {
        Ok(c) if !c.trim().is_empty() => c,
        _ => return McpConfigStatus::NotConfigured,
    };
    if client == McpClient::Codex {
        return if toml_has_manual_osh_section(&content) {
            McpConfigStatus::Configured
        } else {
            McpConfigStatus::NotConfigured
        };
    }
    let Ok(val) = parse_json(&content) else {
        return McpConfigStatus::ParseError;
    };
    let key = json_container_key(client);
    if let Some(servers) = val.get(key).and_then(JsonValue::as_object)
        && (servers.contains_key("osh") || servers.contains_key("oneshell"))
    {
        return McpConfigStatus::Configured;
    }
    McpConfigStatus::NotConfigured
}

/// Idempotently adds or updates the `osh` MCP server entry in `client`'s config file.
///
/// Fails closed without modifying the file if existing JSON/TOML markers are malformed.
///
/// # Errors
///
/// Returns an error message on invalid JSON, non-object schema mismatch, or I/O failure.
pub fn configure_client(
    client: McpClient,
    home: &Path,
    xdg_config: Option<&Path>,
    command: &str,
    dry_run: bool,
) -> Result<(PathBuf, RcEditOutcome), String> {
    let path = client.config_path(home, xdg_config);
    let existing = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };

    let (next_content, outcome) = if client == McpClient::Codex {
        let block = toml_mcp_block(command);
        if let Some((s, e)) = find_marker_range(&existing, CODEX_START, CODEX_END)
            .map_err(|err| format!("{}: {err}", path.display()))?
        {
            if existing[s..e] == block {
                (existing, RcEditOutcome::Unchanged)
            } else {
                let mut out = String::with_capacity(existing.len() + block.len());
                out.push_str(&existing[..s]);
                out.push_str(&block);
                out.push_str(&existing[e..]);
                (out, RcEditOutcome::Updated)
            }
        } else if toml_has_manual_osh_section(&existing) {
            (existing, RcEditOutcome::Unchanged)
        } else {
            let mut out = existing.clone();
            if !out.is_empty() {
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                if !out.ends_with("\n\n") {
                    out.push('\n');
                }
            }
            out.push_str(&block);
            (out, RcEditOutcome::Added)
        }
    } else {
        let mut root = if existing.trim().is_empty() {
            JsonValue::Object(BTreeMap::new())
        } else {
            parse_json(&existing).map_err(|err| {
                format!(
                    "cannot parse {} ({err}); refusing to overwrite — add snippet manually",
                    path.display()
                )
            })?
        };
        let JsonValue::Object(ref mut root_map) = root else {
            return Err(format!(
                "{}: expected top-level JSON object",
                path.display()
            ));
        };
        let container_key = json_container_key(client);
        if !root_map.contains_key(container_key) {
            root_map.insert(container_key.to_owned(), JsonValue::Object(BTreeMap::new()));
        }
        let Some(JsonValue::Object(servers)) = root_map.get_mut(container_key) else {
            return Err(format!(
                "{}: expected '{container_key}' to be a JSON object",
                path.display()
            ));
        };
        if servers.contains_key("oneshell") && !servers.contains_key("osh") {
            return Ok((path, RcEditOutcome::Unchanged));
        }
        let entry = build_json_entry(client, command);
        let outcome = match servers.get("osh") {
            Some(prev) if prev == &entry => RcEditOutcome::Unchanged,
            Some(_) => {
                servers.insert("osh".to_owned(), entry);
                RcEditOutcome::Updated
            }
            None => {
                servers.insert("osh".to_owned(), entry);
                RcEditOutcome::Added
            }
        };
        (format_json_pretty(&root), outcome)
    };

    if !dry_run && matches!(outcome, RcEditOutcome::Added | RcEditOutcome::Updated) {
        write_file_atomic(&path, &next_content)?;
    }
    Ok((path, outcome))
}

/// Removes the managed `osh` MCP server entry from `client`'s config file.
///
/// # Errors
///
/// Returns an error message on malformed existing files or I/O failures.
pub fn remove_client_config(
    client: McpClient,
    home: &Path,
    xdg_config: Option<&Path>,
    dry_run: bool,
) -> Result<(PathBuf, RcEditOutcome), String> {
    let path = client.config_path(home, xdg_config);
    let existing = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((path, RcEditOutcome::NotPresent));
        }
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };

    let (next_content, outcome) = if client == McpClient::Codex {
        let Some((mut s, mut e)) = find_marker_range(&existing, CODEX_START, CODEX_END)
            .map_err(|err| format!("{}: {err}", path.display()))?
        else {
            return Ok((path, RcEditOutcome::NotPresent));
        };
        if s >= 2 && existing[..s].ends_with("\n\n") {
            s -= 1;
        } else if s == 1 && existing.starts_with('\n') {
            s = 0;
        } else if e < existing.len() && existing[e..].starts_with('\n') {
            e += 1;
        }
        let mut out = String::with_capacity(existing.len());
        out.push_str(&existing[..s]);
        out.push_str(&existing[e..]);
        (out, RcEditOutcome::Removed)
    } else {
        let Ok(mut root) = parse_json(&existing) else {
            return Ok((path, RcEditOutcome::NotPresent));
        };
        let container_key = json_container_key(client);
        let removed = if let JsonValue::Object(ref mut root_map) = root
            && let Some(JsonValue::Object(servers)) = root_map.get_mut(container_key)
        {
            servers.remove("osh").is_some()
        } else {
            false
        };
        if !removed {
            return Ok((path, RcEditOutcome::NotPresent));
        }
        (format_json_pretty(&root), RcEditOutcome::Removed)
    };

    if !dry_run {
        write_file_atomic(&path, &next_content)?;
    }
    Ok((path, outcome))
}

/// Renders a copy-paste MCP configuration snippet for `client`.
#[must_use]
pub fn render_client_snippet(client: McpClient, command: &str) -> String {
    if client == McpClient::Codex {
        return toml_mcp_block(command);
    }
    let mut servers = BTreeMap::new();
    servers.insert("osh".to_owned(), build_json_entry(client, command));
    let mut root = BTreeMap::new();
    root.insert(
        json_container_key(client).to_owned(),
        JsonValue::Object(servers),
    );
    format_json_pretty(&JsonValue::Object(root))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("osh-mcp-cli-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn configures_and_removes_all_clients_preserving_user_entries() {
        let home = temp_home("all");
        let claude_path = McpClient::Claude.config_path(&home, None);
        std::fs::write(
            &claude_path,
            r#"{"theme":"dark","mcpServers":{"other":{"command":"foo"}}}"#,
        )
        .unwrap();

        let codex_path = McpClient::Codex.config_path(&home, None);
        std::fs::create_dir_all(codex_path.parent().unwrap()).unwrap();
        std::fs::write(&codex_path, "model = \"o3\"\n").unwrap();

        for client in ALL_MCP_CLIENTS {
            let (_, added) = configure_client(client, &home, None, "osh", false).unwrap();
            assert_eq!(added, RcEditOutcome::Added, "client={client:?}");
            assert_eq!(
                inspect_client(client, &home, None),
                McpConfigStatus::Configured,
                "client={client:?}"
            );
            let (_, same) = configure_client(client, &home, None, "osh", false).unwrap();
            assert_eq!(same, RcEditOutcome::Unchanged, "client={client:?}");
        }

        let claude_text = std::fs::read_to_string(&claude_path).unwrap();
        assert!(claude_text.contains("\"theme\": \"dark\""));
        assert!(claude_text.contains("\"other\""));
        assert!(claude_text.contains("\"osh\""));
        let cmd_pos = claude_text.find("\"command\": \"osh\"").unwrap();
        let args_pos = claude_text
            .find("\"args\": [\"mcp\", \"--timeout-ms\", \"60000\", \"--max-output\", \"32768\", \"--truncate\", \"middle\"]")
            .unwrap();
        assert!(cmd_pos < args_pos, "command should precede inline args");

        let opencode_text =
            std::fs::read_to_string(McpClient::OpenCode.config_path(&home, None)).unwrap();
        assert!(opencode_text.contains("\"type\": \"local\""));
        assert!(opencode_text.contains("\"enabled\": true"));

        for client in ALL_MCP_CLIENTS {
            let (_, rem) = remove_client_config(client, &home, None, false).unwrap();
            assert_eq!(rem, RcEditOutcome::Removed, "client={client:?}");
        }
        assert!(
            std::fs::read_to_string(&claude_path)
                .unwrap()
                .contains("\"other\"")
        );
        assert_eq!(
            std::fs::read_to_string(&codex_path).unwrap(),
            "model = \"o3\"\n"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn fails_closed_on_invalid_json_and_dedups_manual_oneshell() {
        let home = temp_home("guard");
        let cursor = McpClient::Cursor.config_path(&home, None);
        std::fs::create_dir_all(cursor.parent().unwrap()).unwrap();
        std::fs::write(&cursor, "{ // comment not valid json\n}").unwrap();
        assert_eq!(
            inspect_client(McpClient::Cursor, &home, None),
            McpConfigStatus::ParseError
        );
        assert!(configure_client(McpClient::Cursor, &home, None, "osh", false).is_err());

        let agy = McpClient::Antigravity.config_path(&home, None);
        std::fs::create_dir_all(agy.parent().unwrap()).unwrap();
        std::fs::write(
            &agy,
            r#"{"mcpServers":{"oneshell":{"command":"osh","args":["mcp"]}}}"#,
        )
        .unwrap();
        assert_eq!(
            inspect_client(McpClient::Antigravity, &home, None),
            McpConfigStatus::Configured
        );
        let (_, res) = configure_client(McpClient::Antigravity, &home, None, "osh", false).unwrap();
        assert_eq!(res, RcEditOutcome::Unchanged);
        let _ = std::fs::remove_dir_all(&home);
    }
}
