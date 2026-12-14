//! Parsing and validation of the stage 2 review output (`review.json`).

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::github::graphql::ThreadInfo;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Event {
    #[serde(rename = "COMMENT")]
    Comment,
    #[serde(rename = "REQUEST_CHANGES")]
    RequestChanges,
    #[serde(rename = "APPROVE")]
    Approve,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Side {
    #[serde(rename = "LEFT")]
    Left,
    #[serde(rename = "RIGHT")]
    Right,
}

fn default_side() -> Side {
    Side::Right
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineComment {
    pub path: String,
    pub line: u32,
    #[serde(default = "default_side")]
    pub side: Side,
    pub body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DropReason {
    #[serde(rename = "resolved")]
    Resolved,
    #[serde(rename = "already discussed")]
    AlreadyDiscussed,
    #[serde(rename = "not in diff")]
    NotInDiff,
    #[serde(rename = "low confidence")]
    LowConfidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dropped {
    pub finding: String,
    pub reason: DropReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewOutput {
    pub event: Event,
    pub summary: String,
    #[serde(default)]
    pub comments: Vec<InlineComment>,
    #[serde(default)]
    pub dropped: Vec<Dropped>,
}

#[derive(Debug, thiserror::Error)]
pub enum ReviewError {
    #[error("review output is invalid: {detail}")]
    Parse {
        detail: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("event APPROVE is not allowed for this host")]
    ApproveNotAllowed,
    #[error("review summary is empty; every review needs a non-empty summary")]
    EmptySummary,
    #[error(
        "event REQUEST_CHANGES needs at least one comment or a non-empty summary naming the blocking issue"
    )]
    RequestChangesEmpty,
}

impl ReviewOutput {
    /// Parse `review.json`. Missing `event`, `summary`, or a comment's
    /// `path`, `line`, or `body` is an error.
    pub fn parse(json: &str) -> Result<Self, ReviewError> {
        serde_json::from_str(json).map_err(|e| {
            // serde can echo offending values, so only name a missing field
            // or the position; the full error stays in the source chain.
            let msg = e.to_string();
            let detail = match msg
                .strip_prefix("missing field `")
                .and_then(|r| r.split_once('`'))
            {
                Some((field, _)) => format!("missing field `{field}`"),
                None => format!(
                    "malformed JSON or wrong field type or value (line {}, column {})",
                    e.line(),
                    e.column()
                ),
            };
            ReviewError::Parse { detail, source: e }
        })
    }
}

/// Which `(path, side, line)` positions a diff covers.
#[derive(Debug, Clone, Default)]
pub struct DiffIndex {
    lines: HashSet<(String, Side, u32)>,
    paths: HashSet<String>,
}

impl DiffIndex {
    pub fn from_patch(diff: &str) -> DiffIndex {
        let mut idx = DiffIndex::default();
        let mut path: Option<String> = None;
        let (mut left, mut right) = (0u32, 0u32);
        let (mut left_left, mut right_left) = (0u32, 0u32);
        for raw in diff.split('\n') {
            let line = raw.trim_end_matches('\r');
            if left_left > 0 || right_left > 0 {
                let p = path.clone();
                match line.as_bytes().first() {
                    Some(b'+') => {
                        idx.add(&p, Side::Right, right);
                        right += 1;
                        right_left = right_left.saturating_sub(1);
                    }
                    Some(b'-') => {
                        idx.add(&p, Side::Left, left);
                        left += 1;
                        left_left = left_left.saturating_sub(1);
                    }
                    Some(b'\\') => {}
                    _ => {
                        idx.add(&p, Side::Left, left);
                        idx.add(&p, Side::Right, right);
                        left += 1;
                        right += 1;
                        left_left = left_left.saturating_sub(1);
                        right_left = right_left.saturating_sub(1);
                    }
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("diff --git ") {
                path = rest.rsplit_once(" b/").map(|(_, p)| p.to_string());
                if let Some(p) = &path {
                    idx.paths.insert(p.clone());
                }
            } else if let Some(p) = line.strip_prefix("+++ ") {
                if p != "/dev/null" {
                    let p = p.strip_prefix("b/").unwrap_or(p).to_string();
                    idx.paths.insert(p.clone());
                    path = Some(p);
                }
            } else if let Some(p) = line.strip_prefix("--- ") {
                // Deleted files have `+++ /dev/null`; keep the old path then.
                if p != "/dev/null" && path.is_none() {
                    let p = p.strip_prefix("a/").unwrap_or(p).to_string();
                    idx.paths.insert(p.clone());
                    path = Some(p);
                }
            } else if line.starts_with("@@") {
                if let Some((a, b, c, d)) = parse_hunk(line) {
                    left = a;
                    left_left = b;
                    right = c;
                    right_left = d;
                }
            } else if line.starts_with("Binary files ") {
                // Path already recorded from the `diff --git` header.
            }
        }
        idx
    }

    fn add(&mut self, path: &Option<String>, side: Side, line: u32) {
        if let Some(p) = path {
            self.lines.insert((p.clone(), side, line));
        }
    }

    pub fn contains(&self, path: &str, side: Side, line: u32) -> bool {
        self.lines.contains(&(path.to_string(), side, line))
    }

    pub fn has_path(&self, path: &str) -> bool {
        self.paths.contains(path)
    }
}

/// Parse `@@ -a,b +c,d @@` into `(a, b, c, d)`; a missing count means 1.
fn parse_hunk(line: &str) -> Option<(u32, u32, u32, u32)> {
    let rest = line.strip_prefix("@@ -")?;
    let (old, rest) = rest.split_once(" +")?;
    let new = rest.split_once(" @@").map(|(n, _)| n).unwrap_or(rest);
    let pair = |s: &str| -> Option<(u32, u32)> {
        match s.split_once(',') {
            Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
            None => Some((s.parse().ok()?, 1)),
        }
    };
    let (a, b) = pair(old)?;
    let (c, d) = pair(new.trim())?;
    Some((a, b, c, d))
}

pub struct ValidationContext<'a> {
    pub diff_lines: DiffIndex,
    pub threads: &'a [ThreadInfo],
    pub allow_approve: bool,
    pub posted_hashes: &'a dyn Fn(&InlineComment) -> bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Validated {
    pub payload_comments: Vec<InlineComment>,
    pub extra_notes: Vec<String>,
    pub dropped: Vec<Dropped>,
}

impl Event {
    /// The string GitHub expects in the `event` field.
    pub fn as_wire(self) -> &'static str {
        match self {
            Event::Comment => "COMMENT",
            Event::RequestChanges => "REQUEST_CHANGES",
            Event::Approve => "APPROVE",
        }
    }
}

impl Side {
    pub fn as_wire(self) -> &'static str {
        match self {
            Side::Left => "LEFT",
            Side::Right => "RIGHT",
        }
    }
}

/// Builds the wire payload. The body is the summary, then an "Other notes"
/// section when there are extra notes. Dropped items never appear in it.
pub fn build_payload(
    validated: &Validated,
    event: Event,
    head_sha: &str,
    summary: &str,
) -> crate::github::api::ReviewPayload {
    use crate::github::api::{ReviewCommentWire, ReviewPayload};
    let mut body = summary.to_string();
    if !validated.extra_notes.is_empty() {
        body.push_str("\n\n## Other notes\n");
        for n in &validated.extra_notes {
            body.push_str("- ");
            body.push_str(n);
            body.push('\n');
        }
        body.truncate(body.trim_end().len());
    }
    ReviewPayload {
        commit_id: head_sha.to_string(),
        event: event.as_wire().to_string(),
        body,
        comments: validated
            .payload_comments
            .iter()
            .map(|c| ReviewCommentWire {
                path: c.path.clone(),
                line: c.line,
                side: c.side.as_wire().to_string(),
                body: c.body.clone(),
            })
            .collect(),
    }
}

pub fn validate(out: &ReviewOutput, ctx: &ValidationContext) -> Result<Validated, ReviewError> {
    if out.summary.trim().is_empty() {
        return Err(ReviewError::EmptySummary);
    }
    if out.event == Event::Approve && !ctx.allow_approve {
        return Err(ReviewError::ApproveNotAllowed);
    }

    // Threads indexed by path. A thread with no line (outdated) matches any
    // comment on its path: conservative, it prevents re-raising.
    let mut by_path: HashMap<&str, Vec<&ThreadInfo>> = HashMap::new();
    for t in ctx.threads {
        by_path.entry(t.path.as_str()).or_default().push(t);
    }

    let mut v = Validated {
        payload_comments: Vec::new(),
        extra_notes: Vec::new(),
        dropped: out.dropped.clone(),
    };
    for c in &out.comments {
        let finding = format!("{}:{}: {}", c.path, c.line, c.body);
        let matched = by_path
            .get(c.path.as_str())
            .into_iter()
            .flatten()
            .filter(|t| t.line.is_none_or(|l| l == c.line))
            .fold(None, |acc: Option<bool>, t| {
                Some(acc.unwrap_or(true) && t.is_resolved)
            });
        if let Some(all_resolved) = matched {
            let reason = if all_resolved {
                DropReason::Resolved
            } else {
                DropReason::AlreadyDiscussed
            };
            v.dropped.push(Dropped { finding, reason });
        } else if (ctx.posted_hashes)(c) {
            v.dropped.push(Dropped {
                finding,
                reason: DropReason::AlreadyDiscussed,
            });
        } else if !ctx.diff_lines.contains(&c.path, c.side, c.line) {
            v.extra_notes.push(finding);
        } else {
            v.payload_comments.push(c.clone());
        }
    }
    if out.event == Event::RequestChanges
        && v.payload_comments.is_empty()
        && out.summary.trim().is_empty()
    {
        return Err(ReviewError::RequestChangesEmpty);
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "diff --git a/src/x.rs b/src/x.rs\n--- a/src/x.rs\n+++ b/src/x.rs\n@@ -1,3 +40,4 @@\n ctx\n-old\n+new1\n+new2\n ctx2\n";

    fn c(path: &str, line: u32) -> InlineComment {
        InlineComment {
            path: path.into(),
            line,
            side: Side::Right,
            body: "b".into(),
        }
    }
    fn out(event: Event, summary: &str, comments: Vec<InlineComment>) -> ReviewOutput {
        ReviewOutput {
            event,
            summary: summary.into(),
            comments,
            dropped: vec![],
        }
    }
    fn thread(path: &str, line: Option<u32>, resolved: bool) -> ThreadInfo {
        ThreadInfo {
            path: path.into(),
            line,
            is_resolved: resolved,
            is_outdated: line.is_none(),
            comments: vec![],
        }
    }
    fn run(
        o: &ReviewOutput,
        diff: &str,
        threads: &[ThreadInfo],
        approve: bool,
    ) -> Result<Validated, ReviewError> {
        let no = |_: &InlineComment| false;
        validate(
            o,
            &ValidationContext {
                diff_lines: DiffIndex::from_patch(diff),
                threads,
                allow_approve: approve,
                posted_hashes: &no,
            },
        )
    }

    #[test]
    fn missing_summary_fails() {
        assert!(ReviewOutput::parse(r#"{"event":"COMMENT"}"#).is_err());
        assert!(ReviewOutput::parse(r#"{"summary":"s"}"#).is_err());
        assert!(
            ReviewOutput::parse(
                r#"{"event":"COMMENT","summary":"s","comments":[{"path":"a","body":"b"}]}"#
            )
            .is_err()
        );
        let ok = ReviewOutput::parse(
            r#"{"event":"COMMENT","summary":"s","comments":[{"path":"a","line":1,"body":"b"}]}"#,
        )
        .unwrap();
        assert_eq!(ok.comments[0].side, Side::Right);
    }

    #[test]
    fn approve_rejected_when_host_disallows() {
        let o = out(Event::Approve, "ok", vec![]);
        assert!(matches!(
            run(&o, DIFF, &[], false),
            Err(ReviewError::ApproveNotAllowed)
        ));
        assert!(run(&o, DIFF, &[], true).is_ok());
    }

    #[test]
    fn request_changes_needs_a_comment_or_blocking_summary() {
        let o = out(Event::RequestChanges, "  ", vec![]);
        assert!(matches!(
            run(&o, DIFF, &[], true),
            Err(ReviewError::EmptySummary)
        ));
        assert!(
            run(
                &out(Event::RequestChanges, "blocking: x", vec![]),
                DIFF,
                &[],
                true
            )
            .is_ok()
        );
        assert!(
            run(
                &out(
                    Event::RequestChanges,
                    "needs a fix",
                    vec![c("src/x.rs", 41)]
                ),
                DIFF,
                &[],
                true
            )
            .is_ok()
        );
    }

    #[test]
    fn empty_or_blank_summary_is_rejected_for_every_event() {
        for event in [Event::Comment, Event::RequestChanges, Event::Approve] {
            for summary in ["", "  \n\t"] {
                let o = out(event, summary, vec![c("src/x.rs", 41)]);
                assert!(
                    matches!(run(&o, DIFF, &[], true), Err(ReviewError::EmptySummary)),
                    "{event:?} {summary:?}"
                );
            }
        }
    }

    #[test]
    fn comment_outside_diff_moves_to_extra_notes() {
        let o = out(
            Event::Comment,
            "s",
            vec![c("src/x.rs", 41), c("src/x.rs", 999)],
        );
        let v = run(&o, DIFF, &[], false).unwrap();
        assert_eq!(v.payload_comments.len(), 1);
        assert_eq!(v.extra_notes.len(), 1);
        assert!(v.extra_notes[0].contains("999"));
        assert!(v.dropped.is_empty());
    }

    #[test]
    fn comment_on_resolved_thread_is_dropped() {
        let o = out(Event::Comment, "s", vec![c("src/x.rs", 41)]);
        let v = run(&o, DIFF, &[thread("src/x.rs", Some(41), true)], false).unwrap();
        assert!(v.payload_comments.is_empty());
        assert_eq!(v.dropped[0].reason, DropReason::Resolved);
        assert_eq!(
            serde_json::to_string(&v.dropped[0].reason).unwrap(),
            "\"resolved\""
        );
    }

    #[test]
    fn comment_on_open_thread_is_dropped() {
        let o = out(
            Event::Comment,
            "s",
            vec![c("src/x.rs", 41), c("src/x.rs", 42)],
        );
        let v = run(
            &o,
            DIFF,
            &[
                thread("src/x.rs", Some(41), false),
                thread("src/x.rs", Some(41), true),
            ],
            false,
        )
        .unwrap();
        assert_eq!(v.dropped.len(), 1);
        assert_eq!(v.dropped[0].reason, DropReason::AlreadyDiscussed);
        assert_eq!(
            serde_json::to_string(&v.dropped[0].reason).unwrap(),
            "\"already discussed\""
        );
        assert_eq!(v.payload_comments.len(), 1);
    }

    #[test]
    fn outdated_thread_matches_whole_path() {
        let o = out(Event::Comment, "s", vec![c("src/x.rs", 41)]);
        let v = run(&o, DIFF, &[thread("src/x.rs", None, false)], false).unwrap();
        assert_eq!(v.dropped[0].reason, DropReason::AlreadyDiscussed);
    }

    #[test]
    fn comment_matching_posted_hash_is_dropped() {
        let o = out(Event::Comment, "s", vec![c("src/x.rs", 41)]);
        let yes = |_: &InlineComment| true;
        let v = validate(
            &o,
            &ValidationContext {
                diff_lines: DiffIndex::from_patch(DIFF),
                threads: &[],
                allow_approve: false,
                posted_hashes: &yes,
            },
        )
        .unwrap();
        assert!(v.payload_comments.is_empty());
        assert_eq!(v.dropped[0].reason, DropReason::AlreadyDiscussed);
    }

    #[test]
    fn request_changes_with_every_comment_dropped_and_empty_summary_fails() {
        let o = out(Event::RequestChanges, "", vec![c("src/x.rs", 41)]);
        let r = run(&o, DIFF, &[thread("src/x.rs", Some(41), false)], false);
        assert!(matches!(r, Err(ReviewError::EmptySummary)));
        // A non-empty summary still passes after filtering.
        let o = out(
            Event::RequestChanges,
            "blocking: x",
            vec![c("src/x.rs", 41)],
        );
        assert!(run(&o, DIFF, &[thread("src/x.rs", Some(41), false)], false).is_ok());
    }

    #[test]
    fn parse_error_does_not_echo_values() {
        let e = ReviewOutput::parse(r#"{"event":"COMMENT","summary":"s","comments":[{"path":"a","line":"SECRET-VALUE","body":"b"}]}"#).unwrap_err();
        assert!(!e.to_string().contains("SECRET-VALUE"));
        assert!(std::error::Error::source(&e).is_some());
        let e = ReviewOutput::parse(r#"{"event":"SECRET-EVENT","summary":"s"}"#).unwrap_err();
        assert!(!e.to_string().contains("SECRET-EVENT"));
        let e = ReviewOutput::parse(r#"{"event":"COMMENT"}"#).unwrap_err();
        assert!(e.to_string().contains("summary"));
    }

    #[test]
    fn stage_two_dropped_items_are_kept() {
        let mut o = out(Event::Comment, "s", vec![]);
        o.dropped.push(Dropped {
            finding: "f".into(),
            reason: DropReason::LowConfidence,
        });
        assert_eq!(run(&o, DIFF, &[], false).unwrap().dropped.len(), 1);
    }

    #[test]
    fn crlf_patch_maps_lines_correctly() {
        let crlf = DIFF.replace('\n', "\r\n");
        let idx = DiffIndex::from_patch(&crlf);
        assert!(idx.contains("src/x.rs", Side::Right, 42));
        assert!(idx.contains("src/x.rs", Side::Right, 40)); // context
        assert!(idx.contains("src/x.rs", Side::Left, 2)); // removed
        assert!(!idx.contains("src/x.rs", Side::Right, 44));
        assert!(!idx.contains("src/x.rs", Side::Left, 3 + 1));
    }

    #[test]
    fn binary_patch_does_not_panic() {
        let d = "diff --git a/img.png b/img.png\nindex 1..2 100644\nBinary files a/img.png and b/img.png differ\n";
        let idx = DiffIndex::from_patch(d);
        assert!(idx.has_path("img.png"));
        assert!(!idx.contains("img.png", Side::Right, 1));
    }

    #[test]
    fn empty_diff_yields_no_inline_comments_without_error() {
        let o = out(Event::Comment, "s", vec![c("src/x.rs", 1)]);
        let v = run(&o, "", &[], false).unwrap();
        assert!(v.payload_comments.is_empty());
        assert_eq!(v.extra_notes.len(), 1);
    }
}
