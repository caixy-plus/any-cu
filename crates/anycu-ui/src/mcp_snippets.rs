use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpClientKind {
    Claude,
    Cursor,
    Codex,
    Antigravity,
    Opencode,
}

impl McpClientKind {
    pub fn all() -> &'static [McpClientKind] {
        &[
            Self::Antigravity,
            Self::Claude,
            Self::Cursor,
            Self::Codex,
            Self::Opencode,
        ]
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Cursor => "Cursor",
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity",
            Self::Opencode => "OpenCode",
        }
    }

    pub fn config_hint_path(&self) -> Option<PathBuf> {
        let home = dirs::home_dir()?;
        Some(match self {
            Self::Antigravity => home.join(".gemini/config/mcp_config.json"),
            Self::Claude => home.join(".claude.json"),
            Self::Cursor => home.join(".cursor/mcp.json"),
            Self::Codex => home.join(".codex/config.toml"),
            Self::Opencode => home.join(".config/opencode/opencode.json"),
        })
    }

    pub fn from_cli(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Some(Self::Claude),
            "cursor" => Some(Self::Cursor),
            "codex" => Some(Self::Codex),
            "antigravity" | "agy" => Some(Self::Antigravity),
            "opencode" => Some(Self::Opencode),
            _ => None,
        }
    }
}

pub fn render_universal_mcp_config_json(binary_path: &Path) -> String {
    let exe = binary_path.to_string_lossy();
    serde_json::to_string_pretty(&serde_json::json!({
        "mcpServers": {
            "anycu": {
                "command": exe.as_ref(),
                "args": ["mcp"]
            }
        }
    }))
    .unwrap_or_default()
}

pub fn render_mcp_config_json(client: McpClientKind, binary_path: &Path) -> String {
    let exe = binary_path.to_string_lossy();
    match client {
        McpClientKind::Codex => format!(
            "[mcp_servers.anycu]\ncommand = \"{exe}\"\nargs = [\"mcp\"]\n"
        ),
        McpClientKind::Opencode => serde_json::to_string_pretty(&serde_json::json!({
            "mcp": {
                "anycu": {
                    "type": "local",
                    "command": [exe.as_ref(), "mcp"],
                    "enabled": true
                }
            }
        }))
        .unwrap_or_default(),
        McpClientKind::Claude | McpClientKind::Cursor | McpClientKind::Antigravity => {
            render_universal_mcp_config_json(binary_path)
        }
    }
}

pub fn render_mcp_config_for_client_str(client: &str, binary_path: &Path) -> Result<String, String> {
    let kind = McpClientKind::from_cli(client.trim()).ok_or_else(|| {
        format!(
            "unsupported MCP client `{client}`; expected one of: antigravity, claude, cursor, codex, opencode"
        )
    })?;
    Ok(render_mcp_config_json(kind, binary_path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_valid_snippets_for_all_clients() {
        let bin = Path::new("/usr/local/bin/anycu");
        let universal: serde_json::Value =
            serde_json::from_str(&render_universal_mcp_config_json(bin))
                .expect("universal MCP JSON should parse");
        assert_eq!(universal["mcpServers"]["anycu"]["command"], "/usr/local/bin/anycu");
        assert_eq!(universal["mcpServers"]["anycu"]["args"], serde_json::json!(["mcp"]));

        assert_eq!(McpClientKind::all().len(), 5);
        for &client in McpClientKind::all() {
            let out = render_mcp_config_json(client, bin);
            assert!(out.contains("anycu"));
            assert!(out.contains("mcp"));
            assert!(client.config_hint_path().is_some());
        }
        assert!(render_mcp_config_for_client_str("antigravity", bin).is_ok());
        assert!(render_mcp_config_for_client_str("claude-code", bin).is_ok());
        assert!(render_mcp_config_for_client_str("unknown_client", bin).is_err());
    }
}
