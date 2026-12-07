//! Bake the libtorch rpath into the binary when built with `--features torch`,
//! so `oura sessions` finds `libtorch_*.dylib` at runtime without the caller
//! having to export `DYLD_LIBRARY_PATH`. The lib dir is resolved from `LIBTORCH`
//! if set, else from the active `python3`'s torch install (the pip wheel — the
//! only libtorch available on Apple Silicon).

fn main() {
    embed_macos_info_plist();
    torch_rpath();
}

/// Give the `oura` binary an embedded Info.plist (the `__TEXT,__info_plist` section,
/// the standard way for a command-line tool to carry one). Run from Terminal, the
/// Bluetooth permission belongs to Terminal; run by launchd (`oura agent` as a
/// LaunchAgent), the binary is its own "responsible process", and CoreBluetooth
/// refuses (or kills) a process that has no NSBluetoothAlwaysUsageDescription. With
/// this, macOS shows the normal Bluetooth prompt for `oura` itself.
fn embed_macos_info_plist() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>io.github.open-health.oura</string>
  <key>CFBundleName</key><string>oura</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>CFBundleVersion</key><string>{version}</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>NSBluetoothAlwaysUsageDescription</key>
  <string>oura syncs your Oura ring's data over Bluetooth into your local open_health database.</string>
</dict>
</plist>
"#
    );
    let out =
        std::path::PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR")).join("Info.plist");
    std::fs::write(&out, plist).expect("writing Info.plist");
    println!(
        "cargo:rustc-link-arg-bins=-Wl,-sectcreate,__TEXT,__info_plist,{}",
        out.display()
    );
}

fn torch_rpath() {
    println!("cargo:rerun-if-env-changed=LIBTORCH");
    println!("cargo:rerun-if-env-changed=LIBTORCH_USE_PYTORCH");
    println!("cargo:rerun-if-env-changed=VIRTUAL_ENV");
    println!("cargo:rerun-if-env-changed=PATH");
    if std::env::var_os("CARGO_FEATURE_TORCH").is_none() {
        return;
    }
    let lib_dir = std::env::var("LIBTORCH")
        .ok()
        .map(|p| format!("{p}/lib"))
        .or_else(torch_lib_from_python);
    if let Some(dir) = lib_dir {
        if std::path::Path::new(&dir).is_dir() {
            println!("cargo:rustc-link-arg=-Wl,-rpath,{dir}");
        }
    }
}

fn torch_lib_from_python() -> Option<String> {
    let out = std::process::Command::new("python3")
        .args([
            "-c",
            "import os,torch;print(os.path.join(os.path.dirname(torch.__file__),'lib'))",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let dir = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!dir.is_empty()).then_some(dir)
}
