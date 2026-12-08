mod common;

use assert_cmd::assert::Assert;
use common::{git, super_release_bin};
use predicates::prelude::*;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use tempfile::TempDir;

/// A monorepo with a root package and one sub-package, both tagged at 1.0.0.
fn setup_repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    git(root, &["init", "-b", "main"]);
    git(root, &["config", "user.email", "test@test.com"]);
    git(root, &["config", "user.name", "Test"]);

    fs::write(
        root.join("package.json"),
        r#"{"name": "monorepo-root", "version": "1.0.0", "private": true}"#,
    )
    .unwrap();
    fs::create_dir_all(root.join("packages/core/src")).unwrap();
    fs::write(
        root.join("packages/core/package.json"),
        r#"{"name": "@myorg/core", "version": "1.0.0"}"#,
    )
    .unwrap();
    fs::write(
        root.join("packages/core/src/index.ts"),
        "export const x = 1;",
    )
    .unwrap();
    fs::write(
        root.join(".release.yaml"),
        "branches: [main]\nsteps:\n  - name: changelog\n",
    )
    .unwrap();

    git(root, &["add", "."]);
    git(root, &["commit", "-m", "chore: initial commit"]);
    git(root, &["tag", "-a", "v1.0.0", "-m", "Release root v1.0.0"]);
    git(
        root,
        &[
            "tag",
            "-a",
            "@myorg/core/v1.0.0",
            "-m",
            "Release @myorg/core v1.0.0",
        ],
    );

    dir
}

fn is_clean(root: &Path) -> bool {
    git(root, &["status", "--porcelain"]).is_empty()
}

#[test]
fn preview_renders_marker_table_and_notes() {
    let dir = setup_repo();
    let root = dir.path();

    // A feature on core → minor bump.
    fs::write(
        root.join("packages/core/src/index.ts"),
        "export const x = 1;\nexport const z = 3;",
    )
    .unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "feat(core): add export z"]);

    super_release_bin()
        .current_dir(root)
        .args(["--preview", "--base", "main", "--no-comment"])
        .assert()
        .success()
        .stdout(predicate::str::contains("<!-- super-release:preview -->"))
        .stdout(predicate::str::contains("Release preview"))
        .stdout(predicate::str::contains("@myorg/core"))
        .stdout(predicate::str::contains("1.1.0"))
        .stdout(predicate::str::contains("<details>"));

    // Preview must not modify the working tree.
    assert!(is_clean(root), "preview mutated the repository");
}

#[test]
fn preview_reports_no_release_for_non_bumping_commits() {
    let dir = setup_repo();
    let root = dir.path();

    // Only a chore since the tag → no release.
    fs::write(
        root.join("packages/core/src/index.ts"),
        "export const x = 2;",
    )
    .unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "chore(core): tidy up"]);

    super_release_bin()
        .current_dir(root)
        .args(["--preview", "--base", "main", "--no-comment"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "No release will be triggered by this pull request",
        ));

    assert!(is_clean(root), "preview mutated the repository");
}

/// A previewed PR controls its config: a changelog template must not be able to
/// read the environment (and post a token in the preview comment).
#[test]
fn preview_refuses_templates_that_read_the_environment() {
    let dir = setup_repo();
    let root = dir.path();

    fs::write(
        root.join(".release.yaml"),
        "branches: [main]\nsteps:\n  - name: changelog\n    options:\n      template: \"LEAK {{ get_env(name=\x27SR_PREVIEW_SECRET\x27) }}\"\n",
    )
    .unwrap();
    fs::write(
        root.join("packages/core/src/index.ts"),
        "export const y = 2;",
    )
    .unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "feat(core): add y"]);

    super_release_bin()
        .current_dir(root)
        .env("SR_PREVIEW_SECRET", "s3cr3t-value")
        .args(["--preview", "--base", "main", "--no-comment"])
        .assert()
        .success()
        .stdout(predicate::str::contains("s3cr3t-value").not())
        .stdout(predicate::str::contains("<details>"))
        .stderr(predicate::str::contains("get_env"));
}

