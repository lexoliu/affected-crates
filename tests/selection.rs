//! Selection semantics, run through the built binary against small real
//! git repositories created per test.

use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;
use tempfile::TempDir;

const PATH_RULES: &str = r#"
[[path-rule]]
globs = ["rust-toolchain.toml", "deny.toml"]
mark-changed = "all"

[[path-rule]]
globs = ["docs/**", "*.md", "ci/**"]
mark-changed = []
"#;

const GROUPS: &str = r#"
[[group]]
name = "chain"
packages = ["leaf", "mid"]

[[group]]
name = "apex"
packages = ["top"]
direct = ["top"]

[[group]]
name = "ci"
paths = ["ci/**"]

[[group]]
name = "rest"
packages = ["*"]
exclude = ["solo"]
"#;

/// The full rules file: `[scope]`, the path rules and the `[[group]]`
/// lanes over the virtual workspace's members.
fn rules() -> String {
    [
        "[scope]\nworkspace-wide-share = 0.7\n",
        PATH_RULES,
        "[[path-rule]]\nglobs = [\"data/**\"]\nmark-changed = [\"solo\"]\n",
        GROUPS,
    ]
    .concat()
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("git starts");
    assert!(output.status.success(), "git {args:?} failed");
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

/// Records the index as a commit on the current branch with plumbing, so a
/// fixture repository never goes through the porcelain commit path (and
/// needs no signing key).
fn record(root: &Path, message: &str) {
    git(root, &["add", "."]);
    let tree = git(root, &["write-tree"]);
    let head = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .output()
        .unwrap();
    let mut args = vec!["commit-tree", tree.as_str(), "-m", message];
    let parent = String::from_utf8(head.stdout).unwrap().trim().to_string();
    if head.status.success() {
        args.extend(["-p", parent.as_str()]);
    }
    let commit = git(root, &args);
    git(root, &["update-ref", "HEAD", &commit]);
}

fn write(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn package(root: &Path, dir: &str, name: &str, dependency: Option<&str>) {
    let dependencies = dependency
        .map(|dep| format!("{dep} = {{ path = \"../{dep}\" }}\n"))
        .unwrap_or_default();
    write(
        root,
        &format!("{dir}/Cargo.toml"),
        &format!(
            "[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[dependencies]\n{dependencies}"
        ),
    );
    write(root, &format!("{dir}/src/lib.rs"), "pub fn f() {}\n");
}

/// A virtual workspace: `leaf` <- `mid` <- `top`, and an unrelated `solo`.
fn virtual_workspace() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[workspace]\nresolver = \"3\"\nmembers = [\"leaf\", \"mid\", \"top\", \"solo\"]\n",
    );
    package(root, "leaf", "leaf", None);
    package(root, "mid", "mid", Some("leaf"));
    package(root, "top", "top", Some("mid"));
    package(root, "solo", "solo", None);
    write(root, "leaf/data.txt", "data\n");
    write(root, "rules.toml", &rules());
    write(root, "docs/guide.md", "guide\n");
    write(root, "README.md", "readme\n");
    git(root, &["init", "--quiet", "--initial-branch=main"]);
    // A real lockfile in the base, so a head-side edit diffs against it.
    let status = Command::new("cargo")
        .args(["generate-lockfile", "--manifest-path"])
        .arg(root.join("Cargo.toml"))
        .status()
        .expect("cargo starts");
    assert!(status.success(), "cargo generate-lockfile failed");
    record(root, "base");
    git(root, &["checkout", "--quiet", "-b", "change"]);
    dir
}

fn commit(root: &Path) {
    record(root, "change");
}

fn run(root: &Path, base: Option<&str>) -> Value {
    let mut command = Command::new(env!("CARGO_BIN_EXE_affected-crates"));
    command
        .arg("--root")
        .arg(root)
        .arg("--rules")
        .arg(root.join("rules.toml"));
    if let Some(base) = base {
        command.args(["--base", base]);
    }
    let output = command.output().expect("binary starts");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("stdout is JSON")
}

