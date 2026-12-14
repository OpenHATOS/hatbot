use hatbot::cli::Trust;
use hatbot::run_dir::RunDir;
use hatbot::stage::{
    StageError, StageKind, StageSpec, allowed_tools, default_allowed_writes, run_stage,
};
use std::path::{Path, PathBuf};
use std::process::Command;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-hc.sh")
}

/// Write an `hc` wrapper into `dir` that bakes in the fake's config, so tests need no env mutation.
fn make_hc(dir: &Path, exec: bool, exit: i32) -> (PathBuf, PathBuf) {
    let log = dir.join("rec");
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let stub = bin.join("claude");
    std::fs::write(
        &stub,
        format!(
            "#!/bin/sh\ncat > '{d}/stdin.txt'\nprintf '%s\\n' \"$@\" > '{d}/claude.argv'\n",
            d = dir.display()
        ),
    )
    .unwrap();
    let hc = dir.join("hc");
    std::fs::write(
        &hc,
        format!(
            "#!/bin/sh\nexport FAKE_HC_LOG='{}' FAKE_HC_EXEC={} FAKE_HC_EXIT={}\nPATH='{}':\"$PATH\"\nexec '{}' \"$@\"\n",
            log.display(),
            exec as i32,
            exit,
            bin.display(),
            fixture().display()
        ),
    )
    .unwrap();
    for p in [&stub, &hc] {
        Command::new("chmod").arg("+x").arg(p).status().unwrap();
    }
    (hc, log)
}

fn spec(root: &Path, kind: StageKind, trust: Trust) -> StageSpec {
    let rd = RunDir::create(root, "run1").unwrap();
    let cwd = rd.worktree();
    std::fs::create_dir_all(&cwd).unwrap();
    let prompt_file = rd.root.join("finder.prompt.md");
    std::fs::write(&prompt_file, "review this PR").unwrap();
    StageSpec {
        kind,
        cwd,
        prompt_file,
        output: rd.report(),
        model: Some("sonnet".into()),
        trust,
        allowed_writes: default_allowed_writes(kind, &rd),
    }
}

fn lines(p: PathBuf) -> Vec<String> {
    std::fs::read_to_string(p)
        .unwrap()
        .lines()
        .map(String::from)
        .collect()
}

#[test]
fn untrusted_tools_are_read_only() {
    assert_eq!(
        allowed_tools(StageKind::Finder, Trust::Untrusted),
        ["Read", "Grep", "Glob"]
    );
    assert_eq!(
        allowed_tools(StageKind::Reviewer, Trust::Untrusted),
        ["Read", "Grep", "Glob"]
    );
}

#[test]
fn trusted_adds_bash_and_nobody_gets_write_in_list() {
    for kind in [StageKind::Finder, StageKind::Reviewer] {
        let t = allowed_tools(kind, Trust::Trusted);
        assert!(t.contains(&"Bash"));
        assert!(
            !t.iter()
                .any(|x| x.starts_with("Write") || x.starts_with("Edit"))
        );
    }
}

#[test]
fn reviewer_can_write_report_and_review_only() {
    let tmp = tempfile::tempdir().unwrap();
    let rd = RunDir::create(tmp.path(), "r").unwrap();
    assert_eq!(
        default_allowed_writes(StageKind::Reviewer, &rd),
        vec![rd.report(), rd.review()]
    );
    assert_eq!(
        default_allowed_writes(StageKind::Finder, &rd),
        vec![rd.report()]
    );
}

#[test]
fn run_stage_passes_cwd_and_reports_missing_output() {
    let tmp = tempfile::tempdir().unwrap();
    let (hc, log) = make_hc(tmp.path(), false, 0);
    let s = spec(tmp.path(), StageKind::Finder, Trust::Untrusted);
    let res = run_stage(&hc, &s).unwrap();
    assert!(!res.output_exists);
    let cwd = lines(log.with_extension("cwd")).remove(0);
    assert_eq!(
        std::fs::canonicalize(cwd).unwrap(),
        std::fs::canonicalize(&s.cwd).unwrap()
    );
    let argv = lines(log.with_extension("argv"));
    assert_eq!(argv[0], "run");
    assert!(argv.contains(&"--cwd".to_string()));
    assert!(argv.contains(&"--timeout".to_string()));
}