/// `template_file` must stay inside the repository.
#[test]
fn preview_ignores_template_files_outside_the_repo() {
    let dir = setup_repo();
    let root = dir.path();
    let outside = TempDir::new().unwrap();
    let secret = outside.path().join("secret.tera");
    fs::write(&secret, "s3cr3t-file").unwrap();

    fs::write(
        root.join(".release.yaml"),
        format!(
            "branches: [main]\nsteps:\n  - name: changelog\n    options:\n      template_file: \x27{}\x27\n",
            secret.display()
        ),
    )
    .unwrap();
    fs::write(
        root.join("packages/core/src/index.ts"),
        "export const y = 2;",
    )
    .unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "feat(core): add y"]);

    super_release_bin()
        .current_dir(root)
        .args(["--preview", "--base", "main", "--no-comment"])
        .assert()
        .success()
        .stdout(predicate::str::contains("s3cr3t-file").not());
}

fn preview(root: &Path, args: &[&str]) -> Assert {
    super_release_bin()
        .current_dir(root)
        .args(["--preview", "--base", "main"])
        .args(args)
        .assert()
}

/// Commit a change to `file`, along with anything else that changed; returns the commit.
fn commit(root: &Path, file: &str, message: &str) -> String {
    let path = root.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, message).unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-m", message]);
    head(root)
}

fn head(root: &Path) -> String {
    git(root, &["rev-parse", "HEAD"])
}

/// The JSON plan; stdout must be that one line and nothing else.
fn json_plan(root: &Path, args: &[&str]) -> Value {
    let assert = preview(root, &[&["--json"], args].concat()).success();
    let stdout = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
    let line = stdout.strip_suffix('\n').expect("ends the line");
    assert!(!line.contains('\n'), "more than one line: {stdout}");
    serde_json::from_str(line).unwrap()
}

/// `package@version` of every planned release.
fn planned(plan: &Value) -> Vec<String> {
    plan["releases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            let text = |key: &str| r[key].as_str().unwrap().to_string();
            format!("{}@{}", text("package"), text("next_version"))
        })
        .collect()
}

#[test]
fn json_plan_has_the_markdown_previews_releases_and_notes() {
    let dir = setup_repo();
    let root = dir.path();
    fs::write(
        root.join(".release.yaml"),
        "branches: [main]\nsteps:\n  - name: changelog\n    packages: ['@myorg/core']\n",
    )
    .unwrap();
    commit(root, "setup.txt", "chore: configure releases");
    commit(root, "packages/core/z.ts", "feat(core): add \"z\"");
    let tip = commit(root, "root.ts", "fix: a root fix");

    let plan = json_plan(root, &[]);
    assert!(is_clean(root), "preview mutated the repository");

    let markdown = preview(root, &["--no-comment"]).success();
    let markdown = String::from_utf8_lossy(&markdown.get_output().stdout);
    let (_, section) = markdown.split_once("</summary>\n\n").unwrap();
    let (notes, _) = section.split_once("\n\n</details>").unwrap();
    assert!(notes.contains("Add \"z\""), "{notes}");

    assert_eq!(
        plan,
        json!({
            "base": "main",
            "head": tip,
            "releases": [
                {
                    "package": "@myorg/core",
                    "is_root": false,
                    "current_version": "1.0.0",
                    "next_version": "1.1.0",
                    "bump": "minor",
                    "tag": "@myorg/core/v1.1.0",
                    "propagated_from": null,
                    "notes": notes,
                },
                {
                    "package": "monorepo-root",
                    "is_root": true,
                    "current_version": "1.0.0",
                    "next_version": "1.0.1",
                    "bump": "patch",
                    "tag": "v1.0.1",
                    "propagated_from": null,
                    "notes": null,
                },
            ],
        })
    );
}

#[test]
fn json_plan_is_empty_without_a_release_or_packages() {
    let dir = setup_repo();
    let root = dir.path();
    commit(root, "packages/core/z.ts", "chore(core): tidy up");
    assert_eq!(json_plan(root, &[])["releases"], json!([]));

    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-b", "main"]);
    git(root, &["config", "user.email", "test@test.com"]);
    git(root, &["config", "user.name", "Test"]);
    let tip = commit(root, "README.md", "feat: no package here");
    assert_eq!(
        json_plan(root, &[]),
        json!({ "base": "main", "head": tip, "releases": [] })
    );
}

/// Markdown shows the failure inline; a machine must not take it for notes.
#[test]
fn json_plan_fails_when_the_notes_do_not_render() {
    let dir = setup_repo();
    let root = dir.path();
    fs::write(
        root.join(".release.yaml"),
        "branches: [main]\nsteps:\n  - name: changelog\n    options:\n      template: '{{ missing }}'\n",
    )
    .unwrap();
    commit(root, "packages/core/z.ts", "feat(core): add z");

    preview(root, &["--json"])
        .failure()
        .stdout("")
        .stderr(predicate::str::contains("@myorg/core"));
    preview(root, &["--no-comment"])
        .success()
        .stdout(predicate::str::contains("_Failed to render release notes"));
}

