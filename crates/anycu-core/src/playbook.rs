use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaybookSpec {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub target: serde_json::Value,
    pub steps: Vec<serde_json::Value>,
    #[serde(default)]
    pub settle: bool,
}

fn sanitize_playbook_name(name: &str) -> Result<String, String> {
    let clean: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.is_empty() {
        return Err("playbook name must not be empty".into());
    }
    Ok(clean)
}

pub fn default_playbooks_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".anycu")
        .join("playbooks")
}

pub fn save_playbook_to(dir: &std::path::Path, spec: &PlaybookSpec) -> Result<PathBuf, String> {
    let slug = sanitize_playbook_name(&spec.name)?;
    std::fs::create_dir_all(dir).map_err(|e| format!("create playbooks dir failed: {e}"))?;
    let path = dir.join(format!("{slug}.json"));
    let json = serde_json::to_string_pretty(spec)
        .map_err(|e| format!("serialize playbook failed: {e}"))?;
    std::fs::write(&path, json).map_err(|e| format!("write playbook failed: {e}"))?;
    Ok(path)
}

pub fn load_playbook_from(dir: &std::path::Path, name: &str) -> Result<PlaybookSpec, String> {
    let slug = sanitize_playbook_name(name)?;
    let path = dir.join(format!("{slug}.json"));
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| format!("load playbook `{}` failed: {e}", path.display()))?;
    serde_json::from_str::<PlaybookSpec>(&raw)
        .map_err(|e| format!("parse playbook `{}` failed: {e}", path.display()))
}

pub fn substitute_playbook_params(
    val: &serde_json::Value,
    params: &HashMap<String, String>,
) -> serde_json::Value {
    match val {
        serde_json::Value::String(s) => {
            let mut out = s.clone();
            for (k, v) in params {
                let placeholder = format!("{{{{{k}}}}}");
                if out.contains(&placeholder) {
                    out = out.replace(&placeholder, v);
                }
            }
            serde_json::Value::String(out)
        }
        serde_json::Value::Array(arr) => serde_json::Value::Array(
            arr.iter()
                .map(|item| substitute_playbook_params(item, params))
                .collect(),
        ),
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), substitute_playbook_params(v, params));
            }
            serde_json::Value::Object(out)
        }
        other => other.clone(),
    }
}
