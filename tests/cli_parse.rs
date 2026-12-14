use hatbot::cli::{Commands, Trust, parse_from};

#[test]
fn review_requires_trust() {
    assert!(hatbot::cli::try_parse_from(["hatbot", "review", "acme/app#7"]).is_err());
}

#[test]
fn review_parses_one_target_and_flags() {
    let c = parse_from([
        "hatbot",
        "review",
        "ghes:acme/app#7",
        "--trust",
        "trusted",
        "--dry-run",
    ]);
    let Commands::Review(a) = c;
    assert_eq!(a.target, "ghes:acme/app#7");
    assert_eq!(a.trust, Trust::Trusted);
    assert!(a.dry_run);
    assert!(!a.force);
}
