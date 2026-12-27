use std::{collections::HashMap, path::Path, str::FromStr, sync::Arc};

use anyhow::{Context, Result, bail};
use bitcoin_hashes::sha1::Hash as Sha1Hash;
use nostr::prelude::{
    Event, EventBuilder, EventId, FromBech32, Kind, PublicKey, Tag, Timestamp,
    event::{FinalizeUnsignedEvent, UnsignedEvent},
    nip01::{Coordinate, Nip01Tag},
    nip10::{Marker, Nip10Tag},
    nip19::Nip19,
    nip34::Nip34Tag,
};

use crate::{
    cli_interactor::{Interactor, InteractorPrompt, PromptInputParms},
    client::sign_event,
    content_tags::tags_from_content,
    git::{Repo, RepoActions},
    repo_ref::RepoRef,
    utils::get_open_or_draft_proposals,
};

pub fn tag_value(event: &Event, tag_name: &str) -> Result<String> {
    let tag = event
        .tags
        .iter()
        .find(|tag| tag.as_slice().first().is_some_and(|name| name.eq(tag_name)))
        .context(format!("tag '{tag_name}' not present"))?;

    tag.as_slice()
        .get(1)
        .cloned()
        .context(format!("tag '{tag_name}' has no value"))
}

/// Extract submitter-provided git-server URLs from a PR-event's `clone` tags.
///
/// These URLs are caller-controlled (anyone can publish a PR with any value)
/// so the result must only be used in contexts where the user has explicitly
/// targeted this specific event (e.g. `ngit pr apply <id>` /
/// `ngit pr checkout <id>`). Do NOT use as a fallback for passive operations
/// like clone or generic fetch — see the rationale in
/// `src/bin/git_remote_nostr/list.rs::get_open_and_draft_proposals_state`.
#[must_use]
pub fn pr_event_clone_tag_urls(event: &Event) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for tag in event.tags.as_slice() {
        if tag.kind() == "clone" {
            for clone_url in tag.as_slice().iter().skip(1) {
                out.push(clone_url.clone());
            }
        }
    }
    out
}

pub fn get_commit_id_from_patch(event: &Event) -> Result<String> {
    let value = tag_value(event, "commit");

    if value.is_ok() {
        value
    } else if [KIND_PULL_REQUEST, KIND_PULL_REQUEST_UPDATE].contains(&event.kind) {
        // PR and PR-update events store the tip commit in the "c" tag
        tag_value(event, "c").context("PR event missing 'c' (tip commit) tag")
    } else {
        let first_line = event
            .content
            .lines()
            .next()
            .context("event is not a patch")?;
        let commit_id = first_line
            .strip_prefix("From ")
            .and_then(|line| line.split_whitespace().next())
            .filter(|value| value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .context("patch mbox envelope does not contain a valid commit id")?;
        Ok(commit_id.to_string())
    }
}

pub fn get_parent_commit_from_patch(event: &Event, git_repo: Option<&Repo>) -> Result<String> {
    if let Ok(parent) = tag_value(event, "parent-commit") {
        return Ok(parent);
    }

    let metadata = crate::mbox_parser::parse_mbox_patch(&event.content)
        .context("failed to parse patch for timestamp")?;
    let timestamp = metadata
        .committer_timestamp
        .unwrap_or(metadata.author_timestamp);

    if let Some(repo) = git_repo {
        if let Some(best_guess) = repo
            .find_best_guess_parent_commit(timestamp)
            .context("failed to find best guess parent commit")?
        {
            return Ok(best_guess.to_string());
        }
    }

    bail!("no parent-commit tag and could not determine best guess parent")
}

pub fn get_event_root(event: &nostr::prelude::Event) -> Result<EventId> {
    let root_tag = event
        .tags
        .iter()
        .find(|tag| {
            Nip10Tag::parse(tag.as_slice())
                .ok()
                .is_some_and(|nip10_tag| nip10_tag.is_root())
        })
        .context("no thread root in event")?;
    let root_id = root_tag
        .as_slice()
        .get(1)
        .context("thread root tag has no event id")?;
    Ok(EventId::parse(root_id)?)
}

pub fn status_kinds() -> Vec<Kind> {
    vec![
        Kind::GitStatusOpen,
        Kind::GitStatusApplied,
        Kind::GitStatusClosed,
        Kind::GitStatusDraft,
    ]
}

/// Sign a proposal-status event after ordering it against authorized statuses
/// referencing the same proposal. Match reader authority: the proposal
/// author and confirmed repository members may provide predecessors.
pub async fn sign_ordered_status_event(
    builder: EventBuilder,
    signer: &Arc<crate::NgitSigner>,
    statuses: &[Event],
    proposal: &Event,
    repo_ref: &RepoRef,
    description: String,
) -> Result<Event> {
    let authorized_members = repo_ref.confirmed_members();
    let reference = crate::event_ordering::latest_event(statuses.iter().filter(|event| {
        status_kinds().contains(&event.kind)
            && event.tags.iter().any(|tag| {
                let parts = tag.as_slice();
                parts.len() >= 2 && parts[0] == "e" && parts[1] == proposal.id.to_hex()
            })
            && (event.pubkey == proposal.pubkey || authorized_members.contains(&event.pubkey))
    }));
    crate::client::sign_draft_event(
        crate::event_ordering::finalize_ordered_unsigned(
            builder,
            signer.get_public_key().await?,
            reference,
            crate::event_ordering::OrderingPolicy::PreferSameTimestamp,
        )?,
        signer,
        description,
    )
    .await
}

pub const KIND_PULL_REQUEST: Kind = Kind::Custom(1618);
pub const KIND_PULL_REQUEST_UPDATE: Kind = Kind::Custom(1619);
pub const KIND_USER_GRASP_LIST: Kind = Kind::Custom(10317);
pub const KIND_PRIVATE_GIT_RELAY_LIST: Kind = Kind::Custom(10318);
/// NIP-22 comment (kind 1111) — threaded comments on any event.
pub const KIND_COMMENT: Kind = Kind::Custom(1111);
/// NIP-32 label event (kind 1985) — applies hashtag labels to an existing
/// event. Used to add labels to issues, patches and PRs after the fact.
pub const KIND_LABEL: Kind = Kind::Custom(1985);
/// Cover note event (kind 1624) — a markdown note attached to a PR, patch or
/// issue by its author or a repository maintainer.  Only the latest authorised
/// event is displayed (replaceable semantics with hex-id tiebreak).
pub const KIND_COVER_NOTE: Kind = Kind::Custom(1624);

/// Proposal markers are hashtags. A value in any other tag is not a marker.
fn has_hashtag(event: &Event, values: &[&str]) -> bool {
    event.tags.iter().any(|t| {
        matches!(t.as_slice(), [name, value, ..] if name == "t" && values.contains(&value.as_str()))
    })
}

pub fn event_is_patch_set_root(event: &Event) -> bool {
    event.kind.eq(&Kind::GitPatch) && has_hashtag(event, &["root"])
}

pub fn event_is_revision_root(event: &Event) -> bool {
    (event.kind.eq(&Kind::GitPatch) && has_hashtag(event, &["revision-root", "root-revision"]))
        || (event.kind.eq(&KIND_PULL_REQUEST)
            && event
                .tags
                .iter()
                .any(|t| t.as_slice().len() > 1 && t.as_slice()[0].eq("e")))
}

pub fn patch_supports_commit_ids(event: &Event) -> bool {
    if !event.kind.eq(&Kind::GitPatch) {
        return false;
    }

    if event
        .tags
        .iter()
        .any(|t| !t.as_slice().is_empty() && t.as_slice()[0].eq("commit-pgp-sig"))
    {
        return true;
    }

    if event
        .tags
        .iter()
        .any(|t| !t.as_slice().is_empty() && t.as_slice()[0].eq("parent-commit"))
    {
        return true;
    }

    crate::mbox_parser::parse_mbox_patch(&event.content).is_ok()
}

pub fn event_is_valid_pr_or_pr_update(event: &Event) -> bool {
    [KIND_PULL_REQUEST, KIND_PULL_REQUEST_UPDATE].contains(&event.kind)
        && event.tags.iter().any(|t| {
            t.as_slice().len().gt(&1)
                && t.as_slice()[0].eq("c")
                && git2::Oid::from_str(&t.as_slice()[1]).is_ok()
        })
        && event
            .tags
            .iter()
            .any(|t| t.as_slice().len().gt(&1) && t.as_slice()[0].eq("clone"))
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines)]
pub async fn generate_patch_event(
    git_repo: &Repo,
    root_commit: &Sha1Hash,
    commit: &Sha1Hash,
    thread_event_id: Option<nostr::prelude::EventId>,
    signer: &Arc<crate::NgitSigner>,
    repo_ref: &RepoRef,
    parent_patch_event_id: Option<nostr::prelude::EventId>,
    series_count: Option<(u64, u64)>,
    branch_name: Option<String>,
    root_proposal_id: &Option<String>,
    mentions: &[nostr::prelude::Tag],
) -> Result<nostr::prelude::Event> {
    generate_patch_event_at(
        git_repo,
        root_commit,
        commit,
        thread_event_id,
        signer,
        repo_ref,
        parent_patch_event_id,
        series_count,
        branch_name,
        root_proposal_id,
        mentions,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines)]
