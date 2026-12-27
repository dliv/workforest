#![allow(
    clippy::disallowed_methods,
    reason = "integration tests drive the built binary against real git repositories"
)]
use assert_cmd::cargo::cargo_bin_cmd;
use predicates::prelude::PredicateBooleanExt;

fn bin_name() -> &'static str {
    #[cfg(feature = "beta")]
    {
        "git-forest-beta"
    }
    #[cfg(not(feature = "beta"))]
    {
        "git-forest"
    }
}

/// The built binary for this channel, in its own isolated environment (see `ForestCmd`).
fn bin_cmd() -> ForestCmd {
    ForestCmd::new()
}

// --- Test isolation ---
//
// No test reads or writes the developer's home, and no test lets the version check act: it
// would write its state file, start a background `--internal-version-check` process and send the
// current version to the update server. Every command runs through `ForestCmd`, whose state
// directory leaves the check nothing to do whatever the test's config says, and which fails the
// test if that state changes. Environments whose first command is `init --force` (`setup_new_env`
// and the goldens) also disable the check in their config. The tests that exercise the check
// itself opt out by name, and those that need the network or the background check run only with
// `--ignored`.

/// The version-check state that leaves the check nothing to do: a check that ran recently (dated
/// in the future, so it never goes stale) and found the current version. With it, the check
/// prints no notice, writes no state, starts no background check and contacts no server.
fn inert_version_state() -> String {
    format!(
        "[version_check]\nlast_checked = \"2099-01-01T00:00:00Z\"\nlatest_version = \"{}\"\n",
        env!("CARGO_PKG_VERSION")
    )
}

/// One command of the built binary in its own environment: HOME is an empty directory unless the
/// test sets its own, XDG_CONFIG_HOME is cleared unless the test sets it, and XDG_STATE_HOME is
/// the command's own directory, seeded with `inert_version_state`. After the run the command
/// fails the test if that state changed. A test that needs another state directory says so with
/// `state_home` or `exercise_version_check`; setting XDG_STATE_HOME directly is refused.
struct ForestCmd {
    cmd: assert_cmd::Command,
    guard: StateGuard,
    _sandbox: tempfile::TempDir,
}

/// What a command checks about the version-check state after it runs.
enum StateGuard {
    /// The seeded state at this path must still hold `inert_version_state`, or be gone (`reset`
    /// deletes it).
    Inert(std::path::PathBuf),
    /// The test chose the state directory and checks it itself.
    ChosenByTest,
}

impl ForestCmd {
    fn new() -> Self {
        let sandbox = tempfile::tempdir().unwrap();
        let home = sandbox.path().join("home");
        let state_home = sandbox.path().join("state");
        let state_dir = state_home.join(bin_name());
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();
        let state_file = state_dir.join("state.toml");
        std::fs::write(&state_file, inert_version_state()).unwrap();

        // The only place the binary is built into a command, so nothing bypasses the isolation.
        #[cfg(feature = "beta")]
        let mut cmd = cargo_bin_cmd!("git-forest-beta");
        #[cfg(not(feature = "beta"))]
        let mut cmd = cargo_bin_cmd!("git-forest");
        cmd.env("HOME", &home)
            .env_remove("XDG_CONFIG_HOME")
            .env("XDG_STATE_HOME", &state_home);
        Self {
            cmd,
            guard: StateGuard::Inert(state_file),
            _sandbox: sandbox,
        }
    }

    fn arg(&mut self, arg: impl AsRef<std::ffi::OsStr>) -> &mut Self {
        self.cmd.arg(arg);
        self
    }

    fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        self.cmd.args(args);
        self
    }

    fn env(
        &mut self,
        key: impl AsRef<std::ffi::OsStr>,
        value: impl AsRef<std::ffi::OsStr>,
    ) -> &mut Self {
        refuse_state_home(key.as_ref());
        self.cmd.env(key, value);
        self
    }

    fn env_remove(&mut self, key: impl AsRef<std::ffi::OsStr>) -> &mut Self {
        refuse_state_home(key.as_ref());
        self.cmd.env_remove(key);
        self
    }

    /// Points XDG_STATE_HOME at `dir`, which the test guards itself: the goldens disable the
    /// check in their config and assert that `dir` never appears.
    fn state_home(&mut self, dir: impl AsRef<std::path::Path>) -> &mut Self {
        self.cmd.env("XDG_STATE_HOME", dir.as_ref());
        self.guard = StateGuard::ChosenByTest;
        self
    }

    /// Lets the version check use the state under HOME, for the tests that exercise the check
    /// itself and seed that state first.
    fn exercise_version_check(&mut self) -> &mut Self {
        self.cmd.env_remove("XDG_STATE_HOME");
        self.guard = StateGuard::ChosenByTest;
        self
    }

    fn output(&mut self) -> std::io::Result<std::process::Output> {
        let output = self.cmd.output();
        self.check_state();
        output
    }

    fn assert(&mut self) -> assert_cmd::assert::Assert {
        let assert = self.cmd.assert();
        self.check_state();
        assert
    }

    fn check_state(&self) {
        let StateGuard::Inert(path) = &self.guard else {
            return;
        };
        match std::fs::read_to_string(path) {
            Ok(state) => assert_eq!(
                state,
                inert_version_state(),
                "the version check ran in a test and changed {}; run the binary through bin_cmd() \
                 and keep its state directory",
                path.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("cannot read {}: {error}", path.display()),
        }
    }
}

/// Refuses XDG_STATE_HOME through `env` or `env_remove`: it holds the version check's state.
fn refuse_state_home(key: &std::ffi::OsStr) {
    assert!(
        key != "XDG_STATE_HOME",
        "XDG_STATE_HOME holds the version check's state; leave it to bin_cmd(), or choose it with \
         state_home() or exercise_version_check() so the test says why"
    );
}

#[test]
#[should_panic(expected = "the version check ran in a test")]
fn the_isolation_guard_fails_when_the_version_check_changes_its_state() {
    let mut cmd = bin_cmd();
    let StateGuard::Inert(state) = &cmd.guard else {
        panic!("bin_cmd() should seed its own state");
    };
    // Stand in for a version check that rewrote its state during the run.
    std::fs::write(
        state,
        "[version_check]\nlast_checked = \"2020-01-01T00:00:00Z\"\n",
    )
    .unwrap();
    let _ = cmd.arg("--version").output();
}

#[test]
#[should_panic(expected = "XDG_STATE_HOME holds the version check's state")]
fn the_isolation_guard_refuses_an_unexplained_state_directory() {
    bin_cmd().env_remove("XDG_STATE_HOME");
}

#[test]
fn help_exits_zero() {
    bin_cmd().arg("--help").assert().success();
}

#[test]
fn init_without_feature_branch_template_shows_hint() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("my-repo");
    create_test_git_repo(&repo_dir);

    bin_cmd()
        .args(["init", "--repo", repo_dir.to_str().unwrap()])
        .assert()
        .failure()
        .stderr(predicates::str::contains("--feature-branch-template"));
}

#[test]
fn init_show_path() {
    bin_cmd()
        .args(["init", "--show-path"])
        .assert()
        .success()
        .stdout(predicates::str::contains("config.toml"));
}

/// Returns the env vars needed to isolate config to a fake home directory.
/// XDG paths resolve via $HOME (~/.config/git-forest/) on Unix/macOS.
/// We clear XDG_CONFIG_HOME so the $HOME default is used; XDG_STATE_HOME is each command's own
/// (see `ForestCmd`).
fn config_env(fake_home: &std::path::Path) -> Vec<(&'static str, std::path::PathBuf)> {
    vec![("HOME", fake_home.to_path_buf())]
}

const CLEARED_XDG_VARS: [&str; 1] = ["XDG_CONFIG_HOME"];

/// Returns the expected config path under a fake home directory.
fn expected_config_path(fake_home: &std::path::Path) -> std::path::PathBuf {
    fake_home
        .join(".config")
        .join(bin_name())
        .join("config.toml")
}

fn create_test_git_repo(dir: &std::path::Path) {
    std::fs::create_dir_all(dir).unwrap();
    let run = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@test.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@test.com")
            .output()
            .unwrap();
    };
    run(&["init", "-b", "main"]);
    run(&["commit", "--allow-empty", "-m", "initial"]);
}

#[test]
fn init_creates_config() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("my-repo");
    create_test_git_repo(&repo_dir);

    let fake_home = tmp.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();

    let expected_config = expected_config_path(&fake_home);

    let mut cmd = bin_cmd();
    cmd.args([
        "init",
        "--feature-branch-template",
        "testuser/{name}",
        "--repo",
        repo_dir.to_str().unwrap(),
        "--force",
    ]);
    for (k, v) in config_env(&fake_home) {
        cmd.env(k, v);
    }
    for k in CLEARED_XDG_VARS {
        cmd.env_remove(k);
    }
    cmd.assert()
        .success()
        .stdout(predicates::str::contains("Config written to"));

    assert!(expected_config.exists());
}

#[test]
fn init_force_overwrites() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("my-repo");
    create_test_git_repo(&repo_dir);

    let fake_home = tmp.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();

    let run_init = |force: bool| {
        let mut cmd = bin_cmd();
        cmd.args([
            "init",
            "--feature-branch-template",
            "testuser/{name}",
            "--repo",
            repo_dir.to_str().unwrap(),
        ]);
        if force {
            cmd.arg("--force");
        }
        for (k, v) in config_env(&fake_home) {
            cmd.env(k, v);
        }
        for k in CLEARED_XDG_VARS {
            cmd.env_remove(k);
        }
        cmd
    };

    // First run succeeds
    run_init(false).assert().success();
    // Second run without force fails
    run_init(false)
        .assert()
        .failure()
        .stderr(predicates::str::contains("already exists"));
    // Third run with force succeeds
    run_init(true).assert().success();
}

#[test]
fn init_json_output() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("my-repo");
    create_test_git_repo(&repo_dir);

    let fake_home = tmp.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();

    bin_cmd()
        .args([
            "--json",
            "init",
            "--feature-branch-template",
            "testuser/{name}",
            "--repo",
            repo_dir.to_str().unwrap(),
            "--force",
        ])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success()
        .stdout(predicates::str::contains("\"config_path\""))
        .stdout(predicates::str::contains("\"worktree_base\""));
}