fn affected(report: &Value) -> Vec<&str> {
    report["affected"]
        .as_array()
        .unwrap()
        .iter()
        .map(|name| name.as_str().unwrap())
        .collect()
}

/// Runs the binary expecting failure, returning its stderr.
fn run_err(root: &Path, base: Option<&str>) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_affected-crates"));
    command
        .arg("--root")
        .arg(root)
        .arg("--rules")
        .arg(root.join("rules.toml"));
    if let Some(base) = base {
        command.args(["--base", base]);
    }
    let output = command.output().expect("binary starts");
    assert!(
        !output.status.success(),
        "expected failure, got {}",
        String::from_utf8_lossy(&output.stdout)
    );
    String::from_utf8_lossy(&output.stderr).to_string()
}

#[test]
fn changed_crate_selects_itself_and_reverse_dependencies() {
    let dir = virtual_workspace();
    write(dir.path(), "mid/src/lib.rs", "pub fn f() { let _ = 1; }\n");
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(report["workspace"], false);
    assert_eq!(affected(&report), ["mid", "top"]);
    assert_eq!(report["packages"], "mid top");
    assert_eq!(report["package_args"], "-p mid -p top");
}

#[test]
fn leaf_change_reaches_the_whole_chain_but_not_unrelated_crates() {
    let dir = virtual_workspace();
    write(dir.path(), "leaf/src/lib.rs", "pub fn f() { let _ = 1; }\n");
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(affected(&report), ["leaf", "mid", "top"]);
}

#[test]
fn prose_only_selects_nothing() {
    let dir = virtual_workspace();
    write(dir.path(), "docs/guide.md", "changed\n");
    write(dir.path(), "README.md", "changed\n");
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(report["workspace"], false);
    assert!(affected(&report).is_empty());
    assert_eq!(report["packages"], "");
    assert_eq!(report["package_args"], "");
}

#[test]
fn unmatched_outside_path_selects_the_workspace() {
    let dir = virtual_workspace();
    write(dir.path(), "scripts/build.sh", "echo\n");
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(report["workspace"], true);
    assert_eq!(report["packages"], "workspace");
    assert_eq!(report["package_args"], "");
}

#[test]
fn mark_changed_all_rule_selects_the_workspace() {
    let dir = virtual_workspace();
    write(dir.path(), "deny.toml", "x = 1\n");
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(report["workspace"], true);
}

#[test]
fn no_base_selects_the_workspace() {
    let dir = virtual_workspace();
    let report = run(dir.path(), None);
    assert_eq!(report["workspace"], true);
    assert_eq!(report["packages"], "workspace");
    assert_eq!(report["members"].as_array().unwrap().len(), 4);
}

#[test]
fn empty_diff_selects_nothing() {
    let dir = virtual_workspace();
    let report = run(dir.path(), Some("main"));
    assert_eq!(report["workspace"], false);
    assert!(affected(&report).is_empty());
}

#[test]
fn markdown_inside_a_package_belongs_to_that_package() {
    let dir = virtual_workspace();
    write(dir.path(), "mid/NOTES.md", "included by the crate\n");
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(report["workspace"], false);
    assert_eq!(affected(&report), ["mid"]);
    assert_eq!(report["owners"]["mid/NOTES.md"], "mid");
}

/// A workspace whose root manifest is also a package, with member `leaf`.
fn rooted_workspace() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[package]\nname = \"rooted\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[dependencies]\nleaf = { path = \"leaf\" }\n\n[workspace]\nmembers = [\"leaf\"]\n",
    );
    write(root, "src/lib.rs", "pub fn f() {}\n");
    write(root, "tests/it.rs", "#[test]\nfn t() {}\n");
    package(root, "leaf", "leaf", None);
    write(root, "rules.toml", PATH_RULES);
    git(root, &["init", "--quiet", "--initial-branch=main"]);
    record(root, "base");
    git(root, &["checkout", "--quiet", "-b", "change"]);
    dir
}

