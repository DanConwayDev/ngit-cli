//! End-to-end coverage for explicit PR targets through both
//! user-facing creation paths.

use anyhow::{Context, Result};
use nostr_sdk::prelude::*;
use test_harness::{
    CloneLogin, Harness, KIND_PULL_REQUEST, PublishRepoOpts, event_branch_name_tag, tag_value,
};

#[tokio::test]
async fn send_and_git_push_accept_an_explicit_default_target() -> Result<()> {
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .with_relay("default")
    .with_grasp_server("repo")
    .build()
    .await?;
    let (_, published) = harness.publish_repo(PublishRepoOpts::default()).await?;
    let contributor = harness
        .clone_published_repo(
            &published,
            CloneLogin::AsContributor {
                display_name: "explicit default contributor".into(),
            },
        )
        .await?;
    let base = contributor.rev_parse("origin/main").await?;
    for (branch, use_send) in [("pr/default-send", true), ("pr/default-push", false)] {
        contributor
            .git_ok(["checkout", "-b", branch, "origin/main"], "create proposal")
            .await?;
        commit_file(&contributor, "change.md", branch, "default target change").await?;
        let tip = contributor.rev_parse("HEAD").await?;
        if use_send {
            ngit_ok(
                &contributor,
                &[
                    "send",
                    "--defaults",
                    "--force-pr",
                    "--target-branch",
                    "main",
                ],
            )
            .await?;
        } else {
            contributor
                .nostr_push(["origin", branch, "-o", "target-branch=main"])
                .await?;
        }
        let proposal = find_pr(&harness, branch.trim_start_matches("pr/")).await?;
        assert_eq!(tag_value(&proposal, "b").as_deref(), Some("main"));
        assert_eq!(
            tag_value(&proposal, "merge-base").as_deref(),
            Some(base.as_str())
        );
        assert_eq!(tag_value(&proposal, "c").as_deref(), Some(tip.as_str()));
    }
    Ok(())
}

#[tokio::test]
async fn send_update_from_local_main_keeps_unpublished_changes_in_the_pr() -> Result<()> {
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .with_relay("default")
    .with_grasp_server("repo")
    .build()
    .await?;
    let (_publisher, published) = harness.publish_repo(PublishRepoOpts::default()).await?;
    let contributor = harness
        .clone_published_repo(
            &published,
            CloneLogin::AsContributor {
                display_name: "local main contributor".into(),
            },
        )
        .await?;
    let target = contributor.rev_parse("origin/main").await?;
    commit_file(&contributor, "first.md", "first", "first change").await?;
    ngit_ok(&contributor, &["send", "--defaults", "--force-pr"]).await?;
    let root = harness
        .grasp("repo")
        .events(Filter::new().kind(KIND_PULL_REQUEST))
        .await?
        .into_iter()
        .next()
        .context("missing PR from main")?;
    assert_eq!(
        tag_value(&root, "merge-base").as_deref(),
        Some(target.as_str())
    );

    commit_file(&contributor, "second.md", "second", "extend proposal").await?;
    ngit_ok(
        &contributor,
        &["send", "--defaults", "--in-reply-to", &root.id.to_hex()],
    )
    .await?;
    let tip = contributor.rev_parse("main").await?;
    assert_ne!(tip, target);
    let update = find_pr_update_at(&harness, &tip).await?;
    assert_eq!(
        tag_value(&update, "merge-base").as_deref(),
        Some(target.as_str())
    );
    Ok(())
}