async fn generate_patch_event_at(
    git_repo: &Repo,
    root_commit: &Sha1Hash,
    commit: &Sha1Hash,
    thread_event_id: Option<nostr::prelude::EventId>,
    signer: &Arc<crate::NgitSigner>,
    repo_ref: &RepoRef,
    parent_patch_event_id: Option<nostr::prelude::EventId>,
    series_count: Option<(u64, u64)>,
    branch_name: Option<String>,
    root_proposal_id: &Option<String>,
    mentions: &[nostr::prelude::Tag],
    created_at: Option<Timestamp>,
) -> Result<nostr::prelude::Event> {
    let commit_parent = git_repo
        .get_commit_parent(commit)
        .context("failed to get parent commit")?;
    let relay_hint = repo_ref.relays.first().cloned();

    // NIP-21 mention tags from commit message (description tag value, with mbox
    // fallback)
    let commit_message = git_repo.get_commit_message(commit).unwrap_or_default();
    let patch_content_tags = tags_from_content(&commit_message, git_repo.get_path().ok()).await?;

    let patch_tags = crate::content_tags::dedup_tags(
        [
            repo_ref
                .members_for_announcement_tags()
                .iter()
                .map(|m| {
                    Tag::from(Nip01Tag::Coordinate {
                        coordinate: Coordinate {
                            kind: nostr::prelude::Kind::GitRepoAnnouncement,
                            public_key: *m,
                            identifier: repo_ref.identifier.to_string(),
                        },
                        relay_hint: repo_ref.relays.first().cloned(),
                    })
                })
                .collect::<Vec<Tag>>(),
            vec![
                Tag::from(Nip34Tag::Reference(*root_commit)),
                // commit id reference is a trade-off. its now
                // unclear which one is the root commit id but it
                // enables easier location of code comments againt
                // code that makes it into the main branch, assuming
                // the commit id is correct
                Tag::from(Nip34Tag::Reference(*commit)),
                Tag::parse([
                    "alt",
                    &format!(
                        "git patch: {}",
                        git_repo
                            .get_commit_message_summary(commit)
                            .unwrap_or_default()
                    ),
                ])
                .expect("valid alt tag"),
            ],
            if let Some(thread_event_id) = thread_event_id {
                vec![Tag::from(Nip10Tag::Event {
                    id: thread_event_id,
                    relay_hint: relay_hint.clone(),
                    marker: Some(Marker::Root),
                    public_key: None,
                })]
            } else if let Some(event_ref) = root_proposal_id.clone() {
                vec![
                    Tag::hashtag("root"),
                    Tag::hashtag("root-revision"),
                    // TODO check if id is for a root proposal (perhaps its for an issue?)
                    event_tag_from_nip19_or_hex(
                        &event_ref,
                        "proposal",
                        EventRefType::Reply,
                        false,
                        false,
                    )?,
                ]
            } else {
                vec![Tag::hashtag("root")]
            },
            mentions.to_vec(),
            if let Some(id) = parent_patch_event_id {
                vec![Tag::from(Nip10Tag::Event {
                    id,
                    relay_hint: relay_hint.clone(),
                    marker: Some(Marker::Reply),
                    public_key: None,
                })]
            } else {
                vec![]
            },
            // see comment on branch names in cover letter event creation
            if let Some(branch_name) = branch_name {
                if thread_event_id.is_none() {
                    vec![Tag::from(Nip34Tag::BranchName(branch_name))]
                } else {
                    vec![]
                }
            } else {
                vec![]
            },
            // whilst it is in nip34 draft to tag the maintainers
            // I'm not sure it is a good idea because if they are
            // interested in all patches then their specialised
            // client should subscribe to patches tagged with the
            // repo reference. maintainers of large repos will not
            // be interested in every patch.
            repo_ref
                .members_for_announcement_tags()
                .iter()
                .map(|pk| Tag::public_key(*pk))
                .collect(),
            vec![
                // a fallback is now in place to extract this from the patch
                Tag::from(Nip34Tag::Commit(*commit)),
                // this is required as patches cannot be relied upon to include the 'base
                // commit'
                Tag::from(Nip34Tag::ParentCommit(commit_parent)),
                // this is required to ensure the commit id matches
                Tag::from(Nip34Tag::CommitPgpSig(
                    git_repo
                        .extract_commit_pgp_signature(commit)
                        .unwrap_or_default(),
                )),
                // removing description tag will not cause anything to break
                Tag::from(Nip34Tag::Description(
                    git_repo.get_commit_message(commit)?.to_string(),
                )),
                Tag::parse(
                    [
                        vec!["author".to_string()],
                        git_repo.get_commit_author(commit)?,
                    ]
                    .concat(),
                )
                .expect("valid author tag"),
                // this is required to ensure the commit id matches
                Tag::parse(
                    [
                        vec!["committer".to_string()],
                        git_repo.get_commit_comitter(commit)?,
                    ]
                    .concat(),
                )
                .expect("valid committer tag"),
            ],
            patch_content_tags,
        ]
        .concat(),
    );

    let builder = EventBuilder::new(
        nostr::event::Kind::GitPatch,
        git_repo
            .make_patch_from_commit(commit, &series_count)
            .context(format!("failed to make patch for commit {commit}"))?,
    )
    .tags(patch_tags);
    let builder = if let Some(created_at) = created_at {
        builder.custom_created_at(created_at)
    } else {
        builder
    };
    sign_event(
        builder,
        signer,
        if let Some((n, total)) = series_count {
            format!("commit {n}/{total}")
        } else {
            "commit 1/1".to_string()
        },
    )
    .await
    .context("failed to sign event")
}

#[derive(Debug, PartialEq)]
pub enum EventRefType {
    Root,
    Reply,
    Quote,
}