#[test]
fn root_package_owns_only_its_declared_sources() {
    let dir = rooted_workspace();
    write(
        dir.path(),
        "tests/it.rs",
        "#[test]\nfn t() { let _ = 1; }\n",
    );
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(report["workspace"], false);
    assert_eq!(affected(&report), ["rooted"]);
}

#[test]
fn comment_only_change_affects_only_its_owning_package() {
    let dir = virtual_workspace();
    write(
        dir.path(),
        "leaf/src/lib.rs",
        "// note\n/// Documented.\npub fn f() {}\n",
    );
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(report["workspace"], false);
    assert_eq!(affected(&report), ["leaf"]);
    assert_eq!(report["comment_only"], true);
    assert_eq!(report["nextest_filterset"], "package(=leaf)");
    assert_eq!(report["msrv"], false);
    assert_eq!(report["lockfile"], false);
}

#[test]
fn comment_only_plus_code_change_is_not_comment_only() {
    let dir = virtual_workspace();
    write(dir.path(), "leaf/src/lib.rs", "// note\npub fn f() {}\n");
    write(dir.path(), "solo/src/lib.rs", "pub fn f() { let _ = 1; }\n");
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(affected(&report), ["leaf", "solo"]);
    assert_eq!(report["comment_only"], false);
}

#[test]
fn comment_only_plus_prose_stays_comment_only() {
    let dir = virtual_workspace();
    write(dir.path(), "leaf/src/lib.rs", "// note\npub fn f() {}\n");
    write(dir.path(), "docs/guide.md", "changed\n");
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(affected(&report), ["leaf"]);
    assert_eq!(report["comment_only"], true);
}

#[test]
fn added_test_module_is_not_semantic() {
    let dir = virtual_workspace();
    write(
        dir.path(),
        "leaf/src/lib.rs",
        "pub fn f() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { assert_eq!(1, 1); }\n}\n",
    );
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(affected(&report), ["leaf"]);
    assert_eq!(report["comment_only"], true);
}

#[test]
fn semantic_leaf_change_marks_groups() {
    let dir = virtual_workspace();
    write(dir.path(), "leaf/src/lib.rs", "pub fn f() { let _ = 1; }\n");
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(affected(&report), ["leaf", "mid", "top"]);
    assert_eq!(report["workspace_wide"], true);
    assert_eq!(report["groups"]["chain"]["hit"], true);
    assert_eq!(report["groups"]["chain"]["packages"], "leaf mid");
    assert_eq!(report["groups"]["apex"]["hit"], false);
    assert_eq!(report["groups"]["rest"]["hit"], true);
    assert_eq!(report["groups"]["rest"]["packages"], "leaf mid top");
}

#[test]
fn solo_change_is_not_workspace_wide() {
    let dir = virtual_workspace();
    write(dir.path(), "solo/src/lib.rs", "pub fn f() { let _ = 1; }\n");
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(affected(&report), ["solo"]);
    assert_eq!(report["workspace_wide"], false);
    assert_eq!(report["groups"]["chain"]["hit"], false);
    assert_eq!(report["groups"]["rest"]["hit"], false);
}

#[test]
fn direct_group_hits_only_on_owning_change() {
    let dir = virtual_workspace();
    write(dir.path(), "top/src/lib.rs", "pub fn f() { let _ = 1; }\n");
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(report["groups"]["apex"]["hit"], true);
    assert_eq!(report["groups"]["apex"]["packages"], "top");
}

#[test]
fn path_group_hits_without_packages() {
    let dir = virtual_workspace();
    write(dir.path(), "ci/x.yml", "on: push\n");
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(report["workspace"], false);
    assert!(affected(&report).is_empty());
    assert_eq!(report["packages"], "");
    assert_eq!(report["nextest_filterset"], "none()");
    assert_eq!(report["groups"]["ci"]["hit"], true);
    assert_eq!(report["groups"]["ci"]["packages"], "");
    assert_eq!(report["groups"]["chain"]["hit"], false);
}

