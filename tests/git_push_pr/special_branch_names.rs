//! End-to-end coverage of a force push of a `pr/` branch whose name ngit
//! changes when it derives a branch name from the PR.
//!
//! ## What this test covers
//!
//! On push, ngit finds the existing PR by comparing the pushed branch with a
//! name derived from the PR's `branch-name` tag. That name replaces `_`, `.`
//! and other characters with `-`, and the tag is cut to 60 characters. Before
//! the fix, a force push of such a branch found no PR and opened a second
//! KIND_PULL_REQUEST instead of a KIND_PULL_REQUEST_UPDATE.
//!
//! Three cases share one harness. Each branch is checked out:
//!
//! - **underscore** — `pr/fix_typo`.
//! - **dot** — `pr/v1.2-fix`.
//! - **long** — `pr/` followed by 70 characters.
//!
//! ## Arrangement
//!
//! 1. Harness: one vanilla relay (`"default"`) + one GRASP server (`"repo"`).
//! 2. Maintainer publishes the repo; a fresh contributor clones it.
//! 3. For each case: check out the branch from `main`, commit, push; amend,
//!    force push.
//! 4. [`capture_snapshot`] reads the PR and PR Update events from the GRASP
//!    server. Each `#[rstest]` case asserts on one slice of the snapshot.

use std::sync::Arc;

use anyhow::{Context, Result};
use nostr_sdk::prelude::*;
use rstest::*;
use test_harness::{
    CloneLogin, Harness, KIND_PULL_REQUEST, KIND_PULL_REQUEST_UPDATE, PublishRepoOpts, Repo,
    tag_value,
};
use tokio::sync::OnceCell;

/// Identifier for the test repo — distinct from the other git_push_pr
/// scenarios to avoid cross-test relay pollution on the shared vanilla relay.
const IDENTIFIER: &str = "git-push-pr-special-branch-names";

/// A branch name of 70 characters, longer than the 60-character tag.
fn long_branch_name() -> String {
    "long-name-".repeat(7)
}

/// Tips of one case: the first push and the force push after the amend.
struct CaseTips {
    first_tip: String,
    amended_tip: String,
}

/// Everything observable after the three cases, shared read-only across the
/// `#[rstest]` cases via [`SNAPSHOT`].
struct Snapshot {
    /// All KIND_PULL_REQUEST events by the contributor on the GRASP server.
    prs: Vec<Event>,
    /// All KIND_PULL_REQUEST_UPDATE events by the contributor on the GRASP
    /// server.
    updates: Vec<Event>,
    underscore: CaseTips,
    dot: CaseTips,
    long: CaseTips,
}

/// The events whose `c` tag is `tip`.
fn events_with_tip<'a>(events: &'a [Event], tip: &str) -> Vec<&'a Event> {
    events
        .iter()
        .filter(|event| tag_value(event, "c").as_deref() == Some(tip))
        .collect()
}

static SNAPSHOT: OnceCell<Arc<Snapshot>> = OnceCell::const_new();

/// rstest fixture: run [`capture_snapshot`] exactly once per test binary via
/// [`SNAPSHOT`] and hand each case a cheap `Arc` clone.
#[fixture]
async fn snapshot() -> Arc<Snapshot> {
    SNAPSHOT
        .get_or_init(|| async {
            Arc::new(
                capture_snapshot()
                    .await
                    .expect("git_push_pr::special_branch_names fixture: capture_snapshot failed"),
            )
        })
        .await
        .clone()
}

// ---------------------------------------------------------------------------
// Arrange + act + capture
// ---------------------------------------------------------------------------

/// Write `change.md` with `content` and stage it.
async fn write_and_stage(repo: &Repo, content: &str) -> Result<()> {
    std::fs::write(repo.dir().join("change.md"), content).context("failed to write change.md")?;
    repo.git_ok(["add", "change.md"], "git add change.md").await
}

/// Check out `pr/<name>` from `main`, commit and push; then amend the commit
/// and force push.
async fn push_then_amend_and_force_push(repo: &Repo, name: &str) -> Result<CaseTips> {
    let branch = format!("pr/{name}");
    repo.git_ok(
        ["checkout", "-b", &branch, "main"],
        &format!("git checkout -b {branch} main"),
    )
    .await?;

    write_and_stage(repo, &format!("first version on {branch}\n")).await?;
    repo.git_ok(
        [
            "commit",
            "-m",
            &format!("change on {branch}"),
            "--no-gpg-sign",
        ],
        &format!("git commit on {branch}"),
    )
    .await?;
    let first_tip = repo.rev_parse("HEAD").await?;
    repo.nostr_push(["origin", &branch])
        .await
        .with_context(|| format!("first nostr_push origin {branch} failed"))?;

    write_and_stage(repo, &format!("amended version on {branch}\n")).await?;
    repo.git_ok(
        ["commit", "--amend", "--no-edit", "--no-gpg-sign"],
        &format!("git commit --amend on {branch}"),
    )
    .await?;
    let amended_tip = repo.rev_parse("HEAD").await?;
    repo.nostr_push(["-f", "origin", &branch])
        .await
        .with_context(|| format!("nostr_push -f origin {branch} failed"))?;

    Ok(CaseTips {
        first_tip,
        amended_tip,
    })
}