pub fn event_tag_from_nip19_or_hex(
    reference: &str,
    reference_name: &str,
    ref_type: EventRefType,
    allow_npub_reference: bool,
    prompt_for_correction: bool,
) -> Result<nostr::prelude::Tag> {
    let mut bech32 = reference.to_string();
    loop {
        if bech32.is_empty() {
            bech32 = Interactor::default().input(
                PromptInputParms::default().with_prompt(format!("{reference_name} reference")),
            )?;
        }
        let marker = match ref_type {
            EventRefType::Root => Some(Marker::Root),
            EventRefType::Reply => Some(Marker::Reply),
            EventRefType::Quote => None,
        };
        if let Ok(nip19) = Nip19::from_bech32(&bech32) {
            match nip19 {
                Nip19::Event(n) => {
                    if ref_type == EventRefType::Quote {
                        break Ok(Tag::parse(["q", &n.event_id.to_hex()]).expect("valid q tag"));
                    }
                    break Ok(Tag::from(Nip10Tag::Event {
                        id: n.event_id,
                        relay_hint: n.relays.first().cloned(),
                        marker,
                        public_key: None,
                    }));
                }
                Nip19::EventId(id) => {
                    if ref_type == EventRefType::Quote {
                        break Ok(Tag::parse(["q", &id.to_hex()]).expect("valid q tag"));
                    }
                    break Ok(Tag::from(Nip10Tag::Event {
                        id,
                        relay_hint: None,
                        marker,
                        public_key: None,
                    }));
                }
                Nip19::Coordinate(coordinate) => {
                    break Ok(Tag::from(Nip01Tag::Coordinate {
                        coordinate: coordinate.coordinate,
                        relay_hint: coordinate.relays.first().cloned(),
                    }));
                }
                Nip19::Profile(profile) if allow_npub_reference => {
                    break Ok(Tag::public_key(profile.public_key));
                }
                Nip19::Pubkey(public_key) if allow_npub_reference => {
                    break Ok(Tag::public_key(public_key));
                }
                _ => {}
            }
        }
        if let Ok(id) = nostr::prelude::EventId::from_str(&bech32) {
            if ref_type == EventRefType::Quote {
                break Ok(Tag::parse(["q", &id.to_hex()]).expect("valid q tag"));
            }
            break Ok(Tag::from(Nip10Tag::Event {
                id,
                relay_hint: None,
                marker,
                public_key: None,
            }));
        }
        if prompt_for_correction {
            eprintln!("not a valid {reference_name} event reference");
        } else {
            bail!(format!("not a valid {reference_name} event reference"));
        }

        bech32 = String::new();
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn generate_unsigned_pr_or_update_event(
    git_repo: &Repo,
    repo_ref: &RepoRef,
    signing_public_key: &PublicKey,
    root_proposal: Option<&Event>,
    title_description_overide: &Option<(String, String)>,
    tip: &Sha1Hash,
    first_commit: &Sha1Hash,
    merge_base: Option<&Sha1Hash>,
    proposal_metadata: &crate::push::ProposalMetadata,
    clone_url_hint: &[&str],
    mentions: &[nostr::prelude::Tag],
    git_repo_path: Option<&Path>,
    ordering_reference: Option<&Event>,
) -> Result<UnsignedEvent> {
    let root_patch_cover_letter = if let Some(root_proposal) = root_proposal {
        if root_proposal.kind.eq(&Kind::GitPatch) {
            Some(event_to_cover_letter(root_proposal)?)
        } else {
            None
        }
    } else {
        None
    };

    let title = if let Some((title, _)) = &title_description_overide {
        title.clone()
    } else if let Some(cl) = &root_patch_cover_letter {
        cl.title.clone()
    } else {
        git_repo.get_commit_message_summary(first_commit)?
    };

    let description = if let Some((_, description)) = &title_description_overide {
        description.clone()
    } else if let Some(cl) = &root_patch_cover_letter {
        cl.description.clone()
    } else {
        let mut description = git_repo
            .get_commit_message(first_commit)?
            .trim()
            .to_string();
        if let Some(remaining_description) = description.strip_prefix(&title) {
            description = remaining_description.trim().to_string();
        }
        description
    };

    let root_commit = git_repo
        .get_root_commit()
        .context("failed to get root commit of the repository")?;

    let pr_update_specific_tags = |root_proposal: &Event| {
        vec![
            Tag::parse(["alt", "git Pull Request Update"]).expect("valid alt tag"),
            Tag::parse(["E", &root_proposal.id.to_hex()]).expect("valid E tag"),
            Tag::parse(["P", &root_proposal.pubkey.to_hex()]).expect("valid P tag"),
        ]
    };
    let pr_specific_tags = || {
        [
            vec![
                Tag::from(Nip34Tag::Subject(title.clone())),
                Tag::parse(["alt", &format!("git Pull Request: {}", title.clone())])
                    .expect("valid alt tag"),
            ],
            if let Some(cl) = &root_patch_cover_letter {
                vec![
                    Tag::parse(["e", &root_proposal.unwrap().id.to_hex()]).expect("valid e tag"),
                    Tag::from(Nip34Tag::BranchName(
                        cl.branch_name_without_id_or_prefix.clone(),
                    )),
                    Tag::public_key(root_proposal.unwrap().pubkey),
                ]
            } else if let Some(branch_name) =
                proposal_branch_name(git_repo, proposal_metadata.branch_name.as_deref())
            {
                vec![Tag::from(Nip34Tag::BranchName(branch_name))]
            } else {
                vec![]
            },
        ]
        .concat()
    };

    let merge_base_tag = if let Some(merge_base) = merge_base {
        vec![Tag::from(Nip34Tag::MergeBase(*merge_base))]
    } else {
        vec![]
    };

    let proposal_metadata_tags = if root_proposal.is_none() {
        make_proposal_metadata_tags(proposal_metadata)
    } else {
        vec![]
    };

    // NIP-21 mention tags from PR description content (only for new PRs, not
    // updates)
    let is_pr_update = root_proposal.is_some() && root_patch_cover_letter.is_none();
    let content_mention_tags = if is_pr_update {
        vec![]
    } else {
        tags_from_content(&description, git_repo_path).await?
    };

    let all_tags = crate::content_tags::dedup_tags(
        [
            repo_ref
                .members_for_announcement_tags()
                .iter()
                .map(|m| {
                    Tag::from(Nip01Tag::Coordinate {
                        coordinate: Coordinate {
                            kind: nostr::prelude::Kind::GitRepoAnnouncement,
                            public_key: *m,
                            identifier: repo_ref.identifier.to_string(),
                        },
                        relay_hint: repo_ref.relays.first().cloned(),
                    })
                })
                .collect::<Vec<Tag>>(),
            mentions.to_vec(),
            if let Some(root_proposal) = root_proposal {
                if root_patch_cover_letter.is_none() {
                    pr_update_specific_tags(root_proposal)
                } else {
                    pr_specific_tags()
                }
            } else {
                pr_specific_tags()
            },
            vec![
                Tag::from(Nip34Tag::Reference(root_commit)),
                Tag::from(Nip34Tag::CurrentCommit(*tip)),
                Tag::parse(
                    [
                        vec!["clone".to_string()],
                        clone_url_hint
                            .iter()
                            .map(|s| s.to_string())
                            .collect::<Vec<String>>(),
                    ]
                    .concat(),
                )
                .expect("valid clone tag"),
            ],
            merge_base_tag,
            proposal_metadata_tags,
            repo_ref
                .members_for_announcement_tags()
                .iter()
                .map(|pk| Tag::public_key(*pk))
                .collect(),
            content_mention_tags,
        ]
        .concat(),
    );

    let builder = if is_pr_update {
        EventBuilder::new(KIND_PULL_REQUEST_UPDATE, "")
    } else {
        EventBuilder::new(KIND_PULL_REQUEST, description)
    }
    .tags(all_tags);
    if ordering_reference.is_some() {
        crate::event_ordering::finalize_ordered_unsigned(
            builder,
            *signing_public_key,
            ordering_reference,
            crate::event_ordering::OrderingPolicy::StrictlyLater,
        )
    } else {
        Ok(builder.finalize_unsigned(*signing_public_key))
    }
}

fn make_proposal_metadata_tags(metadata: &crate::push::ProposalMetadata) -> Vec<Tag> {
    let mut tags = vec![];
    if let Some(target_branch) = &metadata.target_branch {
        tags.push(Tag::parse(["b", target_branch]).expect("valid target branch tag"));
    }
    tags
}

/// The `branch-name` tag value for a branch or ref name: without
/// `refs/heads/` and `pr/`. Keep the full name for push lookup. `None` for
/// default branch names.
fn branch_name_tag_value(name: &str) -> Option<String> {
    let name = name.strip_prefix("refs/heads/").unwrap_or(name);
    if ["main", "master", "origin/main", "origin/master"].contains(&name) {
        return None;
    }
    Some(name.strip_prefix("pr/").unwrap_or(name).to_owned())
}

/// The `branch-name` tag value for proposal events. It comes from
/// `branch_name` when given, such as the pushed `pr/` ref, and else from the
/// checked-out branch.
fn proposal_branch_name(git_repo: &Repo, branch_name: Option<&str>) -> Option<String> {
    match branch_name {
        Some(name) => branch_name_tag_value(name),
        None => branch_name_tag_value(&git_repo.get_checked_out_branch_name().ok()?),
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub async fn generate_cover_letter_and_patch_events(
    cover_letter_title_description: Option<(String, String)>,
    git_repo: &Repo,
    commits: &[Sha1Hash],
    signer: &Arc<crate::NgitSigner>,
    repo_ref: &RepoRef,
    root_proposal_id: &Option<String>,
    mentions: &[nostr::prelude::Tag],
    branch_name: Option<&str>,
    ordering_reference: Option<&Event>,
) -> Result<Vec<nostr::prelude::Event>> {
    let git_repo_path = git_repo.get_path().ok();
    let branch_name = proposal_branch_name(git_repo, branch_name);
    let root_commit = git_repo
        .get_root_commit()
        .context("failed to get root commit of the repository")?;

    let mut events = vec![];
    // Give the whole series one timestamp so signing across a wall-clock
    // second cannot split it. Advance revisions for interoperability with
    // clients that omit the lower-ID tie-break when selecting the latest tip.
    let now = Timestamp::now();
    let created_at =
        crate::event_ordering::strictly_later_timestamp(ordering_reference, now)?.unwrap_or(now);

    if let Some((title, description)) = cover_letter_title_description {
        // NIP-21 mention tags from cover letter title and description
        let cover_letter_text = format!("{title}\n\n{description}");
        let cover_letter_content_tags =
            tags_from_content(&cover_letter_text, git_repo_path).await?;

        let cover_letter_tags = crate::content_tags::dedup_tags(
            [
                repo_ref
                    .maintainers
                    .iter()
                    .map(|m| {
                        Tag::from(Nip01Tag::Coordinate {
                            coordinate: Coordinate {
                                kind: nostr::prelude::Kind::GitRepoAnnouncement,
                                public_key: *m,
                                identifier: repo_ref.identifier.to_string(),
                            },
                            relay_hint: repo_ref.relays.first().cloned(),
                        })
                    })
                    .collect::<Vec<Tag>>(),
                vec![
                    Tag::from(Nip34Tag::Reference(root_commit)),
                    Tag::hashtag("cover-letter"),
                    Tag::parse(["alt", &format!("git patch cover letter: {}", title.clone())])
                        .expect("valid alt tag"),
                ],
                if let Some(event_ref) = root_proposal_id.clone() {
                    vec![
                        Tag::hashtag("root"),
                        Tag::hashtag("root-revision"),
                        // TODO check if id is for a root proposal (perhaps its for an issue?)
                        event_tag_from_nip19_or_hex(
                            &event_ref,
                            "proposal",
                            EventRefType::Reply,
                            false,
                            false,
                        )?,
                    ]
                } else {
                    vec![Tag::hashtag("root")]
                },
                mentions.to_vec(),
                // this is not strictly needed but makes for prettier branch names
                // eventually a prefix will be needed of the event id to stop 2 proposals with the
                // same name colliding a change like this, or the removal of this
                // tag will require the actual branch name to be tracked so pulling
                // and pushing still work
                if let Some(branch_name) = &branch_name {
                    vec![Tag::from(Nip34Tag::BranchName(branch_name.clone()))]
                } else {
                    vec![]
                },
                repo_ref
                    .maintainers
                    .iter()
                    .map(|pk| Tag::public_key(*pk))
                    .collect(),
                cover_letter_content_tags,
            ]
            .concat(),
        );

        let builder = EventBuilder::new(
            nostr::event::Kind::GitPatch,
            format!(
                "From {} Mon Sep 17 00:00:00 2001\nSubject: [PATCH 0/{}] {title}\n\n{description}",
                commits.last().unwrap(),
                commits.len()
            ),
        )
        .tags(cover_letter_tags);
        let builder = builder.custom_created_at(created_at);
        events.push(
            sign_event(builder, signer, format!("commit 0/{}", commits.len()))
                .await
                .context("failed to create cover-letter event")?,
        );
    }

    for (i, commit) in commits.iter().enumerate() {
        events.push(
            generate_patch_event_at(
                git_repo,
                &root_commit,
                commit,
                events.first().map(|event| event.id),
                signer,
                repo_ref,
                events.last().map(|e| e.id),
                if events.is_empty() && commits.len().eq(&1) {
                    None
                } else {
                    Some(((i + 1).try_into()?, commits.len().try_into()?))
                },
                if events.is_empty() {
                    branch_name.clone()
                } else {
                    None
                },
                root_proposal_id,
                if events.is_empty() { mentions } else { &[] },
                Some(created_at),
            )
            .await
            .context("failed to generate patch event")?,
        );
    }
    Ok(events)
}

pub struct CoverLetter {
    pub title: String,
    pub description: String,
    pub branch_name_without_id_or_prefix: String,
    pub event_id: Option<nostr::prelude::EventId>,
}

impl CoverLetter {
    pub fn get_branch_name_with_pr_prefix_and_shorthand_id(&self) -> Result<String> {
        Ok(format!(
            "pr/{}({})",
            self.branch_name_without_id_or_prefix,
            &self
                .event_id
                .context("proposal root event_id must be know to get it's branch name")?
                .to_hex()
                .as_str()[..8],
        ))
    }
}
pub fn event_is_cover_letter(event: &nostr::prelude::Event) -> bool {
    // TODO: look for Subject:[ PATCH 0/n ] but watch out for:
    //   [PATCH v1 0/n ] or
    //   [PATCH subsystem v2 0/n ]
    event_is_patch_set_root(event) && has_hashtag(event, &["cover-letter"])
}

pub fn commit_msg_from_patch(patch: &nostr::prelude::Event) -> Result<String> {
    if let Ok(msg) = tag_value(patch, "description") {
        Ok(msg)
    } else {
        let (_, commit_msg) = patch
            .content
            .split_once("] ")
            .context("event is not formatted as a patch or cover letter")?;
        let commit_msg = commit_msg
            .split_once("\ndiff --git")
            .map_or(commit_msg, |(message, _)| message);
        Ok(commit_msg.to_string())
    }
}

pub fn commit_msg_from_patch_oneliner(patch: &nostr::prelude::Event) -> Result<String> {
    Ok(commit_msg_from_patch(patch)?
        .split('\n')
        .next()
        .unwrap_or_default()
        .to_string())
}

pub fn event_to_cover_letter(event: &nostr::prelude::Event) -> Result<CoverLetter> {
    if !event.kind.eq(&KIND_PULL_REQUEST) && !event_is_patch_set_root(event) {
        bail!("event is not a patch set root event (root patch or cover letter)")
    }

    let (title, description) = if event.kind.eq(&KIND_PULL_REQUEST) {
        (
            tag_value(event, "subject").unwrap_or("untitled".to_owned()),
            event.content.clone(),
        )
    } else {
        let commit_msg = commit_msg_from_patch(event)?;
        let (title, description) = commit_msg
            .split_once('\n')
            .unwrap_or((commit_msg.as_str(), ""));
        (title.to_string(), description.trim().to_string())
    };

    Ok(CoverLetter {
        title: title.clone(),
        description,
        branch_name_without_id_or_prefix: if let Ok(name) = tag_value(event, "branch-name") {
            if !name.eq("main") && !name.eq("master") {
                safe_branch_name_for_pr(&name)
            } else {
                safe_branch_name_for_pr(&title)
            }
        } else {
            safe_branch_name_for_pr(&title)
        },
        event_id: Some(event.id),
    })
}

fn safe_branch_name_for_pr(s: &str) -> String {
    s.replace(' ', "-")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c.eq(&'/') {
                c
            } else {
                '-'
            }
        })
        .take(60)
        .collect()
}

pub fn get_pr_tip_event_or_most_recent_patch_with_ancestors(
    mut proposal_events: Vec<nostr::prelude::Event>,
) -> Result<Vec<nostr::prelude::Event>> {
    proposal_events.sort_by_key(|e| e.created_at);

    let youngest = proposal_events.last().context("no proposal events found")?;

    let events_with_youngest_created_at: Vec<&nostr::prelude::Event> = proposal_events
        .iter()
        .filter(|p| p.created_at.eq(&youngest.created_at))
        .collect();

    let mut res = vec![];

    let mut event_id_to_search = events_with_youngest_created_at
        .clone()
        .iter()
        .find(|p| {
            !events_with_youngest_created_at.iter().any(|p2| {
                if let Ok(reply_to) = get_event_parent_id(p2) {
                    reply_to.eq(&p.id.to_string())
                } else {
                    false
                }
            })
        })
        .context("failed to find events_with_youngest_created_at")?
        .id
        .to_string();

    while let Some(event) = proposal_events
        .iter()
        .find(|e| e.id.to_string().eq(&event_id_to_search))
    {
        res.push(event.clone());
        if [KIND_PULL_REQUEST, KIND_PULL_REQUEST_UPDATE].contains(&event.kind)
            || event_is_patch_set_root(event)
        {
            break;
        }
        event_id_to_search = get_event_parent_id(event).unwrap_or_default();
    }
    Ok(res)
}

fn get_event_parent_id(event: &nostr::prelude::Event) -> Result<String> {
    Ok(if let Some(reply_tag) = event
        .tags
        .iter()
        .find(|t| t.as_slice().len().gt(&3) && t.as_slice()[3].eq("reply"))
    {
        reply_tag
    } else {
        event
            .tags
            .iter()
            .find(|t| t.as_slice().len().gt(&3) && t.as_slice()[3].eq("root"))
            .context("no reply or root e tag present".to_string())?
    }
    .as_slice()[1]
        .clone())
}

/// Whether the event's `branch-name` tag was written for `branch_name`, such
/// as `pr/fix_typo`. The tag keeps characters such as `_` and `.`, which the
/// cover letter's branch name replaces with `-`.
fn branch_name_tag_matches(event: &Event, branch_name: &str) -> bool {
    let Some(name) = branch_name.strip_prefix("pr/") else {
        return false;
    };
    tag_value(event, "branch-name").is_ok_and(|tag| tag == name)
}

pub fn is_event_proposal_root_for_branch(
    e: &Event,
    branch_name_or_refstr: &str,
    logged_in_user: Option<&PublicKey>,
) -> Result<bool> {
    let branch_name = branch_name_or_refstr
        .strip_prefix("refs/heads/")
        .unwrap_or(branch_name_or_refstr);
    Ok(event_to_cover_letter(e).is_ok_and(|cl| {
        (logged_in_user.is_some_and(|public_key| e.pubkey.eq(public_key))
            && (branch_name.eq(&format!("pr/{}", cl.branch_name_without_id_or_prefix))
                || branch_name_tag_matches(e, branch_name)))
            || cl
                .get_branch_name_with_pr_prefix_and_shorthand_id()
                .is_ok_and(|s| s.eq(branch_name))
    }) && (
        // If we wanted to treat to list Pull Requests that revise a Patch we would do this:
        // Note: whilst this the the case elsewhere event_is_revision_root is used, there is more to
        //       think about here?
        // e.kind.eq(&KIND_PULL_REQUEST) ||
        !event_is_revision_root(e)
    ))
}

/// Process hashtag labels (`#t` namespace) from a pre-fetched set of kind-1985
/// events.
///
/// Labels come from two sources, both subject to the same permission check:
///
/// 1. `t` tags on the event itself (self-reported by the event author).
/// 2. NIP-32 kind-1985 label events in `label_events` that reference `event`
///    via a lowercase `e` tag and carry `["L", "#t"]` + `["l", "<value>",
///    "#t"]` tags.
///
/// A label is only applied when the author of the source event is either the
/// author of `event` itself or a confirmed repository member (maintainer or
/// moderator).
///
/// Labels are additive — all valid label events contribute; there is no
/// "latest wins" replacement semantics.
pub fn process_labels(event: &Event, repo_ref: &RepoRef, label_events: &[Event]) -> Vec<String> {
    let authorized_members = repo_ref.confirmed_members();
    let is_permitted = |pubkey: &PublicKey| -> bool {
        pubkey.eq(&event.pubkey) || authorized_members.contains(pubkey)
    };

    // 1. Inline `t` tags on the event itself.
    let mut labels: Vec<String> = if is_permitted(&event.pubkey) {
        event
            .tags
            .iter()
            .filter(|t| {
                let s = t.as_slice();
                s.len() >= 2 && s[0].eq("t")
            })
            .map(|t| t.as_slice()[1].clone())
            .collect()
    } else {
        vec![]
    };

    // 2. External NIP-32 kind-1985 label events (`#t` namespace).
    //
    // A valid label event must:
    //   - be kind 1985
    //   - reference `event` via a lowercase `e` tag
    //   - have `["L", "#t"]` (namespace declaration)
    //   - have at least one `["l", "<value>", "#t"]` tag
    //   - be authored by a permitted pubkey
    let event_id_str = event.id.to_string();
    for label_event in label_events {
        if !label_event.kind.eq(&KIND_LABEL) {
            continue;
        }
        if !is_permitted(&label_event.pubkey) {
            continue;
        }
        // Must reference our event via a lowercase `e` tag.
        let references_event = label_event.tags.iter().any(|t| {
            let s = t.as_slice();
            s.len() >= 2 && s[0].eq("e") && s[1].eq(&event_id_str)
        });
        if !references_event {
            continue;
        }
        // Must declare the `#t` namespace.
        let has_namespace = label_event.tags.iter().any(|t| {
            let s = t.as_slice();
            s.len() >= 2 && s[0].eq("L") && s[1].eq("#t")
        });
        if !has_namespace {
            continue;
        }
        // Collect all `["l", "<value>", "#t"]` labels from this event.
        for tag in label_event.tags.iter() {
            let s = tag.as_slice();
            if s.len() >= 3 && s[0].eq("l") && s[2].eq("#t") && !s[1].is_empty() {
                let label = s[1].clone();
                if !labels.contains(&label) {
                    labels.push(label);
                }
            }
        }
    }

    labels
}

/// Process the effective subject/title override for `event` from a pre-fetched
/// set of kind-1985 events.
///
/// Subject overrides use the `#subject` namespace:
///   `["L", "#subject"]` + `["l", "<new title>", "#subject"]`
///
/// Unlike hashtag labels, subject overrides are replaceable-style: only the
/// latest authorised event wins, with tiebreak by lexicographically lower
/// event ID as required by NIP-01.
///
/// Only the author of `event` or a confirmed repository member (maintainer
/// or moderator) may set the subject. Returns `None` when no valid subject
/// override exists.
pub fn process_subject(
    event: &Event,
    repo_ref: &RepoRef,
    label_events: &[Event],
) -> Option<String> {
    let winner = subject_event(event, repo_ref, label_events)?;

    // Extract the subject value from the winning event.
    winner.tags.iter().find_map(|t| {
        let s = t.as_slice();
        if s.len() >= 3 && s[0].eq("l") && s[2].eq("#subject") && !s[1].is_empty() {
            Some(s[1].clone())
        } else {
            None
        }
    })
}

/// Select the authorized subject override used by both readers and writers.
pub fn subject_event<'a>(
    event: &Event,
    repo_ref: &RepoRef,
    label_events: &'a [Event],
) -> Option<&'a Event> {
    let authorized_members = repo_ref.confirmed_members();
    let is_permitted = |pubkey: &PublicKey| -> bool {
        pubkey.eq(&event.pubkey) || authorized_members.contains(pubkey)
    };

    let event_id_str = event.id.to_string();

    // Find the NIP-01 winner: latest created_at, then lower event ID.
    crate::event_ordering::latest_event(label_events.iter().filter(|le| {
        if !le.kind.eq(&KIND_LABEL) {
            return false;
        }
        if !is_permitted(&le.pubkey) {
            return false;
        }
        // Must reference our event via a lowercase `e` tag.
        let references_event = le.tags.iter().any(|t| {
            let s = t.as_slice();
            s.len() >= 2 && s[0].eq("e") && s[1].eq(&event_id_str)
        });
        if !references_event {
            return false;
        }
        // Must declare the `#subject` namespace.
        let has_namespace = le.tags.iter().any(|t| {
            let s = t.as_slice();
            s.len() >= 2 && s[0].eq("L") && s[1].eq("#subject")
        });
        if !has_namespace {
            return false;
        }
        // Must have at least one non-empty `["l", "<value>", "#subject"]` tag.
        le.tags.iter().any(|t| {
            let s = t.as_slice();
            s.len() >= 3 && s[0].eq("l") && s[2].eq("#subject") && !s[1].is_empty()
        })
    }))
}

