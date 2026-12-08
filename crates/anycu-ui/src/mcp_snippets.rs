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
    }
}

pub fn detect_mcp_installed(client: McpClientKind) -> bool {
    let Some(path) = client.config_hint_path() else {
        return false;
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return false;
    };
    raw.contains("anycu")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_valid_snippets_for_all_clients() {
        let bin = Path::new("/usr/local/bin/anycu");
        assert_eq!(McpClientKind::all().len(), 5);
        for &client in McpClientKind::all() {
            let out = render_mcp_config_json(client, bin);
            assert!(out.contains("anycu"));
            assert!(out.contains("mcp"));
            assert!(client.config_hint_path().is_some());
        }
    }
}
