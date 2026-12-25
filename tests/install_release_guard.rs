//! `install-release.sh` must not replace a build that has private hooks.
//! `curl` is a stub: it answers the health check and fails every download, so
//! no test can reach the network, the real gateway, or an install.
//! Unix only: on Windows `bash` resolves to the WSL launcher, not Git Bash.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::process::Command;

const STUB: &str = r#"#!/bin/sh
for a in "$@"; do
  case "$a" in
    */__mur/health) [ -n "$FAKE_HEALTH" ] || exit 7; printf '%s' "$FAKE_HEALTH"; exit 0 ;;
  esac
done
exit 22
"#;

/// Runs the installer and returns its stderr. It always fails: either the
/// guard stops it or the stubbed download does, and the message says which.
fn run(health: &str, args: &[&str]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let stub = dir.path().join("curl");
    std::fs::write(&stub, STUB).unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").unwrap()
    );
    let out = Command::new("bash")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/scripts/install-release.sh"
        ))
        .arg("0.0.0")
        .args(args)
        .env("PATH", path)
        .env("HOME", dir.path())
        .env("INSTALL_DIR", dir.path().join("bin"))
        .env("FAKE_HEALTH", health)
        .output()
        .expect("bash runs the installer");
    assert!(!out.status.success());
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn blocked(stderr: &str) -> bool {
    let guard = stderr.contains("built with private hooks");
    assert_ne!(guard, stderr.contains("download failed"), "{stderr}");
    guard
}

#[test]
fn stops_when_either_hook_is_compiled_in() {
    assert!(blocked(&run(
        r#"{"claudeHook":true,"codexHook":false}"#,
        &[]
    )));
    assert!(blocked(&run(
        r#"{"claudeHook":false,"codexHook":true}"#,
        &[]
    )));
}

#[test]
fn continues_for_a_release_build_or_no_gateway() {
    assert!(!blocked(&run(
        r#"{"claudeHook":false,"codexHook":false}"#,
        &[]
    )));
    assert!(!blocked(&run("", &[])));
}

#[test]
fn force_overrides_the_guard() {
    assert!(!blocked(&run(
        r#"{"claudeHook":true,"codexHook":true}"#,
        &["--force"]
    )));
}

#[test]
fn no_service_into_an_empty_directory_is_harmless() {
    assert!(!blocked(&run(
        r#"{"claudeHook":true,"codexHook":true}"#,
        &["--no-service"]
    )));
}