/// Compute both the effective hashtag labels and the subject/title override for
/// `event` from a pre-fetched set of kind-1985 events.
///
/// This is the primary entry point: callers should fetch label events once
/// (covering both `#t` and `#subject` namespaces) and pass them here to get
/// both results in a single pass.
///
/// Returns `(labels, subject_override)` where `subject_override` is `None`
/// when no authorised `#subject` label exists.
pub fn get_labels_and_subject(
    event: &Event,
    repo_ref: &RepoRef,
    label_events: &[Event],
) -> (Vec<String>, Option<String>) {
    (
        process_labels(event, repo_ref, label_events),
        process_subject(event, repo_ref, label_events),
    )
}

/// Compatibility wrapper — returns only the hashtag labels.
///
/// Prefer [`get_labels_and_subject`] when the subject override is also needed.
pub fn get_labels(event: &Event, repo_ref: &RepoRef, label_events: &[Event]) -> Vec<String> {
    process_labels(event, repo_ref, label_events)
}

/// Drop label events that carry a valid NIP-09 deletion.
///
/// A kind-5 deletion removes a kind-1985 label event only when the deleter
/// is the label event's own author and the deletion references the label
/// event's ID in an `e` tag. Anything else — a deletion by a third party,
/// one referencing another event, or a non-deletion kind — is ignored, so
/// labels stay additive unless explicitly and validly deleted. Deletion is
/// whole-event granularity: every label carried by a deleted event goes
/// with it; callers that remove a single value republish the survivors.
#[must_use]
pub fn apply_label_deletions(label_events: Vec<Event>, deletion_events: &[Event]) -> Vec<Event> {
    let deleted = deletion_events
        .iter()
        .filter(|event| event.kind == Kind::EventDeletion)
        .flat_map(|event| event.tags.event_ids().map(|id| (event.pubkey, id)))
        .collect::<std::collections::HashSet<_>>();
    label_events
        .into_iter()
        .filter(|label| !deleted.contains(&(label.pubkey, label.id)))
        .collect()
}