#[rstest::rstest]
#[case::maintainer_with_local_merge(CloneLogin::AsMaintainer, false)]
#[case::contributor_with_explicit_target(CloneLogin::AsContributor {
    display_name: "explicit target contributor".into(),
}, true)]
#[tokio::test]
async fn push_update_ignores_unpublished_target_history(
    #[case] login: CloneLogin,
    #[case] explicit_target: bool,
) -> Result<()> {
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .with_relay("default")
    .with_grasp_server("repo")
    .build()
    .await?;
    let (_publisher, published) = harness.publish_repo(PublishRepoOpts::default()).await?;
    let repo = harness.clone_published_repo(&published, login).await?;
    let target = repo.rev_parse("origin/main").await?;
    let branch = "pr/local-target";
    repo.git_ok(["checkout", "-b", branch], "start proposal")
        .await?;
    commit_file(&repo, "first.md", "first", "first change").await?;
    if explicit_target {
        repo.nostr_push(["origin", branch, "-o", "target-branch=main"])
            .await?;
        commit_file(&repo, "second.md", "second", "extend proposal").await?;
        // Local main contains the entire proposal.
        repo.git_ok(["branch", "-f", "main", "HEAD"], "advance local main")
            .await?;
    } else {
        repo.nostr_push(["origin", branch]).await?;
        // A maintainer tested the original PR locally before extending it.
        repo.git_ok(["checkout", "main"], "check out main").await?;
        repo.git_ok(
            [
                "merge",
                "--no-ff",
                "--no-gpg-sign",
                "-m",
                "trial merge",
                branch,
            ],
            "merge proposal locally",
        )
        .await?;
        repo.git_ok(["checkout", branch], "resume proposal").await?;
        commit_file(&repo, "second.md", "second", "extend proposal").await?;
    }
    let tip = repo.rev_parse("HEAD").await?;
    repo.nostr_push(["origin", branch]).await?;
    assert_eq!(repo.rev_parse("origin/main").await?, target);
    let update = find_pr_update_at(&harness, &tip).await?;
    assert_eq!(
        tag_value(&update, "merge-base").as_deref(),
        Some(target.as_str())
    );
    Ok(())
}

#[tokio::test]
async fn push_update_uses_explicit_target_published_in_same_batch() -> Result<()> {
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .with_relay("default")
    .with_grasp_server("repo")
    .build()
    .await?;
    let (repo, _) = harness.publish_repo(PublishRepoOpts::default()).await?;
    let branch = "pr/release-fix";
    repo.git_ok(["checkout", "-b", "release"], "create target")
        .await?;
    commit_file(&repo, "release.md", "release", "start release").await?;
    repo.nostr_push(["origin", "release"]).await?;
    repo.git_ok(["checkout", "-b", branch], "start proposal")
        .await?;
    commit_file(&repo, "fix.md", "fix", "release fix").await?;
    repo.nostr_push(["origin", branch, "-o", "target-branch=release"])
        .await?;

    repo.git_ok(["checkout", "release"], "check out target")
        .await?;
    commit_file(&repo, "update.md", "update", "advance target").await?;
    let target = repo.rev_parse("HEAD").await?;
    repo.git_ok(["checkout", branch], "resume proposal").await?;
    repo.git_ok(
        [
            "merge",
            "--no-ff",
            "--no-gpg-sign",
            "-m",
            "merge target",
            "release",
        ],
        "merge advanced target",
    )
    .await?;
    let tip = repo.rev_parse("HEAD").await?;
    repo.nostr_push(["origin", branch, "release"]).await?;
    assert_eq!(repo.rev_parse("origin/release").await?, target);
    let update = find_pr_update_at(&harness, &tip).await?;
    assert_eq!(
        tag_value(&update, "merge-base").as_deref(),
        Some(target.as_str())
    );
    Ok(())
}

