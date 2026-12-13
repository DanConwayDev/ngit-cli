//! End-to-end coverage of `git push` for a `pr/` branch that is not the
//! checked-out branch.
//!
//! ## What this test covers
//!
//! A new PR takes its `branch-name` tag from the pushed ref, not from `HEAD`.
//! A later `git push -f` of the same `pr/` branch finds the PR by that name
//! and publishes a KIND_PULL_REQUEST_UPDATE instead of a second
//! KIND_PULL_REQUEST.
//!
//! Two cases share one harness:
//!
//! - **detached** — `HEAD` is detached, as it always is in a `jj` (Jujutsu)
//!   repository. Before the fix the PR was tagged `["branch-name", "HEAD"]`.
//! - **other** — a different branch (`work`) is checked out. Before the fix the
//!   PR was tagged with the name of that branch.
//!
//! In both cases the force push then found no PR and opened a second one.
//!
//! ## Arrangement
//!
//! 1. Harness: one vanilla relay (`"default"`) + one GRASP server (`"repo"`).
//! 2. Maintainer publishes the repo; a fresh contributor clones it.
//! 3. Detached case: detach `HEAD`, commit, point `pr/detached` at `HEAD`,
//!    push; amend, move `pr/detached`, force push.
//! 4. Other case: check out `work`, commit, point `pr/other` at `HEAD`, push;
//!    amend, move `pr/other`, force push. `work` stays checked out.
//! 5. [`capture_snapshot`] reads the PR and PR Update events from the GRASP
//!    server. Each `#[rstest]` case asserts on one slice of the snapshot.

use std::sync::Arc;

use anyhow::{Context, Result};
use nostr_sdk::prelude::*;
use rstest::*;
use test_harness::{
    CloneLogin, Harness, KIND_PULL_REQUEST, KIND_PULL_REQUEST_UPDATE, PublishRepoOpts, Repo,
    event_branch_name_tag, tag_value,
};
use tokio::sync::OnceCell;

/// Identifier for the test repo — distinct from the other git_push_pr
/// scenarios to avoid cross-test relay pollution on the shared vanilla relay.
const IDENTIFIER: &str = "git-push-pr-not-checked-out";

/// Tips of one case: the first push and the force push after the amend.
struct CaseTips {
    first_tip: String,
    amended_tip: String,
}

/// Everything observable after both cases, shared read-only across the
/// `#[rstest]` cases via [`SNAPSHOT`].
struct Snapshot {
    /// All KIND_PULL_REQUEST events by the contributor on the GRASP server.
    prs: Vec<Event>,
    /// All KIND_PULL_REQUEST_UPDATE events by the contributor on the GRASP
    /// server.
    updates: Vec<Event>,
    detached: CaseTips,
    other: CaseTips,
}

impl Snapshot {
    /// The PR whose `c` tag is `tip`, if exactly one exists.
    fn pr_with_tip(&self, tip: &str) -> Result<&Event> {
        let matches: Vec<&Event> = self
            .prs
            .iter()
            .filter(|event| tag_value(event, "c").as_deref() == Some(tip))
            .collect();
        match matches.as_slice() {
            [event] => Ok(event),
            _ => anyhow::bail!(
                "expected exactly one KIND_PULL_REQUEST with c={tip}; found {}",
                matches.len()
            ),
        }
    }

    /// The PR Updates whose `c` tag is `tip`.
    fn updates_with_tip(&self, tip: &str) -> Vec<&Event> {
        self.updates
            .iter()
            .filter(|event| tag_value(event, "c").as_deref() == Some(tip))
            .collect()
    }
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
                    .expect("git_push_pr::not_checked_out fixture: capture_snapshot failed"),
            )
        })
        .await
        .clone()
}

// ---------------------------------------------------------------------------
// Arrange + act + capture
// ---------------------------------------------------------------------------

/// Write `file`, stage it and commit. With `amend`, replace the last commit.
async fn commit_file(repo: &Repo, file: &str, content: &str, amend: bool) -> Result<()> {
    std::fs::write(repo.dir().join(file), content)
        .with_context(|| format!("failed to write {file}"))?;
    repo.git_ok(["add", file], &format!("git add {file}"))
        .await?;
    if amend {
        repo.git_ok(
            ["commit", "--amend", "--no-edit", "--no-gpg-sign"],
            &format!("git commit --amend ({file})"),
        )
        .await
    } else {
        repo.git_ok(
            ["commit", "-m", &format!("add {file}"), "--no-gpg-sign"],
            &format!("git commit {file}"),
        )
        .await
    }
}

/// Point `pr/<name>` at `HEAD` without checking it out.
async fn point_branch_at_head(repo: &Repo, name: &str) -> Result<()> {
    repo.git_ok(
        ["branch", "-f", &format!("pr/{name}"), "HEAD"],
        &format!("git branch -f pr/{name} HEAD"),
    )
    .await
}

