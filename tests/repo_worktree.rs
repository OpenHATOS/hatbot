use hatbot::repo::{RepoCache, basic_auth_header};
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Build a local "remote" with one commit and a refs/pull/7/head ref.
/// Returns (remote dir, head sha).
fn make_remote(tmp: &Path) -> (PathBuf, String) {
    let remote = tmp.join("remote");
    std::fs::create_dir_all(&remote).unwrap();
    git(&remote, &["init", "-q"]);
    git(&remote, &["config", "user.email", "t@example.com"]);
    git(&remote, &["config", "user.name", "T"]);
    git(&remote, &["config", "commit.gpgsign", "false"]);
    git(&remote, &["config", "core.autocrlf", "false"]);
    std::fs::write(remote.join("crlf.txt"), b"one\r\ntwo\r\n").unwrap();
    let bin: Vec<u8> = (0..=255u8).chain([0, 13, 10, 0]).collect();
    std::fs::write(remote.join("blob.bin"), &bin).unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-q", "-m", "init"]);
    let sha = git(&remote, &["rev-parse", "HEAD"]);
    git(&remote, &["update-ref", "refs/pull/7/head", &sha]);
    (remote, sha)
}

fn fetch(cache: &RepoCache, remote: &Path, auth: Option<(&str, &str)>) {
    cache
        .fetch_pr("h.example", "o", "r", 7, remote.to_str().unwrap(), auth)
        .unwrap();
}

#[test]
fn fetch_pr_creates_bare_cache_and_pr_ref() {
    let tmp = tempfile::tempdir().unwrap();
    let (remote, sha) = make_remote(tmp.path());
    let cache = RepoCache::new(tmp.path().join("cache"));
    fetch(&cache, &remote, None);
    let bare = cache.bare_path("h.example", "o", "r");
    assert!(bare.ends_with("h.example/o/r.git"));
    assert_eq!(git(&bare, &["rev-parse", "--is-bare-repository"]), "true");
    assert_eq!(git(&bare, &["rev-parse", "refs/hatbot/pr/7"]), sha);
    // A second fetch into the existing cache works.
    fetch(&cache, &remote, None);
}

#[test]
fn add_worktree_is_detached_at_sha() {
    let tmp = tempfile::tempdir().unwrap();
    let (remote, sha) = make_remote(tmp.path());
    let cache = RepoCache::new(tmp.path().join("cache"));
    fetch(&cache, &remote, None);
    let bare = cache.bare_path("h.example", "o", "r");
    let dest = tmp.path().join("run").join("worktree");
    RepoCache::add_worktree(&bare, &sha, &dest).unwrap();
    assert_eq!(git(&dest, &["rev-parse", "HEAD"]), sha);
    assert_eq!(git(&dest, &["branch", "--show-current"]), "");
    assert_eq!(git(&bare, &["branch", "--list"]), "");
}

#[test]
fn token_is_not_written_to_git_config() {
    let tmp = tempfile::tempdir().unwrap();
    let (remote, _) = make_remote(tmp.path());
    let cache = RepoCache::new(tmp.path().join("cache"));
    let token = "ghs_supersecrettoken123";
    fetch(&cache, &remote, Some(("x-access-token", token)));
    let bare = cache.bare_path("h.example", "o", "r");
    let cfg = git(&bare, &["config", "--list"]);
    let b64 = basic_auth_header("x-access-token", token);
    assert!(!cfg.contains(token));
    assert!(!cfg.contains("extraHeader"));
    assert!(!cfg.contains(b64.rsplit(' ').next().unwrap()));
    let raw = std::fs::read_to_string(bare.join("config")).unwrap();
    assert!(!raw.contains(token));
}

