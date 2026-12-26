//! `install-release.sh` must not replace a build that has private hooks.
//! `curl` is a stub: it answers the health check on one address and fails
//! everything else, so no test can reach the network, the real gateway, or an
//! install. Unix only: on Windows `bash` resolves to the WSL launcher.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const STUB: &str = r#"#!/bin/sh
for a in "$@"; do
  case "$a" in http*) echo "$a" >> "$CURL_LOG" ;; esac
  if [ -n "$FAKE_HEALTH" ] && [ "$a" = "http://$FAKE_ADDR/__mur/health" ]; then
    printf '%s' "$FAKE_HEALTH"; exit 0
  fi
done
exit 22
"#;

const DEFAULT: &str = "127.0.0.1:8088";
const PRIVATE: &str = r#"{"claudeHook":true,"codexHook":true}"#;
const PLIST: &str = "Library/LaunchAgents/run.mur-model-gateway.plist";
const UNIT: &str = ".config/systemd/user/mur-model-gateway.service";

struct Run {
    stderr: String,
    /// Every URL requested, in order.
    urls: Vec<String>,
}

impl Run {
    /// Stopped by the guard, before anything but health checks was requested.
    fn blocked(&self) -> bool {
        let guard = self.stderr.contains("built with private hooks");
        let only_health = self.urls.iter().all(|u| u.ends_with("/__mur/health"));
        assert_eq!(guard, only_health, "{}\n{:?}", self.stderr, self.urls);
        guard
    }
}

/// Runs the installer with `home` as HOME and a gateway answering `health` on
/// `addr`. It always fails: at the guard, or at the first stubbed download.
fn run_in(home: &Path, addr: &str, health: &str, args: &[&str]) -> Run {
    let stubs = home.join("stubs");
    std::fs::create_dir_all(&stubs).unwrap();
    let stub = stubs.join("curl");
    std::fs::write(&stub, STUB).unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let log = home.join("curl.log");
    let path = format!("{}:{}", stubs.display(), std::env::var("PATH").unwrap());
    let out = Command::new("bash")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/scripts/install-release.sh"
        ))
        .args(args)
        .env("PATH", path)
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .env("INSTALL_DIR", home.join("bin"))
        .env("CURL_LOG", &log)
        .env("FAKE_ADDR", addr)
        .env("FAKE_HEALTH", health)
        .output()
        .expect("bash runs the installer");
    assert!(!out.status.success());
    Run {
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        urls: std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect(),
    }
}

fn run(health: &str, args: &[&str]) -> Run {
    run_in(tempfile::tempdir().unwrap().path(), DEFAULT, health, args)
}

fn write(home: &Path, file: &str, body: &str) {
    let file = home.join(file);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, body).unwrap();
}

#[test]
fn stops_when_either_hook_is_compiled_in() {
    // No version given: `blocked` also proves the guard precedes the lookup.
    assert!(run(r#"{"claudeHook":true,"codexHook":false}"#, &[]).blocked());
    assert!(run(r#"{"claudeHook":false,"codexHook":true}"#, &[]).blocked());
}

#[test]
fn finds_a_gateway_on_a_custom_bind() {
    for (bind, addr) in [
        ("127.0.0.1:9099", "127.0.0.1:9099"),
        ("0.0.0.0:9099", "127.0.0.1:9099"),
        ("[::]:9099", "[::1]:9099"),
    ] {
        let env = [("MUR_MODEL_GATEWAY_BIND".to_string(), bind.to_string())];
        let bin = Path::new("/x/mur-model-gateway");
        // Rendered by the real installer code, so a format change fails here.
        let plist = mur_model_gateway::install::render_macos_plist(bin, Path::new("/x/log"), &env);
        let unit = mur_model_gateway::install::render_linux_unit(bin, &env);
        for (file, body) in [(PLIST, plist), (UNIT, unit)] {
            let home = tempfile::tempdir().unwrap();
            write(home.path(), file, &body);
            assert!(
                run_in(home.path(), addr, PRIVATE, &[]).blocked(),
                "{file} {bind}"
            );
        }
    }
}

#[test]
fn continues_for_a_release_build_or_no_gateway() {
    let release = run(r#"{"claudeHook":false,"codexHook":false}"#, &["0.0.0"]);
    assert!(!release.blocked());
    assert_eq!(release.urls[0], format!("http://{DEFAULT}/__mur/health"));
    assert!(!run("", &["0.0.0"]).blocked());
}

#[test]
fn force_overrides_the_guard() {
    assert!(!run(PRIVATE, &["0.0.0", "--force"]).blocked());
}

#[test]
fn no_service_is_checked_only_when_it_replaces_a_binary() {
    let home = tempfile::tempdir().unwrap();
    let args = ["0.0.0", "--no-service"];
    assert!(!run_in(home.path(), DEFAULT, PRIVATE, &args).blocked());

    let home = tempfile::tempdir().unwrap();
    write(home.path(), "bin/mur-model-gateway", "private build");
    assert!(run_in(home.path(), DEFAULT, PRIVATE, &args).blocked());
    let kept = std::fs::read_to_string(home.path().join("bin/mur-model-gateway")).unwrap();
    assert_eq!(kept, "private build");
}