/// The effective cover note for `event`, selected from a pre-fetched set of
/// kind-1624 events.
///
/// A cover note is a markdown body attached to a PR, patch or issue by its
/// author or a confirmed repository member (maintainer or moderator). Only
/// the latest authorised event wins
/// (replaceable semantics: newest `created_at`, tiebreak by lexicographically
/// lower event ID). Events authored by other pubkeys are ignored.
///
/// Returns `None` when no valid cover note exists.
pub fn process_cover_note(
    event: &Event,
    repo_ref: &RepoRef,
    cover_note_events: &[Event],
) -> Option<(Event, bool)> {
    let authorized_members = repo_ref.confirmed_members();
    let is_permitted = |pubkey: &PublicKey| -> bool {
        pubkey.eq(&event.pubkey) || authorized_members.contains(pubkey)
    };

    let event_id_str = event.id.to_string();

    // Find the NIP-01 winner: latest created_at, then lower event ID.
    let winner = crate::event_ordering::latest_event(cover_note_events.iter().filter(|cn| {
        if !cn.kind.eq(&KIND_COVER_NOTE) {
            return false;
        }
        if !is_permitted(&cn.pubkey) {
            return false;
        }
        // Must reference our event via a lowercase `e` tag.
        cn.tags.iter().any(|t| {
            let s = t.as_slice();
            s.len() >= 2 && s[0].eq("e") && s[1].eq(&event_id_str)
        })
    }))?;

    // True when the cover note author differs from the original event author
    // (i.e. a maintainer wrote it, not the PR/issue author).
    let by_different_author = winner.pubkey != event.pubkey;
    Some((winner.clone(), by_different_author))
}

pub fn get_status(
    proposal: &Event,
    repo_ref: &RepoRef,
    all_status_in_repo: &[Event],
    all_pr_roots_in_repo: &[Event],
) -> Kind {
    // per NIP-34 a status is valid from the root event's author or an
    // authorized repository member: confirmed moderators count alongside
    // confirmed maintainers
    let authorized_members = repo_ref.confirmed_members();
    let get_direct_status = |proposal: &Event| {
        if let Some(e) =
            crate::event_ordering::latest_event(all_status_in_repo.iter().filter(|e| {
                status_kinds().contains(&e.kind)
                    && e.tags.iter().any(|t| {
                        t.as_slice().len() > 1 && t.as_slice()[1].eq(&proposal.id.to_string())
                    })
                    && (proposal.pubkey.eq(&e.pubkey) || authorized_members.contains(&e.pubkey))
            }))
        {
            e.kind
        } else {
            Kind::GitStatusOpen
        }
    };
    // Only the signers whose revisions are read into the patch's history may
    // upgrade it. Anyone else's PR naming the patch does not speak for it.
    let confirmed_maintainers = repo_ref.confirmed_maintainers();
    let is_proposal_pr_revision_of_patch = |proposal: &Event, patch: &Event| {
        proposal.kind.eq(&KIND_PULL_REQUEST)
            && (proposal.pubkey == patch.pubkey || confirmed_maintainers.contains(&proposal.pubkey))
            && proposal.tags.clone().into_iter().any(|t| {
                t.as_slice().len() > 1
                    && t.as_slice()[0].eq("e")
                    && t.as_slice()[1].eq(&patch.id.to_string())
            })
    };

    let direct_status = get_direct_status(proposal);
    if direct_status.eq(&Kind::GitStatusClosed) && proposal.kind.eq(&Kind::GitPatch) {
        if let Some(pr_revision) = all_pr_roots_in_repo
            .iter()
            .find(|p| is_proposal_pr_revision_of_patch(p, proposal))
        {
            get_direct_status(pr_revision)
        } else {
            direct_status
        }
    } else {
        direct_status
    }
}