#[tokio::test]
async fn updates_recompute_the_merge_base_after_merging_the_target() -> Result<()> {
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .with_relay("default")
    .with_grasp_server("repo")
    .build()
    .await?;
    let (publisher, published) = harness.publish_repo(PublishRepoOpts::default()).await?;
    let contributor = harness
        .clone_published_repo(
            &published,
            CloneLogin::AsContributor {
                display_name: "target sync contributor".into(),
            },
        )
        .await?;
    let fork_point = contributor.rev_parse("origin/main").await?;
    let branches = [("pr/sync-send", true), ("pr/sync-push", false)];
    let mut roots = Vec::new();
    for (branch, use_send) in branches {
        contributor
            .git_ok(["checkout", "-b", branch, "origin/main"], "create proposal")
            .await?;
        commit_file(
            &contributor,
            &format!("{}.md", branch.trim_start_matches("pr/")),
            branch,
            "proposal change",
        )
        .await?;
        if use_send {
            ngit_ok(&contributor, &["send", "--defaults", "--force-pr"]).await?;
        } else {
            contributor.nostr_push(["origin", branch]).await?;
        }
        let proposal = find_pr(&harness, branch.trim_start_matches("pr/")).await?;
        assert_eq!(
            tag_value(&proposal, "merge-base").as_deref(),
            Some(fork_point.as_str())
        );
        roots.push(proposal);
    }

    commit_file(&publisher, "on-main.md", "main\n", "advance main").await?;
    publisher.nostr_push(["-u", "origin", "main"]).await?;
    let advanced_target = publisher.rev_parse("HEAD").await?;
    contributor
        .git_ok(["fetch", "origin"], "fetch advanced target")
        .await?;
    assert_ne!(advanced_target, fork_point);

    for ((branch, use_send), root) in branches.into_iter().zip(&roots) {
        contributor
            .git_ok(["checkout", branch], "check out proposal")
            .await?;
        if use_send {
            commit_file(&contributor, "more.md", "more", "extend proposal").await?;
        }
        contributor
            .git_ok(
                [
                    "merge",
                    "--no-ff",
                    "--no-gpg-sign",
                    "-m",
                    "merge target",
                    "origin/main",
                ],
                "merge the advanced target into the proposal",
            )
            .await?;
        let synced_tip = contributor.rev_parse("HEAD").await?;
        if use_send {
            // Publish only through the first parent before sending the merge.
            // The target's new tip is not an ancestor of this partial update.
            let before_merge = contributor.rev_parse("HEAD^1").await?;
            ngit_ok(
                &contributor,
                &[
                    "send",
                    &format!("{fork_point}..HEAD^1"),
                    "--defaults",
                    "--in-reply-to",
                    &root.id.to_hex(),
                ],
            )
            .await?;
            let partial = find_pr_update_at(&harness, &before_merge).await?;
            assert_eq!(
                tag_value(&partial, "merge-base").as_deref(),
                Some(fork_point.as_str())
            );

            ngit_ok(
                &contributor,
                &[
                    "send",
                    "--defaults",
                    "--force-pr",
                    "--in-reply-to",
                    &root.id.to_hex(),
                ],
            )
            .await?;
        } else {
            contributor.nostr_push(["origin", branch]).await?;
        }
        // The update is a fast-forward of the previous tip, but the target
        // now contains the old fork point, so it is no longer the most recent
        // common ancestor.
        let update = find_pr_update_at(&harness, &synced_tip).await?;
        assert_eq!(
            tag_value(&update, "merge-base").as_deref(),
            Some(advanced_target.as_str())
        );

        // The next send reads the new base from the previous update. The
        // original proposal commit still predates that base.
        commit_file(
            &contributor,
            "follow-up.md",
            branch,
            "follow up after merge",
        )
        .await?;
        ngit_ok(
            &contributor,
            &["send", "--defaults", "--in-reply-to", &root.id.to_hex()],
        )
        .await?;
        let tip = contributor.rev_parse("HEAD").await?;
        let follow_up = find_pr_update_at(&harness, &tip).await?;
        assert_eq!(
            tag_value(&follow_up, "merge-base").as_deref(),
            Some(advanced_target.as_str())
        );
    }
    Ok(())
}

