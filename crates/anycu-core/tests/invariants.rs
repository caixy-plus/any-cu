use std::fs;
use std::path::{Path, PathBuf};

/// Protected invariant test:
/// `NO_GLOBAL_HID_INJECTION` forbids any production source code across `crates/` and `apps/`
/// from calling global physical mouse/keyboard hijacking or focus-stealing APIs.
const FORBIDDEN_APIS: &[&str] = &[
    "SendInput",
    "SetCursorPos",
    "SetForegroundWindow",
    "kCGHIDEventTap",
    "CGWarpMouseCursorPosition",
    "CGDisplayMoveCursorToPoint",
    "xdotool",
    "ydotool",
];

fn collect_rs_files(dir: &Path, is_top_level: bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name == "target" || name == ".git" || (is_top_level && name == "tests") {
                continue;
            }
            collect_rs_files(&path, false, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn strip_comments_preserving_lines(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let bytes = source.as_bytes();
    let mut i = 0;
    let mut block_depth = 0usize;
    while i < bytes.len() {
        if block_depth > 0 {
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                block_depth += 1;
                i += 2;
            } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                block_depth -= 1;
                i += 2;
            } else {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            continue;
        }
        // Raw string literals: r"...", r#"..."#, br#"..."#
        if bytes[i] == b'r'
            || (bytes[i] == b'b' && i + 1 < bytes.len() && bytes[i + 1] == b'r')
        {
            let prev_is_ident = i > 0
                && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if !prev_is_ident {
                let prefix_len = if bytes[i] == b'b' { 2 } else { 1 };
                let mut j = i + prefix_len;
                let mut hashes = 0usize;
                while j < bytes.len() && bytes[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'"' {
                    out.push_str(&source[i..=j]);
                    i = j + 1;
                    while i < bytes.len() {
                        if bytes[i] == b'"'
                            && i + 1 + hashes <= bytes.len()
                            && bytes[i + 1..i + 1 + hashes].iter().all(|&b| b == b'#')
                        {
                            out.push_str(&source[i..i + 1 + hashes]);
                            i += 1 + hashes;
                            break;
                        }
                        let ch = source[i..].chars().next().unwrap();
                        out.push(ch);
                        i += ch.len_utf8();
                    }
                    continue;
                }
            }
        }
        // Normal string literal (including b"...")
        if bytes[i] == b'"' {
            out.push('"');
            i += 1;
            while i < bytes.len() {
                let ch = source[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
                if ch == '\\' && i < bytes.len() {
                    let esc = source[i..].chars().next().unwrap();
                    out.push(esc);
                    i += esc.len_utf8();
                } else if ch == '"' {
                    break;
                }
            }
            continue;
        }
        // Character literal (avoid confusing lifetimes like `'a`)
        if bytes[i] == b'\'' {
            let start = i;
            if i + 2 < bytes.len() && bytes[i + 1] == b'\\' {
                let mut j = i + 2;
                let esc = source[j..].chars().next().unwrap();
                j += esc.len_utf8();
                if j < bytes.len() && bytes[j] == b'\'' {
                    out.push_str(&source[start..=j]);
                    i = j + 1;
                    continue;
                }
            } else if i + 1 < bytes.len() {
                let ch = source[i + 1..].chars().next().unwrap();
                let j = i + 1 + ch.len_utf8();
                if j < bytes.len() && bytes[j] == b'\'' {
                    out.push_str(&source[start..=j]);
                    i = j + 1;
                    continue;
                }
            }
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            block_depth = 1;
            i += 2;
        } else {
            let ch = source[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

#[test]
fn comment_stripper_preserves_code_after_strings_containing_comment_tokens() {
    let sample = r##"
        let s = "/*";
        let url = "https://example.com"; SendInput();
        let raw = r#"/* not a comment */"#;
        /* real comment SendInput(); */
        // line comment SetCursorPos();
        SetForegroundWindow();
    "##;
    let stripped = strip_comments_preserving_lines(sample);
    assert!(stripped.contains("SendInput();"));
    assert!(stripped.contains("SetForegroundWindow();"));
    assert!(!stripped.contains("SetCursorPos();"));
}

#[test]
fn no_global_hid_injection_apis_in_production_code() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir.parent().unwrap().parent().unwrap();

    let mut files = Vec::new();
    for root in [workspace_root.join("crates"), workspace_root.join("apps")] {
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    collect_rs_files(&p, true, &mut files);
                }
            }
        }
    }

    assert!(!files.is_empty(), "expected Rust source files in workspace");

    let mut violations = Vec::new();
    for file in files {
        let content = fs::read_to_string(&file).expect("read source file");
        let stripped = strip_comments_preserving_lines(&content);
        for (idx, line) in stripped.lines().enumerate() {
            for api in FORBIDDEN_APIS {
                if line.contains(api) {
                    violations.push(format!("{}:{}: forbidden API `{api}`", file.display(), idx + 1));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Zero-hijack invariant violated:\n{}",
        violations.join("\n")
    );
}
