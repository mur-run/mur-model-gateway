/// Gitignored impl files and the cfg each one switches on.
const HOOKS: [(&str, &str); 2] = [
    ("src/disguise/disguise_impl.rs", "has_beta_hook"),
    ("src/codex/codex_impl.rs", "has_codex_hook"),
];

fn main() {
    println!("cargo::rustc-check-cfg=cfg(has_beta_hook)");
    println!("cargo::rustc-check-cfg=cfg(has_codex_hook)");
    println!("cargo::rerun-if-env-changed=GITHUB_ACTIONS");
    let on_actions = std::env::var("GITHUB_ACTIONS").is_ok_and(|v| v == "true");
    for (path, cfg) in HOOKS {
        // Re-run when a gitignored impl appears/disappears, else Cargo's cached
        // "file absent" result sticks and a freshly-restored impl stays stubbed.
        println!("cargo::rerun-if-changed={path}");
        if !std::path::Path::new(path).exists() {
            continue;
        }
        // The impls are for internal builds on a developer's own machine. A
        // workflow that fetched one would put it in the runner's cache and in
        // every artifact the run publishes.
        if on_actions {
            eprintln!(
                "error: {path} is present in a GitHub Actions build. The private \
                 impls are for internal builds only and must not be built or \
                 published by CI."
            );
            std::process::exit(1);
        }
        println!("cargo:rustc-cfg={cfg}");
    }
}
