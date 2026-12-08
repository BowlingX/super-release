use assert_cmd::Command;
use std::path::Path;
use std::process;

/// Run git and return its trimmed stdout.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let output = process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    if !output.status.success() {
        panic!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

pub fn super_release_bin() -> Command {
    let mut cmd = Command::cargo_bin("super-release").unwrap();
    // Keep output free of CI log-group markers when the tests themselves run in CI.
    cmd.env_remove("GITHUB_ACTIONS")
        .env_remove("GITLAB_CI")
        .env_remove("TF_BUILD");
    // Stay offline: with a token, runs query the GitHub API.
    cmd.env_remove("GITHUB_TOKEN")
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_EVENT_PATH")
        .env_remove("GITHUB_REF");
    cmd
}