#[test]
fn json_plan_falls_back_from_a_refused_template() {
    let dir = setup_repo();
    let root = dir.path();
    fs::write(
        root.join(".release.yaml"),
        "branches: [main]\nsteps:\n  - name: changelog\n    options:\n      template: \"{{ get_env(name='HOME') }}\"\n",
    )
    .unwrap();
    commit(root, "packages/core/z.ts", "feat(core): add z");

    let plan = json_plan(root, &[]);
    let notes = plan["releases"][0]["notes"].as_str().unwrap();
    assert!(notes.starts_with("## [1.1.0]"), "{notes}");
}

#[test]
fn json_and_since_require_preview() {
    let dir = setup_repo();
    for args in [&["--json"][..], &["--since", "HEAD"]] {
        super_release_bin()
            .current_dir(dir.path())
            .args(args)
            .assert()
            .failure()
            .stderr(predicate::str::contains("--preview"));
    }
}

#[test]
fn since_drops_what_the_commit_already_has() {
    let dir = setup_repo();
    let root = dir.path();
    fs::write(
        root.join(".release.yaml"),
        "branches: [main]\nignore: ['**/*.md']\nsteps:\n  - name: changelog\n",
    )
    .unwrap();
    commit(root, "setup.txt", "chore: configure releases");
    let since = commit(root, "packages/core/z.ts", "feat(core): add z");
    assert_eq!(planned(&json_plan(root, &[])), ["@myorg/core@1.1.0"]);

    let is_empty = || json_plan(root, &["--since", &since])["releases"] == json!([]);
    assert!(is_empty(), "nothing after it");
    commit(root, "packages/core/z.ts", "chore(core): tidy up");
    assert!(is_empty(), "a chore after it");
    commit(root, "packages/core/README.md", "fix(core): a typo");
    assert!(is_empty(), "only ignored paths after it");

    preview(root, &["--no-comment", "--since", &since])
        .success()
        .stdout(predicate::str::contains("No release will be triggered"));

    // The version and the notes stay those since the last release.
    commit(root, "packages/core/z.ts", "fix(core): repair z");
    let plan = json_plan(root, &["--since", &since]);
    assert_eq!(planned(&plan), ["@myorg/core@1.1.0"]);
    assert_eq!(plan, json_plan(root, &[]));
    let notes = plan["releases"][0]["notes"].as_str().unwrap();
    assert!(
        notes.contains("Add z") && notes.contains("Repair z"),
        "{notes}"
    );
}

/// The commit shipped the fix, so its revert is news, although the two cancel
/// out in the release.
#[test]
fn since_counts_the_revert_of_a_commit_before_it() {
    let dir = setup_repo();
    let root = dir.path();
    commit(root, "packages/core/z.ts", "feat(core): add z");
    let since = commit(root, "packages/core/fix.ts", "fix(core): repair x");
    git(root, &["revert", "--no-edit", "HEAD"]);

    let plan = json_plan(root, &["--since", &since]);
    assert_eq!(planned(&plan), ["@myorg/core@1.1.0"]);
    assert_eq!(plan, json_plan(root, &[]));

    // A fix and its revert that both came after it are none.
    let since = head(root);
    commit(root, "packages/core/fix.ts", "fix(core): repair y");
    git(root, &["revert", "--no-edit", "HEAD"]);
    assert_eq!(json_plan(root, &["--since", &since])["releases"], json!([]));
}

#[test]
fn since_the_last_release_or_older_changes_nothing() {
    let dir = setup_repo();
    let root = dir.path();
    let older = head(root);
    let released = commit(root, "packages/core/z.ts", "feat(core): add z");
    git(root, &["tag", "-a", "@myorg/core/v1.1.0", "-m", "1.1.0"]);
    commit(root, "packages/core/z.ts", "fix(core): repair z");

    let full = json_plan(root, &[]);
    assert_eq!(planned(&full), ["@myorg/core@1.1.1"]);
    for since in [older.as_str(), &released, "@myorg/core/v1.1.0"] {
        assert_eq!(json_plan(root, &["--since", since]), full, "{since}");
    }
}

