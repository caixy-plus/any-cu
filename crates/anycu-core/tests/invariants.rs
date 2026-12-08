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
];

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name == "target" || name == ".git" || name == "tests" {
                continue;
            }
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn no_global_hid_injection_apis_in_production_code() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir.parent().unwrap().parent().unwrap();

    let mut files = Vec::new();
    collect_rs_files(&workspace_root.join("crates"), &mut files);
    collect_rs_files(&workspace_root.join("apps"), &mut files);

    assert!(!files.is_empty(), "expected Rust source files in workspace");

    let mut violations = Vec::new();
    for file in files {
        let content = fs::read_to_string(&file).expect("read source file");
        for (idx, line) in content.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
                continue;
            }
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
