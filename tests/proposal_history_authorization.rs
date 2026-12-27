//! Who may supply commits for another author's proposal.
//!
//! A proposal's history is read from its author and the repository's
//! confirmed maintainers. A lead listing someone as a maintainer is only an
//! invitation: until the invitee publishes their own announcement, a PR
//! update they sign must not move the proposal's tip.

use anyhow::{Context, Result};
use nostr_sdk::prelude::*;
use test_harness::{Harness, KIND_PULL_REQUEST_UPDATE, PublishPrOpts, PublishRepoOpts, RoleEntry};

#[tokio::test]
async fn invited_maintainer_cannot_move_another_authors_pr_tip() -> Result<()> {
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .with_relay("default")
    .with_grasp_server("repo")
    .build()
    .await?;
    let default_relay_url = harness.relay("default").url().to_string();
    let identifier = "invited-revision";

    let (lead_repo, published) = harness
        .publish_repo(PublishRepoOpts {
            display_name: Some(identifier.to_string()),
            identifier: Some(identifier.to_string()),
            extra_repo_relays: vec![default_relay_url.clone()],
            assert_self_as_lead: true,
            ..Default::default()
        })
        .await?;
    let lead = published.maintainer_keys.public_key();

    // The lead invites a co-maintainer, who never publishes an announcement
    // of their own.
    let base = harness
        .grasp("repo")
        .events(
            Filter::new()
                .kind(Kind::GitRepoAnnouncement)
                .author(lead)
                .identifier(identifier),
        )
        .await?
        .into_iter()
        .max_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| b.id.cmp(&a.id))
        })
        .context("no lead announcement on the grasp relay")?;
    let invitee = Keys::generate();
    harness
        .republish_announcement_with_roles(
            &published.maintainer_keys,
            &base,
            vec![
                RoleEntry::lead(lead),
                RoleEntry::co_maintainer(invitee.public_key()),
            ],
            Some(vec![lead, invitee.public_key()]),
            vec![default_relay_url.clone(), harness.grasp("repo").relay_url()],
        )
        .await?;

    let pr = harness
        .publish_pr(
            &published,
            PublishPrOpts {
                branch: None,
                commits: vec![],
                title: "a proposal the invitee tries to revise".to_string(),
                description: "proposal history authorization".to_string(),
                in_reply_to: vec![],
            },
        )
        .await?;

    // The invitee claims an existing commit as the PR's new tip. Reusing the
    // root's repository and clone tags keeps the update otherwise valid.
    let mut tags: Vec<Tag> = pr
        .root_event
        .tags
        .iter()
        .filter(|tag| {
            matches!(
                tag.as_slice().first().map(String::as_str),
                Some("a" | "clone")
            )
        })
        .cloned()
        .collect();
    tags.push(Tag::parse(["E", &pr.event_id.to_hex()])?);
    tags.push(Tag::parse(["P", &pr.author_pubkey.to_hex()])?);
    tags.push(Tag::parse(["c", &published.initial_oid])?);
    let update = EventBuilder::new(KIND_PULL_REQUEST_UPDATE, "")
        .tags(tags)
        .custom_created_at(pr.root_event.created_at + 60)
        .finalize(&invitee)?;
    harness
        .publish_ci_events(&default_relay_url, std::slice::from_ref(&update))
        .await?;

    let checkout = lead_repo
        .ngit(["pr", "checkout", &pr.event_id.to_hex()])
        .output()
        .await
        .context("failed to spawn ngit pr checkout")?;
    anyhow::ensure!(
        checkout.status.success(),
        "ngit pr checkout exited {:?}\nstdout: {}\nstderr: {}",
        checkout.status,
        String::from_utf8_lossy(&checkout.stdout),
        String::from_utf8_lossy(&checkout.stderr),
    );
    let head = lead_repo
        .git(["rev-parse", "HEAD"])
        .output()
        .await
        .context("failed to spawn git rev-parse")?;
    assert_eq!(
        String::from_utf8_lossy(&head.stdout).trim(),
        pr.tip,
        "an invited maintainer's update must not replace the author's tip",
    );
    Ok(())
}
