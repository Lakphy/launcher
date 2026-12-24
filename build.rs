//! Platform build metadata.
//!
//! Every native updater verifies the public release key exported here. On
//! Windows, Explorer, the taskbar, and the Programs list also read the icon
//! and version block out of the PE image itself.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-check-cfg=cfg(launcher_ghostty)");
    generate_embedded_icons();
    export_sparkle_public_key();
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        build_ghostty();
    }

    #[cfg(target_os = "windows")]
    {
        // GPUI's Taffy layout and text shaping recurse deeply enough to
        // overflow the 1 MiB the MSVC linker defaults to.
        println!("cargo:rustc-link-arg-bins=/stack:{}", 8 * 1024 * 1024);
        embed_windows_resources();
    }
}

fn build_ghostty() {
    println!("cargo:rerun-if-changed=scripts/build-ghostty.sh");
    println!("cargo:rerun-if-changed=scripts/ghostty-apple.sh");
    println!("cargo:rerun-if-changed=resources/terminal/LauncherClipboard.swift");
    println!("cargo:rerun-if-changed=resources/terminal/LauncherTerminal.swift");
    for key in [
        "LAUNCHER_GHOSTTY",
        "CARGO_NET_OFFLINE",
        "DEVELOPER_DIR",
        "SDKROOT",
    ] {
        println!("cargo:rerun-if-env-changed={key}");
    }
    let release = std::env::var("PROFILE").as_deref() == Ok("release");
    let mode = std::env::var("LAUNCHER_GHOSTTY").unwrap_or_else(|_| "auto".into());
    match mode.as_str() {
        "off" if !release => return,
        "auto" | "required" => {}
        _ => panic!("LAUNCHER_GHOSTTY must be auto, required, or off (debug only)"),
    }

    let status = std::process::Command::new("/bin/zsh")
        .arg("scripts/build-ghostty.sh")
        .status()
        .expect("run the macOS Ghostty build");
    if status.success() {
        println!("cargo:rustc-cfg=launcher_ghostty");
    } else if status.code() == Some(77) && !release && mode == "auto" {
        println!(
            "cargo:warning=Ghostty download unavailable. Using the daemon-backed Alacritty terminal. Set LAUNCHER_GHOSTTY=required to retry."
        );
    } else {
        panic!("building the macOS Ghostty terminal failed ({status})");
    }
}

/// Generate the embedded SVG icon table from `assets/icons/` so every icon on
/// disk is automatically registered in `Assets` without a hand-maintained list.
fn generate_embedded_icons() {
    use std::fmt::Write as _;
    use std::path::{Path, PathBuf};

    fn collect_svgs(root: &Path, dir: &Path, out: &mut Vec<String>) {
        println!(
            "cargo:rerun-if-changed={}",
            dir.to_string_lossy().replace('\\', "/")
        );
        let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
            .expect("read assets/icons directory")
            .map(|entry| entry.expect("dir entry").path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                collect_svgs(root, &path, out);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("svg") {
                let rel = path
                    .strip_prefix(root)
                    .expect("icon path under assets/icons")
                    .to_string_lossy()
                    .replace('\\', "/");
                println!("cargo:rerun-if-changed=assets/icons/{rel}");
                out.push(rel);
            }
        }
    }

    let icons_root = Path::new("assets/icons");
    let mut rel_paths = Vec::new();
    collect_svgs(icons_root, icons_root, &mut rel_paths);
    rel_paths.sort();

    let mut generated = String::from("const ICONS: &[(&str, &[u8])] = &[\n");
    for rel in &rel_paths {
        let _ = writeln!(
            generated,
            "    (\"icons/{rel}\", include_bytes!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/assets/icons/{rel}\")).as_slice()),"
        );
    }
    generated.push_str("];\n");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("cargo sets OUT_DIR"));
    let dest = out_dir.join("embedded_icons.rs");
    if std::fs::read_to_string(&dest).ok().as_deref() != Some(generated.as_str()) {
        std::fs::write(&dest, generated).expect("write embedded_icons.rs");
    }
}

/// Republish `SUPublicEDKey` from the macOS Info.plist as a compile-time
/// constant.
///
/// The Linux and Windows updaters verify the same EdDSA signatures
/// `generate_appcast` writes, against the same key. Reading the plist here
/// rather than repeating the key in Rust means the platforms cannot drift
/// into a feed the app rejects.
fn export_sparkle_public_key() {
    const PLIST: &str = "resources/Info.plist";
    const KEY: &str = "<key>SUPublicEDKey</key>";

    println!("cargo:rerun-if-changed={PLIST}");

    let plist = std::fs::read_to_string(PLIST).expect("read the app Info.plist");
    let value = plist
        .split_once(KEY)
        .and_then(|(_, rest)| rest.split_once("<string>"))
        .and_then(|(_, rest)| rest.split_once("</string>"))
        .map(|(value, _)| value.trim())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| panic!("{PLIST} has no SUPublicEDKey"));

    println!("cargo:rustc-env=LAUNCHER_SPARKLE_PUBLIC_ED_KEY={value}");
}

#[cfg(target_os = "windows")]
fn embed_windows_resources() {
    const ICON: &str = "resources/windows/AppIcon.ico";

    println!("cargo:rerun-if-changed={ICON}");

    let icon = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(ICON);
    // The resource compiler reads `.rc` as C source, so a Windows path
    // separator has to survive as a literal backslash.
    let icon = icon.to_string_lossy().replace('\\', "\\\\");

    let package_version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    // VERSIONINFO wants four numeric fields; Launcher's version has three.
    let mut fields = package_version
        .split(['.', '-', '+'])
        .map(|field| field.parse::<u16>().unwrap_or(0))
        .chain(std::iter::repeat(0));
    let file_version = format!(
        "{},{},{},{}",
        fields.next().unwrap_or(0),
        fields.next().unwrap_or(0),
        fields.next().unwrap_or(0),
        fields.next().unwrap_or(0),
    );
    let description = std::env::var("CARGO_PKG_DESCRIPTION").unwrap_or_default();

    let resources = format!(
        r#"1 ICON "{icon}"

1 VERSIONINFO
FILEVERSION {file_version}
PRODUCTVERSION {file_version}
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "CompanyName", "Lakphy\0"
            VALUE "FileDescription", "{description}\0"
            VALUE "FileVersion", "{package_version}\0"
            VALUE "InternalName", "launcher\0"
            VALUE "LegalCopyright", "Copyright (C) 2026 Lakphy. Modified from Waku. GPL-3.0-only. NO WARRANTY.\0"
            VALUE "OriginalFilename", "launcher.exe\0"
            VALUE "ProductName", "Launcher\0"
            VALUE "ProductVersion", "{package_version}\0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
    );

    let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("cargo sets OUT_DIR"));
    let script = out_dir.join("launcher.rc");
    std::fs::write(&script, resources).expect("write the resource script");

    // GPUI embeds the application manifest through its own resource script,
    // so this one only claims the icon and version block.
    embed_resource::compile(&script, embed_resource::NONE)
        .manifest_optional()
        .expect("compile Windows resources");
}