#[test]
fn subcommand_new_requires_mode() {
    bin_cmd()
        .args(["new", "test-feature"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("--mode"));
}

#[cfg(feature = "stable")]
#[test]
fn new_without_config_shows_init_hint() {
    with_no_config()
        .args(["new", "test-feature", "--mode", "feature"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("git forest init"));
}

#[cfg(feature = "stable")]
#[test]
fn subcommand_rm_recognized() {
    // rm without config should fail with init hint (same as other commands)
    with_no_config()
        .args(["rm", "test-feature"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("git forest init"));
}

fn with_no_config() -> ForestCmd {
    let tmp = tempfile::tempdir().unwrap();
    let fake_home = tmp.path().join("empty-home");
    std::fs::create_dir_all(&fake_home).unwrap();
    let mut cmd = bin_cmd();
    for (k, v) in config_env(&fake_home) {
        cmd.env(k, v);
    }
    for k in CLEARED_XDG_VARS {
        cmd.env_remove(k);
    }
    // Keep tmpdir alive by leaking it (tests are short-lived)
    std::mem::forget(tmp);
    cmd
}

#[cfg(feature = "stable")]
#[test]
fn ls_without_config_shows_init_hint() {
    with_no_config()
        .arg("ls")
        .assert()
        .failure()
        .stderr(predicates::str::contains("git forest init"));
}

#[cfg(feature = "stable")]
#[test]
fn status_without_config_shows_init_hint() {
    with_no_config()
        .arg("status")
        .assert()
        .failure()
        .stderr(predicates::str::contains("git forest init"));
}

#[cfg(feature = "stable")]
#[test]
fn exec_without_config_shows_init_hint() {
    with_no_config()
        .args(["exec", "test-forest", "--", "echo", "hello"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("git forest init"));
}

#[test]
fn no_args_shows_help() {
    bin_cmd().assert().failure();
}

// --- new command integration tests ---

/// Creates a bare repo + regular repo with the bare as origin, returns the regular repo path.
fn create_repo_with_remote(base: &std::path::Path, name: &str) -> std::path::PathBuf {
    let bare_path = base.join("bare").join(format!("{}.git", name));
    let repo_path = base.join("src").join(name);

    std::fs::create_dir_all(&bare_path).unwrap();
    std::fs::create_dir_all(&repo_path).unwrap();

    let run = |dir: &std::path::Path, args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@test.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@test.com")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} in {} failed: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    };

    run(&bare_path, &["init", "--bare", "-b", "main"]);
    run(&repo_path, &["init", "-b", "main"]);
    run(
        &repo_path,
        &["remote", "add", "origin", bare_path.to_str().unwrap()],
    );
    run(&repo_path, &["commit", "--allow-empty", "-m", "initial"]);
    run(&repo_path, &["push", "origin", "main"]);
    run(&repo_path, &["fetch", "origin"]);

    repo_path
}

/// A config with a placeholder template and the version check disabled, for an environment
/// whose first command is `init --force`: the parser refuses a `default_template` that names no
/// template, and `init --force` replaces the placeholder and keeps `[version_check]`.
const VERSION_CHECK_DISABLED_CONFIG: &str = r#"default_template = "default"

[template.default]
worktree_base = "/placeholder"
base_branch = "main"
feature_branch_template = "placeholder/{name}"
repos = [{ path = "/placeholder/repo" }]

[version_check]
enabled = false
"#;

/// Writes `VERSION_CHECK_DISABLED_CONFIG` as the config under `fake_home`.
fn write_version_check_disabled_config(fake_home: &std::path::Path) {
    let config_dir = fake_home.join(".config").join(bin_name());
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        VERSION_CHECK_DISABLED_CONFIG,
    )
    .unwrap();
}

/// Sets up a complete test environment: fake HOME, two repos with remotes, and a config with
/// the version check disabled before the first command. Returns (tmpdir, fake_home,
/// worktree_base).
fn setup_new_env() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let fake_home = tmp.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();
    write_version_check_disabled_config(&fake_home);

    let repo_a = create_repo_with_remote(tmp.path(), "foo-api");
    let repo_b = create_repo_with_remote(tmp.path(), "foo-web");
    let worktree_base = tmp.path().join("worktrees");

    // Init config
    bin_cmd()
        .args([
            "init",
            "--feature-branch-template",
            "testuser/{name}",
            "--repo",
            repo_a.to_str().unwrap(),
            "--repo",
            repo_b.to_str().unwrap(),
            "--base-branch",
            "main",
            "--worktree-base",
            worktree_base.to_str().unwrap(),
            "--disposable-root-entry",
            ".idea",
            "--force",
        ])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    (tmp, fake_home, worktree_base)
}

fn run_git(dir: &std::path::Path, args: &[&str]) -> Vec<u8> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@test.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@test.com")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {:?} in {} failed: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[test]
fn new_feature_mode_creates_forest() {
    let (tmp, fake_home, worktree_base) = setup_new_env();

    bin_cmd()
        .args(["new", "my-feature", "--mode", "feature", "--no-fetch"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success()
        .stdout(predicates::str::contains("my-feature"))
        .stdout(predicates::str::contains("feature"));

    // Verify forest directory and worktrees exist
    let forest_dir = worktree_base.join("my-feature");
    assert!(forest_dir.exists());
    assert!(forest_dir.join("foo-api").exists());
    assert!(forest_dir.join("foo-web").exists());
    assert!(forest_dir.join(".forest-meta.toml").exists());

    drop(tmp);
}

#[test]
fn new_review_mode_with_repo_branch() {
    let (tmp, fake_home, base) = setup_new_env();
    let web = tmp.path().join("src/foo-web");
    run_git(&web, &["checkout", "-b", "custom/branch"]);
    run_git(&web, &["commit", "--allow-empty", "-m", "PR head"]);
    let head = run_git(&web, &["rev-parse", "HEAD"]);
    run_git(&web, &["checkout", "main"]);
    let api_base = run_git(
        &tmp.path().join("src/foo-api"),
        &["rev-parse", "origin/main"],
    );

    let output = bin_cmd()
        .args([
            "new",
            "review-pr",
            "--mode",
            "review",
            "--repo-branch",
            "foo-web=custom/branch",
            "--no-fetch",
            "--json",
        ])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();
    let result: serde_json::Value = serde_json::from_slice(&output.get_output().stdout).unwrap();
    assert_eq!(result["repos"][0]["branch"], "forest/review-pr");
    assert_eq!(result["repos"][0]["checkout_kind"], "new_branch");
    assert_eq!(result["repos"][1]["branch"], "custom/branch");
    assert_eq!(result["repos"][1]["checkout_kind"], "existing_local");
    let forest = base.join("review-pr");
    assert_eq!(
        run_git(&forest.join("foo-api"), &["rev-parse", "HEAD"]),
        api_base
    );
    assert_eq!(
        run_git(&forest.join("foo-web"), &["rev-parse", "HEAD"]),
        head
    );
}

#[test]
fn new_review_missing_branch_refuses_the_whole_forest() {
    let (tmp, home, base) = setup_new_env();
    let api = tmp.path().join("src/foo-api");
    let web = tmp.path().join("src/foo-web");
    // A matching branch on a different remote must not satisfy the override.
    run_git(&web, &["update-ref", "refs/remotes/other/topic", "HEAD"]);
    let inventory = || {
        [&api, &web].map(|repo| {
            (
                run_git(repo, &["for-each-ref", "refs/heads/"]),
                run_git(repo, &["worktree", "list", "--porcelain", "-z"]),
            )
        })
    };
    let before = inventory();
    for dry_run in [true, false] {
        for json in [true, false] {
            let mut cmd = bin_cmd();
            cmd.args([
                "new",
                "review",
                "--mode",
                "review",
                "--repo-branch",
                "foo-web=topic",
                "--no-fetch",
            ])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"));
            if dry_run {
                cmd.arg("--dry-run");
            }
            if json {
                cmd.arg("--json");
            }
            let failure = cmd.assert().code(1);
            let output = failure.get_output();
            let message = "review branch \"topic\" for repo \"foo-web\" not found locally or as remote-tracking ref \"origin/topic\"";
            if json {
                assert!(output.stderr.is_empty());
                let doc: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(doc["error"]["code"], "command-failed");
                assert_eq!(doc["error"]["message"], message);
                assert!(doc["error"]["hint"].as_str().unwrap().contains("fetch"));
            } else {
                assert!(output.stdout.is_empty());
                let stderr = std::str::from_utf8(&output.stderr).unwrap();
                assert!(stderr.contains(message), "{stderr}");
                assert!(stderr.contains("\n  hint: "), "{stderr}");
            }
            assert!(!base.join("review").exists());
            assert_eq!(inventory(), before);
        }
    }
}

#[test]
fn new_dry_run_does_not_create() {
    let (tmp, fake_home, worktree_base) = setup_new_env();

    bin_cmd()
        .args([
            "new",
            "dry-test",
            "--mode",
            "feature",
            "--no-fetch",
            "--dry-run",
        ])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success()
        .stdout(predicates::str::contains("Dry run"))
        .stdout(predicates::str::contains("dry-test"));

    // Forest directory should NOT exist
    let forest_dir = worktree_base.join("dry-test");
    assert!(!forest_dir.exists());

    drop(tmp);
}

#[test]
fn new_json_output() {
    let (tmp, fake_home, _) = setup_new_env();

    let output = bin_cmd()
        .args([
            "--json",
            "new",
            "json-test",
            "--mode",
            "feature",
            "--no-fetch",
        ])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(json["forest_name"], "json-test");
    assert_eq!(json["mode"], "feature");
    assert_eq!(json["dry_run"], false);
    assert!(json["repos"].is_array());
    assert_eq!(json["repos"].as_array().unwrap().len(), 2);
    assert!(json["repos"][0]["checkout_kind"].is_string());
    assert_eq!(json["disposable_root_entries"][0], ".idea");

    drop(tmp);
}

#[test]
fn new_duplicate_forest_name_errors() {
    let (tmp, fake_home, _) = setup_new_env();

    // First create succeeds
    bin_cmd()
        .args(["new", "dup-forest", "--mode", "feature", "--no-fetch"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    // Second create fails
    bin_cmd()
        .args(["new", "dup-forest", "--mode", "feature", "--no-fetch"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .failure()
        .stderr(predicates::str::contains("already exists"));

    drop(tmp);
}

#[test]
fn new_no_fetch_skips_fetch() {
    let (tmp, fake_home, _) = setup_new_env();

    // --no-fetch should work even if we can't reach the remote
    bin_cmd()
        .args(["new", "no-fetch-test", "--mode", "feature", "--no-fetch"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    drop(tmp);
}

#[test]
fn ls_shows_new_forest() {
    let (tmp, fake_home, _) = setup_new_env();

    bin_cmd()
        .args(["new", "visible-forest", "--mode", "feature", "--no-fetch"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    bin_cmd()
        .arg("ls")
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success()
        .stdout(predicates::str::contains("visible-forest"));

    drop(tmp);
}

#[test]
fn init_keeps_the_config_sections_it_does_not_own() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_home = tmp.path().join("home");
    let config_dir = fake_home.join(".config").join(bin_name());
    std::fs::create_dir_all(&config_dir).unwrap();
    let config_path = config_dir.join("config.toml");
    std::fs::write(
        &config_path,
        format!("note = \"kept\"\n{VERSION_CHECK_DISABLED_CONFIG}\n[other]\nx = 1\n"),
    )
    .unwrap();
    let repo = create_repo_with_remote(tmp.path(), "foo-api");
    let worktree_base = tmp.path().join("worktrees");

    bin_cmd()
        .args([
            "init",
            "--feature-branch-template",
            "testuser/{name}",
            "--repo",
            repo.to_str().unwrap(),
            "--base-branch",
            "main",
            "--worktree-base",
            worktree_base.to_str().unwrap(),
            "--force",
        ])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    let written = std::fs::read_to_string(&config_path).unwrap();
    let lines: Vec<&str> = written.lines().collect();
    for line in [
        "note = \"kept\"",
        "[other]",
        "x = 1",
        "[version_check]",
        "enabled = false",
    ] {
        assert!(
            lines.contains(&line),
            "{line:?} is missing from:\n{written}"
        );
    }
}

#[test]
fn forest_commands_ignore_a_malformed_version_check_table() {
    let (tmp, fake_home, _) = setup_new_env();
    let config_path = expected_config_path(&fake_home);
    let config = std::fs::read_to_string(&config_path).unwrap();
    assert!(config.contains("enabled = false"), "{config}");
    std::fs::write(
        &config_path,
        config.replace("enabled = false", "enabled = \"no\""),
    )
    .unwrap();

    bin_cmd()
        .arg("ls")
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success()
        .stderr(predicates::str::contains("failed to parse config").not());

    drop(tmp);
}

#[test]
fn ls_succeeds_when_inventory_has_only_findings() {
    let (tmp, fake_home, worktree_base) = setup_new_env();
    let unreadable_dir = worktree_base.join("unreadable");
    std::fs::create_dir_all(&unreadable_dir).unwrap();
    std::fs::write(
        unreadable_dir.join(".forest-meta.toml"),
        "not valid metadata",
    )
    .unwrap();
    let missing_dir = worktree_base.join("missing");
    std::fs::create_dir_all(&missing_dir).unwrap();

    let json_output = bin_cmd()
        .args(["--json", "ls"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .output()
        .unwrap();

    assert!(
        json_output.status.success(),
        "ls stderr: {}",
        String::from_utf8_lossy(&json_output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&json_output.stdout).unwrap();
    assert!(json["forests"].as_array().unwrap().is_empty());
    assert_eq!(json["findings"].as_array().unwrap().len(), 2);

    bin_cmd()
        .arg("ls")
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success()
        .stdout(predicates::str::contains("No readable forests found"))
        .stdout(predicates::str::contains("Inventory findings:"))
        .stdout(predicates::str::contains("missing-metadata"))
        .stdout(predicates::str::contains("unreadable-metadata"));

    drop(tmp);
}

#[test]
fn ls_json_succeeds_with_partial_inventory_findings() {
    let (tmp, fake_home, worktree_base) = setup_new_env();

    bin_cmd()
        .args(["new", "readable", "--mode", "feature", "--no-fetch"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    let unreadable_dir = worktree_base.join("unreadable");
    std::fs::create_dir_all(&unreadable_dir).unwrap();
    std::fs::write(
        unreadable_dir.join(".forest-meta.toml"),
        "not valid metadata",
    )
    .unwrap();
    let missing_dir = worktree_base.join("missing");
    std::fs::create_dir_all(&missing_dir).unwrap();

    let output = bin_cmd()
        .args(["--json", "ls"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "ls stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(json["forests"]
        .as_array()
        .unwrap()
        .iter()
        .any(|forest| forest["name"] == "readable"));
    assert!(json["findings"].as_array().unwrap().iter().any(|finding| {
        finding["code"] == "missing-metadata"
            && finding["path"] == missing_dir.to_string_lossy().as_ref()
    }));
    assert!(json["findings"].as_array().unwrap().iter().any(|finding| {
        finding["code"] == "unreadable-metadata"
            && finding["path"] == unreadable_dir.to_string_lossy().as_ref()
            && finding["message"]
                .as_str()
                .unwrap()
                .contains("failed to parse forest meta TOML")
    }));

    drop(tmp);
}

#[test]
fn ls_json_suppresses_dot_prefixed_directory_without_metadata() {
    let (tmp, fake_home, worktree_base) = setup_new_env();
    let hidden_missing_dir = worktree_base.join(".claude");
    let hidden_unreadable_dir = worktree_base.join(".hidden-unreadable");
    let visible_missing_dir = worktree_base.join("visible-missing");
    std::fs::create_dir_all(&hidden_missing_dir).unwrap();
    std::fs::create_dir_all(&hidden_unreadable_dir).unwrap();
    std::fs::write(
        hidden_unreadable_dir.join(".forest-meta.toml"),
        "not valid metadata",
    )
    .unwrap();
    std::fs::create_dir_all(&visible_missing_dir).unwrap();

    let output = bin_cmd()
        .args(["--json", "ls"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "ls stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let findings = json["findings"].as_array().unwrap();
    assert_eq!(findings.len(), 2);
    assert!(findings.iter().any(|finding| {
        finding["code"] == "unreadable-metadata"
            && finding["path"] == hidden_unreadable_dir.to_string_lossy().as_ref()
    }));
    assert!(findings.iter().any(|finding| {
        finding["code"] == "missing-metadata"
            && finding["path"] == visible_missing_dir.to_string_lossy().as_ref()
    }));
    assert!(!findings
        .iter()
        .any(|finding| finding["path"] == hidden_missing_dir.to_string_lossy().as_ref()));

    drop(tmp);
}

#[test]
fn named_commands_ignore_unreadable_sibling_metadata() {
    let (tmp, fake_home, worktree_base) = setup_new_env();

    bin_cmd()
        .args(["new", "good-one", "--mode", "feature", "--no-fetch"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    let unreadable_dir = worktree_base.join("bad-one");
    std::fs::create_dir_all(&unreadable_dir).unwrap();
    std::fs::write(
        unreadable_dir.join(".forest-meta.toml"),
        "not valid metadata",
    )
    .unwrap();

    bin_cmd()
        .args(["--json", "status", "good-one"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    bin_cmd()
        .args(["exec", "good-one", "--", "git", "status", "--short"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    bin_cmd()
        .args(["--json", "rm", "good-one", "--dry-run"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    bin_cmd()
        .args(["status", "bad-one"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .failure()
        .stderr(predicates::str::contains("could not read forest metadata"));

    bin_cmd()
        .args(["--json", "rm", "--all", "--dry-run"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .failure()
        .stdout(predicates::str::contains("\"command-failed\""))
        .stdout(predicates::str::contains("could not read forest metadata"));

    assert!(worktree_base.join("good-one").exists());
    drop(tmp);
}

#[test]
fn json_outputs_report_branch_metadata_drift() {
    let (tmp, fake_home, worktree_base) = setup_new_env();

    bin_cmd()
        .args(["new", "json-drift", "--mode", "feature", "--no-fetch"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    let source_repo = tmp.path().join("src").join("foo-api");
    let forest_dir = worktree_base.join("json-drift");
    let worktree = forest_dir.join("foo-api");
    run_git(&source_repo, &["checkout", "-b", "source-other"]);
    run_git(&worktree, &["checkout", "main"]);

    let status_output = bin_cmd()
        .args(["--json", "status", "json-drift"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .output()
        .unwrap();
    assert!(
        status_output.status.success(),
        "status stderr: {}",
        String::from_utf8_lossy(&status_output.stderr)
    );
    let status_json: serde_json::Value = serde_json::from_slice(&status_output.stdout).unwrap();
    assert_eq!(
        status_json["repos"][0]["branch_state"]["expected_branch"],
        "testuser/json-drift"
    );
    assert_eq!(
        status_json["repos"][0]["branch_state"]["actual_type"],
        "branch"
    );
    assert_eq!(
        status_json["repos"][0]["branch_state"]["actual_branch"],
        "main"
    );
    assert_eq!(
        status_json["repos"][0]["branch_state"]["branch_drift"],
        true
    );

    let ls_output = bin_cmd()
        .args(["--json", "ls"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .output()
        .unwrap();
    assert!(
        ls_output.status.success(),
        "ls stderr: {}",
        String::from_utf8_lossy(&ls_output.stderr)
    );
    let ls_json: serde_json::Value = serde_json::from_slice(&ls_output.stdout).unwrap();
    assert_eq!(ls_json["forests"][0]["branch_drift_count"], 1);
    assert_eq!(
        ls_json["forests"][0]["branch_drifts"][0]["branch_state"]["actual_type"],
        "branch"
    );
    assert_eq!(
        ls_json["forests"][0]["branch_drifts"][0]["branch_state"]["actual_branch"],
        "main"
    );
    assert_eq!(ls_json["forests"][0]["branch_lookup_error_count"], 0);

    let rm_output = bin_cmd()
        .args(["--json", "rm", "json-drift", "--dry-run"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .output()
        .unwrap();
    assert!(
        rm_output.status.success(),
        "rm stderr: {}",
        String::from_utf8_lossy(&rm_output.stderr)
    );
    let rm_json: serde_json::Value = serde_json::from_slice(&rm_output.stdout).unwrap();
    assert_eq!(
        rm_json["repos"][0]["branch_state"]["expected_branch"],
        "testuser/json-drift"
    );
    assert_eq!(rm_json["repos"][0]["branch_state"]["actual_type"], "branch");
    assert_eq!(rm_json["repos"][0]["branch_state"]["actual_branch"], "main");
    assert_eq!(rm_json["repos"][0]["branch_state"]["branch_drift"], true);
    assert!(worktree.exists());

    drop(tmp);
}

#[test]
fn json_rm_reports_detached_head_safety_outcomes() {
    let (tmp, fake_home, worktree_base) = setup_new_env();

    bin_cmd()
        .args(["new", "json-detached", "--mode", "feature", "--no-fetch"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    let forest_dir = worktree_base.join("json-detached");
    let worktree = forest_dir.join("foo-api");
    run_git(&worktree, &["checkout", "--detach", "HEAD"]);
    std::fs::write(worktree.join("detached.txt"), "unique detached work").unwrap();
    run_git(&worktree, &["add", "detached.txt"]);
    run_git(&worktree, &["commit", "-m", "detached commit"]);

    let status_output = bin_cmd()
        .args(["--json", "status", "json-detached"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .output()
        .unwrap();
    assert!(
        status_output.status.success(),
        "status stderr: {}",
        String::from_utf8_lossy(&status_output.stderr)
    );
    let status_json: serde_json::Value = serde_json::from_slice(&status_output.stdout).unwrap();
    assert_eq!(
        status_json["repos"][0]["branch_state"]["actual_type"],
        "detached"
    );
    assert_eq!(
        status_json["repos"][0]["branch_state"]["branch_drift"],
        true
    );

    let rm_output = bin_cmd()
        .args(["--json", "rm", "json-detached", "--dry-run"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .output()
        .unwrap();
    assert!(
        !rm_output.status.success(),
        "rm should fail safely for unique detached HEAD"
    );
    let rm_json: serde_json::Value = serde_json::from_slice(&rm_output.stdout).unwrap();
    assert_eq!(
        rm_json["repos"][0]["branch_state"]["actual_type"],
        "detached"
    );
    assert_eq!(rm_json["repos"][0]["worktree_removed"]["status"], "failed");
    assert!(rm_json["repos"][0]["worktree_removed"]["error"]
        .as_str()
        .unwrap()
        .contains("detached HEAD"));
    assert_eq!(rm_json["repos"][0]["branch_deleted"]["status"], "skipped");
    assert_eq!(
        rm_json["repos"][0]["branch_deleted"]["reason"],
        "worktree not removed"
    );
    assert!(rm_json["errors"][0]["message"]
        .as_str()
        .unwrap()
        .contains("not reachable"));
    assert!(worktree.exists());

    drop(tmp);
}

// --- rm command integration tests ---

#[test]
fn rm_removes_forest() {
    let (tmp, fake_home, worktree_base) = setup_new_env();

    // Create forest
    bin_cmd()
        .args(["new", "rm-e2e", "--mode", "feature", "--no-fetch"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    let forest_dir = worktree_base.join("rm-e2e");
    assert!(forest_dir.exists());
    assert!(forest_dir.join("foo-api").exists());
    assert!(forest_dir.join("foo-web").exists());
    std::fs::create_dir(forest_dir.join(".idea")).unwrap();
    std::fs::write(forest_dir.join(".idea/workspace.xml"), "incidental").unwrap();

    // Remove forest
    bin_cmd()
        .args(["rm", "rm-e2e"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success()
        .stdout(predicates::str::contains("Removing forest"))
        .stdout(predicates::str::contains(
            "Discarded forest-root entry .idea",
        ));

    // Verify everything is gone
    assert!(!forest_dir.exists());
    assert!(!forest_dir.join("foo-api").exists());
    assert!(!forest_dir.join("foo-web").exists());

    drop(tmp);
}

#[test]
fn rm_dry_run_preserves_forest() {
    let (tmp, fake_home, worktree_base) = setup_new_env();

    bin_cmd()
        .args(["new", "rm-dry-e2e", "--mode", "feature", "--no-fetch"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    let forest_dir = worktree_base.join("rm-dry-e2e");
    assert!(forest_dir.exists());
    std::fs::create_dir(forest_dir.join(".idea")).unwrap();
    std::fs::write(forest_dir.join(".idea/workspace.xml"), "incidental").unwrap();

    // Dry run
    bin_cmd()
        .args(["rm", "rm-dry-e2e", "--dry-run"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success()
        .stdout(predicates::str::contains("Dry run"))
        .stdout(predicates::str::contains("Would remove forest"))
        .stdout(predicates::str::contains(
            "Would discard forest-root entry .idea",
        ));

    // Everything should still exist
    assert!(forest_dir.exists());
    assert!(forest_dir.join("foo-api").exists());
    assert!(forest_dir.join(".forest-meta.toml").exists());

    drop(tmp);
}

#[test]
fn rm_json_output() {
    let (tmp, fake_home, worktree_base) = setup_new_env();

    bin_cmd()
        .args(["new", "rm-json-e2e", "--mode", "feature", "--no-fetch"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();
    let forest_dir = worktree_base.join("rm-json-e2e");
    std::fs::create_dir(forest_dir.join(".idea")).unwrap();
    std::fs::write(forest_dir.join(".idea/workspace.xml"), "incidental").unwrap();

    let output = bin_cmd()
        .args(["--json", "rm", "rm-json-e2e"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(json["forest_name"], "rm-json-e2e");
    assert_eq!(json["dry_run"], false);
    assert!(json["repos"].is_array());
    assert_eq!(json["repos"].as_array().unwrap().len(), 2);
    assert!(json["forest_dir_removed"].as_bool().unwrap());
    assert!(json["errors"].as_array().unwrap().is_empty());
    assert_eq!(json["forest_root_cleanup"][0]["path"], ".idea");
    assert_eq!(json["forest_root_cleanup"][0]["kind"], "disposable_entry");
    assert_eq!(
        json["forest_root_cleanup"][0]["removal"]["status"],
        "success"
    );

    drop(tmp);
}

#[test]
fn rm_one_off_disposable_entry_is_previewed_and_removed() {
    let (tmp, fake_home, worktree_base) = setup_new_env();

    bin_cmd()
        .args(["new", "rm-one-off-e2e", "--mode", "feature", "--no-fetch"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();
    let forest_dir = worktree_base.join("rm-one-off-e2e");
    std::fs::create_dir(forest_dir.join(".claude")).unwrap();
    std::fs::write(forest_dir.join(".claude/state.json"), "incidental").unwrap();

    let preview = bin_cmd()
        .args([
            "--json",
            "rm",
            "rm-one-off-e2e",
            "--discard-root-entry",
            ".claude",
            "--dry-run",
        ])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .output()
        .unwrap();

    assert!(preview.status.success());
    let json: serde_json::Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(json["force"], false);
    assert_eq!(json["forest_root_cleanup"][0]["path"], ".claude");
    assert!(forest_dir.join(".claude/state.json").exists());

    bin_cmd()
        .args(["rm", "rm-one-off-e2e", "--discard-root-entry", ".claude"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success()
        .stdout(predicates::str::contains(
            "Discarded forest-root entry .claude",
        ));

    assert!(!forest_dir.exists());
    drop(tmp);
}

#[test]
fn rm_rejects_nested_disposable_entry_and_force_combination_at_cli_boundary() {
    with_no_config()
        .args(["rm", "test-forest", "--discard-root-entry", ".claude/cache"])
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "use one exact name at the forest root",
        ));

    with_no_config()
        .args([
            "rm",
            "test-forest",
            "--force",
            "--discard-root-entry",
            ".idea",
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("cannot be used with"));
}

#[test]
fn rm_rejects_repeated_one_off_disposable_entry() {
    let (_tmp, fake_home, _) = setup_new_env();

    bin_cmd()
        .args([
            "new",
            "rm-duplicate-one-off",
            "--mode",
            "feature",
            "--no-fetch",
        ])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    bin_cmd()
        .args([
            "rm",
            "rm-duplicate-one-off",
            "--discard-root-entry",
            ".claude",
            "--discard-root-entry",
            ".claude",
            "--dry-run",
        ])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .failure()
        .stderr(predicates::str::contains("duplicate disposable root entry"));
}

#[test]
fn rm_nonexistent_forest_errors() {
    let (_tmp, fake_home, _) = setup_new_env();

    bin_cmd()
        .args(["rm", "does-not-exist"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .failure()
        .stderr(predicates::str::contains("not found"));
}

#[test]
fn rm_force_flag() {
    let (tmp, fake_home, worktree_base) = setup_new_env();

    bin_cmd()
        .args(["new", "rm-force-e2e", "--mode", "feature", "--no-fetch"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    let forest_dir = worktree_base.join("rm-force-e2e");

    // Make foo-api dirty
    let dirty_file = forest_dir.join("foo-api").join("dirty.txt");
    std::fs::write(&dirty_file, "dirty content").unwrap();
    let run = |dir: &std::path::Path, args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@test.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@test.com")
            .output()
            .unwrap();
    };
    run(&forest_dir.join("foo-api"), &["add", "dirty.txt"]);

    // Without --force: should exit 1 (partial failure)
    bin_cmd()
        .args(["rm", "rm-force-e2e"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .failure();

    // Re-create (the forest dir still exists with leftover worktree)
    // Need to clean up and recreate
    std::fs::remove_dir_all(&forest_dir).unwrap();
    // Also prune worktrees in source repos
    run(
        &tmp.path().join("src").join("foo-api"),
        &["worktree", "prune"],
    );
    run(
        &tmp.path().join("src").join("foo-web"),
        &["worktree", "prune"],
    );

    bin_cmd()
        .args(["new", "rm-force-e2e", "--mode", "feature", "--no-fetch"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    // Make dirty again
    let dirty_file = forest_dir.join("foo-api").join("dirty2.txt");
    std::fs::write(&dirty_file, "dirty content 2").unwrap();
    run(&forest_dir.join("foo-api"), &["add", "dirty2.txt"]);

    // With --force: should succeed
    bin_cmd()
        .args(["rm", "rm-force-e2e", "--force"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success()
        .stdout(predicates::str::contains("Removing forest"));

    assert!(!forest_dir.exists());

    drop(tmp);
}

// --- multi-template integration tests ---

#[test]
fn init_with_template_name() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("my-repo");
    create_test_git_repo(&repo_dir);

    let fake_home = tmp.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();

    bin_cmd()
        .args([
            "init",
            "--template",
            "my-project",
            "--feature-branch-template",
            "testuser/{name}",
            "--repo",
            repo_dir.to_str().unwrap(),
        ])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success()
        .stdout(predicates::str::contains("Template: my-project"));

    drop(tmp);
}

#[test]
fn new_with_template_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_home = tmp.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();

    let repo_a = create_repo_with_remote(tmp.path(), "alpha-api");
    let repo_b = create_repo_with_remote(tmp.path(), "beta-api");
    let wt_base = tmp.path().join("worktrees");

    // Create template "alpha" with alpha-api
    bin_cmd()
        .args([
            "init",
            "--template",
            "alpha",
            "--feature-branch-template",
            "testuser/{name}",
            "--repo",
            repo_a.to_str().unwrap(),
            "--base-branch",
            "main",
            "--worktree-base",
            wt_base.to_str().unwrap(),
        ])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    // Add template "beta" with beta-api
    bin_cmd()
        .args([
            "init",
            "--template",
            "beta",
            "--feature-branch-template",
            "testuser/{name}",
            "--repo",
            repo_b.to_str().unwrap(),
            "--base-branch",
            "main",
            "--worktree-base",
            wt_base.to_str().unwrap(),
        ])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    // Create forest using --template beta → should only have beta-api
    bin_cmd()
        .args([
            "new",
            "beta-feature",
            "--mode",
            "feature",
            "--template",
            "beta",
            "--no-fetch",
        ])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success()
        .stdout(predicates::str::contains("beta-api"));

    // Forest should exist with only beta-api worktree
    let forest_dir = wt_base.join("beta-feature");
    assert!(forest_dir.join("beta-api").exists());
    assert!(!forest_dir.join("alpha-api").exists());

    drop(tmp);
}

#[test]
fn multi_template_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_home = tmp.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();

    let repo_alpha = create_repo_with_remote(tmp.path(), "foo-api");
    let repo_beta = create_repo_with_remote(tmp.path(), "foo-web");

    let wt_alpha = tmp.path().join("worktrees").join("alpha");
    let wt_beta = tmp.path().join("worktrees").join("beta");

    // init --template alpha with repo foo-api
    bin_cmd()
        .args([
            "init",
            "--template",
            "alpha",
            "--feature-branch-template",
            "testuser/{name}",
            "--repo",
            repo_alpha.to_str().unwrap(),
            "--base-branch",
            "main",
            "--worktree-base",
            wt_alpha.to_str().unwrap(),
        ])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    // init --template beta with repo foo-web
    bin_cmd()
        .args([
            "init",
            "--template",
            "beta",
            "--feature-branch-template",
            "testuser/{name}",
            "--repo",
            repo_beta.to_str().unwrap(),
            "--base-branch",
            "main",
            "--worktree-base",
            wt_beta.to_str().unwrap(),
        ])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    // new alpha-feature --mode feature --template alpha --no-fetch
    bin_cmd()
        .args([
            "new",
            "alpha-feature",
            "--mode",
            "feature",
            "--template",
            "alpha",
            "--no-fetch",
        ])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    // new beta-feature --mode feature --template beta --no-fetch
    bin_cmd()
        .args([
            "new",
            "beta-feature",
            "--mode",
            "feature",
            "--template",
            "beta",
            "--no-fetch",
        ])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    // ls → both forests visible
    bin_cmd()
        .arg("ls")
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success()
        .stdout(predicates::str::contains("alpha-feature"))
        .stdout(predicates::str::contains("beta-feature"));

    // rm alpha-feature
    bin_cmd()
        .args(["rm", "alpha-feature"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    // ls → only beta-feature remains
    bin_cmd()
        .arg("ls")
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success()
        .stdout(predicates::str::contains("beta-feature"))
        .stdout(predicates::str::contains("alpha-feature").not());

    // rm beta-feature
    bin_cmd()
        .args(["rm", "beta-feature"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    // ls → empty
    bin_cmd()
        .arg("ls")
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success()
        .stdout(predicates::str::contains("No forests found"));

    drop(tmp);
}

// --- non-blocking version check integration tests ---

fn write_version_state(
    fake_home: &std::path::Path,
    last_checked: &str,
    latest_version: Option<&str>,
) {
    let state_dir = fake_home.join(".local").join("state").join(bin_name());
    std::fs::create_dir_all(&state_dir).unwrap();
    let mut content = format!("[version_check]\nlast_checked = \"{}\"\n", last_checked);
    if let Some(v) = latest_version {
        content.push_str(&format!("latest_version = \"{}\"\n", v));
    }
    std::fs::write(state_dir.join("state.toml"), content).unwrap();
}

fn read_version_state(fake_home: &std::path::Path) -> Option<String> {
    let path = fake_home
        .join(".local")
        .join("state")
        .join(bin_name())
        .join("state.toml");
    std::fs::read_to_string(path).ok()
}

fn xdg_version_state_file(state_home: &std::path::Path) -> std::path::PathBuf {
    state_home.join(bin_name()).join("state.toml")
}

fn write_xdg_version_state(
    state_home: &std::path::Path,
    last_checked: &str,
    latest_version: &str,
) -> std::path::PathBuf {
    let path = xdg_version_state_file(state_home);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        format!(
            "[version_check]\nlast_checked = \"{last_checked}\"\nlatest_version = \"{latest_version}\"\n"
        ),
    )
    .unwrap();
    path
}

fn read_version_state_field(path: &std::path::Path, field: &str) -> Option<String> {
    let contents = std::fs::read_to_string(path).ok()?;
    contents.lines().find_map(|line| {
        let (name, value) = line.split_once('=')?;
        if name.trim() != field {
            return None;
        }
        value
            .trim()
            .strip_prefix('"')?
            .strip_suffix('"')
            .map(str::to_owned)
    })
}

fn wait_for_version_state_field(
    path: &std::path::Path,
    field: &str,
    timeout: std::time::Duration,
) -> String {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(value) = read_version_state_field(path, field) {
            return value;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {field} in {}",
            path.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
fn version_check_fresh_cache_no_notice() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_home = tmp.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();

    // Cache is fresh with same version as current — no notice expected
    write_version_state(
        &fake_home,
        "2099-01-01T00:00:00Z",
        Some(env!("CARGO_PKG_VERSION")),
    );

    let output = bin_cmd()
        .args(["init", "--show-path"])
        .env("HOME", &fake_home)
        .env_remove("XDG_CONFIG_HOME")
        .exercise_version_check()
        .output()
        .unwrap();

    assert!(output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        !stderr.contains("Update available"),
        "unexpected update notice: {}",
        stderr
    );
    assert!(
        !stderr.contains("checks for updates daily"),
        "unexpected first-run notice: {}",
        stderr
    );
}

#[test]
fn version_check_cached_newer_version_shows_notice() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_home = tmp.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();

    // Cache has a newer version — should print notice from cache (no network)
    write_version_state(&fake_home, "2099-01-01T00:00:00Z", Some("99.99.99"));

    let output = bin_cmd()
        .args(["init", "--show-path"])
        .env("HOME", &fake_home)
        .env_remove("XDG_CONFIG_HOME")
        .exercise_version_check()
        .output()
        .unwrap();

    assert!(output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("Update available"),
        "expected update notice: {}",
        stderr
    );
    assert!(
        stderr.contains("99.99.99"),
        "expected version in notice: {}",
        stderr
    );
}

#[test]
#[ignore = "contacts the update server or starts the background version check; run with --ignored"]
fn version_check_stale_cache_updates_timestamp() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_home = tmp.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();

    // Cache is stale — should update last_checked and spawn background check
    write_version_state(
        &fake_home,
        "2020-01-01T00:00:00Z",
        Some(env!("CARGO_PKG_VERSION")),
    );

    let output = bin_cmd()
        .args(["init", "--show-path"])
        .env("HOME", &fake_home)
        .env_remove("XDG_CONFIG_HOME")
        .exercise_version_check()
        .output()
        .unwrap();

    assert!(output.status.success());

    // last_checked should have been updated (no longer 2020)
    let state = read_version_state(&fake_home).unwrap();
    assert!(
        !state.contains("2020-01-01"),
        "last_checked should have been updated: {}",
        state
    );

    // No update notice (same version cached)
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        !stderr.contains("Update available"),
        "no update notice expected: {}",
        stderr
    );
}

#[test]
#[ignore = "contacts the update server or starts the background version check; run with --ignored"]
fn version_check_stale_cache_with_newer_version_shows_notice_and_updates() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_home = tmp.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();

    // Cache is stale AND has newer version — should show notice AND update timestamp
    write_version_state(&fake_home, "2020-01-01T00:00:00Z", Some("99.99.99"));

    let output = bin_cmd()
        .args(["init", "--show-path"])
        .env("HOME", &fake_home)
        .env_remove("XDG_CONFIG_HOME")
        .exercise_version_check()
        .output()
        .unwrap();

    assert!(output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("Update available"),
        "expected update notice: {}",
        stderr
    );
    assert!(
        stderr.contains("99.99.99"),
        "expected version in notice: {}",
        stderr
    );

    // Timestamp should have been updated
    let state = read_version_state(&fake_home).unwrap();
    assert!(
        !state.contains("2020-01-01"),
        "last_checked should have been updated: {}",
        state
    );
}

#[test]
#[ignore = "contacts the update server or starts the background version check; run with --ignored"]
fn version_check_first_run_shows_privacy_notice() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_home = tmp.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();

    // No state file — should show privacy notice and create state
    let output = bin_cmd()
        .args(["init", "--show-path"])
        .env("HOME", &fake_home)
        .env_remove("XDG_CONFIG_HOME")
        .exercise_version_check()
        .output()
        .unwrap();

    assert!(output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("checks for updates daily"),
        "expected privacy notice: {}",
        stderr
    );

    // State file should have been created (even if network failed)
    let state = read_version_state(&fake_home);
    assert!(state.is_some(), "state file should have been created");
}

#[test]
#[ignore = "contacts the update server or starts the background version check; run with --ignored"]
fn version_check_missing_latest_version_does_sync_check() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_home = tmp.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();

    // State exists but latest_version is missing — triggers background check
    write_version_state(&fake_home, "2099-01-01T00:00:00Z", None);

    let output = bin_cmd()
        .args(["init", "--show-path"])
        .env("HOME", &fake_home)
        .env_remove("XDG_CONFIG_HOME")
        .exercise_version_check()
        .output()
        .unwrap();

    assert!(output.status.success());

    // Should NOT show privacy notice (state file existed)
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        !stderr.contains("checks for updates daily"),
        "should not show privacy notice when state file exists: {}",
        stderr
    );

    // State file should still exist with last_checked updated
    let state = read_version_state(&fake_home);
    assert!(state.is_some(), "state file should still exist");

    // last_checked should have been updated (no longer far-future)
    let state_content = state.unwrap();
    assert!(
        !state_content.contains("2099-01-01"),
        "last_checked should have been updated: {}",
        state_content
    );
}

#[test]
#[ignore = "contacts the update server or starts the background version check; run with --ignored"]
fn internal_version_check_flag_exits_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_home = tmp.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();

    write_version_state(&fake_home, "2020-01-01T00:00:00Z", Some("0.0.1"));

    let output = bin_cmd()
        .arg("--internal-version-check")
        .env("HOME", &fake_home)
        .env_remove("XDG_CONFIG_HOME")
        .exercise_version_check()
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(
        output.stdout.is_empty(),
        "subprocess should produce no stdout"
    );
    assert!(
        output.stderr.is_empty(),
        "subprocess should produce no stderr"
    );
}

#[test]
#[ignore = "requires the public update endpoint and a successful background refresh; run with --ignored"]
fn update_check_live_cli_completes() {
    let tmp = tempfile::tempdir().unwrap();
    let state_home = tmp.path().join("first-state");
    let config_home = tmp.path().join("config");
    let state_file = xdg_version_state_file(&state_home);

    let mut first_run = bin_cmd();
    let output = first_run
        .args(["init", "--show-path"])
        .state_home(&state_home)
        .env("XDG_CONFIG_HOME", &config_home)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "eligible command failed: {output:?}"
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        config_home
            .join(bin_name())
            .join("config.toml")
            .display()
            .to_string()
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(
        stderr,
        format!(
            "Note: {} checks for updates daily (current version sent to forest.dliv.gg).\n\
             Disable: set version_check.enabled = false in config.\n",
            bin_name()
        )
    );

    let first_observed_timestamp = wait_for_version_state_field(
        &state_file,
        "last_checked",
        std::time::Duration::from_secs(2),
    );
    let latest = wait_for_version_state_field(
        &state_file,
        "latest_version",
        std::time::Duration::from_secs(8),
    );
    assert!(!latest.is_empty(), "the refreshed version must be nonempty");
    assert_eq!(
        read_version_state_field(&state_file, "last_checked").as_deref(),
        Some(first_observed_timestamp.as_str()),
        "background refresh must preserve the first observed cache timestamp"
    );

    let child_state_home = tmp.path().join("child-state");
    let child_state_file =
        write_xdg_version_state(&child_state_home, "2001-01-01T00:00:00Z", "0.0.0-sentinel");
    let mut direct_child = bin_cmd();
    let child_output = direct_child
        .arg("--internal-version-check")
        .state_home(&child_state_home)
        .output()
        .unwrap();
    assert!(
        child_output.status.success(),
        "direct refresh child failed: {child_output:?}"
    );
    assert!(
        child_output.stdout.is_empty(),
        "child stdout must stay silent"
    );
    assert!(
        child_output.stderr.is_empty(),
        "child stderr must stay silent"
    );
    let child_latest = wait_for_version_state_field(
        &child_state_file,
        "latest_version",
        std::time::Duration::from_secs(8),
    );
    assert_ne!(child_latest, "0.0.0-sentinel");
    assert_eq!(
        read_version_state_field(&child_state_file, "last_checked").as_deref(),
        Some("2001-01-01T00:00:00Z"),
        "direct child refresh must preserve the existing timestamp"
    );
}

#[test]
#[ignore = "contacts the update server or starts the background version check; run with --ignored"]
fn version_check_no_ambiguous_message() {
    // Ensure the old confusing "or the update server is unreachable" message is gone
    let output = bin_cmd()
        .exercise_version_check()
        .args(["version", "--check"])
        .output()
        .unwrap();

    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        !stderr.contains("or the update server is unreachable"),
        "old ambiguous message should be gone: {}",
        stderr
    );
}

#[test]
fn cleanup_never_uses_a_tag_to_prove_a_branch_is_merged() {
    for reset in [false, true] {
        let (tmp, home, base) = setup_new_env();
        bin_cmd()
            .args(["new", "collision", "--mode", "feature", "--no-fetch"])
            .env("HOME", &home)
            .assert()
            .success();
        let forest = base.join("collision");
        let branch = "refs/heads/testuser/collision";
        let read_tip = ["show-ref", "--verify", "--hash", branch];
        // Hide the unmerged source in one repo and impersonate its base in the other.
        let cases = [
            ("foo-api", "testuser/collision", "refs/heads/main"),
            ("foo-web", "main", branch),
        ];
        let tips = cases.map(|(name, tag, target)| {
            let wt = forest.join(name);
            run_git(&wt, &["commit", "--allow-empty", "-m", "local only"]);
            run_git(&wt, &["tag", tag, target]);
            run_git(&wt, &read_tip)
        });

        for preview in [true, false] {
            let mut cmd = bin_cmd();
            if reset {
                cmd.args(["reset", if preview { "--dry-run" } else { "--confirm" }]);
            } else {
                cmd.args(["rm", "collision"]);
                if preview {
                    cmd.arg("--dry-run");
                }
            }
            cmd.env("HOME", &home).assert().code(1);
            for ((name, _, _), tip) in cases.iter().zip(&tips) {
                assert_eq!(&run_git(&tmp.path().join("src").join(name), &read_tip), tip);
                assert_eq!(forest.join(name).is_dir(), preview || !reset);
            }
            assert!(forest.join(".forest-meta.toml").is_file());
            assert!(expected_config_path(&home).is_file());
        }
    }
}

#[cfg(unix)]
#[test]
fn confirmed_reset_preserves_work_blocked_by_unreadable_inventory() {
    use std::os::unix::ffi::OsStrExt;

    let (tmp, home, base) = setup_new_env();
    bin_cmd()
        .args(["new", "partial", "--mode", "feature", "--no-fetch"])
        .env("HOME", &home)
        .assert()
        .success();
    let forest = base.join("partial");
    let source = tmp.path().join("src/foo-api");
    let sibling = tmp.path().join("sibling");
    run_git(
        &source,
        &["worktree", "add", "--detach", sibling.to_str().unwrap()],
    );
    assert!(std::process::Command::new("git")
        .current_dir(&sibling)
        .args(["worktree", "lock", "--reason"])
        .arg(std::ffi::OsStr::from_bytes(b"holding \xff"))
        .arg(".")
        .status()
        .unwrap()
        .success());

    let blocked = forest.join("foo-api");
    let tracked = blocked.join("file");
    std::fs::write(&tracked, "first").unwrap();
    run_git(&blocked, &["add", "file"]);
    run_git(&blocked, &["commit", "-m", "local only"]);
    std::fs::write(&tracked, "edits").unwrap();
    std::fs::write(blocked.join("scratch"), "untracked").unwrap();
    let healthy = forest.join("foo-web");
    std::fs::write(healthy.join("scratch"), "disposable").unwrap();
    let state = tmp.path().join("state");
    let state_file = state.join(bin_name()).join("state.toml");
    std::fs::create_dir_all(state_file.parent().unwrap()).unwrap();
    std::fs::write(&state_file, inert_version_state()).unwrap();
    let meta = forest.join(".forest-meta.toml");
    let config = expected_config_path(&home);
    let files = [tracked, blocked.join("scratch"), meta, config, state_file];
    let before = files.each_ref().map(|path| std::fs::read(path).unwrap());
    let inventory = ["worktree", "list", "--porcelain", "-z"];
    let registrations = run_git(&source, &inventory);
    let refs = run_git(&source, &["show-ref"]);
    for flag in ["--dry-run", "--confirm"] {
        let output = bin_cmd()
            .args(["reset", flag, "--json"])
            .env("HOME", &home)
            .state_home(&state)
            .assert()
            .code(1)
            .get_output()
            .stdout
            .clone();
        let result: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(result["errors"][0]["code"], "worktree-refused");
        assert!(result["errors"][0]["message"]
            .as_str()
            .unwrap()
            .contains("could not inspect git worktree metadata"));
        let repo = &result["forests"][0]["repos"][0];
        assert_eq!(repo["worktree_removed"]["status"], "failed");
        assert_eq!(repo["branch_deleted"]["status"], "skipped");
        assert_eq!(
            files.each_ref().map(|path| std::fs::read(path).unwrap()),
            before
        );
        assert_eq!(run_git(&source, &inventory), registrations);
        assert_eq!(run_git(&source, &["show-ref"]), refs);
        assert_eq!(healthy.exists(), flag == "--dry-run");
    }
}

#[cfg(unix)]
#[test]
fn reset_refuses_a_link_in_place_of_a_managed_worktree() {
    let (tmp, home, base) = setup_new_env();
    bin_cmd()
        .args(["new", "linked", "--mode", "feature", "--no-fetch"])
        .env("HOME", &home)
        .assert()
        .success();
    let forest = base.join("linked");
    let worktree = forest.join("foo-api");
    let moved = tmp.path().join("moved");
    std::fs::rename(&worktree, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &worktree).unwrap();
    let keep = moved.join("keep.txt");
    std::fs::write(&keep, "retain").unwrap();
    let source = tmp.path().join("src/foo-api");
    let metadata = forest.join(".forest-meta.toml");
    let before = std::fs::read(&metadata).unwrap();
    let inventory = ["worktree", "list", "--porcelain", "-z"];
    let registered = run_git(&source, &inventory);

    for flag in ["--dry-run", "--confirm"] {
        let output = bin_cmd()
            .args(["reset", "--json", flag])
            .env("HOME", &home)
            .assert()
            .code(1)
            .get_output()
            .stdout
            .clone();
        let result: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(result["errors"][0]["code"], "worktree-refused");
        assert!(result["errors"][0]["message"]
            .as_str()
            .unwrap()
            .contains("symlink"));
        assert_eq!(result["forests"][0]["removed"], false);
        assert!(worktree.is_symlink());
        assert_eq!(forest.join("foo-web").is_dir(), flag == "--dry-run");
        assert_eq!(run_git(&source, &inventory), registered);
        assert_eq!(std::fs::read_to_string(&keep).unwrap(), "retain");
        assert_eq!(std::fs::read(&metadata).unwrap(), before);
        assert!(expected_config_path(&home).exists());
        run_git(
            &source,
            &["show-ref", "--verify", "refs/heads/testuser/linked"],
        );
        run_git(&worktree, &["rev-parse", "--is-inside-work-tree"]);
    }
}

#[cfg(unix)]
#[test]
fn offline_entry_blocks_batch_cleanup_and_preserves_reset_state() {
    let (tmp, home, base) = setup_new_env();
    bin_cmd()
        .args(["new", "visible", "--mode", "feature", "--no-fetch"])
        .env("HOME", &home)
        .assert()
        .success();
    std::os::unix::fs::symlink(tmp.path().join("offline"), base.join("hidden")).unwrap();
    let state = tmp.path().join("state");
    let file = state.join(bin_name()).join("state.toml");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, inert_version_state()).unwrap();
    for args in [["rm", "--all"], ["reset", "--confirm"]] {
        bin_cmd()
            .args(args)
            .env("HOME", &home)
            .state_home(&state)
            .assert()
            .code(1);
        assert!(base.join("visible/foo-api").is_dir());
        assert!(base.join("visible/.forest-meta.toml").is_file());
        assert!(expected_config_path(&home).is_file());
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            inert_version_state()
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn json_reset_rejects_non_utf8_forest_before_any_cleanup() {
    use std::os::unix::ffi::OsStrExt;
    let (tmp, home, base) = setup_new_env();
    bin_cmd()
        .args(["new", "first", "--mode", "feature", "--no-fetch"])
        .env("HOME", &home)
        .assert()
        .success();
    // A partially created forest can have metadata before its first worktree.
    let raw = base.join(std::ffi::OsStr::from_bytes(b"raw-\xff"));
    std::fs::create_dir(&raw).unwrap();
    std::fs::write(
        raw.join(".forest-meta.toml"),
        "name = 'raw'\ncreated_at = '2026-01-01T00:00:00Z'\nmode = 'feature'\nrepos = []\n",
    )
    .unwrap();
    let state = tmp.path().join("state");
    let file = state.join(bin_name()).join("state.toml");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, inert_version_state()).unwrap();
    let result = bin_cmd()
        .args(["reset", "--confirm", "--json"])
        .env("HOME", &home)
        .state_home(&state)
        .assert()
        .code(1)
        .stderr("");
    assert!(base.join("first/foo-api").is_dir());
    assert!(raw.join(".forest-meta.toml").is_file());
    assert!(expected_config_path(&home).is_file());
    assert_eq!(
        std::fs::read_to_string(file).unwrap(),
        inert_version_state()
    );
    let json: serde_json::Value = serde_json::from_slice(&result.get_output().stdout).unwrap();
    assert_eq!(json["error"]["code"], "command-failed");
    assert!(json["error"]["message"].as_str().unwrap().contains("UTF-8"));
}

#[test]
fn reset_confirm_does_not_trigger_version_check() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_home = tmp.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();

    // Write a config so reset has something to delete
    let config_dir = fake_home.join(".config").join(bin_name());
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("config.toml"),
        r#"
default_template = "default"
[template.default]
worktree_base = "/tmp/nonexistent"
base_branch = "main"
feature_branch_template = "test/{name}"
[[template.default.repos]]
path = "/tmp/nonexistent-repo"
"#,
    )
    .unwrap();

    // Write a version state file
    write_version_state(&fake_home, "2020-01-01T00:00:00Z", Some("0.0.1"));

    bin_cmd()
        .args(["reset", "--confirm"])
        .env("HOME", &fake_home)
        .env_remove("XDG_CONFIG_HOME")
        .exercise_version_check()
        .assert()
        .success();

    // State file should be gone (deleted by reset) and NOT recreated by version check
    assert!(
        read_version_state(&fake_home).is_none(),
        "version check should not run after reset"
    );
}

// --- version / update command integration tests ---

#[test]
fn version_flag_outputs_version() {
    bin_cmd()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicates::str::contains(format!("{} 0.", bin_name())));
}

#[test]
fn version_subcommand_outputs_version() {
    bin_cmd()
        .arg("version")
        .assert()
        .success()
        .stdout(predicates::str::contains(format!("{} 0.", bin_name())));
}

#[test]
#[ignore = "contacts the update server or starts the background version check; run with --ignored"]
fn version_check_graceful_failure() {
    // --check should succeed even when the endpoint is unreachable
    bin_cmd()
        .exercise_version_check()
        .args(["version", "--check"])
        .assert()
        .success()
        .stdout(predicates::str::contains(format!("{} 0.", bin_name())));
}

#[test]
#[ignore = "contacts the update server or starts the background version check; run with --ignored"]
fn debug_version_check_shows_debug_output() {
    let output = bin_cmd()
        .exercise_version_check()
        .args(["--debug", "version", "--check"])
        .output()
        .unwrap();

    assert!(output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("[debug]"),
        "expected debug output on stderr, got: {}",
        stderr
    );
}

fn fake_brew_path(fake_bin: &std::path::Path) -> std::ffi::OsString {
    let mut paths = vec![fake_bin.to_path_buf()];
    if let Some(existing_path) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing_path));
    }
    std::env::join_paths(paths).unwrap()
}

fn write_fake_brew(fake_bin: &std::path::Path) {
    std::fs::create_dir_all(fake_bin).unwrap();
    let brew_path = fake_bin.join("brew");
    let script = format!(
        r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$GIT_FOREST_FAKE_BREW_LOG"

case "$*" in
    "--prefix {app_name}") exit "${{GIT_FOREST_FAKE_BREW_PREFIX_STATUS:-0}}" ;;
    "update --quiet") exit 0 ;;
    "upgrade {app_name}") exit "${{GIT_FOREST_FAKE_BREW_UPGRADE_STATUS:-0}}" ;;
    *) echo "unexpected brew args: $*" >&2; exit 42 ;;
esac
"#,
        app_name = bin_name()
    );
    std::fs::write(&brew_path, script).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut permissions = std::fs::metadata(&brew_path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&brew_path, permissions).unwrap();
    }
}

#[test]
fn update_command_uses_homebrew_when_installed() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_bin = tmp.path().join("bin");
    let brew_log = tmp.path().join("brew.log");
    write_fake_brew(&fake_bin);

    bin_cmd()
        .arg("update")
        .env("PATH", fake_brew_path(&fake_bin))
        .env("GIT_FOREST_FAKE_BREW_LOG", &brew_log)
        .assert()
        .success()
        .stdout(predicates::str::contains("Updating via Homebrew..."));

    assert_eq!(
        std::fs::read_to_string(brew_log).unwrap(),
        format!(
            "--prefix {app_name}\nupdate --quiet\nupgrade {app_name}\n",
            app_name = bin_name()
        )
    );
}

#[test]
fn update_command_prints_download_link_when_homebrew_package_is_absent() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_bin = tmp.path().join("bin");
    let brew_log = tmp.path().join("brew.log");
    write_fake_brew(&fake_bin);

    bin_cmd()
        .arg("update")
        .env("PATH", fake_brew_path(&fake_bin))
        .env("GIT_FOREST_FAKE_BREW_LOG", &brew_log)
        .env("GIT_FOREST_FAKE_BREW_PREFIX_STATUS", "1")
        .assert()
        .success()
        .stdout(predicates::str::contains("Download the latest release:"));

    assert_eq!(
        std::fs::read_to_string(brew_log).unwrap(),
        format!("--prefix {}\n", bin_name())
    );
}

// --- Dry-runs write nothing ---

#[test]
fn new_dry_run_leaves_a_missing_worktree_base_absent() {
    let (_tmp, fake_home, worktree_base) = setup_new_env();
    if worktree_base.exists() {
        std::fs::remove_dir_all(&worktree_base).unwrap();
    }

    bin_cmd()
        .args(["new", "t", "--mode", "feature", "--dry-run", "--no-fetch"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    assert!(
        !worktree_base.exists(),
        "new --dry-run created the worktree base {}",
        worktree_base.display()
    );
}

#[test]
fn rm_dry_run_leaves_the_worktree_index_untouched() {
    let (_tmp, fake_home, worktree_base) = setup_new_env();
    bin_cmd()
        .args(["new", "feat", "--mode", "feature", "--no-fetch"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .assert()
        .success();

    // Commit a tracked file, then make its stat data stale so `git status` would refresh and
    // rewrite the index unless optional locks are off.
    let worktree = worktree_base.join("feat").join("foo-api");
    let tracked = worktree.join("tracked.txt");
    std::fs::write(&tracked, "tracked\n").unwrap();
    run_git(&worktree, &["add", "tracked.txt"]);
    run_git(&worktree, &["commit", "-m", "add tracked file"]);
    let modified = std::fs::metadata(&tracked).unwrap().modified().unwrap();
    std::fs::File::options()
        .write(true)
        .open(&tracked)
        .unwrap()
        .set_modified(modified + std::time::Duration::from_secs(10))
        .unwrap();

    let output = std::process::Command::new("git")
        .args(["rev-parse", "--git-path", "index"])
        .current_dir(&worktree)
        .output()
        .unwrap();
    assert!(output.status.success());
    let index_path = std::path::PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
    let index = if index_path.is_absolute() {
        index_path
    } else {
        worktree.join(index_path)
    };
    let pinned = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    std::fs::File::options()
        .write(true)
        .open(&index)
        .unwrap()
        .set_modified(pinned)
        .unwrap();

    // The new commit may leave the branch unmerged, so the exit status does not matter here.
    bin_cmd()
        .args(["rm", "feat", "--dry-run"])
        .env("HOME", fake_home.to_str().unwrap())
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .output()
        .unwrap();

    assert_eq!(
        std::fs::metadata(&index).unwrap().modified().unwrap(),
        pinned,
        "rm --dry-run rewrote the worktree index {}",
        index.display()
    );
}

#[test]
fn dry_runs_skip_the_version_check() {
    let tmp = tempfile::tempdir().unwrap();
    let fake_home = tmp.path().join("home");
    std::fs::create_dir_all(&fake_home).unwrap();
    // A fresh cache that knows a newer version: the check prints its notice from the cache and
    // neither writes state nor reaches the network, so the notice shows whether it ran.
    write_version_state(&fake_home, "2099-01-01T00:00:00Z", Some("99.99.99"));
    let repo = create_repo_with_remote(tmp.path(), "foo-api");
    let worktree_base = tmp.path().join("worktrees");
    let run = |args: &[&str]| {
        bin_cmd()
            .args(args)
            .env("HOME", &fake_home)
            .env("XDG_CONFIG_HOME", fake_home.join(".config"))
            .exercise_version_check()
            .output()
            .unwrap()
    };
    let notice = |output: &std::process::Output| {
        assert!(
            output.status.success(),
            "command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stderr).contains("Update available")
    };

    let init = run(&[
        "init",
        "--feature-branch-template",
        "testuser/{name}",
        "--repo",
        repo.to_str().unwrap(),
        "--base-branch",
        "main",
        "--worktree-base",
        worktree_base.to_str().unwrap(),
        "--force",
    ]);
    assert!(notice(&init), "control: the version check runs after init");

    let new_preview = run(&[
        "new",
        "feat",
        "--mode",
        "feature",
        "--dry-run",
        "--no-fetch",
    ]);
    assert!(!notice(&new_preview), "new --dry-run ran the version check");

    let new = run(&["new", "feat", "--mode", "feature", "--no-fetch"]);
    assert!(notice(&new), "control: the version check runs after new");

    let rm_preview = run(&["rm", "feat", "--dry-run"]);
    assert!(!notice(&rm_preview), "rm --dry-run ran the version check");
}

// --- Golden transcripts ---
//
// Each golden records one run of the built binary: its exit code, stdout and stderr, with the
// temp directory and the package version redacted. They pin the failure output, exit codes and
// help text, so a change to any of them shows up as a snapshot diff. They run in the stable
// channel only; the beta binary differs only in its name. The golden environment disables the
// version check before the first command, so no golden prints its notice, writes its state file,
// starts its background process or reaches the network.

/// Renders one run as `exit: <code>`, `--- stdout ---`, the stdout text, `--- stderr ---` and the
/// stderr text, with the temp directory replaced by `[TMP]` (canonical form first, then the raw
/// form) and the package version by `[VERSION]`. A stream that does not end with a newline gets
/// a final `[no final newline]` line, so losing a final newline changes the transcript.
#[cfg(feature = "stable")]
fn golden_transcript(output: &std::process::Output, tmp: &std::path::Path) -> String {
    let exit = match output.status.code() {
        Some(code) => code.to_string(),
        None => "signal".to_owned(),
    };
    let section = |bytes: &[u8]| {
        let mut text = String::from_utf8_lossy(bytes).into_owned();
        if !text.is_empty() && !text.ends_with('\n') {
            text.push_str("\n[no final newline]\n");
        }
        text
    };
    let transcript = format!(
        "exit: {exit}\n--- stdout ---\n{}--- stderr ---\n{}",
        section(&output.stdout),
        section(&output.stderr)
    );
    let canonical = std::fs::canonicalize(tmp).unwrap();
    transcript
        .replace(canonical.to_str().unwrap(), "[TMP]")
        .replace(tmp.to_str().unwrap(), "[TMP]")
        .replace(env!("CARGO_PKG_VERSION"), "[VERSION]")
}

/// The built binary with its home, configuration and state directories inside `tmp`. Nothing may
/// create `<tmp>/golden-state`: only the version check writes there.
#[cfg(feature = "stable")]
fn golden_cmd(tmp: &std::path::Path) -> ForestCmd {
    let home = tmp.join("home");
    let mut cmd = bin_cmd();
    cmd.env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .state_home(tmp.join("golden-state"));
    cmd
}

/// Runs the built binary through `golden_cmd` and returns its output.
#[cfg(feature = "stable")]
fn golden_run(tmp: &std::path::Path, args: &[&str]) -> std::process::Output {
    golden_cmd(tmp).args(args).output().unwrap()
}

/// Runs `args` and returns the golden transcript of the run.
#[cfg(feature = "stable")]
fn golden(tmp: &std::path::Path, args: &[&str]) -> String {
    golden_transcript(&golden_run(tmp, args), tmp)
}

/// The golden environment: repositories `foo-api` and `foo-web` with remotes, a template with
/// the version check disabled, and the forest `feat`. Returns the temp dir and the worktree base.
#[cfg(feature = "stable")]
fn golden_env() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let repo_a = create_repo_with_remote(tmp.path(), "foo-api");
    let repo_b = create_repo_with_remote(tmp.path(), "foo-web");
    let worktree_base = tmp.path().join("worktrees");

    write_version_check_disabled_config(&tmp.path().join("home"));

    let init = [
        "init",
        "--feature-branch-template",
        "testuser/{name}",
        "--repo",
        repo_a.to_str().unwrap(),
        "--repo",
        repo_b.to_str().unwrap(),
        "--base-branch",
        "main",
        "--worktree-base",
        worktree_base.to_str().unwrap(),
        "--disposable-root-entry",
        ".idea",
        "--force",
    ];
    let new = ["new", "feat", "--mode", "feature", "--no-fetch"];
    for args in [&init[..], &new[..]] {
        let output = golden_run(tmp.path(), args);
        assert!(
            output.status.success(),
            "golden setup {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stderr.is_empty(),
            "golden setup {args:?} wrote to stderr (the version check may have run): {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    (tmp, worktree_base)
}

#[cfg(feature = "stable")]
#[test]
fn golden_transcript_marks_a_missing_final_newline() {
    use std::os::unix::process::ExitStatusExt;

    let tmp = tempfile::tempdir().unwrap();
    let output = |stdout: &[u8], stderr: &[u8]| std::process::Output {
        status: std::process::ExitStatus::from_raw(0),
        stdout: stdout.to_vec(),
        stderr: stderr.to_vec(),
    };
    let transcript =
        |stdout: &[u8], stderr: &[u8]| golden_transcript(&output(stdout, stderr), tmp.path());

    assert_ne!(transcript(b"x", b""), transcript(b"x\n", b""));
    assert_ne!(transcript(b"", b"x"), transcript(b"", b"x\n"));
    assert_eq!(
        transcript(b"x", b""),
        "exit: 0\n--- stdout ---\nx\n[no final newline]\n--- stderr ---\n"
    );
    assert_eq!(
        transcript(b"x\n", b""),
        "exit: 0\n--- stdout ---\nx\n--- stderr ---\n"
    );
}

/// Fails when the version check left its state directory behind in a golden run.
#[cfg(feature = "stable")]
fn assert_no_version_check(tmp: &std::path::Path) {
    assert!(
        !tmp.join("golden-state").exists(),
        "the version check ran in a golden"
    );
}

#[cfg(feature = "stable")]
#[test]
fn golden_version_and_help() {
    let tmp = tempfile::tempdir().unwrap();
    insta::assert_snapshot!("version", golden(tmp.path(), &["--version"]));
    insta::assert_snapshot!("help", golden(tmp.path(), &["--help"]));
    assert_no_version_check(tmp.path());
}

#[cfg(feature = "stable")]
#[test]
fn golden_usage_errors() {
    let (tmp, _base) = golden_env();
    let t = tmp.path();
    let repo_a = t.join("src").join("foo-api");
    let repo_a = repo_a.to_str().unwrap();

    insta::assert_snapshot!("usage_clap_human", golden(t, &["new"]));
    insta::assert_snapshot!("usage_clap_json", golden(t, &["--json", "new"]));
    insta::assert_snapshot!(
        "usage_init_template_human",
        golden(t, &["init", "--repo", repo_a])
    );
    insta::assert_snapshot!(
        "usage_init_template_json",
        golden(t, &["--json", "init", "--repo", repo_a])
    );
    insta::assert_snapshot!(
        "usage_repo_base_branch_json",
        golden(
            t,
            &[
                "--json",
                "init",
                "--feature-branch-template",
                "t/{name}",
                "--repo",
                repo_a,
                "--repo-base-branch",
                "bad",
            ]
        )
    );
    insta::assert_snapshot!(
        "usage_repo_branch_json",
        golden(
            t,
            &[
                "--json",
                "new",
                "x",
                "--mode",
                "feature",
                "--no-fetch",
                "--repo-branch",
                "nope",
            ]
        )
    );
    insta::assert_snapshot!(
        "init_unknown_repo_base_branch_json",
        golden(
            t,
            &[
                "--json",
                "init",
                "--feature-branch-template",
                "t/{name}",
                "--repo",
                repo_a,
                "--repo-base-branch",
                "nope=main",
            ]
        )
    );
    assert_no_version_check(t);
}

#[cfg(feature = "stable")]
#[test]
fn golden_command_failures() {
    let fresh = tempfile::tempdir().unwrap();
    let f = fresh.path();
    insta::assert_snapshot!("ls_no_config_human", golden(f, &["ls"]));
    insta::assert_snapshot!("ls_no_config_json", golden(f, &["--json", "ls"]));
    insta::assert_snapshot!(
        "reset_nothing_json",
        golden(f, &["--json", "reset", "--dry-run"])
    );
    assert_no_version_check(f);

    let (tmp, _base) = golden_env();
    let t = tmp.path();
    insta::assert_snapshot!(
        "status_missing_json",
        golden(t, &["--json", "status", "nope"])
    );
    insta::assert_snapshot!("rm_missing_json", golden(t, &["--json", "rm", "nope"]));
    insta::assert_snapshot!(
        "new_exists_json",
        golden(
            t,
            &["--json", "new", "feat", "--mode", "feature", "--no-fetch"]
        )
    );
    insta::assert_snapshot!("exec_no_command_human", golden(t, &["exec", "feat"]));
    insta::assert_snapshot!(
        "exec_no_command_json",
        golden(t, &["--json", "exec", "feat"])
    );
    assert_no_version_check(t);
}

#[cfg(feature = "stable")]
#[test]
fn golden_rm_partial() {
    let (tmp, base) = golden_env();
    let t = tmp.path();
    std::fs::write(
        base.join("feat").join("foo-api").join("dirty.txt"),
        "dirty\n",
    )
    .unwrap();

    insta::assert_snapshot!(
        "rm_dirty_dry_run_human",
        golden(t, &["rm", "feat", "--dry-run"])
    );
    insta::assert_snapshot!(
        "rm_dirty_dry_run_json",
        golden(t, &["--json", "rm", "feat", "--dry-run"])
    );
    insta::assert_snapshot!("rm_dirty_human", golden(t, &["rm", "feat"]));
    insta::assert_snapshot!("rm_dirty_json", golden(t, &["--json", "rm", "feat"]));
    insta::assert_snapshot!(
        "rm_all_dirty_dry_run_json",
        golden(t, &["--json", "rm", "--all", "--dry-run"])
    );
    assert_no_version_check(t);
}

#[cfg(feature = "stable")]
#[test]
fn golden_reset_partial() {
    let (tmp, base) = golden_env();
    let t = tmp.path();

    insta::assert_snapshot!("reset_unconfirmed_human", golden(t, &["reset"]));
    insta::assert_snapshot!("reset_unconfirmed_json", golden(t, &["--json", "reset"]));

    let worktree = base.join("feat").join("foo-api");
    run_git(
        &t.join("src").join("foo-api"),
        &["worktree", "lock", worktree.to_str().unwrap()],
    );
    insta::assert_snapshot!(
        "reset_locked_dry_run_human",
        golden(t, &["reset", "--dry-run"])
    );
    insta::assert_snapshot!(
        "reset_locked_dry_run_json",
        golden(t, &["--json", "reset", "--dry-run"])
    );
    assert_no_version_check(t);
}

#[cfg(feature = "stable")]
#[test]
fn golden_exec_partial() {
    let (tmp, base) = golden_env();
    let t = tmp.path();
    let failing = [
        "exec",
        "feat",
        "--",
        "sh",
        "-c",
        "echo out; echo err >&2; exit 3",
    ];

    insta::assert_snapshot!("exec_failing_human", golden(t, &failing));
    let mut failing_json = vec!["--json"];
    failing_json.extend(failing);
    insta::assert_snapshot!("exec_failing_json", golden(t, &failing_json));

    let feat = base.join("feat");
    std::fs::rename(feat.join("foo-web"), t.join("foo-web-moved")).unwrap();
    insta::assert_snapshot!(
        "exec_missing_worktree_json",
        golden(t, &["--json", "exec", "feat", "--", "true"])
    );
    assert_no_version_check(t);
}

#[cfg(feature = "stable")]
#[test]
fn golden_update_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let fake_bin = t.join("bin");
    write_fake_brew(&fake_bin);

    // Under --json, update is refused before it runs Homebrew or prints anything.
    let refused = golden_cmd(t)
        .args(["--json", "update"])
        .env("PATH", fake_brew_path(&fake_bin))
        .env("GIT_FOREST_FAKE_BREW_LOG", t.join("brew.log"))
        .env("GIT_FOREST_FAKE_BREW_UPGRADE_STATUS", "3")
        .output()
        .unwrap();
    insta::assert_snapshot!("update_json_refused", golden_transcript(&refused, t));
    assert!(!t.join("brew.log").exists(), "--json update ran Homebrew");

    let output = golden_cmd(t)
        .arg("update")
        .env("PATH", fake_brew_path(&fake_bin))
        .env("GIT_FOREST_FAKE_BREW_LOG", t.join("brew.log"))
        .env("GIT_FOREST_FAKE_BREW_UPGRADE_STATUS", "3")
        .output()
        .unwrap();
    insta::assert_snapshot!("update_brew_fails", golden_transcript(&output, t));
    assert_no_version_check(t);
}

/// Locks are inventory observations, independent of branch/status health. Drive the actual
/// binary after every Git transition, including failures and missing registrations.
#[test]
fn ls_and_status_report_worktree_locks() {
    let (tmp, home, base) = setup_new_env();
    bin_cmd()
        .args(["new", "locks", "--mode", "feature", "--no-fetch"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .assert()
        .success();
    let forest = base.join("locks");
    let api = forest.join("foo-api");
    let web = forest.join("foo-web");
    let output = |command: &str, json: bool| {
        let mut cmd = bin_cmd();
        cmd.arg(command);
        if command == "status" {
            cmd.arg("locks");
        }
        if json {
            cmd.arg("--json");
        }
        String::from_utf8(
            cmd.env("HOME", &home)
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .assert()
                .success()
                .get_output()
                .stdout
                .clone(),
        )
        .unwrap()
    };
    let check = |states: &[serde_json::Value],
                 locked: serde_json::Value,
                 unavailable: serde_json::Value| {
        let status: serde_json::Value = serde_json::from_str(&output("status", true)).unwrap();
        assert_eq!(
            status["repos"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["name"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["foo-api", "foo-web"]
        );
        for (repo, state) in status["repos"].as_array().unwrap().iter().zip(states) {
            assert_eq!(&repo["lock_state"], state);
            assert!(repo["branch_state"].is_object());
            assert!(repo["status"].is_object());
        }
        let ls: serde_json::Value = serde_json::from_str(&output("ls", true)).unwrap();
        let summary = &ls["forests"][0];
        assert_eq!(summary["locked_worktrees"], locked);
        assert_eq!(
            summary["locked_worktree_count"],
            locked.as_array().unwrap().len()
        );
        assert_eq!(summary["lock_unavailable_repos"], unavailable);
        assert_eq!(
            summary["lock_unavailable_count"],
            unavailable.as_array().unwrap().len()
        );
        (output("status", false), output("ls", false), status, ls)
    };
    use serde_json::json;
    let unlocked = json!({"type":"unlocked"});
    let unavailable = json!({"type":"unavailable"});
    let bare = json!({"type":"locked","reason":null});
    let (human, listing, _, _) = check(&[unlocked.clone(), unlocked.clone()], json!([]), json!([]));
    assert!(!human.contains("locked"));
    assert!(!listing.contains("locked"));
    assert!(!listing.contains("lock state unavailable"));

    run_git(&api, &["worktree", "lock", "."]);
    let reason = format!("stop dev first\n\t\x1b[31m{} end", "x".repeat(400));
    run_git(&web, &["worktree", "lock", "--reason", &reason, "."]);
    let (human, listing, _, _) = check(
        &[bare.clone(), json!({"type":"locked","reason":reason})],
        json!([{"name":"foo-api","reason":null},{"name":"foo-web","reason":reason}]),
        json!([]),
    );
    assert!(listing.contains("[2 locked]"));
    assert!(human.contains("=== foo-api ===\n  locked\n##"));
    assert!(human.contains("locked: stop dev first\\n\\t\\u{1b}[31m"));
    assert!(human.contains(&format!("{} end", "x".repeat(400))));
    assert!(!human.contains('\x1b'));

    // A locked registration survives an absent directory and must retain both facts.
    std::fs::remove_dir_all(&api).unwrap();
    let (human, _, status, ls) = check(
        &[bare.clone(), json!({"type":"locked","reason":reason})],
        json!([{"name":"foo-api","reason":null},{"name":"foo-web","reason":reason}]),
        json!([]),
    );
    assert_eq!(status["repos"][0]["status"]["type"], "Missing");
    assert_eq!(ls["forests"][0]["missing_worktree_count"], 1);
    assert!(human.contains("  locked\n  warning: worktree missing"));

    // Failed source observation cannot claim unlocked, but status still reads the worktree.
    let source = tmp.path().join("src/foo-web");
    let moved = tmp.path().join("src/foo-web-moved");
    std::fs::rename(&source, &moved).unwrap();
    let (human, listing, _, _) = check(
        &[bare.clone(), unavailable.clone()],
        json!([{"name":"foo-api","reason":null}]),
        json!(["foo-web"]),
    );
    assert!(human.contains("warning: lock state unavailable"));
    assert!(listing.contains("[1 locked] [lock state unavailable: 1 repo]"));
    std::fs::rename(&moved, &source).unwrap();

    // Successful inventory with no expected record is unavailable, even if a directory exists.
    run_git(&web, &["worktree", "unlock", "."]);
    run_git(&source, &["worktree", "remove", web.to_str().unwrap()]);
    std::fs::create_dir_all(&web).unwrap();
    let (_, _, status, _) = check(
        &[bare, unavailable],
        json!([{"name":"foo-api","reason":null}]),
        json!(["foo-web"]),
    );
    assert_eq!(status["repos"][1]["status"]["type"], "Error");
}

/// Shared sources are observed once, without sharing one worktree's lock with another.
/// Git's own trace records actual subprocess starts, including failed inventories.
#[test]
fn ls_reuses_source_lock_inventories_per_invocation() {
    use serde_json::json;

    let (tmp, home, base) = setup_new_env();
    for name in ["locks-a", "locks-b"] {
        bin_cmd()
            .args(["new", name, "--mode", "feature", "--no-fetch"])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .assert()
            .success();
    }
    let forest_a = base.join("locks-a");
    let forest_b = base.join("locks-b");
    run_git(&forest_a.join("foo-api"), &["worktree", "lock", "."]);
    let reason = "second forest only éĀ\n\x1b[31m";
    run_git(
        &forest_b.join("foo-web"),
        &["worktree", "lock", "--reason", reason, "."],
    );

    // Aliases of the same source must reuse its observation as well.
    #[cfg(unix)]
    {
        let source = tmp.path().join("src");
        let alias = tmp.path().join("source-alias");
        std::os::unix::fs::symlink(&source, &alias).unwrap();
        let meta_path = forest_b.join(".forest-meta.toml");
        let meta = std::fs::read_to_string(&meta_path).unwrap();
        assert_eq!(meta.matches(source.to_str().unwrap()).count(), 2);
        std::fs::write(
            meta_path,
            meta.replace(source.to_str().unwrap(), alias.to_str().unwrap()),
        )
        .unwrap();
    }

    let trace = tmp.path().join("git-trace.jsonl");
    let listing = || {
        std::fs::write(&trace, "").unwrap();
        let stdout = bin_cmd()
            .args(["ls", "--json"])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("GIT_TRACE2_EVENT", &trace)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let inventories = std::fs::read_to_string(&trace)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|event| {
                event["event"] == "start"
                    && event["argv"].as_array().is_some_and(|args| {
                        args.len() == 5
                            && args[1..]
                                == json!(["worktree", "list", "--porcelain", "-z"])
                                    .as_array()
                                    .unwrap()[..]
                    })
            })
            .count();
        assert_eq!(
            inventories, 2,
            "one inventory per source across both forests"
        );
        let result: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
        let forest = |name: &str| {
            result["forests"]
                .as_array()
                .unwrap()
                .iter()
                .find(|forest| forest["name"] == name)
                .unwrap()
                .clone()
        };
        (forest("locks-a"), forest("locks-b"))
    };

    let (a, b) = listing();
    assert_eq!(
        a["locked_worktrees"],
        json!([{"name":"foo-api","reason":null}])
    );
    assert_eq!(
        b["locked_worktrees"],
        json!([{"name":"foo-web","reason":reason}])
    );
    assert_eq!(a["lock_unavailable_count"], 0);
    assert_eq!(b["lock_unavailable_count"], 0);

    // No cache survives the invocation: a later Git change appears on the next call.
    run_git(&forest_a.join("foo-api"), &["worktree", "unlock", "."]);
    let (a, b) = listing();
    assert_eq!(a["locked_worktree_count"], 0);
    assert_eq!(b["locked_worktree_count"], 1);

    // A bad reason affects only that registration in a shared source.
    let admin = run_git(
        &forest_a.join("foo-web"),
        &["rev-parse", "--absolute-git-dir"],
    );
    let admin = String::from_utf8(admin).unwrap();
    let lock = std::path::Path::new(admin.strip_suffix('\n').unwrap()).join("locked");
    std::fs::write(&lock, b"bad \xff").unwrap();
    let (a, b) = listing();
    assert_eq!(a["lock_unavailable_repos"], json!(["foo-web"]));
    assert_eq!(a["lock_unavailable_count"], 1);
    assert_eq!(a["locked_worktree_count"], 0);
    assert_eq!(b["lock_unavailable_count"], 0);
    assert_eq!(b["locked_worktree_count"], 1);
    assert_eq!(
        b["locked_worktrees"],
        json!([{"name":"foo-web","reason":reason}])
    );

    let web_lock = |name: &str| {
        let output = bin_cmd()
            .args(["status", name, "--json"])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .assert()
            .success();
        let status: serde_json::Value =
            serde_json::from_slice(&output.get_output().stdout).unwrap();
        assert_eq!(status["repos"][1]["name"], "foo-web");
        status["repos"][1]["lock_state"].clone()
    };
    assert_eq!(web_lock("locks-a"), json!({"type":"unavailable"}));
    assert_eq!(
        web_lock("locks-b"),
        json!({"type":"locked","reason":reason})
    );
    std::fs::remove_file(lock).unwrap();
    assert_eq!(web_lock("locks-a"), json!({"type":"unlocked"}));

    // A failed inventory is shared too, but does not poison the other source.
    let source = tmp.path().join("src/foo-web");
    let moved = tmp.path().join("src/foo-web-moved");
    std::fs::rename(&source, &moved).unwrap();
    std::fs::create_dir(&source).unwrap();
    let (a, b) = listing();
    for forest in [a, b] {
        assert_eq!(forest["lock_unavailable_repos"], json!(["foo-web"]));
        assert_eq!(forest["lock_unavailable_count"], 1);
        assert_eq!(forest["locked_worktree_count"], 0);
    }

    std::fs::remove_dir(&source).unwrap();
    std::fs::rename(&moved, &source).unwrap();
    let (_, b) = listing();
    assert_eq!(b["lock_unavailable_count"], 0);
    assert_eq!(
        b["locked_worktrees"],
        json!([{"name":"foo-web","reason":reason}])
    );
}

/// The assembled CLI returns the same blocked operations in preview and live mode.
#[test]
fn rm_preflight_preserves_dirty_and_locked_forest_and_reports_truthfully() {
    for locked_name in ["foo-api", "foo-web"] {
        let (_tmp, home, base) = setup_new_env();
        bin_cmd()
            .args(["new", "preflight", "--mode", "feature", "--no-fetch"])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .assert()
            .success();
        let dir = base.join("preflight");
        let locked = dir.join(locked_name);
        let dirty = dir.join(if locked_name == "foo-api" {
            "foo-web"
        } else {
            "foo-api"
        });
        run_git(&locked, &["worktree", "lock", "."]);
        std::fs::write(dirty.join("keep.txt"), "retain").unwrap();
        let metadata = std::fs::read(dir.join(".forest-meta.toml")).unwrap();
        for force in [false, true] {
            let mut results = vec![];
            for dry in [true, false] {
                let mut args = vec!["--json", "rm", "preflight"];
                if force {
                    args.push("--force");
                }
                if dry {
                    args.push("--dry-run");
                }
                let output = bin_cmd()
                    .args(&args)
                    .env("HOME", &home)
                    .env("XDG_CONFIG_HOME", home.join(".config"))
                    .assert()
                    .code(1)
                    .get_output()
                    .stdout
                    .clone();
                let result: serde_json::Value = serde_json::from_slice(&output).unwrap();
                assert_eq!(
                    result["errors"].as_array().unwrap().len(),
                    if force { 1 } else { 2 }
                );
                for repo in result["repos"].as_array().unwrap() {
                    assert_ne!(repo["worktree_removed"]["status"], "success");
                    assert_ne!(repo["branch_deleted"]["status"], "success");
                }
                assert_eq!(result["forest_dir_removed"], false);
                assert_eq!(result["forest_root_cleanup"], serde_json::json!([]));
                results.push(result);
            }
            assert_eq!(results[0]["errors"], results[1]["errors"]);
            assert_eq!(results[0]["repos"], results[1]["repos"]);
            let mut args = vec!["rm", "preflight"];
            if force {
                args.push("--force");
            }
            let output = bin_cmd()
                .args(&args)
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .assert()
                .code(1)
                .get_output()
                .stdout
                .clone();
            let human = String::from_utf8(output).unwrap();
            assert!(human.contains("Removal blocked"), "{human}");
            assert!(!human.contains("worktree removed"), "{human}");
            assert_eq!(
                std::fs::read(dir.join(".forest-meta.toml")).unwrap(),
                metadata
            );
            assert_eq!(
                std::fs::read_to_string(dirty.join("keep.txt")).unwrap(),
                "retain"
            );
            assert!(locked.exists());
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum RmSafetyFixture {
    HiddenUntracked,
    InitializedSubmodule,
    HiddenDirtySubmodule,
    UninitializedSubmodule,
    DeinitializedSubmodule,
    EmbeddedSubmodule,
    EmptyModulesDirectory,
}

fn check_rm_safety_fixture(fixture: RmSafetyFixture, affected: &str, all: bool) {
    let (tmp, home, base) = setup_new_env();
    let source = tmp.path().join("src").join(affected);
    let has_submodule = !matches!(
        fixture,
        RmSafetyFixture::HiddenUntracked | RmSafetyFixture::EmptyModulesDirectory
    );
    let nested = tmp.path().join("nested-source");
    if has_submodule {
        create_test_git_repo(&nested);
        run_git(
            &source,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                nested.to_str().unwrap(),
                "nested",
            ],
        );
        run_git(&source, &["commit", "-am", "add submodule"]);
        run_git(&source, &["push", "origin", "main"]);
    }
    for name in if all {
        vec!["healthy", "safety"]
    } else {
        vec!["safety"]
    } {
        bin_cmd()
            .args(["new", name, "--mode", "feature", "--no-fetch"])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .assert()
            .success();
    }
    let dir = base.join("safety");
    let worktree = dir.join(affected);
    let git_output = |cwd: &std::path::Path, args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {:?}", output.stderr);
        String::from_utf8(output.stdout).unwrap()
    };
    match fixture {
        RmSafetyFixture::HiddenUntracked => {
            std::fs::write(worktree.join("keep.txt"), "retain untracked bytes").unwrap();
            run_git(&worktree, &["config", "status.showUntrackedFiles", "no"]);
        }
        RmSafetyFixture::UninitializedSubmodule => {}
        RmSafetyFixture::EmbeddedSubmodule => {
            run_git(&worktree, &["clone", nested.to_str().unwrap(), "nested"]);
            assert!(worktree.join("nested/.git").is_dir());
            run_git(&worktree, &["config", "submodule.nested.active", "false"]);
        }
        RmSafetyFixture::EmptyModulesDirectory => {
            let git_dir = git_output(&worktree, &["rev-parse", "--absolute-git-dir"]);
            std::fs::create_dir(std::path::Path::new(git_dir.trim()).join("modules")).unwrap();
        }
        RmSafetyFixture::InitializedSubmodule
        | RmSafetyFixture::HiddenDirtySubmodule
        | RmSafetyFixture::DeinitializedSubmodule => {
            run_git(
                &worktree,
                &[
                    "-c",
                    "protocol.file.allow=always",
                    "submodule",
                    "update",
                    "--init",
                ],
            );
            match fixture {
                RmSafetyFixture::HiddenDirtySubmodule => {
                    std::fs::write(worktree.join("nested/keep.txt"), "retain nested bytes")
                        .unwrap();
                    run_git(&worktree, &["config", "submodule.nested.ignore", "all"]);
                }
                RmSafetyFixture::DeinitializedSubmodule => {
                    run_git(&worktree, &["submodule", "deinit", "--all"]);
                }
                _ => {}
            }
        }
    }
    assert!(git_output(&worktree, &["status", "--porcelain"]).is_empty());
    let metadata = std::fs::read(dir.join(".forest-meta.toml")).unwrap();
    let registration = |source: &std::path::Path, wt: &std::path::Path| {
        git_output(source, &["worktree", "list", "--porcelain", "-z"])
            .split("\0\0")
            .find(|record| {
                record.starts_with(&format!(
                    "worktree {}\0",
                    wt.canonicalize().unwrap().display()
                ))
            })
            .expect("fixture registration")
            .to_string()
    };
    let before: Vec<_> = ["foo-api", "foo-web"]
        .into_iter()
        .map(|name| {
            let source = tmp.path().join("src").join(name);
            let wt = dir.join(name);
            let tip = git_output(&source, &["rev-parse", "refs/heads/testuser/safety"]);
            let registered = registration(&source, &wt);
            (source, wt, tip, registered)
        })
        .collect();
    let blocked = !matches!(fixture, RmSafetyFixture::UninitializedSubmodule);
    let mut results = Vec::new();
    for dry in [true, false] {
        let mut args = vec!["rm", if all { "--all" } else { "safety" }, "--json"];
        if dry {
            args.push("--dry-run");
        }
        let output = bin_cmd()
            .args(args)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .assert()
            .code(if blocked { 1 } else { 0 })
            .get_output()
            .stdout
            .clone();
        let result: serde_json::Value = serde_json::from_slice(&output).unwrap();
        let result = if all {
            result["results"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["forest_name"] == "safety")
                .unwrap()
                .clone()
        } else {
            result
        };
        if blocked {
            assert!(!result["errors"].as_array().unwrap().is_empty());
            for repo in result["repos"].as_array().unwrap() {
                assert_ne!(repo["worktree_removed"]["status"], "success");
                assert_ne!(repo["branch_deleted"]["status"], "success");
            }
            assert_eq!(result["forest_dir_removed"], false);
        }
        if dry || blocked {
            assert_eq!(
                std::fs::read(dir.join(".forest-meta.toml")).unwrap(),
                metadata
            );
            for (source, wt, tip, registered) in &before {
                assert!(wt.is_dir(), "{fixture:?}: {}", wt.display());
                assert_eq!(
                    &git_output(source, &["rev-parse", "refs/heads/testuser/safety"]),
                    tip
                );
                assert_eq!(&registration(source, wt), registered);
            }
            let payload = match fixture {
                RmSafetyFixture::HiddenUntracked => {
                    Some((worktree.join("keep.txt"), "retain untracked bytes"))
                }
                RmSafetyFixture::HiddenDirtySubmodule => {
                    Some((worktree.join("nested/keep.txt"), "retain nested bytes"))
                }
                _ => None,
            };
            if let Some((path, bytes)) = payload {
                assert_eq!(std::fs::read_to_string(path).unwrap(), bytes);
            }
        }
        if all {
            assert_eq!(base.join("healthy").exists(), dry);
        }
        results.push(result);
    }
    assert_eq!(results[0]["errors"], results[1]["errors"]);
    assert_eq!(results[0]["repos"], results[1]["repos"]);
    if blocked {
        for dry in [true, false] {
            let mut args = vec!["rm", "safety", "--force", "--json"];
            if dry {
                args.push("--dry-run");
            }
            bin_cmd()
                .args(args)
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .assert()
                .success();
            assert_eq!(dir.exists(), dry);
        }
    } else {
        assert!(!dir.exists());
    }
}

#[test]
fn rm_preflight_rejects_hidden_untracked_content() {
    for affected in ["foo-api", "foo-web"] {
        for all in [false, true] {
            check_rm_safety_fixture(RmSafetyFixture::HiddenUntracked, affected, all);
        }
    }
}

#[test]
fn rm_preflight_handles_submodule_removal_states() {
    for fixture in [
        RmSafetyFixture::InitializedSubmodule,
        RmSafetyFixture::HiddenDirtySubmodule,
        RmSafetyFixture::UninitializedSubmodule,
        RmSafetyFixture::DeinitializedSubmodule,
        RmSafetyFixture::EmbeddedSubmodule,
        RmSafetyFixture::EmptyModulesDirectory,
    ] {
        for affected in ["foo-api", "foo-web"] {
            check_rm_safety_fixture(fixture, affected, false);
        }
    }
    check_rm_safety_fixture(RmSafetyFixture::InitializedSubmodule, "foo-web", true);
}

#[test]
fn rm_preflight_failed_status_is_a_blocker_with_existing_force_recovery() {
    let (_tmp, home, base) = setup_new_env();
    bin_cmd()
        .args(["new", "bad-index", "--mode", "feature", "--no-fetch"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .assert()
        .success();
    let dir = base.join("bad-index");
    let wt = dir.join("foo-web");
    let git_dir = String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "--absolute-git-dir"])
            .current_dir(&wt)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    std::fs::write(
        std::path::Path::new(git_dir.trim()).join("index"),
        "corrupt index",
    )
    .unwrap();
    let output = bin_cmd()
        .args(["--json", "rm", "bad-index"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let result: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert!(result["errors"]
        .as_array()
        .unwrap()
        .iter()
        .any(|issue| issue["message"].as_str().unwrap().contains("dirtiness")));
    assert!(dir.join("foo-api").exists());
    assert!(wt.exists());
    bin_cmd()
        .args(["rm", "bad-index", "--force"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .assert()
        .success();
    assert!(!dir.exists());
}

#[test]
fn removal_reports_lock_reasons_without_interpreting_them() {
    let (_tmp, home, base) = setup_new_env();
    bin_cmd()
        .args(["new", "reason", "--mode", "feature", "--no-fetch"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .assert()
        .success();
    let forest = base.join("reason");
    let api = forest.join("foo-api");
    let web = forest.join("foo-web");
    run_git(
        &api,
        &[
            "worktree",
            "lock",
            "--reason",
            "stop \"api\"\n  hint: opaque\t\x1b[31m",
            ".",
        ],
    );
    run_git(&web, &["worktree", "lock", "--reason", "web reason", "."]);
    for dry in [false, true] {
        for force in [false, true] {
            for all in [false, true] {
                for json in [false, true] {
                    let mut cmd = bin_cmd();
                    cmd.arg("rm");
                    if all {
                        cmd.arg("--all");
                    } else {
                        cmd.arg("reason");
                    }
                    if dry {
                        cmd.arg("--dry-run");
                    }
                    if force {
                        cmd.arg("--force");
                    }
                    if json {
                        cmd.arg("--json");
                    }
                    let output = cmd
                        .env("HOME", &home)
                        .env("XDG_CONFIG_HOME", home.join(".config"))
                        .assert()
                        .failure()
                        .get_output()
                        .stdout
                        .clone();
                    let text = String::from_utf8(output).unwrap();
                    if json {
                        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let errors = if all {
                            &value["results"][0]["errors"]
                        } else {
                            &value["errors"]
                        };
                        let errors = errors.as_array().expect(&text);
                        assert!(errors
                            .iter()
                            .any(|e| e["message"].as_str().unwrap().contains("web reason")));
                        assert!(errors.iter().any(|e| e["message"]
                            .as_str()
                            .unwrap()
                            .contains("stop \"api\"\\n  hint: opaque\\t\\u{1b}[31m")));
                        for e in errors {
                            assert!(e["hint"].is_null(), "{text}");
                        }
                    } else {
                        assert!(text.contains("web reason"), "{text}");
                        assert!(
                            text.contains("stop \"api\"\\n  hint: opaque\\t\\u{1b}[31m"),
                            "{text}"
                        );
                        assert!(!text.contains('\x1b'));
                    }
                    assert!(api.exists() && web.exists());
                }
            }
        }
    }
}

#[test]
fn structured_status_reuses_comparisons_and_saved_metadata() {
    let (tmp, home, base) = setup_new_env();
    bin_cmd()
        .args(["new", "summary-cli", "--mode", "feature", "--no-fetch"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .assert()
        .success();
    run_git(
        &base.join("summary-cli/foo-api"),
        &["branch", "--set-upstream-to=origin/main"],
    );
    let trace = tmp.path().join("status-trace.jsonl");
    let output = bin_cmd()
        .args(["status", "summary-cli", "--json"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_TRACE2_EVENT", &trace)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    let repo = &value["repos"][0];
    assert_eq!(repo["status"]["type"], "Ok");
    assert!(repo["status"]["output"]
        .as_str()
        .unwrap()
        .starts_with("## "));
    let summary = &repo["status"]["summary"];
    assert_eq!(summary["upstream"], summary["base"]);
    assert_eq!(summary["changed_path_count"], 0);
    let calls: Vec<Vec<String>> = std::fs::read_to_string(trace)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|event| event["event"] == "start")
        .map(|event| {
            event["argv"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap().to_string())
                .collect()
        })
        .collect();
    assert_eq!(
        calls
            .iter()
            .filter(|a| a.get(1).is_some_and(|s| s == "rev-list")
                && a.get(2).is_some_and(|s| s == "--left-right"))
            .count(),
        2
    );
    assert!(!calls.iter().any(|a| a.get(1).is_some_and(|s| s == "fetch")));
    assert_eq!(
        calls
            .iter()
            .filter(|a| a.get(2).is_some_and(|s| s == "--porcelain=v2"))
            .count(),
        2
    );
    let config = home.join(".config").join(bin_name()).join("config.toml");
    let before = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        before.replace(
            "base_branch = \"main\"",
            "base_branch = \"missing-template-base\"",
        ),
    )
    .unwrap();
    let output = bin_cmd()
        .args(["status", "summary-cli", "--json"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(
        value["repos"][0]["status"]["summary"]["base"]["ref"],
        "refs/remotes/origin/main"
    );
}

#[cfg(unix)]
#[test]
fn structured_status_partial_failures_and_branch_race_are_explicit() {
    use std::os::unix::fs::PermissionsExt;
    let (tmp, home, base) = setup_new_env();
    bin_cmd()
        .args(["new", "summary-fail", "--mode", "feature", "--no-fetch"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .assert()
        .success();
    let api = base.join("summary-fail/foo-api");
    run_git(&api, &["commit", "--allow-empty", "-m", "local feature"]);
    let head = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&api)
        .output()
        .unwrap()
        .stdout;
    let head = String::from_utf8(head).unwrap().trim().to_string();
    let real_git = std::process::Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap()
        .stdout;
    let real_git = String::from_utf8(real_git).unwrap().trim().to_string();
    let fake_bin = tmp.path().join("status-fault-bin");
    std::fs::create_dir(&fake_bin).unwrap();
    let wrapper = fake_bin.join("git");
    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
case "$PWD" in
*/foo-api)
  case "$FOREST_STATUS_FAULT" in
    porcelain-fail)
      if [ "$2" = '--porcelain=v2' ]; then echo 'fixture failure' >&2; exit 7; fi ;;
    porcelain-malformed)
      if [ "$2" = '--porcelain=v2' ]; then printf '# branch.oid broken\000'; exit 0; fi ;;
    config-fail)
      if [ "$1" = config ]; then echo 'fixture config failure' >&2; exit 3; fi ;;
    remote-fail)
      if [ "$2" = '--format=%(refname)' ]; then exit 7; fi ;;
    count-malformed)
      if [ "$1" = rev-list ] && [ "$2" = --count ]; then printf '%s\n' '-1'; exit 0; fi ;;
    comparison-fail)
      if [ "$1" = rev-list ] && [ "$2" = --left-right ]; then exit 7; fi ;;
    branch-move)
      if [ "$2" = '--format=%(refname)%00%(objectname)%00%(upstream)' ]; then
        "$FOREST_REAL_GIT" update-ref refs/heads/testuser/summary-fail HEAD^
      fi ;;
  esac ;;
esac
exec "$FOREST_REAL_GIT" "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    for fault in [
        "porcelain-fail",
        "porcelain-malformed",
        "config-fail",
        "remote-fail",
        "count-malformed",
        "comparison-fail",
        "branch-move",
    ] {
        let output = bin_cmd()
            .args(["status", "summary-fail", "--json"])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("PATH", fake_brew_path(&fake_bin))
            .env("FOREST_REAL_GIT", &real_git)
            .env("FOREST_STATUS_FAULT", fault)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
        let status = &value["repos"][0]["status"];
        assert_eq!(status["type"], "Ok", "{fault}: {value}");
        assert!(status["output"].as_str().unwrap().contains("## "));
        let summary = &status["summary"];
        match fault {
            "porcelain-fail" => assert_eq!(summary["reason"], "observation_failed"),
            "porcelain-malformed" => assert_eq!(summary["reason"], "invalid_output"),
            other => {
                assert_eq!(summary["type"], "available", "{fault}: {value}");
                assert_eq!(summary["changed_path_count"], 0);
                match other {
                    "config-fail" => {
                        assert_eq!(summary["upstream"]["reason"], "observation_failed")
                    }
                    "remote-fail" => assert_eq!(
                        summary["commits_not_on_known_remotes"]["reason"],
                        "observation_failed"
                    ),
                    "count-malformed" => assert_eq!(
                        summary["commits_not_on_known_remotes"]["reason"],
                        "invalid_output"
                    ),
                    "comparison-fail" => {
                        assert_eq!(summary["base"]["reason"], "observation_failed")
                    }
                    "branch-move" => {
                        assert_eq!(summary["upstream"]["reason"], "observation_changed");
                        assert_eq!(
                            summary["base"]["ahead"], 1,
                            "comparison must use pinned HEAD"
                        );
                    }
                    _ => unreachable!(),
                }
            }
        }
        assert_eq!(value["repos"][1]["status"]["summary"]["type"], "available");
        run_git(
            &api,
            &["update-ref", "refs/heads/testuser/summary-fail", &head],
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn structured_status_counts_non_utf8_filename_on_linux() {
    use std::os::unix::ffi::OsStrExt;
    let (_tmp, home, base) = setup_new_env();
    bin_cmd()
        .args(["new", "raw-path", "--mode", "feature", "--no-fetch"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .assert()
        .success();
    let api = base.join("raw-path/foo-api");
    std::fs::write(api.join(std::ffi::OsStr::from_bytes(b"raw-\xff")), b"raw").unwrap();
    let output = bin_cmd()
        .args(["status", "raw-path", "--json"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(
        value["repos"][0]["status"]["summary"]["changed_path_count"],
        1
    );
}