#[test]
fn run_stage_reports_output_when_written() {
    let tmp = tempfile::tempdir().unwrap();
    let (hc, _) = make_hc(tmp.path(), false, 0);
    let s = spec(tmp.path(), StageKind::Finder, Trust::Untrusted);
    std::fs::write(&s.output, "x").unwrap();
    assert!(run_stage(&hc, &s).unwrap().output_exists);
}

#[test]
fn run_stage_fails_when_hc_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let s = spec(tmp.path(), StageKind::Finder, Trust::Untrusted);
    let err = run_stage(&tmp.path().join("nope-hc"), &s).unwrap_err();
    assert!(matches!(err, StageError::HcNotFound(_)), "{err:?}");
}

#[test]
fn run_stage_fails_on_nonzero_hc_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let (hc, _) = make_hc(tmp.path(), false, 3);
    let s = spec(tmp.path(), StageKind::Finder, Trust::Untrusted);
    assert!(matches!(
        run_stage(&hc, &s).unwrap_err(),
        StageError::HcFailed { code: Some(3), .. }
    ));
}

#[test]
fn prompt_goes_through_stdin_even_with_hostile_path() {
    let tmp = tempfile::tempdir().unwrap();
    let (hc, _) = make_hc(tmp.path(), true, 0);
    let mut s = spec(tmp.path(), StageKind::Reviewer, Trust::Trusted);
    let weird = tmp.path().join("it's a dir");
    std::fs::create_dir_all(&weird).unwrap();
    let pf = weird.join("p $(touch pwned) `x`.md");
    std::fs::write(&pf, "PR text: $(boom) 'q' \"dq\"").unwrap();
    s.prompt_file = pf;
    run_stage(&hc, &s).unwrap();
    let stdin = std::fs::read_to_string(tmp.path().join("stdin.txt")).unwrap();
    assert_eq!(stdin, "PR text: $(boom) 'q' \"dq\"");
    assert!(!tmp.path().join("pwned").exists());
    let argv = lines(tmp.path().join("claude.argv"));
    let joined = argv.join("\n");
    assert!(
        !joined.contains("PR text"),
        "prompt text must not be in argv"
    );
    assert!(
        !joined.contains("it's a dir"),
        "prompt path must not be in claude argv"
    );
    assert_eq!(argv[0], "-p");
    let val = |flag: &str| argv[argv.iter().position(|a| a == flag).unwrap() + 1].clone();
    assert_eq!(val("--permission-mode"), "dontAsk");
    assert_eq!(val("--model"), "sonnet");
    assert_eq!(val("--allowed-tools"), "Read,Grep,Glob,Bash");
    assert_eq!(val("--add-dir"), s.cwd.display().to_string());
    let settings: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(val("--settings")).unwrap()).unwrap();
    let allow: Vec<String> = settings["permissions"]["allow"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(settings.as_object().unwrap().len(), 1);
    for w in &s.allowed_writes {
        assert!(
            allow.contains(&format!("Write(/{})", w.display())),
            "{allow:?}"
        );
    }
    assert_eq!(allow.iter().filter(|a| a.starts_with("Write")).count(), 2);
    assert!(allow.contains(&"Bash".to_string()));
}

#[test]
fn child_env_drops_tokens_and_hatbot_vars() {
    if let Ok(dir) = std::env::var("PROBE_DIR") {
        // Child mode: run under the parent's poisoned environment.
        let dir = PathBuf::from(dir);
        let (hc, _) = make_hc(&dir, false, 0);
        let s = spec(&dir, StageKind::Finder, Trust::Untrusted);
        run_stage(&hc, &s).unwrap();
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "child_env_drops_tokens_and_hatbot_vars",
            "--test-threads=1",
        ])
        .env("PROBE_DIR", tmp.path())
        .env("GH_TOKEN", "secret-a")
        .env("GITHUB_TOKEN", "secret-b")
        .env("HATBOT_DB", "/x")
        .env("HATBOT_CONFIG", "/y")
        .env("KEEP_ME", "yes")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let env = std::fs::read_to_string(tmp.path().join("rec.env")).unwrap();
    for name in ["GH_TOKEN", "GITHUB_TOKEN", "HATBOT_DB", "HATBOT_CONFIG"] {
        assert!(
            !env.lines().any(|l| l.starts_with(&format!("{name}="))),
            "{name} leaked"
        );
    }
    assert!(!env.contains("secret-"));
    assert!(env.lines().any(|l| l == "KEEP_ME=yes"));
}