#[tokio::test]
async fn send_and_git_push_target_a_non_default_branch() -> Result<()> {
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .with_relay("default")
    .with_grasp_server("repo")
    .build()
    .await?;
    let (publisher, published) = harness
        .publish_repo(PublishRepoOpts {
            identifier: Some("pr-target-test".into()),
            ..Default::default()
        })
        .await?;

    publisher
        .git_ok(["checkout", "-b", "release/2.x"], "create target branch")
        .await?;
    commit_file(&publisher, "release.md", "release\n", "release baseline").await?;
    publisher
        .nostr_push(["-u", "origin", "release/2.x"])
        .await?;
    let target_tip = publisher.rev_parse("release/2.x").await?;

    let contributor = harness
        .clone_published_repo(
            &published,
            CloneLogin::AsContributor {
                display_name: "target contributor".into(),
            },
        )
        .await?;

    contributor
        .git_ok(
            ["checkout", "-b", "release-fix", "origin/release/2.x"],
            "branch from target",
        )
        .await?;
    commit_file(&contributor, "fix.md", "fix\n", "fix release").await?;
    ngit_ok(
        &contributor,
        &[
            "send",
            "--defaults",
            "--force-pr",
            "--target-branch",
            "release/2.x",
        ],
    )
    .await?;

    contributor
        .git_ok(
            ["checkout", "-b", "pr/push-target", "origin/release/2.x"],
            "create pushed target PR",
        )
        .await?;
    commit_file(
        &contributor,
        "push-target.md",
        "push target\n",
        "push target change",
    )
    .await?;
    contributor
        .nostr_push([
            "-u",
            "origin",
            "pr/push-target",
            "-o",
            "target-branch=release/2.x",
        ])
        .await?;

    let targeted = find_pr(&harness, "release-fix").await?;
    assert_eq!(tag_value(&targeted, "b").as_deref(), Some("release/2.x"));
    assert_eq!(
        tag_value(&targeted, "merge-base").as_deref(),
        Some(target_tip.as_str())
    );
    let pushed_target = find_pr(&harness, "push-target").await?;
    assert_eq!(
        tag_value(&pushed_target, "b").as_deref(),
        Some("release/2.x")
    );
    assert_eq!(
        tag_value(&pushed_target, "merge-base").as_deref(),
        Some(target_tip.as_str())
    );

    contributor
        .git_ok(["checkout", "pr/push-target"], "check out pushed target PR")
        .await?;
    commit_file(
        &contributor,
        "push-target-update.md",
        "push update\n",
        "update pushed target",
    )
    .await?;
    let pushed_update_tip = contributor.rev_parse("HEAD").await?;
    contributor.nostr_push(["origin", "pr/push-target"]).await?;

    contributor
        .git_ok(["checkout", "release-fix"], "check out sent target PR")
        .await?;
    commit_file(
        &contributor,
        "send-target-update.md",
        "send update\n",
        "update sent target",
    )
    .await?;
    let sent_update_tip = contributor.rev_parse("HEAD").await?;
    ngit_ok(
        &contributor,
        &[
            "send",
            "--defaults",
            "--force-pr",
            "--in-reply-to",
            &targeted.id.to_hex(),
        ],
    )
    .await?;

    for update_tip in [&pushed_update_tip, &sent_update_tip] {
        let update = find_pr_update_at(&harness, update_tip).await?;
        assert_eq!(
            tag_value(&update, "merge-base").as_deref(),
            Some(target_tip.as_str())
        );
        assert!(tag_value(&update, "b").is_none());
    }

    let maintainer = harness
        .clone_published_repo(&published, CloneLogin::AsMaintainer)
        .await?;
    maintainer
        .git_ok(["remote", "rename", "origin", "upstream"], "rename remote")
        .await?;
    let main_before_merge = maintainer.rev_parse("main").await?;
    ngit_ok(
        &maintainer,
        &["merge", &targeted.id.to_hex(), "--exclude-description"],
    )
    .await?;
    let branch = maintainer
        .git(["branch", "--show-current"])
        .output()
        .await?;
    assert!(branch.status.success());
    assert_eq!(String::from_utf8(branch.stdout)?.trim(), "release/2.x");
    assert_eq!(maintainer.rev_parse("main").await?, main_before_merge);
    maintainer.nostr_push(["upstream", "release/2.x"]).await?;
    let applied = harness
        .grasp("repo")
        .events(Filter::new().kind(Kind::GitStatusApplied))
        .await?;
    assert!(
        applied
            .iter()
            .any(|event| event_root_e_tag(event) == Some(targeted.id))
    );

    let release_before_second_merge = maintainer.rev_parse("release/2.x").await?;
    ngit_ok(&maintainer, &["pr", "checkout", &pushed_target.id.to_hex()]).await?;
    ngit_ok(&maintainer, &["merge", "--exclude-description"]).await?;
    assert_eq!(
        maintainer.rev_parse("release/2.x^1").await?,
        release_before_second_merge
    );
    assert_eq!(
        maintainer.rev_parse("release/2.x^2").await?,
        pushed_update_tip
    );
    assert_eq!(maintainer.rev_parse("main").await?, main_before_merge);
    maintainer.nostr_push(["upstream", "release/2.x"]).await?;
    let applied = harness
        .grasp("repo")
        .events(Filter::new().kind(Kind::GitStatusApplied))
        .await?;
    assert!(
        applied
            .iter()
            .any(|event| event_root_e_tag(event) == Some(pushed_target.id))
    );
    Ok(())
}