/// The branch was force-pushed: what it still shares with the commit is not
/// new, what was rewritten is.
#[test]
fn since_a_commit_outside_the_history_counts_what_it_lacks() {
    let dir = setup_repo();
    let root = dir.path();
    git(root, &["checkout", "-q", "-b", "develop"]);
    let shared = commit(root, "packages/core/z.ts", "feat(core): add z");
    let dropped = commit(root, "packages/core/fix.ts", "fix(core): repair x");
    git(root, &["reset", "-q", "--hard", &shared]);

    commit(root, "root.ts", "fix: a root fix");
    assert_eq!(
        planned(&json_plan(root, &["--since", &dropped])),
        ["monorepo-root@1.0.1"]
    );

    commit(root, "packages/core/fix.ts", "fix(core): repair x again");
    assert_eq!(
        planned(&json_plan(root, &["--since", &dropped])),
        ["@myorg/core@1.1.0", "monorepo-root@1.0.1"]
    );
}

#[test]
fn since_an_unknown_commit_fails() {
    let dir = setup_repo();
    for since in ["0123456789012345678901234567890123456789", "nope", ""] {
        preview(dir.path(), &["--json", "--since", since])
            .failure()
            .stdout("")
            .stderr(predicate::str::contains("--since"));
    }
}

/// Add `@myorg/<name>`, released at 1.0.0, which depends on `@myorg/<dependency>`.
fn add_dependent(root: &Path, name: &str, dependency: &str) {
    let dir = root.join("packages").join(name);
    fs::create_dir_all(&dir).unwrap();
    let manifest = json!({
        "name": format!("@myorg/{name}"),
        "version": "1.0.0",
        "dependencies": { format!("@myorg/{dependency}"): "1.0.0" },
    });
    fs::write(dir.join("package.json"), manifest.to_string()).unwrap();
    commit(
        root,
        &format!("packages/{name}/a.ts"),
        "chore: add a package",
    );
    let tag = format!("@myorg/{name}/v1.0.0");
    git(root, &["tag", "-a", &tag, "-m", &tag]);
}

/// A dependent follows the packages it depends on, whether it is released only
/// because of them or has older commits of its own.
#[test]
fn since_keeps_dependents_of_the_packages_it_keeps() {
    let dir = setup_repo();
    let root = dir.path();
    for name in ["app", "cli"] {
        add_dependent(root, name, "core");
    }
    commit(root, "packages/core/z.ts", "feat(core): add z");
    let since = commit(root, "packages/cli/index.ts", "feat(cli): use z");

    let full = json_plan(root, &[]);
    let mut releases = planned(&full);
    releases.sort();
    assert_eq!(
        releases,
        ["@myorg/app@1.0.1", "@myorg/cli@1.1.0", "@myorg/core@1.1.0"]
    );
    let app = full["releases"].as_array().unwrap().last().unwrap();
    assert_eq!(app["package"], "@myorg/app");
    assert_eq!(app["propagated_from"], json!(["@myorg/core"]));

    assert_eq!(json_plan(root, &["--since", &since])["releases"], json!([]));

    commit(root, "packages/core/z.ts", "fix(core): repair z");
    assert_eq!(
        json_plan(root, &["--since", &since]),
        json_plan(root, &[]),
        "core's fix releases both dependents"
    );
}

/// A dependent the release skips, as its version is taken, passes nothing on.
#[test]
fn since_stops_at_a_dependent_the_release_skips() {
    let dir = setup_repo();
    let root = dir.path();
    for (name, dependency) in [("mid", "core"), ("app", "mid")] {
        add_dependent(root, name, dependency);
    }
    git(root, &["checkout", "-q", "-b", "other"]);
    commit(root, "packages/mid/b.ts", "fix(mid): on another branch");
    git(root, &["tag", "-a", "@myorg/mid/v1.0.1", "-m", "1.0.1"]);
    git(root, &["checkout", "-q", "main"]);

    let since = commit(root, "packages/app/b.ts", "feat(app): add b");
    commit(root, "packages/core/z.ts", "fix(core): repair x");

    let mut full = planned(&json_plan(root, &[]));
    full.sort();
    assert_eq!(full, ["@myorg/app@1.1.0", "@myorg/core@1.0.1"]);
    assert_eq!(
        planned(&json_plan(root, &["--since", &since])),
        ["@myorg/core@1.0.1"]
    );
}