pub async fn identify_clone_urls_for_oids_from_pr_pr_update_events(
    oids: Vec<&String>,
    git_repo: &Repo,
    repo_ref: &RepoRef,
) -> Result<HashMap<String, Vec<String>>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();

    let open_and_draft_proposals = get_open_or_draft_proposals(git_repo, repo_ref).await?;

    for (_, (_, events, _)) in open_and_draft_proposals {
        for event in events {
            if [KIND_PULL_REQUEST, KIND_PULL_REQUEST_UPDATE].contains(&event.kind) {
                if let Ok(c) = tag_value(&event, "c") {
                    if oids.contains(&&c) {
                        for tag in event.tags.as_slice() {
                            if tag.kind() == "clone" {
                                for clone_url in tag.as_slice().iter().skip(1) {
                                    map.entry(c.clone()).or_default().push(clone_url.clone());
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(map)
}

#[cfg(test)]
mod tests {
    use nostr::event::FinalizeEvent;

    use super::*;

    #[test]
    fn proposal_metadata_uses_indexable_target_tag() -> Result<()> {
        let metadata = crate::push::ProposalMetadata {
            target_branch: Some("release/2.x".to_string()),
            explicit_base: None,
            branch_name: None,
        };
        let tags = make_proposal_metadata_tags(&metadata);

        assert!(
            tags.iter()
                .any(|tag| tag.as_slice() == ["b", "release/2.x"])
        );
        assert!(tags.iter().all(|tag| tag.kind() != "s"));
        Ok(())
    }

    #[test]
    fn proposal_markers_are_read_only_from_hashtags() -> Result<()> {
        let keys = nostr::prelude::Keys::generate();
        let patch = |tags: Vec<Tag>| {
            EventBuilder::new(Kind::GitPatch, "")
                .tags(tags)
                .finalize(&keys)
        };

        let marked = patch(vec![
            Tag::hashtag("root"),
            Tag::hashtag("root-revision"),
            Tag::hashtag("cover-letter"),
        ])?;
        assert!(event_is_patch_set_root(&marked));
        assert!(event_is_revision_root(&marked));
        assert!(event_is_cover_letter(&marked));
        assert!(event_is_revision_root(&patch(vec![Tag::hashtag(
            "revision-root"
        )])?));

        // The same values under another tag name describe something else.
        let unmarked = patch(vec![
            Tag::parse(["branch-name", "root"])?,
            Tag::parse(["description", "revision-root"])?,
            Tag::parse(["alt", "cover-letter"])?,
        ])?;
        assert!(!event_is_patch_set_root(&unmarked));
        assert!(!event_is_revision_root(&unmarked));
        assert!(!event_is_cover_letter(&unmarked));

        // A cover letter is still a series root.
        assert!(!event_is_cover_letter(&patch(vec![Tag::hashtag(
            "cover-letter"
        )])?));
        Ok(())
    }

    #[test]
    fn branch_name_tag_value_strips_ref_and_pr_prefixes() {
        assert_eq!(
            branch_name_tag_value("refs/heads/pr/detached").as_deref(),
            Some("detached")
        );
        assert_eq!(
            branch_name_tag_value("pr/feature").as_deref(),
            Some("feature")
        );
        assert_eq!(branch_name_tag_value("work").as_deref(), Some("work"));
    }

    #[test]
    fn branch_name_tag_value_skips_default_branches() {
        for name in [
            "main",
            "master",
            "origin/main",
            "origin/master",
            "refs/heads/main",
        ] {
            assert_eq!(branch_name_tag_value(name), None, "{name}");
        }
    }

    #[test]
    fn branch_name_tag_value_preserves_long_names() {
        let long = format!("pr/{}", "a".repeat(80));
        assert_eq!(
            branch_name_tag_value(&long).map(|name| name.len()),
            Some(80)
        );
    }

    mod get_commit_id_from_patch {
        use super::*;

        fn make_patch_event(commit: &str) -> Result<nostr::prelude::Event> {
            Ok(nostr::event::EventBuilder::new(
                nostr::event::Kind::GitPatch,
                format!("From {commit} Mon Sep 17 00:00:00 2001\nSubject: [PATCH 1/1] test\n\n"),
            )
            .tags([Tag::parse(["commit", commit]).expect("valid commit tag")])
            .finalize(&nostr::prelude::Keys::generate())?)
        }

        fn make_pr_event(tip_commit: &str) -> Result<nostr::prelude::Event> {
            Ok(
                nostr::event::EventBuilder::new(KIND_PULL_REQUEST, "PR description")
                    .tags([Tag::parse(["c", tip_commit]).expect("valid c tag")])
                    .finalize(&nostr::prelude::Keys::generate())?,
            )
        }

        fn make_pr_update_event(tip_commit: &str) -> Result<nostr::prelude::Event> {
            Ok(
                nostr::event::EventBuilder::new(KIND_PULL_REQUEST_UPDATE, "")
                    .tags([Tag::parse(["c", tip_commit]).expect("valid c tag")])
                    .finalize(&nostr::prelude::Keys::generate())?,
            )
        }

        #[test]
        fn returns_commit_tag_for_patch_event() -> Result<()> {
            let commit = "a".repeat(40);
            assert_eq!(
                get_commit_id_from_patch(&make_patch_event(&commit)?)?,
                commit,
            );
            Ok(())
        }

        #[test]
        fn returns_c_tag_for_pr_event() -> Result<()> {
            let commit = "b".repeat(40);
            assert_eq!(get_commit_id_from_patch(&make_pr_event(&commit)?)?, commit,);
            Ok(())
        }

        #[test]
        fn returns_c_tag_for_pr_update_event() -> Result<()> {
            let commit = "c".repeat(40);
            assert_eq!(
                get_commit_id_from_patch(&make_pr_update_event(&commit)?)?,
                commit,
            );
            Ok(())
        }

        #[test]
        fn rejects_mbox_id_with_invalid_utf8_boundary() -> Result<()> {
            let patch = nostr::event::EventBuilder::new(
                nostr::event::Kind::GitPatch,
                format!("From {}💣 Mon Sep 17 00:00:00 2001\n", "a".repeat(39)),
            )
            .finalize(&nostr::prelude::Keys::generate())?;

            assert!(get_commit_id_from_patch(&patch).is_err());
            Ok(())
        }
    }

    mod commit_msg_from_patch {
        use super::*;

        #[test]
        fn extracts_short_message_after_long_header() -> Result<()> {
            let patch = nostr::event::EventBuilder::new(
                nostr::event::Kind::GitPatch,
                concat!(
                    "From 9f8e7d6c5b4a39281706f5e4d3c2b1a099887766 Mon Sep 17 00:00:00 2001\n",
                    "From: A Contributor <contributor@example.com>\n",
                    "Date: Mon, 1 Sep 2026 12:00:00 +0000\n",
                    "Subject: [PATCH 3/46] Add Ditto social client\n",
                    "\n",
                    "diff --git a/apps.toml b/apps.toml\n",
                ),
            )
            .finalize(&nostr::prelude::Keys::generate())?;

            assert_eq!(commit_msg_from_patch(&patch)?, "Add Ditto social client\n");
            Ok(())
        }

        #[test]
        fn ignores_description_tag_without_value() -> Result<()> {
            let patch = nostr::event::EventBuilder::new(
                nostr::event::Kind::GitPatch,
                "Subject: [PATCH] safe fallback\n",
            )
            .tags([Tag::parse(["description"])?])
            .finalize(&nostr::prelude::Keys::generate())?;

            assert_eq!(commit_msg_from_patch(&patch)?, "safe fallback\n");
            Ok(())
        }
    }

    mod event_to_cover_letter {
        use super::*;

        fn generate_cover_letter(title: &str, description: &str) -> Result<nostr::prelude::Event> {
            Ok(nostr::event::EventBuilder::new(
                nostr::event::Kind::GitPatch,
                format!("From ea897e987ea9a7a98e7a987e97987ea98e7a3334 Mon Sep 17 00:00:00 2001\nSubject: [PATCH 0/2] {title}\n\n{description}"),
                )
            .tags([
                    Tag::hashtag("cover-letter"),
                    Tag::hashtag("root"),
                ],
            )
            .finalize(&nostr::prelude::Keys::generate())?)
        }

        #[test]
        fn basic_title() -> Result<()> {
            assert_eq!(
                event_to_cover_letter(&generate_cover_letter("the title", "description here")?)?
                    .title,
                "the title",
            );
            Ok(())
        }

        #[test]
        fn basic_description() -> Result<()> {
            assert_eq!(
                event_to_cover_letter(&generate_cover_letter("the title", "description here")?)?
                    .description,
                "description here",
            );
            Ok(())
        }

        #[test]
        fn description_trimmed() -> Result<()> {
            assert_eq!(
                event_to_cover_letter(&generate_cover_letter(
                    "the title",
                    " \n \ndescription here\n\n "
                )?)?
                .description,
                "description here",
            );
            Ok(())
        }

        #[test]
        fn multi_line_description() -> Result<()> {
            assert_eq!(
                event_to_cover_letter(&generate_cover_letter(
                    "the title",
                    "description here\n\nmore here\nmore"
                )?)?
                .description,
                "description here\n\nmore here\nmore",
            );
            Ok(())
        }

        #[test]
        fn new_lines_in_title_forms_part_of_description() -> Result<()> {
            assert_eq!(
                event_to_cover_letter(&generate_cover_letter(
                    "the title\nwith new line",
                    "description here\n\nmore here\nmore"
                )?)?
                .title,
                "the title",
            );
            assert_eq!(
                event_to_cover_letter(&generate_cover_letter(
                    "the title\nwith new line",
                    "description here\n\nmore here\nmore"
                )?)?
                .description,
                "with new line\n\ndescription here\n\nmore here\nmore",
            );
            Ok(())
        }

        #[test]
        fn malformed_root_returns_error() -> Result<()> {
            let patch = nostr::event::EventBuilder::new(
                nostr::event::Kind::GitPatch,
                "malformed patch content",
            )
            .tags([Tag::hashtag("root")])
            .finalize(&nostr::prelude::Keys::generate())?;

            assert!(event_to_cover_letter(&patch).is_err());
            Ok(())
        }

        mod blank_description {
            use super::*;

            #[test]
            fn title_correct() -> Result<()> {
                assert_eq!(
                    event_to_cover_letter(&generate_cover_letter("the title", "")?)?.title,
                    "the title",
                );
                Ok(())
            }

            #[test]
            fn description_is_empty_string() -> Result<()> {
                assert_eq!(
                    event_to_cover_letter(&generate_cover_letter("the title", "")?)?.description,
                    "",
                );
                Ok(())
            }
        }
    }

    mod member_action_authorization {
        use nostr::prelude::{Keys, event::FinalizeEvent, nip19::Nip19Coordinate};

        use super::*;

        fn role_announcement(keys: &Keys, role_tags: &[Vec<String>]) -> Event {
            let mut tags = vec![Tag::identifier("test-repo")];
            for tag in role_tags {
                tags.push(Tag::parse(tag.clone()).unwrap());
            }
            EventBuilder::new(Kind::GitRepoAnnouncement, "")
                .tags(tags)
                .finalize(keys)
                .unwrap()
        }

        /// A repository whose owner assigns the `o` role to a moderator;
        /// `acknowledged` controls whether the moderator's own announcement
        /// confirms the role.
        fn repo_with_moderator(acknowledged: bool) -> (RepoRef, Keys) {
            let owner_keys = Keys::generate();
            let owner = owner_keys.public_key();
            let moderator_keys = Keys::generate();
            let moderator = moderator_keys.public_key();

            let owner_event = role_announcement(
                &owner_keys,
                &[
                    vec!["M".to_string(), owner.to_string()],
                    vec!["o".to_string(), moderator.to_string()],
                ],
            );
            let mut repo_ref = RepoRef::try_from((owner_event, None)).unwrap();
            if acknowledged {
                let moderator_event = role_announcement(
                    &moderator_keys,
                    &[
                        vec!["M".to_string(), owner.to_string()],
                        vec!["o".to_string(), moderator.to_string()],
                    ],
                );
                repo_ref.events.insert(
                    Nip19Coordinate {
                        coordinate: Coordinate {
                            kind: Kind::GitRepoAnnouncement,
                            public_key: moderator,
                            identifier: "test-repo".to_string(),
                        },
                        relays: vec![],
                    },
                    moderator_event,
                );
            }
            (repo_ref, moderator_keys)
        }

        fn proposal() -> Event {
            EventBuilder::new(KIND_PULL_REQUEST, "PR description")
                .finalize(&Keys::generate())
                .unwrap()
        }

        fn status_closed_by(keys: &Keys, target: &Event) -> Event {
            EventBuilder::new(Kind::GitStatusClosed, "")
                .tags([Tag::parse(["e", &target.id.to_string(), "", "root"]).unwrap()])
                .finalize(keys)
                .unwrap()
        }

        fn ordering_repo(acknowledged: bool) -> (RepoRef, Keys, Keys, Keys) {
            let maintainer = Keys::parse(&"01".repeat(32)).unwrap();
            let author = Keys::parse(&"02".repeat(32)).unwrap();
            let moderator = Keys::parse(&"03".repeat(32)).unwrap();
            let roles = [
                vec!["M".to_owned(), maintainer.public_key().to_hex()],
                vec!["o".to_owned(), moderator.public_key().to_hex()],
            ];
            let mut repo =
                RepoRef::try_from((role_announcement(&maintainer, &roles), None)).unwrap();
            if acknowledged {
                let event = role_announcement(&moderator, &roles);
                repo.events.insert(
                    Nip19Coordinate {
                        coordinate: Coordinate {
                            kind: Kind::GitRepoAnnouncement,
                            public_key: moderator.public_key(),
                            identifier: "test-repo".to_owned(),
                        },
                        relays: vec![],
                    },
                    event,
                );
            }
            (repo, maintainer, author, moderator)
        }

        fn ordering_status(keys: &Keys, proposal: &Event, timestamp: u64) -> Event {
            EventBuilder::new(Kind::GitStatusClosed, "")
                .tag(Tag::parse(["e", &proposal.id.to_hex(), "", "root"]).unwrap())
                .custom_created_at(Timestamp::from_secs(timestamp))
                .finalize(keys)
                .unwrap()
        }

        #[tokio::test]
        async fn status_ordering_ignores_unauthorized_future_predecessors() {
            let (repo, maintainer, author, invitee) = ordering_repo(false);
            let outsider = Keys::parse(&"04".repeat(32)).unwrap();
            assert!(!repo.is_authorized_member(&invitee.public_key()));
            let signer = Arc::new(crate::NgitSigner::Keys(maintainer));
            for kind in [Kind::GitIssue, KIND_PULL_REQUEST, Kind::GitPatch] {
                let proposal = EventBuilder::new(kind, "proposal")
                    .custom_created_at(Timestamp::from_secs(1))
                    .finalize(&author)
                    .unwrap();
                for keys in [&outsider, &invitee] {
                    let hostile = ordering_status(keys, &proposal, u64::MAX);
                    assert_eq!(
                        get_status(&proposal, &repo, std::slice::from_ref(&hostile), &[]),
                        Kind::GitStatusOpen
                    );
                    let event = sign_ordered_status_event(
                        EventBuilder::new(Kind::GitStatusClosed, ""),
                        &signer,
                        &[hostile],
                        &proposal,
                        &repo,
                        "test status".to_owned(),
                    )
                    .await
                    .unwrap();
                    assert!(event.created_at < Timestamp::from_secs(u64::MAX));
                    event.verify().unwrap();
                }
            }
        }

        #[tokio::test]
        async fn status_ordering_retains_author_and_confirmed_member_predecessors() {
            let (repo, maintainer, author, moderator) = ordering_repo(true);
            assert!(repo.is_authorized_member(&maintainer.public_key()));
            assert!(repo.is_authorized_member(&moderator.public_key()));
            let proposal = EventBuilder::new(KIND_PULL_REQUEST, "proposal")
                .custom_created_at(Timestamp::from_secs(1))
                .finalize(&author)
                .unwrap();
            let outsider = Keys::parse(&"04".repeat(32)).unwrap();
            let hostile = ordering_status(&outsider, &proposal, u64::MAX);
            let signer = Arc::new(crate::NgitSigner::Keys(maintainer.clone()));
            for keys in [&author, &maintainer, &moderator] {
                let predecessor = ordering_status(keys, &proposal, 4_000_000_000);
                assert_eq!(
                    get_status(&proposal, &repo, std::slice::from_ref(&predecessor), &[]),
                    Kind::GitStatusClosed
                );
                let event = sign_ordered_status_event(
                    EventBuilder::new(Kind::GitStatusOpen, ""),
                    &signer,
                    &[hostile.clone(), predecessor.clone()],
                    &proposal,
                    &repo,
                    "test status".to_owned(),
                )
                .await
                .unwrap();
                assert_eq!(
                    crate::event_ordering::latest_event([&predecessor, &event])
                        .unwrap()
                        .id,
                    event.id
                );
                assert!(event.created_at < hostile.created_at);
                event.verify().unwrap();
            }
        }

        #[test]
        fn status_from_a_confirmed_moderator_is_valid() {
            let (repo_ref, moderator_keys) = repo_with_moderator(true);
            let proposal = proposal();
            let status = status_closed_by(&moderator_keys, &proposal);

            assert_eq!(
                get_status(&proposal, &repo_ref, &[status], &[]),
                Kind::GitStatusClosed
            );
        }

        #[test]
        fn closed_patch_follows_only_an_authorized_pr_upgrade() {
            let (repo_ref, _) = repo_with_moderator(true);
            let author = Keys::generate();
            let patch = EventBuilder::new(Kind::GitPatch, "")
                .tags([Tag::hashtag("root")])
                .finalize(&author)
                .unwrap();
            let closed = status_closed_by(&author, &patch);
            let upgrade_by = |keys: &Keys| {
                EventBuilder::new(KIND_PULL_REQUEST, "")
                    .tags([Tag::parse(["e", &patch.id.to_string()]).unwrap()])
                    .finalize(keys)
                    .unwrap()
            };

            // A PR without a status is open, so a stranger naming the patch
            // would otherwise reopen it.
            let hostile = upgrade_by(&Keys::generate());
            assert_eq!(
                get_status(
                    &patch,
                    &repo_ref,
                    std::slice::from_ref(&closed),
                    std::slice::from_ref(&hostile)
                ),
                Kind::GitStatusClosed
            );

            let genuine = upgrade_by(&author);
            assert_eq!(
                get_status(&patch, &repo_ref, &[closed], &[hostile, genuine]),
                Kind::GitStatusOpen
            );
        }

        #[test]
        fn status_from_an_unacknowledged_moderator_is_ignored() {
            let (repo_ref, moderator_keys) = repo_with_moderator(false);
            let proposal = proposal();
            let status = status_closed_by(&moderator_keys, &proposal);

            assert_eq!(
                get_status(&proposal, &repo_ref, &[status], &[]),
                Kind::GitStatusOpen
            );
        }

        #[test]
        fn labels_from_a_confirmed_moderator_are_applied() {
            let (repo_ref, moderator_keys) = repo_with_moderator(true);
            let proposal = proposal();
            let label_event = EventBuilder::new(KIND_LABEL, "")
                .tags([
                    Tag::parse(["e", &proposal.id.to_string()]).unwrap(),
                    Tag::parse(["L", "#t"]).unwrap(),
                    Tag::parse(["l", "bug", "#t"]).unwrap(),
                ])
                .finalize(&moderator_keys)
                .unwrap();

            assert_eq!(
                process_labels(&proposal, &repo_ref, std::slice::from_ref(&label_event)),
                vec!["bug".to_string()]
            );

            // the same event from an unacknowledged moderator is ignored
            let (repo_ref, moderator_keys) = repo_with_moderator(false);
            let label_event = EventBuilder::new(KIND_LABEL, "")
                .tags([
                    Tag::parse(["e", &proposal.id.to_string()]).unwrap(),
                    Tag::parse(["L", "#t"]).unwrap(),
                    Tag::parse(["l", "bug", "#t"]).unwrap(),
                ])
                .finalize(&moderator_keys)
                .unwrap();
            assert!(process_labels(&proposal, &repo_ref, &[label_event]).is_empty());
        }
    }

    mod apply_label_deletions {
        use super::*;

        fn make_label_event(
            keys: &nostr::prelude::Keys,
            target: EventId,
            value: &str,
        ) -> Result<nostr::prelude::Event> {
            Ok(nostr::event::EventBuilder::new(KIND_LABEL, "")
                .tags([
                    Tag::parse(["L", "#t"]).expect("valid namespace tag"),
                    Tag::parse(["l", value, "#t"]).expect("valid label tag"),
                    Tag::parse(["e", &target.to_hex()]).expect("valid target tag"),
                ])
                .finalize(keys)?)
        }

        fn make_deletion_event(
            keys: &nostr::prelude::Keys,
            target: EventId,
        ) -> Result<nostr::prelude::Event> {
            Ok(nostr::event::EventBuilder::new(Kind::EventDeletion, "")
                .tags([Tag::parse(["e", &target.to_hex()]).expect("valid target tag")])
                .finalize(keys)?)
        }

        #[test]
        fn matching_author_deletion_removes_the_label_event() -> Result<()> {
            let keys = nostr::prelude::Keys::generate();
            let target = nostr::prelude::EventId::from_byte_array([0u8; 32]);
            let label = make_label_event(&keys, target, "bug")?;
            let label_id = label.id;
            let deletion = make_deletion_event(&keys, label_id)?;
            let survivors = apply_label_deletions(vec![label], &[deletion]);
            assert!(survivors.is_empty());
            Ok(())
        }

        #[test]
        fn deletion_by_another_author_is_ignored() -> Result<()> {
            let keys = nostr::prelude::Keys::generate();
            let other = nostr::prelude::Keys::generate();
            let target = nostr::prelude::EventId::from_byte_array([0u8; 32]);
            let label = make_label_event(&keys, target, "bug")?;
            let deletion = make_deletion_event(&other, label.id)?;
            let survivors = apply_label_deletions(vec![label], &[deletion]);
            assert_eq!(survivors.len(), 1);
            Ok(())
        }

        #[test]
        fn deletion_targeting_another_event_is_ignored() -> Result<()> {
            let keys = nostr::prelude::Keys::generate();
            let target = nostr::prelude::EventId::from_byte_array([0u8; 32]);
            let label = make_label_event(&keys, target, "bug")?;
            let deletion = make_deletion_event(&keys, target)?;
            let survivors = apply_label_deletions(vec![label], &[deletion]);
            assert_eq!(survivors.len(), 1);
            Ok(())
        }

        #[test]
        fn non_deletion_events_never_remove_labels() -> Result<()> {
            let keys = nostr::prelude::Keys::generate();
            let target = nostr::prelude::EventId::from_byte_array([0u8; 32]);
            let label = make_label_event(&keys, target, "bug")?;
            let not_a_deletion = make_label_event(&keys, label.id, "unrelated")?;
            let survivors = apply_label_deletions(vec![label], &[not_a_deletion]);
            assert_eq!(survivors.len(), 1);
            Ok(())
        }

        #[test]
        fn unrelated_label_events_survive() -> Result<()> {
            let keys = nostr::prelude::Keys::generate();
            let target = nostr::prelude::EventId::from_byte_array([0u8; 32]);
            let doomed = make_label_event(&keys, target, "bug")?;
            let kept = make_label_event(&keys, target, "help-wanted")?;
            let deletion = make_deletion_event(&keys, doomed.id)?;
            let survivors = apply_label_deletions(vec![doomed, kept], &[deletion]);
            assert_eq!(survivors.len(), 1);
            assert!(
                survivors[0]
                    .tags
                    .iter()
                    .any(|t| t.as_slice() == ["l", "help-wanted", "#t"])
            );
            Ok(())
        }
    }

    mod event_tag_from_nip19_or_hex {
        use nostr::prelude::ToBech32;

        use super::*;

        /// Returns the tag's first slot (the tag name, e.g. `"e"` / `"q"`)
        /// and its second slot (the referenced id, hex-encoded).
        fn tag_name_and_value(tag: &Tag) -> (String, String) {
            let s = tag.as_slice();
            (
                s.first().cloned().unwrap_or_default(),
                s.get(1).cloned().unwrap_or_default(),
            )
        }

        const EVENT_ID_HEX: &str =
            "0000000000000000000000000000000000000000000000000000000000000001";

        fn event_id_bech32() -> String {
            nostr::prelude::EventId::from_hex(EVENT_ID_HEX)
                .expect("valid hex event id")
                .to_bech32()
                .expect("encoding event id as note1...")
        }

        #[test]
        fn quote_ref_type_emits_q_tag_for_bech32_input() -> Result<()> {
            let tag = event_tag_from_nip19_or_hex(
                &event_id_bech32(),
                "in-reply-to",
                EventRefType::Quote,
                false,
                false,
            )?;
            let (name, value) = tag_name_and_value(&tag);
            assert_eq!(name, "q", "expected NIP-21 quote tag for bech32 input");
            assert_eq!(value, EVENT_ID_HEX);
            Ok(())
        }

        /// Regression: previously the raw-hex branch unconditionally built a
        /// `TagStandard::Event` (serialised as `["e", <id>]`) regardless of
        /// `ref_type`, so callers passing `EventRefType::Quote` with a hex id
        /// got an `e` tag while the bech32 form correctly produced `q`. Now
        /// both forms should yield `q`.
        #[test]
        fn quote_ref_type_emits_q_tag_for_hex_input() -> Result<()> {
            let tag = event_tag_from_nip19_or_hex(
                EVENT_ID_HEX,
                "in-reply-to",
                EventRefType::Quote,
                false,
                false,
            )?;
            let (name, value) = tag_name_and_value(&tag);
            assert_eq!(name, "q", "expected NIP-21 quote tag for raw-hex input");
            assert_eq!(value, EVENT_ID_HEX);
            Ok(())
        }

        #[test]
        fn root_ref_type_still_emits_e_tag_for_hex_input() -> Result<()> {
            let tag = event_tag_from_nip19_or_hex(
                EVENT_ID_HEX,
                "in-reply-to",
                EventRefType::Root,
                false,
                false,
            )?;
            let (name, value) = tag_name_and_value(&tag);
            assert_eq!(name, "e", "non-Quote ref_type must still emit an `e` tag");
            assert_eq!(value, EVENT_ID_HEX);
            Ok(())
        }
    }

    mod is_event_proposal_root_for_branch {
        use super::*;

        fn make_pr(
            keys: &nostr::prelude::Keys,
            branch_name: &str,
        ) -> Result<nostr::prelude::Event> {
            Ok(
                nostr::event::EventBuilder::new(KIND_PULL_REQUEST, "PR description")
                    .tags([Tag::from(Nip34Tag::BranchName(branch_name.to_string()))])
                    .finalize(keys)?,
            )
        }

        #[test]
        fn author_branch_with_underscore_matches_its_pr() -> Result<()> {
            let keys = nostr::prelude::Keys::generate();
            let pr = make_pr(&keys, "fix_typo")?;
            assert!(is_event_proposal_root_for_branch(
                &pr,
                "refs/heads/pr/fix_typo",
                Some(&keys.public_key())
            )?);
            Ok(())
        }

        #[test]
        fn author_branch_with_dot_matches_its_pr() -> Result<()> {
            let keys = nostr::prelude::Keys::generate();
            let pr = make_pr(&keys, "v1.2-fix")?;
            assert!(is_event_proposal_root_for_branch(
                &pr,
                "refs/heads/pr/v1.2-fix",
                Some(&keys.public_key())
            )?);
            Ok(())
        }

        #[test]
        fn author_branch_longer_than_the_tag_does_not_match_a_prefix() -> Result<()> {
            let keys = nostr::prelude::Keys::generate();
            let long_name = "long-name-".repeat(7);
            let stored_name: String = long_name.chars().take(60).collect();
            let pr = make_pr(&keys, &stored_name)?;
            assert!(!is_event_proposal_root_for_branch(
                &pr,
                &format!("refs/heads/pr/{long_name}"),
                Some(&keys.public_key())
            )?);
            Ok(())
        }

        #[test]
        fn converted_branch_name_still_matches() -> Result<()> {
            let keys = nostr::prelude::Keys::generate();
            let pr = make_pr(&keys, "fix_typo")?;
            assert!(is_event_proposal_root_for_branch(
                &pr,
                "pr/fix-typo",
                Some(&keys.public_key())
            )?);
            Ok(())
        }

        #[test]
        fn exact_branch_name_does_not_match_for_another_user() -> Result<()> {
            let keys = nostr::prelude::Keys::generate();
            let other = nostr::prelude::Keys::generate();
            let pr = make_pr(&keys, "fix_typo")?;
            assert!(!is_event_proposal_root_for_branch(
                &pr,
                "pr/fix_typo",
                Some(&other.public_key())
            )?);
            Ok(())
        }
    }
}
