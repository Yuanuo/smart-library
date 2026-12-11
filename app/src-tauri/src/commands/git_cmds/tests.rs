use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "sl-git-test-{}-{}-{}",
        std::process::id(),
        n,
        label
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_git(git: &str, dir: &Path, args: &[&str]) {
    let out = new_cmd(git)
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        git_stderr_or_stdout(&out)
    );
}

fn init_upstream(git: &str, dir: &Path) {
    run_git(git, dir, &["init", "-b", "main"]);
    run_git(git, dir, &["config", "user.email", "test@example.com"]);
    run_git(git, dir, &["config", "user.name", "Test"]);
    std::fs::write(dir.join("note.md"), "v1\n").unwrap();
    run_git(git, dir, &["add", "-A"]);
    run_git(git, dir, &["commit", "-m", "v1"]);
}

fn file_url(dir: &Path) -> String {
    let s = dir.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{}", s)
    } else {
        format!("file:///{}", s)
    }
}

fn find_git() -> Option<String> {
    resolve_git(Path::new(".")).map(|(p, _)| p)
}

#[test]
fn private_files_are_ignored_and_untracked_but_stay_on_disk() {
    let Some(git) = find_git() else { return };
    let dir = temp_dir("private-ignore");
    run_git(&git, &dir, &["init", "-b", "main"]);
    std::fs::write(dir.join("note.md"), "v1").unwrap();
    std::fs::create_dir_all(dir.join(".smart-library/trash")).unwrap();
    std::fs::write(dir.join(".smart-library/meta.json"), "{\"marks\": []}").unwrap();
    std::fs::write(dir.join(".smart-library/trash/old.md"), "x").unwrap();
    run_git(&git, &dir, &["add", "-A"]);

    let cfg = temp_dir("private-ignore-cfg");
    let state = AppState::new(cfg.clone(), cfg.join("data"));
    ensure_private_gitignore(&state, &dir.to_string_lossy());

    let ignore = std::fs::read_to_string(dir.join(".gitignore")).unwrap();
    assert!(ignore.contains(".smart-library/meta.json"), "{ignore}");
    assert!(ignore.contains(".smart-library/trash*"), "{ignore}");
    assert!(dir.join(".smart-library/meta.json").exists(), "the file itself must stay");
    let listed = new_cmd(&git).arg("-C").arg(&dir).args(["ls-files"]).output().unwrap();
    let listed = String::from_utf8_lossy(&listed.stdout);
    assert!(!listed.contains(".smart-library/meta.json"), "{listed}");
    assert!(!listed.contains("trash"), "{listed}");
    assert!(listed.contains("note.md"), "{listed}");

    // running it again adds nothing
    let before = std::fs::read_to_string(dir.join(".gitignore")).unwrap();
    ensure_private_gitignore(&state, &dir.to_string_lossy());
    assert_eq!(std::fs::read_to_string(dir.join(".gitignore")).unwrap(), before);
    drop(state);
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::remove_dir_all(&cfg).unwrap();
}