#[test]
fn remove_worktree_deletes_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let (remote, sha) = make_remote(tmp.path());
    let cache = RepoCache::new(tmp.path().join("cache"));
    fetch(&cache, &remote, None);
    let bare = cache.bare_path("h.example", "o", "r");
    let dest = tmp.path().join("wt");
    RepoCache::add_worktree(&bare, &sha, &dest).unwrap();
    assert!(dest.exists());
    RepoCache::remove_worktree(&bare, &dest).unwrap();
    assert!(!dest.exists());
    assert_eq!(
        git(&bare, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
}

#[test]
fn crlf_and_binary_file_survive_checkout() {
    let tmp = tempfile::tempdir().unwrap();
    let (remote, sha) = make_remote(tmp.path());
    let cache = RepoCache::new(tmp.path().join("cache"));
    fetch(&cache, &remote, None);
    let bare = cache.bare_path("h.example", "o", "r");
    let dest = tmp.path().join("wt");
    RepoCache::add_worktree(&bare, &sha, &dest).unwrap();
    assert_eq!(
        std::fs::read(dest.join("crlf.txt")).unwrap(),
        b"one\r\ntwo\r\n"
    );
    let bin: Vec<u8> = (0..=255u8).chain([0, 13, 10, 0]).collect();
    assert_eq!(std::fs::read(dest.join("blob.bin")).unwrap(), bin);
}

#[test]
fn basic_auth_header_encodes_user_and_token() {
    // base64("x-access-token:abc") = eC1hY2Nlc3MtdG9rZW46YWJj
    assert_eq!(
        basic_auth_header("x-access-token", "abc"),
        "Authorization: Basic eC1hY2Nlc3MtdG9rZW46YWJj"
    );
}

#[test]
fn default_root_is_under_home_cache() {
    let base = directories::BaseDirs::new().unwrap();
    assert_eq!(
        RepoCache::default_root().unwrap(),
        base.home_dir().join(".cache/hatbot/repos")
    );
}

#[test]
fn error_redacts_token_and_header() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = RepoCache::new(tmp.path().join("cache"));
    let token = "ghs_leakytoken999";
    // Remote URL embeds the token so git's stderr echoes it.
    let url = format!("{}/nope/{token}", tmp.path().display());
    let err = cache
        .fetch_pr("h", "o", "r", 7, &url, Some(("x-access-token", token)))
        .unwrap_err();
    let b64 = basic_auth_header("x-access-token", token);
    let b64 = b64.rsplit(' ').next().unwrap();
    for s in [err.to_string(), format!("{err:?}")] {
        assert!(!s.contains(token), "{s}");
        assert!(!s.contains(b64), "{s}");
    }
}

#[test]
fn token_never_appears_in_argv() {
    use hatbot::repo::RepoError;
    let tmp = tempfile::tempdir().unwrap();
    let cache = RepoCache::new(tmp.path().join("cache"));
    let token = "ghs_argvtoken42";
    let url = tmp.path().join("missing").display().to_string();
    let err = cache
        .fetch_pr("h", "o", "r", 7, &url, Some(("x-access-token", token)))
        .unwrap_err();
    let RepoError::Git { args, .. } = err else {
        panic!("expected Git error")
    };
    let b64 = basic_auth_header("x-access-token", token);
    let b64 = b64.rsplit(' ').next().unwrap().to_string();
    for a in &args {
        assert!(!a.contains("http.extraHeader"), "{a}");
        assert!(!a.contains(token) && !a.contains(&b64), "{a}");
    }
}

#[test]
fn remove_worktree_prunes_when_directory_already_gone() {
    let tmp = tempfile::tempdir().unwrap();
    let (remote, sha) = make_remote(tmp.path());
    let cache = RepoCache::new(tmp.path().join("cache"));
    fetch(&cache, &remote, None);
    let bare = cache.bare_path("h.example", "o", "r");
    let dest = tmp.path().join("wt");
    RepoCache::add_worktree(&bare, &sha, &dest).unwrap();
    std::fs::remove_dir_all(&dest).unwrap();
    RepoCache::remove_worktree(&bare, &dest).unwrap();
    let list = git(&bare, &["worktree", "list", "--porcelain"]);
    assert_eq!(list.matches("worktree ").count(), 1, "{list}");
}

#[cfg(unix)]
#[test]
fn worktree_dir_is_0700_and_repo_hooks_do_not_run() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let (remote, sha) = make_remote(tmp.path());
    let cache = RepoCache::new(tmp.path().join("cache"));
    fetch(&cache, &remote, None);
    let bare = cache.bare_path("h.example", "o", "r");
    let marker = tmp.path().join("hook-ran");
    let hook = bare.join("hooks/post-checkout");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let dest = tmp.path().join("run").join("worktree");
    RepoCache::add_worktree(&bare, &sha, &dest).unwrap();
    assert!(!marker.exists(), "post-checkout hook must not run");
    let mode = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
}

#[cfg(unix)]
#[test]
fn symlinks_become_regular_files_in_the_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("remote");
    std::fs::create_dir_all(&remote).unwrap();
    git(&remote, &["init", "-q"]);
    git(&remote, &["config", "user.email", "t@example.com"]);
    git(&remote, &["config", "user.name", "T"]);
    git(&remote, &["config", "commit.gpgsign", "false"]);
    std::os::unix::fs::symlink("/etc/passwd", remote.join("link")).unwrap();
    git(&remote, &["add", "."]);
    git(&remote, &["commit", "-q", "-m", "init"]);
    let sha = git(&remote, &["rev-parse", "HEAD"]);
    git(&remote, &["update-ref", "refs/pull/7/head", &sha]);
    let cache = RepoCache::new(tmp.path().join("cache"));
    fetch(&cache, &remote, None);
    let bare = cache.bare_path("h.example", "o", "r");
    let dest = tmp.path().join("run").join("worktree");
    RepoCache::add_worktree(&bare, &sha, &dest).unwrap();
    let meta = std::fs::symlink_metadata(dest.join("link")).unwrap();
    assert!(
        meta.file_type().is_file(),
        "symlink must be checked out as a regular file"
    );
    assert_eq!(
        std::fs::read_to_string(dest.join("link")).unwrap(),
        "/etc/passwd"
    );
}
