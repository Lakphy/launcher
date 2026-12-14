use std::{env, fs};

fn main() {
    // The desktop release scripts bump the root package, not the internal crates.
    // All binaries in this package must be stamped from that same source.
    println!("cargo:rerun-if-changed=../../Cargo.toml");
    println!("cargo:rerun-if-env-changed=LAUNCHER_BUILD_ID");
    let root: toml::Value = fs::read_to_string("../../Cargo.toml")
        .expect("read Launcher manifest")
        .parse()
        .expect("parse Launcher manifest");
    let version = root["package"]["version"]
        .as_str()
        .expect("Launcher version");
    // The isolated A→B harness builds a predecessor without modifying the
    // checkout. Ordinary releases and desktop builds always use the manifest.
    println!("cargo:rerun-if-env-changed=LAUNCHER_TEST_PREDECESSOR");
    let version = if env::var("LAUNCHER_TEST_PREDECESSOR").as_deref() == Ok("1") {
        assert!(env::var("LAUNCHER_BUILD_ID").is_ok_and(|id| id.starts_with("test-")));
        format!("{version}-rc.1")
    } else {
        version.to_owned()
    };
    let target = env::var("TARGET").unwrap();
    let build = env::var("LAUNCHER_BUILD_ID").unwrap_or_else(|_| format!("dev-{version}-{target}"));
    assert!(
        (1..=128).contains(&build.len())
            && build
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-+".contains(&c)),
        "invalid LAUNCHER_BUILD_ID"
    );
    println!("cargo:rustc-env=LAUNCHER_RELEASE_VERSION={version}");
    println!("cargo:rustc-env=LAUNCHER_BUILD_ID={build}");
}