async fn capture_snapshot() -> Result<Snapshot> {
    // --- 1. Harness: one default relay + one GRASP server --------------------
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .with_relay("default")
    .with_grasp_server("repo")
    .build()
    .await?;

    // --- 2. Maintainer publishes; contributor clones -------------------------
    let (_publisher, published) = harness
        .publish_repo(PublishRepoOpts {
            display_name: Some("special-branch-names maintainer".into()),
            identifier: Some(IDENTIFIER.into()),
            ..Default::default()
        })
        .await?;

    let contributor = harness
        .clone_published_repo(
            &published,
            CloneLogin::AsContributor {
                display_name: "special-branch-names contributor".into(),
            },
        )
        .await?;

    let contributor_nsec = contributor
        .config("nostr.nsec")
        .await?
        .context("nostr.nsec missing after AsContributor login")?;
    let contributor_pubkey = Keys::parse(&contributor_nsec)
        .context("contributor nostr.nsec is not a valid key")?
        .public_key();

    // --- 3. The three cases --------------------------------------------------
    let underscore = push_then_amend_and_force_push(&contributor, "fix_typo").await?;
    let dot = push_then_amend_and_force_push(&contributor, "v1.2-fix").await?;
    let long = push_then_amend_and_force_push(&contributor, &long_branch_name()).await?;

    // --- 4. Capture events from the GRASP server -----------------------------
    let prs = harness
        .grasp("repo")
        .events(
            Filter::new()
                .author(contributor_pubkey)
                .kind(KIND_PULL_REQUEST),
        )
        .await?;
    let updates = harness
        .grasp("repo")
        .events(
            Filter::new()
                .author(contributor_pubkey)
                .kind(KIND_PULL_REQUEST_UPDATE),
        )
        .await?;

    Ok(Snapshot {
        prs,
        updates,
        underscore,
        dot,
        long,
    })
}

// ---------------------------------------------------------------------------
// Assertions — one #[rstest] per property
// ---------------------------------------------------------------------------

/// The force push of a case published one PR Update for its first PR, and no
/// second PR.
fn assert_force_push_updated_first_pr(s: &Snapshot, tips: &CaseTips) {
    let prs = events_with_tip(&s.prs, &tips.first_tip);
    assert_eq!(prs.len(), 1, "expected one PR for the first push");
    assert!(
        events_with_tip(&s.prs, &tips.amended_tip).is_empty(),
        "the force push opened a second PR instead of a PR Update",
    );
    let updates = events_with_tip(&s.updates, &tips.amended_tip);
    assert_eq!(
        updates.len(),
        1,
        "expected one PR Update for the amended tip"
    );
    assert_eq!(
        tag_value(updates[0], "E").as_deref(),
        Some(prs[0].id.to_hex().as_str()),
        "the PR Update should reference the first PR in its `E` tag",
    );
}

/// Assertion 1: `pr/fix_typo`.
#[rstest]
#[tokio::test]
async fn underscore_force_push_updates_existing_pr(#[future] snapshot: Arc<Snapshot>) {
    let s = snapshot.await;
    assert_force_push_updated_first_pr(&s, &s.underscore);
}

/// Assertion 2: `pr/v1.2-fix`.
#[rstest]
#[tokio::test]
async fn dot_force_push_updates_existing_pr(#[future] snapshot: Arc<Snapshot>) {
    let s = snapshot.await;
    assert_force_push_updated_first_pr(&s, &s.dot);
}

/// Assertion 3: a branch name longer than the 60-character tag.
#[rstest]
#[tokio::test]
async fn long_name_force_push_updates_existing_pr(#[future] snapshot: Arc<Snapshot>) {
    let s = snapshot.await;
    assert_force_push_updated_first_pr(&s, &s.long);
}

/// Assertion 4: the three cases produced exactly three PRs and three PR
/// Updates.
#[rstest]
#[tokio::test]
async fn three_prs_three_updates(#[future] snapshot: Arc<Snapshot>) {
    let s = snapshot.await;
    assert_eq!(s.prs.len(), 3, "expected three KIND_PULL_REQUEST events");
    assert_eq!(
        s.updates.len(),
        3,
        "expected three KIND_PULL_REQUEST_UPDATE events"
    );
}