#[tokio::test]
async fn send_uses_advanced_remote_target_when_local_target_is_stale() -> Result<()> {
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .with_relay("default")
    .with_grasp_server("repo")
    .build()
    .await?;
    let (publisher, published) = harness
        .publish_repo(PublishRepoOpts {
            identifier: Some("pr-stale-target-test".into()),
            ..Default::default()
        })
        .await?;

    publisher
        .git_ok(["checkout", "-b", "release/2.x"], "create target branch")
        .await?;
    commit_file(&publisher, "release-one.md", "one\n", "release one").await?;
    publisher
        .nostr_push(["-u", "origin", "release/2.x"])
        .await?;

    let contributor = harness
        .clone_published_repo(
            &published,
            CloneLogin::AsContributor {
                display_name: "stale target contributor".into(),
            },
        )
        .await?;
    contributor
        .git_ok(
            ["branch", "release/2.x", "origin/release/2.x"],
            "create local target copy",
        )
        .await?;

    commit_file(&publisher, "release-two.md", "two\n", "release two").await?;
    publisher.nostr_push(["origin", "release/2.x"]).await?;
    let advanced_target = publisher.rev_parse("release/2.x").await?;
    contributor
        .git_ok(["fetch", "origin"], "refresh remote target")
        .await?;
    contributor
        .git_ok(
            ["checkout", "-b", "stale-target-fix", "origin/release/2.x"],
            "branch from advanced target",
        )
        .await?;
    commit_file(&contributor, "fix.md", "fix\n", "target fix").await?;

    ngit_ok(
        &contributor,
        &[
            "send",
            "--defaults",
            "--force-pr",
            "--target-branch",
            "release/2.x",
        ],
    )
    .await?;

    let proposal = find_pr(&harness, "stale-target-fix").await?;
    assert_eq!(
        tag_value(&proposal, "merge-base").as_deref(),
        Some(advanced_target.as_str())
    );
    Ok(())
}