/// Push `pr/<name>`, amend the commit, move the branch and force push.
/// Whatever `HEAD` is before the call stays checked out.
async fn push_then_amend_and_force_push(repo: &Repo, name: &str) -> Result<CaseTips> {
    let file = format!("{name}.md");

    commit_file(repo, &file, "first version\n", false).await?;
    point_branch_at_head(repo, name).await?;
    let first_tip = repo.rev_parse("HEAD").await?;
    repo.nostr_push(["origin", &format!("pr/{name}")])
        .await
        .with_context(|| format!("first nostr_push origin pr/{name} failed"))?;

    commit_file(repo, &file, "amended version\n", true).await?;
    point_branch_at_head(repo, name).await?;
    let amended_tip = repo.rev_parse("HEAD").await?;
    repo.nostr_push(["-f", "origin", &format!("pr/{name}")])
        .await
        .with_context(|| format!("nostr_push -f origin pr/{name} failed"))?;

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
            display_name: Some("not-checked-out maintainer".into()),
            identifier: Some(IDENTIFIER.into()),
            ..Default::default()
        })
        .await?;

    let contributor = harness
        .clone_published_repo(
            &published,
            CloneLogin::AsContributor {
                display_name: "not-checked-out contributor".into(),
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

    // --- 3. Detached case ----------------------------------------------------
    contributor
        .git_ok(
            ["checkout", "--detach", "main"],
            "git checkout --detach main",
        )
        .await?;
    let detached = push_then_amend_and_force_push(&contributor, "detached").await?;

    // --- 4. Other case: `work` stays checked out -----------------------------
    contributor
        .git_ok(
            ["checkout", "-b", "work", "main"],
            "git checkout -b work main",
        )
        .await?;
    let other = push_then_amend_and_force_push(&contributor, "other").await?;

    // --- 5. Capture events from the GRASP server -----------------------------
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
        detached,
        other,
    })
}

// ---------------------------------------------------------------------------
// Assertions — one #[rstest] per property
// ---------------------------------------------------------------------------

/// Assertion 1: the PR pushed from a detached `HEAD` is named after the pushed
/// ref, not `HEAD`.
#[rstest]
#[tokio::test]
async fn detached_pr_named_after_pushed_branch(#[future] snapshot: Arc<Snapshot>) -> Result<()> {
    let s = snapshot.await;
    let pr = s.pr_with_tip(&s.detached.first_tip)?;
    assert_eq!(
        event_branch_name_tag(pr).as_deref(),
        Some("detached"),
        "PR pushed from a detached HEAD should have branch-name \"detached\"",
    );
    Ok(())
}

/// Assertion 2: the force push from a detached `HEAD` publishes one PR Update
/// for the existing PR, and no second PR.
#[rstest]
#[tokio::test]
async fn detached_force_push_updates_existing_pr(#[future] snapshot: Arc<Snapshot>) -> Result<()> {
    let s = snapshot.await;
    let pr = s.pr_with_tip(&s.detached.first_tip)?;
    assert!(
        s.pr_with_tip(&s.detached.amended_tip).is_err(),
        "force push from a detached HEAD opened a second PR instead of a PR Update",
    );
    let updates = s.updates_with_tip(&s.detached.amended_tip);
    assert_eq!(
        updates.len(),
        1,
        "expected one PR Update for the amended detached tip"
    );
    assert_eq!(
        tag_value(updates[0], "E").as_deref(),
        Some(pr.id.to_hex().as_str()),
        "PR Update should reference the original PR in its `E` tag",
    );
    Ok(())
}

/// Assertion 3: the PR pushed while another branch is checked out is named
/// after the pushed ref, not the checked-out branch.
#[rstest]
#[tokio::test]
async fn other_branch_pr_named_after_pushed_branch(
    #[future] snapshot: Arc<Snapshot>,
) -> Result<()> {
    let s = snapshot.await;
    let pr = s.pr_with_tip(&s.other.first_tip)?;
    assert_eq!(
        event_branch_name_tag(pr).as_deref(),
        Some("other"),
        "PR pushed while `work` is checked out should have branch-name \"other\"",
    );
    Ok(())
}

/// Assertion 4: the force push while another branch is checked out publishes
/// one PR Update for the existing PR, and no second PR.
#[rstest]
#[tokio::test]
async fn other_branch_force_push_updates_existing_pr(
    #[future] snapshot: Arc<Snapshot>,
) -> Result<()> {
    let s = snapshot.await;
    let pr = s.pr_with_tip(&s.other.first_tip)?;
    assert!(
        s.pr_with_tip(&s.other.amended_tip).is_err(),
        "force push while `work` is checked out opened a second PR instead of a PR Update",
    );
    let updates = s.updates_with_tip(&s.other.amended_tip);
    assert_eq!(
        updates.len(),
        1,
        "expected one PR Update for the amended `other` tip"
    );
    assert_eq!(
        tag_value(updates[0], "E").as_deref(),
        Some(pr.id.to_hex().as_str()),
        "PR Update should reference the original PR in its `E` tag",
    );
    Ok(())
}

/// Assertion 5: the two cases produced exactly two PRs and two PR Updates.
#[rstest]
#[tokio::test]
async fn two_prs_two_updates(#[future] snapshot: Arc<Snapshot>) -> Result<()> {
    let s = snapshot.await;
    assert_eq!(s.prs.len(), 2, "expected two KIND_PULL_REQUEST events");
    assert_eq!(
        s.updates.len(),
        2,
        "expected two KIND_PULL_REQUEST_UPDATE events"
    );
    Ok(())
}