#[test]
fn shallow_clone_fetch_and_ff_pull_succeeds() {
    let Some(git) = find_git() else { return };
    let base = temp_dir("shallow-ff");
    let upstream = base.join("upstream");
    let clone_dir = base.join("clone");
    std::fs::create_dir_all(&upstream).unwrap();
    init_upstream(&git, &upstream);

    let url = file_url(&upstream);
    let out = new_cmd(&git)
        .args(["clone", "--depth", "1", &url, &clone_dir.to_string_lossy()])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", git_stderr_or_stdout(&out));
    let clone_str = clone_dir.to_string_lossy().to_string();
    assert!(is_shallow_repo(&git, &clone_str));

    // Upstream publishes v2 without rewriting history.
    std::fs::write(upstream.join("note.md"), "v2\n").unwrap();
    run_git(&git, &upstream, &["add", "-A"]);
    run_git(&git, &upstream, &["commit", "-m", "v2"]);

    let status = check_remote_status(&git, "r1".into(), &clone_str, true);
    assert!(status.error.is_none(), "{:?}", status.error);
    assert_eq!(status.ahead, 0);
    assert_eq!(status.behind, 1);
    assert!(status.has_update);

    let updated = pull_remote_repo(&git, &clone_str).expect("pull should fast-forward");
    assert!(updated);
    assert_eq!(std::fs::read_to_string(clone_dir.join("note.md")).unwrap().trim(), "v2");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn shallow_clone_corrupted_by_depth_1_fetch_recovers_on_pull() {
    let Some(git) = find_git() else { return };
    let base = temp_dir("shallow-recover");
    let upstream = base.join("upstream");
    let clone_dir = base.join("clone");
    std::fs::create_dir_all(&upstream).unwrap();
    init_upstream(&git, &upstream);

    let url = file_url(&upstream);
    let out = new_cmd(&git)
        .args(["clone", "--depth", "1", &url, &clone_dir.to_string_lossy()])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", git_stderr_or_stdout(&out));
    let clone_str = clone_dir.to_string_lossy().to_string();

    // Upstream publishes v2, then simulate the old bug (`fetch --depth 1`).
    std::fs::write(upstream.join("note.md"), "v2\n").unwrap();
    run_git(&git, &upstream, &["add", "-A"]);
    run_git(&git, &upstream, &["commit", "-m", "v2"]);
    run_git(&git, &clone_dir, &["fetch", "--depth", "1"]);

    // Now HEAD and upstream appear diverged (1 ahead, 1 behind).
    let (a, b) = ahead_behind(&git, &clone_str).unwrap();
    assert_eq!((a, b), (1, 1));

    // Our pull_remote_repo should unshallow and fast-forward cleanly.
    let updated = pull_remote_repo(&git, &clone_str).expect("pull should recover old shallow clone");
    assert!(updated);
    assert_eq!(std::fs::read_to_string(clone_dir.join("note.md")).unwrap().trim(), "v2");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn remote_status_distinguishes_ahead_and_refuses_diverged_pull() {
    let Some(git) = find_git() else { return };
    let base = temp_dir("ahead-diverge");
    let upstream = base.join("upstream");
    let clone_dir = base.join("clone");
    std::fs::create_dir_all(&upstream).unwrap();
    init_upstream(&git, &upstream);

    let url = file_url(&upstream);
    let out = new_cmd(&git)
        .args(["clone", "--depth", "1", &url, &clone_dir.to_string_lossy()])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", git_stderr_or_stdout(&out));
    let clone_str = clone_dir.to_string_lossy().to_string();

    // Make a local commit (ahead 1, behind 0): should NOT report has_update.
    run_git(&git, &clone_dir, &["config", "user.email", "test@example.com"]);
    run_git(&git, &clone_dir, &["config", "user.name", "Test"]);
    std::fs::write(clone_dir.join("local.md"), "local\n").unwrap();
    run_git(&git, &clone_dir, &["add", "-A"]);
    run_git(&git, &clone_dir, &["commit", "-m", "local"]);

    let status = check_remote_status(&git, "r1".into(), &clone_str, true);
    assert!(status.error.is_none());
    assert_eq!(status.ahead, 1);
    assert_eq!(status.behind, 0);
    assert!(!status.has_update);

    // Upstream also advances (true divergence): pull_remote_repo must refuse.
    std::fs::write(upstream.join("note.md"), "v2\n").unwrap();
    run_git(&git, &upstream, &["add", "-A"]);
    run_git(&git, &upstream, &["commit", "-m", "v2"]);
    let err = pull_remote_repo(&git, &clone_str).expect_err("true divergence must fail ff-only");
    assert!(err.contains("更新失败"), "unexpected error: {}", err);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn local_pull_does_not_abort_existing_in_progress_rebase() {
    let Some(git) = find_git() else { return };
    let base = temp_dir("existing-rebase");
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_upstream(&git, &repo);
    let repo_str = repo.to_string_lossy().to_string();

    // Simulate an in-progress interactive rebase paused cleanly at `edit`.
    std::fs::create_dir_all(repo.join(".git/rebase-merge")).unwrap();
    assert_eq!(in_progress_git_op(&git, &repo_str), Some("rebase"));

    let err = pull_local_repo(&git, &repo_str).expect_err("must refuse pull during existing rebase");
    assert!(err.contains("rebase"), "unexpected err: {}", err);
    // Existing rebase state must remain untouched.
    assert!(repo.join(".git/rebase-merge").is_dir());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn normalize_git_url_handles_non_ascii_without_git_suffix() {
    assert_eq!(normalize_git_url("https://example.org/文库"), "https://example.org/文库");
    assert_eq!(normalize_git_url("https://example.org/文库.GIT/"), "https://example.org/文库");
}

#[test]
fn windows_proxy_server_forms() {
    assert_eq!(proxy_from_server("127.0.0.1:7890").as_deref(), Some("http://127.0.0.1:7890"));
    assert_eq!(
        proxy_from_server("http=127.0.0.1:7890;https=127.0.0.1:7891").as_deref(),
        Some("http://127.0.0.1:7891")
    );
    assert_eq!(
        proxy_from_server("socks=127.0.0.1:7890").as_deref(),
        Some("socks5h://127.0.0.1:7890")
    );
    assert_eq!(proxy_from_server("  "), None);
}

#[test]
fn scutil_proxy_prefers_https_then_http_then_socks() {
    let https = "<dictionary> {\n  HTTPEnable : 0\n  HTTPSEnable : 1\n  HTTPSProxy : 127.0.0.1\n  HTTPSPort : 7890\n}\n";
    assert_eq!(parse_scutil_proxy(https).as_deref(), Some("http://127.0.0.1:7890"));
    let socks = "<dictionary> {\n  SOCKSEnable : 1\n  SOCKSProxy : ::1\n  SOCKSPort : 7891\n}\n";
    assert_eq!(parse_scutil_proxy(socks).as_deref(), Some("socks5h://[::1]:7891"));
    let off = "<dictionary> {\n  HTTPSEnable : 0\n  HTTPSProxy : 127.0.0.1\n  HTTPSPort : 7890\n}\n";
    assert_eq!(parse_scutil_proxy(off), None);
}

#[test]
fn proxy_host_port_parses_schemes_and_ipv6() {
    assert_eq!(proxy_host_port("http://127.0.0.1:7890"), Some(("127.0.0.1".into(), 7890)));
    assert_eq!(proxy_host_port("socks5h://[::1]:7891"), Some(("::1".into(), 7891)));
    assert_eq!(proxy_host_port("127.0.0.1:7890"), Some(("127.0.0.1".into(), 7890)));
    assert_eq!(proxy_host_port("bad"), None);
}

#[test]
fn auto_id_keeps_the_package_stem() {
    let libs = vec![Library { id: "suodjkb".into(), ..Default::default() }];
    assert_eq!(super::new_id("suodjkb", &libs), "suodjkb-2");
}

#[test]
fn validate_clone_args_blocks_option_injection() {
    assert!(validate_clone_args("--upload-pack=calc", None).is_err());
    assert!(validate_clone_args("ext::sh -c calc", None).is_err());
    assert!(validate_clone_args("-oProxyCommand=calc@host:repo", None).is_err());
    assert!(validate_clone_args("https://github.com/a/b.git", Some("--evil")).is_err());
    assert!(validate_clone_args("https://github.com/a/b.git", Some("main")).is_ok());
    assert!(validate_clone_args("git@github.com:a/b.git", Some("release/v1")).is_ok());
}

#[test]
fn new_cmd_carries_a_detected_system_proxy() {
    let Some(proxy) = system_proxy() else { return };
    let cmd = new_cmd("git");
    let want = std::ffi::OsStr::new(&proxy);
    assert!(
        cmd.get_envs().any(|(k, v)| k == std::ffi::OsStr::new("HTTPS_PROXY") && v == Some(want)),
        "new_cmd did not pass the detected proxy"
    );
}

#[test]
fn staging_dir_protects_user_files_on_failure_and_mid_import_non_empty() {
    let base = temp_dir("staging-protect");

    // 1. Dropped staging dir removes only staging, leaving existing empty dest untouched.
    let dest1 = base.join("dest1");
    std::fs::create_dir_all(&dest1).unwrap();
    let staging_path = {
        let s = StagingDir::create_for(&dest1).unwrap();
        std::fs::write(s.path().join("cloned.md"), b"data").unwrap();
        s.path().to_path_buf()
    };
    assert!(!staging_path.exists());
    assert!(dest1.is_dir());

    // 2. If user adds a file to the empty dest during import, commit refuses
    //    and preserves the user's file while cleaning up staging.
    let dest2 = base.join("dest2");
    std::fs::create_dir_all(&dest2).unwrap();
    let s2 = StagingDir::create_for(&dest2).unwrap();
    let s2_path = s2.path().to_path_buf();
    std::fs::write(s2.path().join("cloned.md"), b"data").unwrap();
    let user_file = dest2.join("user-note.txt");
    std::fs::write(&user_file, b"keep-me").unwrap();
    let err = s2.commit_into(&dest2).err().expect("commit must fail when dest became non-empty");
    assert!(err.contains("非空"), "{err}");
    assert!(!s2_path.exists());
    assert_eq!(std::fs::read_to_string(&user_file).unwrap(), "keep-me");
    assert!(!dest2.join("cloned.md").exists());

    // 3. Successful commit into existing empty dir + rollback restores empty dir.
    let dest3 = base.join("dest3");
    std::fs::create_dir_all(&dest3).unwrap();
    let s3 = StagingDir::create_for(&dest3).unwrap();
    std::fs::write(s3.path().join("cloned.md"), b"data").unwrap();
    let committed = s3.commit_into(&dest3).unwrap();
    assert!(dest3.join("cloned.md").is_file());
    committed.rollback();
    assert!(dest3.is_dir());
    assert!(std::fs::read_dir(&dest3).unwrap().next().is_none());

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn check_repo_status_reports_error_when_upstream_missing() {
    let Some(git) = find_git() else { return };
    let base = std::env::temp_dir().join(format!(
        "smart-library-git-no-upstream-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&base);
    let upstream = base.join("upstream");
    let clone_dir = base.join("clone");
    std::fs::create_dir_all(&upstream).unwrap();
    run_git(&git, &upstream, &["init", "-b", "main"]);
    run_git(&git, &upstream, &["config", "user.email", "test@example.com"]);
    run_git(&git, &upstream, &["config", "user.name", "Test"]);
    std::fs::write(upstream.join("a.md"), "v1\n").unwrap();
    run_git(&git, &upstream, &["add", "-A"]);
    run_git(&git, &upstream, &["commit", "-m", "v1"]);

    let out = new_cmd(&git)
        .args(["clone", &upstream.to_string_lossy(), &clone_dir.to_string_lossy()])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", git_stderr_or_stdout(&out));
    // Unset upstream tracking branch and add a new commit on remote.
    run_git(&git, &clone_dir, &["branch", "--unset-upstream"]);
    std::fs::write(upstream.join("a.md"), "v2\n").unwrap();
    run_git(&git, &upstream, &["add", "-A"]);
    run_git(&git, &upstream, &["commit", "-m", "v2"]);

    let st = check_remote_status(
        &git,
        "lib1".into(),
        &clone_dir.to_string_lossy(),
        true,
    );
    assert!(
        st.error.as_deref().is_some_and(|e| e.contains("上游跟踪分支")),
        "missing upstream must report an error instead of false up-to-date, got {:?}",
        st.error
    );
    let _ = std::fs::remove_dir_all(&base);
}