#[tokio::test]
async fn merge_uses_advanced_state_target_when_tracking_ref_is_stale() -> Result<()> {
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .with_relay("default")
    .with_grasp_server("repo")
    .build()
    .await?;
    let (publisher, published) = harness
        .publish_repo(PublishRepoOpts {
            identifier: Some("pr-stale-merge-target-test".into()),
            ..Default::default()
        })
        .await?;

    publisher
        .git_ok(["checkout", "-b", "release/2.x"], "create target branch")
        .await?;
    commit_file(&publisher, "release-one.md", "one\n", "release one").await?;
    publisher
        .nostr_push(["-u", "origin", "release/2.x"])
        .await?;

    let maintainer = harness
        .clone_published_repo(&published, CloneLogin::AsMaintainer)
        .await?;
    let stale_target = maintainer.rev_parse("origin/release/2.x").await?;
    let contributor = harness
        .clone_published_repo(
            &published,
            CloneLogin::AsContributor {
                display_name: "stale merge target contributor".into(),
            },
        )
        .await?;
    contributor
        .git_ok(
            ["checkout", "-b", "pr/release-fix", "origin/release/2.x"],
            "create targeted PR",
        )
        .await?;
    commit_file(&contributor, "fix.md", "fix\n", "release fix").await?;
    let proposal_tip = contributor.rev_parse("HEAD").await?;
    contributor
        .nostr_push([
            "-u",
            "origin",
            "pr/release-fix",
            "-o",
            "target-branch=release/2.x",
        ])
        .await?;
    let proposal = find_pr(&harness, "release-fix").await?;

    commit_file(&publisher, "release-two.md", "two\n", "release two").await?;
    publisher.nostr_push(["origin", "release/2.x"]).await?;
    let advanced_target = publisher.rev_parse("release/2.x").await?;
    assert_ne!(advanced_target, stale_target);
    assert_eq!(
        maintainer.rev_parse("origin/release/2.x").await?,
        stale_target,
        "the regression requires a stale remote-tracking ref"
    );

    maintainer
        .git_ok(
            ["branch", "release/2.x", "origin/release/2.x"],
            "create stale local target branch",
        )
        .await?;
    let linked_parent = tempfile::tempdir()?;
    let linked = linked_parent.path().join("release-worktree");
    let mut add_worktree = maintainer.git(["worktree", "add"]);
    add_worktree.arg(&linked).arg("release/2.x");
    let output = add_worktree.output().await?;
    anyhow::ensure!(
        output.status.success(),
        "git worktree add failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    let mut merge = maintainer.ngit(["merge", &proposal.id.to_hex(), "--exclude-description"]);
    merge.current_dir(&linked);
    let output = merge.output().await?;
    anyhow::ensure!(
        output.status.success(),
        "ngit merge from linked target worktree failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    let mut linked_branch = maintainer.git(["branch", "--show-current"]);
    linked_branch.current_dir(&linked);
    let output = linked_branch.output().await?;
    anyhow::ensure!(output.status.success(), "git branch --show-current failed");
    assert_eq!(String::from_utf8(output.stdout)?.trim(), "release/2.x");
    assert_eq!(
        String::from_utf8(
            maintainer
                .git(["branch", "--show-current"])
                .output()
                .await?
                .stdout,
        )?
        .trim(),
        "main",
        "the primary worktree must remain on main",
    );

    assert_eq!(
        maintainer.rev_parse("release/2.x^1").await?,
        advanced_target
    );
    assert_eq!(maintainer.rev_parse("release/2.x^2").await?, proposal_tip);
    assert_eq!(
        maintainer.rev_parse("origin/release/2.x").await?,
        stale_target,
        "ngit merge should fetch the target object without mutating tracking refs"
    );
    Ok(())
}

#[tokio::test]
async fn merge_rejects_a_target_deleted_from_repository_state() -> Result<()> {
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .with_relay("default")
    .with_grasp_server("repo")
    .build()
    .await?;
    let (publisher, published) = harness
        .publish_repo(PublishRepoOpts {
            identifier: Some("pr-deleted-merge-target-test".into()),
            ..Default::default()
        })
        .await?;

    publisher
        .git_ok(["checkout", "-b", "release/2.x"], "create target branch")
        .await?;
    commit_file(&publisher, "release.md", "release\n", "release target").await?;
    publisher
        .nostr_push(["-u", "origin", "release/2.x"])
        .await?;

    let maintainer = harness
        .clone_published_repo(&published, CloneLogin::AsMaintainer)
        .await?;
    let contributor = harness
        .clone_published_repo(
            &published,
            CloneLogin::AsContributor {
                display_name: "deleted merge target contributor".into(),
            },
        )
        .await?;
    contributor
        .git_ok(
            ["checkout", "-b", "pr/release-fix", "origin/release/2.x"],
            "create targeted PR",
        )
        .await?;
    commit_file(&contributor, "fix.md", "fix\n", "release fix").await?;
    contributor
        .nostr_push([
            "-u",
            "origin",
            "pr/release-fix",
            "-o",
            "target-branch=release/2.x",
        ])
        .await?;
    let proposal = find_pr(&harness, "release-fix").await?;

    publisher.nostr_push(["origin", ":release/2.x"]).await?;
    let main_before_merge = maintainer.rev_parse("main").await?;
    ngit_fails(
        &maintainer,
        &["merge", &proposal.id.to_hex(), "--exclude-description"],
    )
    .await?;

    assert_eq!(maintainer.rev_parse("main").await?, main_before_merge);
    let local_target = maintainer
        .git(["rev-parse", "--verify", "refs/heads/release/2.x"])
        .output()
        .await?;
    assert!(!local_target.status.success());
    Ok(())
}

#[tokio::test]
async fn target_errors_are_rejected_by_send_and_git_push_without_events() -> Result<()> {
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .with_relay("default")
    .with_grasp_server("repo")
    .build()
    .await?;
    let (publisher, published) = harness
        .publish_repo(PublishRepoOpts {
            identifier: Some("pr-target-errors-test".into()),
            ..Default::default()
        })
        .await?;
    publisher
        .git_ok(["checkout", "-b", "release/2.x"], "create nested target")
        .await?;
    commit_file(
        &publisher,
        "nested-target.md",
        "nested target\n",
        "add nested target",
    )
    .await?;
    publisher
        .nostr_push(["-u", "origin", "release/2.x"])
        .await?;
    let contributor = harness
        .clone_published_repo(
            &published,
            CloneLogin::AsContributor {
                display_name: "target error contributor".into(),
            },
        )
        .await?;
    contributor
        .git_ok(["checkout", "-b", "pr/target-errors"], "create error PR")
        .await?;
    commit_file(&contributor, "error.md", "error\n", "error change").await?;

    for target in ["missing", "bad..target", "2.x"] {
        ngit_fails(
            &contributor,
            &[
                "send",
                "--defaults",
                "--force-pr",
                "--target-branch",
                target,
            ],
        )
        .await?;
        contributor
            .nostr_push_expecting_failure([
                "origin",
                "pr/target-errors",
                "-o",
                &format!("target-branch={target}"),
            ])
            .await?;
    }
    ngit_fails(
        &contributor,
        &[
            "send",
            "--defaults",
            "--target-branch",
            "missing",
            "--force-patch",
        ],
    )
    .await?;

    assert!(
        harness
            .grasp("repo")
            .events(Filter::new().kind(KIND_PULL_REQUEST))
            .await?
            .is_empty()
    );
    Ok(())
}

async fn find_pr(harness: &Harness, branch: &str) -> Result<Event> {
    harness
        .grasp("repo")
        .events(Filter::new().kind(KIND_PULL_REQUEST))
        .await?
        .into_iter()
        .find(|event| event_branch_name_tag(event).as_deref() == Some(branch))
        .with_context(|| format!("missing PR event for branch {branch}"))
}

async fn find_pr_update_at(harness: &Harness, commit: &str) -> Result<Event> {
    harness
        .grasp("repo")
        .events(Filter::new().kind(Kind::Custom(1619)))
        .await?
        .into_iter()
        .find(|event| tag_value(event, "c").as_deref() == Some(commit))
        .with_context(|| format!("missing PR update at commit {commit}"))
}

fn event_root_e_tag(event: &Event) -> Option<EventId> {
    event.tags.iter().find_map(|tag| {
        let values = tag.as_slice();
        if values.first().map(String::as_str) != Some("e")
            || !values.iter().any(|value| value == "root")
        {
            return None;
        }
        values
            .get(1)
            .and_then(|value| EventId::from_hex(value).ok())
    })
}

async fn commit_file(
    repo: &test_harness::Repo,
    filename: &str,
    content: &str,
    message: &str,
) -> Result<()> {
    std::fs::write(repo.dir().join(filename), content)?;
    repo.git_ok(["add", filename], "stage test commit").await?;
    repo.git_ok(
        ["commit", "-m", message, "--no-gpg-sign"],
        "create test commit",
    )
    .await
}

async fn ngit_ok(repo: &test_harness::Repo, args: &[&str]) -> Result<()> {
    let output = repo.ngit(args.iter().copied()).output().await?;
    if !output.status.success() {
        anyhow::bail!(
            "ngit {args:?} failed\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
    Ok(())
}

async fn ngit_fails(repo: &test_harness::Repo, args: &[&str]) -> Result<()> {
    let output = repo.ngit(args.iter().copied()).output().await?;
    if output.status.success() {
        anyhow::bail!(
            "ngit {args:?} succeeded unexpectedly\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
    Ok(())
}
