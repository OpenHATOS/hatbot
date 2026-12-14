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
    make_hc_with(dir, exec, exit, 0, false)
}

/// `claude_exit`: exit status of the claude stand-in. `inject`: the wrapper exports token
/// variables, simulating a pty that hands them to the child regardless of what hc removed.
fn make_hc_with(
    dir: &Path,
    exec: bool,
    exit: i32,
    claude_exit: i32,
    inject: bool,
) -> (PathBuf, PathBuf) {
    let log = dir.join("rec");
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let stub = bin.join("claude");
    std::fs::write(
        &stub,
        format!(
            "#!/bin/sh\ncat > '{d}/stdin.txt'\nprintf '%s\\n' \"$@\" > '{d}/claude.argv'\nenv > '{d}/claude.env'\n[ -f '{d}/write_to' ] && echo out > \"$(cat '{d}/write_to')\"\nexit {ce}\n",
            d = dir.display(),
            ce = claude_exit
        ),
    )
    .unwrap();
    let hc = dir.join("hc");
    std::fs::write(
        &hc,
        format!(
            "#!/bin/sh\necho STDOUT-NOISE-FROM-HC\n{}export FAKE_HC_LOG='{}' FAKE_HC_EXEC={} FAKE_HC_EXIT={}\nPATH='{}':\"$PATH\"\nexec '{}' \"$@\"\n",
            if inject {
                "export GH_TOKEN=tok1 GITHUB_TOKEN=tok2 HATBOT_DB=/d HATBOT_CONFIG=/c\n"
            } else {
                ""
            },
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
        deny_read: vec!["/keys/app.pem".into(), "/home/u/.ssh/**".into()],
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
fn only_the_trusted_finder_gets_bash_and_nobody_gets_write_or_web() {
    for kind in [StageKind::Finder, StageKind::Reviewer] {
        for trust in [Trust::Untrusted, Trust::Trusted] {
            let t = allowed_tools(kind, trust);
            let want_bash = kind == StageKind::Finder && trust == Trust::Trusted;
            assert_eq!(t.contains(&"Bash"), want_bash, "{kind:?} {trust:?}");
            assert!(!t.iter().any(|x| {
                x.starts_with("Write") || x.starts_with("Edit") || x.starts_with("Web")
            }));
        }
    }
}

fn script_argv(tmp: &Path, s: &StageSpec) -> Vec<String> {
    let (hc, _) = make_hc(tmp, true, 0);
    run_stage(&hc, s).unwrap();
    lines(tmp.join("claude.argv"))
}

fn settings_json(s: &StageSpec) -> serde_json::Value {
    let path = s
        .output
        .parent()
        .unwrap()
        .join(format!("{}.settings.json", s.kind.as_str()));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn strings(v: &serde_json::Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn isolation_flags_and_settings_are_present() {
    let tmp = tempfile::tempdir().unwrap();
    let s = spec(tmp.path(), StageKind::Finder, Trust::Untrusted);
    let argv = script_argv(tmp.path(), &s);
    let val = |flag: &str| argv[argv.iter().position(|a| a == flag).unwrap() + 1].clone();
    // An empty value loads no settings sources.
    assert_eq!(val("--setting-sources"), "");
    assert!(argv.contains(&"--strict-mcp-config".to_string()));
    assert!(!argv.contains(&"--mcp-config".to_string()));
    assert_eq!(val("--tools"), "Read,Grep,Glob,Write");
    let settings = settings_json(&s);
    assert_eq!(settings["disableAllHooks"], true);
}

#[test]
fn untrusted_stage_has_no_bash_or_web_in_tools_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let s = spec(tmp.path(), StageKind::Finder, Trust::Untrusted);
    let argv = script_argv(tmp.path(), &s);
    let tools = argv[argv.iter().position(|a| a == "--tools").unwrap() + 1].clone();
    assert!(!tools.contains("Bash") && !tools.contains("Web"), "{tools}");
}

#[test]
fn trusted_reviewer_still_has_no_bash() {
    let tmp = tempfile::tempdir().unwrap();
    let s = spec(tmp.path(), StageKind::Reviewer, Trust::Trusted);
    let argv = script_argv(tmp.path(), &s);
    let tools = argv[argv.iter().position(|a| a == "--tools").unwrap() + 1].clone();
    assert_eq!(tools, "Read,Grep,Glob,Write");
    assert!(!strings(&settings_json(&s)["permissions"]["allow"]).contains(&"Bash".to_string()));
}

#[test]
fn bare_read_tools_are_never_allowed_and_secrets_are_denied() {
    let tmp = tempfile::tempdir().unwrap();
    for trust in [Trust::Untrusted, Trust::Trusted] {
        let s = spec(tmp.path(), StageKind::Finder, trust);
        let argv = script_argv(tmp.path(), &s);
        let flag = argv[argv.iter().position(|a| a == "--allowed-tools").unwrap() + 1].clone();
        let settings = settings_json(&s);
        let allow = strings(&settings["permissions"]["allow"]);
        let deny = strings(&settings["permissions"]["deny"]);
        for bare in ["Read", "Grep", "Glob"] {
            assert!(!allow.contains(&bare.to_string()), "{allow:?}");
            assert!(!flag.split(',').any(|r| r == bare), "{flag}");
        }
        // Claude Code ignores Grep(...) and Glob(...) rules; Read(...) covers all three tools.
        for rule in ["Grep", "Glob"] {
            assert!(!allow.iter().any(|a| a.starts_with(rule)), "{allow:?}");
            assert!(!deny.iter().any(|a| a.starts_with(rule)), "{deny:?}");
        }
        let wt = format!("Read(/{}/**)", s.cwd.display());
        assert!(allow.contains(&wt), "{allow:?}");
        for p in ["/keys/app.pem", "/home/u/.ssh/**"] {
            assert!(deny.contains(&format!("Read(/{p})")), "{deny:?}");
        }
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
    let (hc, log) = make_hc(tmp.path(), true, 0);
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
    let (hc, _) = make_hc(tmp.path(), true, 0);
    let s = spec(tmp.path(), StageKind::Finder, Trust::Untrusted);
    std::fs::write(tmp.path().join("write_to"), s.output.display().to_string()).unwrap();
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
    assert!(
        !val("--allowed-tools").contains("Bash"),
        "reviewer has no Bash"
    );
    assert_eq!(val("--add-dir"), s.cwd.display().to_string());
    let settings: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(val("--settings")).unwrap()).unwrap();
    let allow: Vec<String> = settings["permissions"]["allow"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(settings.as_object().unwrap().len(), 2);
    for w in &s.allowed_writes {
        assert!(
            allow.contains(&format!("Edit(/{})", w.display())),
            "{allow:?}"
        );
    }
    assert_eq!(allow.iter().filter(|a| a.starts_with("Edit")).count(), 2);
    assert!(!allow.iter().any(|a| a.starts_with("Write")), "{allow:?}");
    assert!(!allow.contains(&"Bash".to_string()));
}

#[test]
fn child_env_drops_tokens_and_hatbot_vars() {
    if let Ok(dir) = std::env::var("PROBE_DIR") {
        // Child mode: run under the parent's poisoned environment.
        let dir = PathBuf::from(dir);
        let (hc, _) = make_hc(&dir, true, 0);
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

fn exit_file(s: &StageSpec) -> PathBuf {
    s.output
        .parent()
        .unwrap()
        .join(format!("{}.exit", s.kind.as_str()))
}

#[test]
fn missing_exit_file_is_incomplete() {
    let tmp = tempfile::tempdir().unwrap();
    let (hc, _) = make_hc(tmp.path(), false, 0);
    let s = spec(tmp.path(), StageKind::Finder, Trust::Untrusted);
    let err = run_stage(&hc, &s).unwrap_err();
    assert!(matches!(err, StageError::Incomplete), "{err:?}");
}

#[test]
fn nonzero_claude_exit_is_claude_failed() {
    let tmp = tempfile::tempdir().unwrap();
    let (hc, _) = make_hc_with(tmp.path(), true, 0, 3, false);
    let s = spec(tmp.path(), StageKind::Finder, Trust::Untrusted);
    let err = run_stage(&hc, &s).unwrap_err();
    assert!(
        matches!(err, StageError::ClaudeFailed { code: 3 }),
        "{err:?}"
    );
}

#[test]
fn zero_claude_exit_succeeds() {
    let tmp = tempfile::tempdir().unwrap();
    let (hc, _) = make_hc(tmp.path(), true, 0);
    let s = spec(tmp.path(), StageKind::Finder, Trust::Untrusted);
    let res = run_stage(&hc, &s).unwrap();
    assert!(!res.output_exists);
    assert_eq!(std::fs::read_to_string(exit_file(&s)).unwrap().trim(), "0");
}

#[test]
fn stale_output_and_exit_are_removed_before_run() {
    let tmp = tempfile::tempdir().unwrap();
    let (hc, _) = make_hc(tmp.path(), false, 0);
    let s = spec(tmp.path(), StageKind::Finder, Trust::Untrusted);
    std::fs::write(&s.output, "stale").unwrap();
    std::fs::write(exit_file(&s), "0\n").unwrap();
    let err = run_stage(&hc, &s).unwrap_err();
    assert!(matches!(err, StageError::Incomplete), "{err:?}");
    assert!(!s.output.exists());
    assert!(!exit_file(&s).exists());
}

fn read_rules(s: &StageSpec) -> Vec<String> {
    let path = s
        .output
        .parent()
        .unwrap()
        .join(format!("{}.settings.json", s.kind.as_str()));
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let mut r: Vec<String> = v["permissions"]["allow"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap().to_string())
        .filter(|x| x.starts_with("Read("))
        .collect();
    r.sort();
    r
}

#[test]
fn settings_grant_read_on_exact_input_files() {
    let tmp = tempfile::tempdir().unwrap();
    let (hc, _) = make_hc(tmp.path(), true, 0);
    for kind in [StageKind::Finder, StageKind::Reviewer] {
        let s = spec(tmp.path(), kind, Trust::Untrusted);
        let root = s.output.parent().unwrap().to_path_buf();
        run_stage(&hc, &s).unwrap();
        let mut want = vec![
            format!("Read(/{})", root.join("context.json").display()),
            format!("Read(/{})", root.join("diff.patch").display()),
            format!("Read(/{})", s.prompt_file.display()),
            format!("Read(/{}/**)", s.cwd.display()),
        ];
        if kind == StageKind::Reviewer {
            want.push(format!("Read(/{})", root.join("report.md").display()));
        }
        want.sort();
        assert_eq!(read_rules(&s), want, "{kind:?}");
    }
}

#[test]
fn script_unsets_token_vars_even_if_hc_injects_them() {
    let tmp = tempfile::tempdir().unwrap();
    let (hc, _) = make_hc_with(tmp.path(), true, 0, 0, true);
    let s = spec(tmp.path(), StageKind::Finder, Trust::Untrusted);
    run_stage(&hc, &s).unwrap();
    let env = std::fs::read_to_string(tmp.path().join("claude.env")).unwrap();
    for name in ["GH_TOKEN", "GITHUB_TOKEN", "HATBOT_DB", "HATBOT_CONFIG"] {
        assert!(
            !env.lines().any(|l| l.starts_with(&format!("{name}="))),
            "{name} leaked"
        );
    }
    assert!(!env.contains("tok1") && !env.contains("tok2"));
    assert!(env.lines().any(|l| l.starts_with("PATH=")));
}

#[test]
fn terminal_is_the_name_passed_to_hc_not_its_stdout() {
    let tmp = tempfile::tempdir().unwrap();
    let (hc, log) = make_hc(tmp.path(), true, 0);
    let s = spec(tmp.path(), StageKind::Finder, Trust::Untrusted);
    let res = run_stage(&hc, &s).unwrap();
    let argv = lines(PathBuf::from(format!("{}.argv", log.display())));
    let i = argv
        .iter()
        .position(|a| a == "--name")
        .expect("--name passed");
    assert!(
        i < argv.iter().position(|a| a == "--").unwrap(),
        "--name is an hc option"
    );
    let name = &argv[i + 1];
    assert_eq!(name, "hatbot-run1-finder");
    assert_eq!(&res.terminal, name);
    assert!(!res.terminal.contains("STDOUT-NOISE"));
}

#[test]
fn long_run_ids_give_a_valid_unique_short_name() {
    let tmp = tempfile::tempdir().unwrap();
    let (hc, log) = make_hc(tmp.path(), true, 0);
    let rd = RunDir::create(tmp.path(), "20261214T120000Z-AB12CD34").unwrap();
    std::fs::create_dir_all(rd.worktree()).unwrap();
    let mut s = spec(tmp.path(), StageKind::Reviewer, Trust::Untrusted);
    s.cwd = rd.worktree();
    s.output = rd.review();
    s.prompt_file = rd.root.join("reviewer.prompt.md");
    std::fs::write(&s.prompt_file, "x").unwrap();
    let res = run_stage(&hc, &s).unwrap();
    let _ = log;
    assert!(res.terminal.len() <= 32, "{}", res.terminal);
    assert!(
        res.terminal.ends_with("ab12cd34-reviewer"),
        "{}",
        res.terminal
    );
    assert!(
        res.terminal
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    );
}
