fn main() {
    println!("cargo:rerun-if-env-changed=ANYCU_WINDOWS_UIACCESS");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let ui_access = matches!(
        std::env::var("ANYCU_WINDOWS_UIACCESS")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    );
    let ui_access_str = if ui_access { "true" } else { "false" };
    let manifest = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="1.0.0.0" processorArchitecture="*" name="anycu" type="win32"/>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="{ui_access_str}"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
</assembly>
"#
    );

    if let Ok(out_dir) = std::env::var("OUT_DIR") {
        let manifest_path = std::path::Path::new(&out_dir).join("anycu.exe.manifest");
        let _ = std::fs::write(&manifest_path, manifest);
        println!("cargo:rustc-env=ANYCU_WINDOWS_MANIFEST_PATH={}", manifest_path.display());
        println!("cargo:rustc-env=ANYCU_WINDOWS_UIACCESS_ENABLED={ui_access_str}");

        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
            println!(
                "cargo:rustc-link-arg=/MANIFESTINPUT:{}",
                manifest_path.display()
            );
        }
    }
}