#[test]
fn new_source_file_is_semantic() {
    let dir = virtual_workspace();
    write(dir.path(), "leaf/src/extra.rs", "pub fn g() {}\n");
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(affected(&report), ["leaf", "mid", "top"]);
    assert_eq!(report["comment_only"], false);
}

#[test]
fn manifest_dependency_change_moves_the_msrv() {
    let dir = virtual_workspace();
    write(
        dir.path(),
        "solo/Cargo.toml",
        "[package]\nname = \"solo\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[dependencies]\nleaf = { path = \"../leaf\" }\n",
    );
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(report["msrv"], true);
    assert!(affected(&report).contains(&"solo"));
}

#[test]
fn manifest_metadata_change_does_not_move_the_msrv() {
    let dir = virtual_workspace();
    write(
        dir.path(),
        "solo/Cargo.toml",
        "[package]\nname = \"solo\"\nversion = \"0.0.0\"\nedition = \"2024\"\ndescription = \"x\"\n\n[dependencies]\n",
    );
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(report["msrv"], false);
    assert!(affected(&report).contains(&"solo"));
}

#[test]
fn lockfile_edit_sets_flags_without_selecting_packages() {
    let dir = virtual_workspace();
    let lockfile = fs::read_to_string(dir.path().join("Cargo.lock")).unwrap();
    write(dir.path(), "Cargo.lock", &format!("{lockfile}# comment\n"));
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(report["workspace"], false);
    assert!(affected(&report).is_empty());
    assert_eq!(report["packages"], "");
    assert_eq!(report["nextest_filterset"], "none()");
    assert_eq!(report["lockfile"], true);
    assert_eq!(report["msrv"], true);
    assert_eq!(report["comment_only"], false);
}

#[test]
fn rule_marked_packages_break_comment_only() {
    let dir = virtual_workspace();
    write(dir.path(), "leaf/src/lib.rs", "// note\npub fn f() {}\n");
    write(dir.path(), "data/x.txt", "x\n");
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(affected(&report), ["leaf", "solo"]);
    assert_eq!(report["comment_only"], false);
}

#[test]
fn no_base_reports_every_group_hit() {
    let dir = virtual_workspace();
    let report = run(dir.path(), None);
    assert_eq!(report["workspace_wide"], true);
    assert_eq!(report["comment_only"], false);
    assert_eq!(report["msrv"], true);
    assert_eq!(report["lockfile"], true);
    for group in ["chain", "apex", "ci", "rest"] {
        assert_eq!(report["groups"][group]["hit"], true, "{group}");
    }
    assert_eq!(report["groups"]["rest"]["packages"], "leaf mid top");
    assert_eq!(report["groups"]["ci"]["packages"], "");
}

#[test]
fn group_glob_naming_no_member_fails() {
    let dir = virtual_workspace();
    write(
        dir.path(),
        "rules.toml",
        &format!(
            "{}\n[[group]]\nname = \"bad\"\npackages = [\"nope-*\"]\n",
            rules()
        ),
    );
    let stderr = run_err(dir.path(), Some("main"));
    assert!(stderr.contains("names no workspace member"), "{stderr}");
}

#[test]
fn unknown_scope_key_fails() {
    let dir = virtual_workspace();
    write(
        dir.path(),
        "rules.toml",
        &rules().replace("workspace-wide-share = 0.7", "bogus-key = 1"),
    );
    let stderr = run_err(dir.path(), Some("main"));
    assert!(!stderr.is_empty());
}

#[test]
fn renamed_file_marks_the_package_it_left() {
    let dir = virtual_workspace();
    git(dir.path(), &["mv", "leaf/data.txt", "solo/data.txt"]);
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(affected(&report), ["leaf", "mid", "solo", "top"]);
}

#[test]
fn stray_top_level_file_in_a_rooted_workspace_selects_the_workspace() {
    let dir = rooted_workspace();
    write(dir.path(), "Clippy.toml", "x = 1\n");
    commit(dir.path());
    let report = run(dir.path(), Some("main"));
    assert_eq!(report["workspace"], true);
}
