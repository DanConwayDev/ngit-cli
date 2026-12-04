use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::BufReader,
    str::FromStr,
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use console::Style;
use nostr::prelude::{
    Event, FromBech32, Kind, PublicKey, RelayUrl, Tag, Timestamp, ToBech32, Url, nip01::Coordinate,
    nip19::Nip19Coordinate,
};
use serde::{Deserialize, Serialize};
use urlencoding::encode as pct_encode;

#[cfg(not(test))]
use crate::client::Client;
#[cfg(not(test))]
use crate::login::{existing::load_existing_login, user::discover_private_git_relay_list};
use crate::{
    UrlWithoutSlash,
    cli_interactor::{
        Interactor, InteractorPrompt, PromptChoiceParms, PromptConfirmParms, PromptInputParms,
    },
    client::{
        Connect, PrivateRelayProbeDecision, consolidate_fetch_outcome, finish_fetch_progress,
        get_repo_ref_from_cache, private_relay_probe_decision,
    },
    git::{
        Repo, RepoActions,
        nostr_url::{NostrUrlDecoded, use_nip05_git_config_cache_to_find_nip05_from_public_key},
    },
    login::user::{PrivateGitRelayDiscovery, get_user_details},
    output_mode::{is_quiet, write_progress_line},
};

#[derive(Clone)]
pub struct RepoRef {
    pub name: String,
    pub description: String,
    pub identifier: String,
    pub root_commit: String,
    pub git_server: Vec<String>,
    pub web: Vec<String>,
    /// Informational NIP-34 `u` tags indicating this repository is a
    /// subordinate fork of another repository. Each inner vector contains the
    /// tag fields after the leading `u` tag name.
    pub upstream: Vec<Vec<String>>,
    pub relays: Vec<RelayUrl>,
    pub blossoms: Vec<Url>,
    pub hashtags: Vec<String>,
    /// Whether this announcement marks the repository as private.
    ///
    /// A consolidated [`RepoRef`] is private when any announcement in its
    /// recursive maintainer set carries `["private", "true"]`.
    pub private: bool,
    pub maintainers: Vec<PublicKey>,
    pub selected_maintainer: PublicKey,
    // set to None if not known
    pub maintainers_without_annoucnement: Option<Vec<PublicKey>>,
    pub events: HashMap<Nip19Coordinate, nostr::prelude::Event>,
    pub nostr_git_url: Option<NostrUrlDecoded>,
    /// Tags on the source announcement event whose first slot is not a name
    /// this version of ngit knows about. Round-tripped verbatim on republish
    /// so that tags added by a future ngit version or a third-party tool are
    /// not silently dropped. See [`is_known_tag_name`] for the allowlist of
    /// names this field excludes.
    pub extra_tags: Vec<Tag>,
    /// NIP-34 indexed role tags (`M` lead, `m` co-maintainer, `o` moderator)
    /// carried verbatim from the source announcement. Their currently-active
    /// entries populate `maintainers` and `moderators`; when any role tag is
    /// present the deprecated `maintainers` tag is ignored. On republish
    /// `M`/`m` entries are not re-emitted verbatim: the typed `maintainers`
    /// field is the source of truth for current membership (mirroring the
    /// deprecated tag) and [`RepoRef::generate_role_tags`] emits an active
    /// role tag per member (`M` for `lead`, `m` otherwise) plus closed
    /// per-letter records for removals and role transitions, using these
    /// tags only as the record of start/end history boundaries. `o` tags
    /// are preserved verbatim.
    pub role_tags: Vec<Tag>,
    /// Currently-active moderators from NIP-34 `o` role tags. Moderators are
    /// deliberately excluded from `maintainers`: per NIP-34 they can never
    /// publish authoritative repository state (kind 30618), so they must not
    /// reach the state-event authority checks built on the maintainer set.
    /// An `o` self-entry also stops an announcement author from implicitly
    /// asserting maintainership.
    pub moderators: Vec<PublicKey>,
    /// The lead this announcement asserts: the pubkey of its active `M`
    /// role entry, if any. Drives emission — [`RepoRef::generate_role_tags`]
    /// gives this pubkey the `M` letter when it is a current maintainer and
    /// every other maintainer stays `m`; `None` emits only `m` tags. The
    /// repository-wide lead across members' announcements is read from
    /// `events` by [`RepoRef::lead_maintainer`], not from this field.
    pub lead: Option<PublicKey>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct MaintainerEdge {
    pub from: PublicKey,
    pub to: PublicKey,
}

/// How a member's listing is recorded across the announcements ngit
/// consulted. Informational provenance for UIs (`ngit repo`): authorization
/// stays with the confirmed sets regardless of which mechanism listed a
/// member. See [`RepoRef::member_role_source`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RoleSource {
    /// Named in a currently-active NIP-34 indexed role tag (`M`/`m`/`o`).
    RoleTag,
    /// Listed via the deprecated `maintainers` tag on an announcement
    /// without indexed role tags (the fallback NIP-34 keeps for graceful
    /// degradation; a `maintainers` tag on a role-tag-bearing announcement
    /// is dead and never counts).
    MaintainersTag,
    /// Named in no tag at all: membership is implied by authoring an
    /// announcement — per NIP-34 an author absent from every role tag is
    /// implicitly a maintainer, and an announcement without role tags
    /// implies its author regardless of the deprecated tag.
    Implicit,
}

/// How lead resolution concluded for the selected repository coordinate.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LeadSource {
    ImplicitSole,
    Explicit,
    LegacyInferred,
    ExplicitNone,
    None,
    Pending,
    Conflict,
}

impl LeadSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::ImplicitSole => "implicit_sole",
            Self::Explicit => "explicit",
            Self::LegacyInferred => "legacy_inferred",
            Self::ExplicitNone => "explicit_none",
            Self::None => "none",
            Self::Pending => "pending",
            Self::Conflict => "conflict",
        }
    }
}

/// Lead resolution rooted at [`RepoRef::selected_maintainer`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LeadResolution {
    /// Terminal lead for a completed implicit, explicit, or legacy-inferred
    /// resolution. Pending, absent, and conflicting paths have no lead.
    pub lead: Option<PublicKey>,
    pub source: LeadSource,
    /// Selected maintainer followed by each explicit pointer target. Legacy
    /// inference appends its winner when that differs from the selected
    /// maintainer.
    pub path: Vec<PublicKey>,
}

/// One boundary in an indexed `M`, `m`, or `o` role history.
///
/// Numeric boundaries alternate between starts and ends. `Defer` is valid
/// only as the final value in an end position; it retains a historical
/// interval without asserting a current assignment or a numeric end time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RoleBoundary {
    Timestamp(u64),
    Defer,
}

/// One invalid self-role interval whose final boundary is `defer`.
///
/// `defer` is meaningful only on a history copy about somebody else. The
/// author's own unresolved interval grants no authority and supplies no
/// departure timestamp. A later, explicitly-timed active self-role can
/// supersede it for current-role resolution without repairing the interval.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InvalidSelfDefer {
    pub author: PublicKey,
    pub role: String,
    pub start: u64,
    pub superseded: bool,
    pub successor_role: Option<String>,
    pub suggested_end: Option<u64>,
}

impl InvalidSelfDefer {
    /// Whether the malformed interval prevents this author from holding a
    /// current role. The scope is deliberately the author, not the whole
    /// repository component.
    pub fn blocks_author(&self) -> bool {
        !self.superseded
    }
}

/// Signed membership transition copied into another maintainer's retained
/// history.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MaintainerAcknowledgement {
    Accepted { at: u64, changed: bool },
    Departed { at: u64, changed: bool },
}

/// Names of tags ngit itself parses on `kind:30617` (`GitRepoAnnouncement`)
/// events. Used by [`RepoRef::try_from`] to decide whether a tag is "ours"
/// (consumed by a typed field, with duplicates collapsed on re-emission) or
/// foreign (preserved verbatim in [`RepoRef::extra_tags`]).
///
/// `alt` is in the list because [`RepoRef::to_event`] regenerates it from
/// `self.name`; a stale `alt` on the source event would otherwise survive
/// alongside the regenerated one.
pub fn is_known_tag_name(name: &str) -> bool {
    matches!(
        name,
        "d" | "name"
            | "description"
            | "clone"
            | "web"
            | "u"
            | "r"
            | "relays"
            | "t"
            | "blossoms"
            | "maintainers"
            | "private"
            | "alt"
            | "M"
            | "m"
            | "o"
    )
}

/// Parse the history boundaries of a NIP-34 indexed role tag.
///
/// `defer` is accepted only as the final value in an end position. Any other
/// non-numeric boundary makes the record invalid and therefore unable to
/// grant authority.
fn role_boundaries(slice: &[String]) -> Option<Vec<RoleBoundary>> {
    if slice.len() < 2 {
        return None;
    }
    let raw = &slice[2..];
    let mut boundaries = Vec::with_capacity(raw.len());
    for (index, value) in raw.iter().enumerate() {
        if value == "defer" {
            let is_final_end = index % 2 == 1 && index + 1 == raw.len();
            if !is_final_end {
                return None;
            }
            boundaries.push(RoleBoundary::Defer);
        } else {
            boundaries.push(RoleBoundary::Timestamp(value.parse().ok()?));
        }
    }
    Some(boundaries)
}

fn invalid_self_defer_records(event: &Event) -> Vec<InvalidSelfDefer> {
    let author = event.pubkey.to_string();
    let mut active_successors = Vec::new();
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        let Some(role @ ("M" | "m" | "o")) = slice.first().map(String::as_str) else {
            continue;
        };
        if slice.get(1) != Some(&author) {
            continue;
        }
        let Some(boundaries) = role_boundaries(slice) else {
            continue;
        };
        if boundaries.len() % 2 == 1 {
            if let Some(RoleBoundary::Timestamp(start)) = boundaries.last() {
                active_successors.push((role.to_string(), *start, slice.to_vec()));
            }
        }
    }

    let mut invalid = event
        .tags
        .iter()
        .filter_map(|tag| {
            let slice = tag.as_slice();
            let role = slice.first().map(String::as_str)?;
            if !is_role_tag_name(role) || slice.get(1) != Some(&author) {
                return None;
            }
            let boundaries = role_boundaries(slice)?;
            let [.., RoleBoundary::Timestamp(start), RoleBoundary::Defer] = boundaries.as_slice()
            else {
                return None;
            };
            let mut successors = active_successors
                .iter()
                .filter(|(_, successor_start, _)| successor_start > start)
                .cloned()
                .collect::<Vec<_>>();
            successors.sort();
            successors.dedup();
            let superseded = !successors.is_empty();
            let suggested = (successors.len() == 1).then(|| &successors[0]);
            Some(InvalidSelfDefer {
                author: event.pubkey,
                role: role.to_string(),
                start: *start,
                superseded,
                successor_role: suggested.map(|(role, _, _)| role.clone()),
                suggested_end: suggested.map(|(_, start, _)| *start),
            })
        })
        .collect::<Vec<_>>();
    for index in 0..invalid.len() {
        let same_role_count = invalid
            .iter()
            .filter(|candidate| {
                candidate.author == invalid[index].author && candidate.role == invalid[index].role
            })
            .count();
        if same_role_count > 1 {
            invalid[index].successor_role = None;
            invalid[index].suggested_end = None;
        }
    }
    invalid
}

/// Invalid self-`defer` records in one signed repository announcement.
///
/// Callers may use the suggested boundary in a signing preview, but must not
/// apply it without an explicit role acceptance or repair action.
pub fn announcement_invalid_self_defers(event: &Event) -> Vec<InvalidSelfDefer> {
    invalid_self_defer_records(event)
}

fn invalid_self_defer_blocks_author(event: &Event) -> bool {
    invalid_self_defer_records(event)
        .iter()
        .any(InvalidSelfDefer::blocks_author)
}

/// Whether the author's own role records are exclusively malformed: at
/// least one unparseable record names the author and no parseable record
/// does. Such an author is treated like one blocked by an unsuperseded
/// invalid self-`defer` — excluded from current authority and confirmation
/// — but is *not* recorded as a signed departure: garbage supplies neither
/// an active role nor a departure boundary. Records ending in `defer` parse
/// and are handled by the dedicated self-`defer` machinery instead.
pub fn announcement_author_has_only_malformed_self_records(event: &Event) -> bool {
    let author = event.pubkey.to_string();
    let mut has_malformed_self_entry = false;
    let mut has_parseable_self_entry = false;
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if !slice.first().is_some_and(|name| is_role_tag_name(name))
            || slice.get(1) != Some(&author)
        {
            continue;
        }
        if role_boundaries(slice).is_none() {
            has_malformed_self_entry = true;
        } else {
            has_parseable_self_entry = true;
        }
    }
    has_malformed_self_entry && !has_parseable_self_entry
}

/// One unparseable role record on a signed announcement: malformed history
/// boundaries, a `defer` before the final position, or a missing, empty, or
/// non-hex subject. Preserved byte-for-byte on the author's own announcement
/// (see [`RepoRef::generate_role_tags`]) and surfaced as author-scoped
/// repository health. No automated repair exists for these records.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MalformedRoleRecord {
    /// Author of the announcement carrying the record.
    pub author: PublicKey,
    /// The record's role letter (`M`, `m` or `o`).
    pub role: String,
    /// Whether the record names its own author while no parseable
    /// self-record exists beside it. Mirroring
    /// [`InvalidSelfDefer::blocks_author`], such an author is excluded from
    /// current authority and their own role-dependent writes are gated.
    pub blocks_author: bool,
}

fn malformed_role_records_in(event: &Event) -> Vec<MalformedRoleRecord> {
    let author = event.pubkey.to_string();
    let author_blocked = announcement_author_has_only_malformed_self_records(event);
    let mut records = Vec::new();
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        let Some(role) = slice.first().filter(|name| is_role_tag_name(name)) else {
            continue;
        };
        let unparseable = role_boundaries(slice).is_none()
            || !slice
                .get(1)
                .is_some_and(|subject| PublicKey::from_str(subject).is_ok());
        if !unparseable {
            continue;
        }
        let record = MalformedRoleRecord {
            author: event.pubkey,
            role: role.clone(),
            blocks_author: author_blocked && slice.get(1) == Some(&author),
        };
        if !records.contains(&record) {
            records.push(record);
        }
    }
    records
}

/// Unparseable role records in one signed repository announcement. See
/// [`MalformedRoleRecord`].
pub fn announcement_malformed_role_records(event: &Event) -> Vec<MalformedRoleRecord> {
    malformed_role_records_in(event)
}

/// Whether the author's valid role records explicitly leave maintainership.
/// Invalid self-`defer` records are ignored here because they provide no
/// departure statement; callers can retain those announcements as repairable
/// discovery candidates without mistaking the malformed boundary for a leave.
pub fn announcement_author_validly_declines_maintainership(event: &Event) -> bool {
    let author = event.pubkey.to_string();
    let mut has_valid_self_entry = false;
    let mut has_active_maintainer_entry = false;
    let mut has_numeric_maintainer_departure = false;
    let has_invalid_maintainer_self_defer = invalid_self_defer_records(event)
        .iter()
        .any(|invalid| invalid.role != "o");
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        let Some(name) = slice.first().filter(|name| is_role_tag_name(name)) else {
            continue;
        };
        if slice.get(1) != Some(&author)
            || role_entry_is_self_defer(slice, &author)
            || role_boundaries(slice).is_none()
        {
            continue;
        }
        has_valid_self_entry = true;
        if name != "o" {
            if role_entry_is_active(slice) {
                has_active_maintainer_entry = true;
            } else {
                has_numeric_maintainer_departure = true;
            }
        }
    }
    if has_invalid_maintainer_self_defer {
        has_numeric_maintainer_departure && !has_active_maintainer_entry
    } else {
        has_valid_self_entry && !has_active_maintainer_entry
    }
}

/// Whether the author's valid `o` history explicitly leaves moderatorship.
/// An invalid self-`defer` is not a signed departure and is excluded.
pub fn announcement_author_validly_declines_moderatorship(event: &Event) -> bool {
    let author = event.pubkey.to_string();
    let mut has_valid_self_o = false;
    let mut has_active_self_o = false;
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if slice.first().map(String::as_str) != Some("o")
            || slice.get(1) != Some(&author)
            || role_entry_is_self_defer(slice, &author)
            || role_boundaries(slice).is_none()
        {
            continue;
        }
        has_valid_self_o = true;
        if role_entry_is_active(slice) {
            has_active_self_o = true;
        }
    }
    has_valid_self_o && !has_active_self_o
}

/// Whether a NIP-34 indexed role tag entry is currently active. A role tag
/// lists a pubkey followed by optional alternating start/end history
/// boundaries. An empty history is untimed and active; a numeric history is
/// active when its final boundary is a start. A valid record ending in
/// `defer` is inactive.
fn role_entry_is_active(slice: &[String]) -> bool {
    role_boundaries(slice)
        .is_some_and(|boundaries| boundaries.is_empty() || boundaries.len() % 2 == 1)
}

fn role_entry_is_self_defer(slice: &[String], author: &str) -> bool {
    slice.get(1).is_some_and(|subject| subject == author)
        && role_boundaries(slice)
            .is_some_and(|boundaries| matches!(boundaries.last(), Some(RoleBoundary::Defer)))
}

/// Whether the name is a NIP-34 indexed role tag consumed by the role-tag
/// pass in [`RepoRef::try_from`].
fn is_role_tag_name(name: &str) -> bool {
    matches!(name, "M" | "m" | "o")
}

/// Close an active role entry: append `now` as an end boundary, inserting a
/// `0` start when the entry recorded no history (active from the beginning).
fn close_role_entry(entry: &mut Vec<String>, now: u64) {
    if entry.len().is_multiple_of(2) {
        entry.push("0".to_string());
    }
    entry.push(now.to_string());
}

/// Start a new interval on an inactive role record.
///
/// A numeric-ended record simply gains a new start. A deferred interval has
/// no numeric end, so the new assignment supplies `now` as both the previous
/// interval's end and the new interval's start instead of leaving `defer` in
/// a non-final position.
fn restart_role_entry(entry: &mut Vec<String>, now: u64) {
    if entry.last().is_some_and(|value| value == "defer") {
        *entry.last_mut().unwrap() = now.to_string();
    }
    entry.push(now.to_string());
}

/// Pubkeys named by currently-active role entries on `event`, paired with
/// their role tag letter (`M`, `m` or `o`), in tag order.
fn active_role_entries(event: &nostr::prelude::Event) -> Vec<(String, PublicKey)> {
    let mut entries = Vec::new();
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        let Some(name) = slice.first().filter(|name| is_role_tag_name(name)) else {
            continue;
        };
        if !role_entry_is_active(slice) {
            continue;
        }
        if let Some(pk) = slice
            .get(1)
            .and_then(|value| PublicKey::from_str(value).ok())
        {
            entries.push((name.clone(), pk));
        }
    }
    entries
}

/// Active maintainer subjects represented by indexed `M` and `m` tags, in
/// tag order with duplicates removed. This is also the exact compatibility
/// projection emitted in the deprecated `maintainers` tag.
fn active_maintainer_projection(tags: &[Tag]) -> Vec<PublicKey> {
    let mut maintainers = Vec::new();
    for tag in tags {
        let slice = tag.as_slice();
        if !matches!(slice.first().map(String::as_str), Some("M" | "m"))
            || !role_entry_is_active(slice)
        {
            continue;
        }
        if let Some(pubkey) = slice
            .get(1)
            .and_then(|value| PublicKey::from_str(value).ok())
        {
            if !maintainers.contains(&pubkey) {
                maintainers.push(pubkey);
            }
        }
    }
    maintainers
}

/// The lead a set of indexed role tags asserts: the subject of the first
/// currently-active `M` entry, mirroring how [`RepoRef::try_from`] populates
/// [`RepoRef::lead`] from a signed announcement. `None` when no valid active
/// `M` entry is present.
///
/// Callers that thread an explicitly prepared role-tag history into a
/// republish (acknowledgement, self-defer repair) use this to keep the
/// emitted lead consistent with those tags instead of re-deriving it from a
/// stale cached announcement.
pub fn role_tags_assert_lead(tags: &[Tag]) -> Option<PublicKey> {
    tags.iter().find_map(|tag| {
        let slice = tag.as_slice();
        (slice.first().map(String::as_str) == Some("M") && role_entry_is_active(slice))
            .then(|| {
                slice
                    .get(1)
                    .and_then(|value| PublicKey::from_str(value).ok())
            })
            .flatten()
    })
}

/// Whether `event`'s author does not assert maintainership: at least one
/// role tag names the author but none of them is an active maintainer
/// (`M`/`m`) entry, or an unsuperseded invalid self-`defer` makes their
/// apparent active role unusable. In the valid cases the author left by
/// ending their self-role or acknowledges only moderatorship (`o`). Per
/// NIP-34 the self-role takes precedence over assignments in other
/// announcements, so such an author must not be consolidated as a maintainer
/// — in particular a moderator's acknowledgement announcement must not turn
/// another member's maintainer assignment into authoritative state. An author
/// absent from all role tags has *not* declined — they are implicitly a
/// maintainer for the repository's entire history.
pub fn announcement_author_declines_maintainership(event: &nostr::prelude::Event) -> bool {
    let author = event.pubkey.to_string();
    let mut author_has_entry = false;
    let mut author_has_active_maintainer_entry = false;
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        let Some(name) = slice.first().filter(|name| is_role_tag_name(name)) else {
            continue;
        };
        if slice.get(1) != Some(&author) {
            continue;
        }
        author_has_entry = true;
        if name != "o" && role_entry_is_active(slice) {
            author_has_active_maintainer_entry = true;
        }
    }
    author_has_entry
        && (!author_has_active_maintainer_entry || invalid_self_defer_blocks_author(event))
}

/// Whether `event`'s author does not hold moderatorship by their own
/// account: at least one `o` tag names the author but none of those entries
/// is active — they left by ending their self-role. Per NIP-34 the
/// self-declaration takes precedence over an active `o` assignment in
/// another member's announcement, so such an author must not appear in the
/// consolidated moderator set. An author with no `o` self-entry makes no
/// statement about moderatorship and never declines it here (an
/// unacknowledged assignment is an invitation, which the moderator union
/// currently surfaces).
pub fn announcement_author_declines_moderatorship(event: &nostr::prelude::Event) -> bool {
    let author = event.pubkey.to_string();
    let mut author_has_o_entry = false;
    let mut author_has_active_o_entry = false;
    for tag in event.tags.iter() {
        let slice = tag.as_slice();
        if slice.first().map(String::as_str) != Some("o") || slice.get(1) != Some(&author) {
            continue;
        }
        author_has_o_entry = true;
        if role_entry_is_active(slice) {
            author_has_active_o_entry = true;
        }
    }
    author_has_o_entry && (!author_has_active_o_entry || invalid_self_defer_blocks_author(event))
}

impl TryFrom<(nostr::prelude::Event, Option<PublicKey>)> for RepoRef {
    type Error = anyhow::Error;

    /*
     * this could do with a refactor to intergrate enhancements made by
     * `get_repo_ref_from_cache`. Other than tests, its only used there and the
     * changes made by that function are important.
     */
    fn try_from(
        (event, selected_maintainer): (nostr::prelude::Event, Option<PublicKey>),
    ) -> Result<Self> {
        // TODO: turn selected maintainer into NostrUrlDecoded
        if !event.kind.eq(&Kind::GitRepoAnnouncement) {
            bail!("incorrect kind");
        }

        let mut r = Self {
            name: String::new(),
            description: String::new(),
            identifier: String::new(),
            root_commit: String::new(),
            git_server: Vec::new(),
            web: Vec::new(),
            upstream: Vec::new(),
            relays: Vec::new(),
            blossoms: Vec::new(),
            hashtags: Vec::new(),
            private: false,
            maintainers: Vec::new(),
            selected_maintainer: selected_maintainer.unwrap_or(event.pubkey),
            maintainers_without_annoucnement: None,
            events: HashMap::new(),
            nostr_git_url: None,
            extra_tags: Vec::new(),
            role_tags: Vec::new(),
            moderators: Vec::new(),
            lead: None,
        };

        // NIP-34 indexed role tags: ["M"|"m"|"o", "<pubkey>", <alternating
        // start/end unix timestamps>...]. The lead/co-maintainer distinction
        // carries no meaning for ngit's authorization, so both collapse into
        // one maintainer set; moderators (`o`) are kept separate because they
        // can never publish authoritative repository state. Entries whose
        // history shows the role has ended are ignored entirely: role history
        // only ever concludes that a pubkey no longer holds the role, never
        // grants retroactive authority over historic events. Duplicate tags
        // for the same pubkey are consolidated: the pubkey holds a role while
        // any of its entries is active.
        let mut role_tags_present = false;
        let mut author_has_role_entry = false;
        let mut active_role_maintainers: Vec<PublicKey> = Vec::new();
        for tag in event.tags.iter() {
            let slice = tag.as_slice();
            let Some(name) = slice.first() else { continue };
            if !is_role_tag_name(name) {
                continue;
            }
            role_tags_present = true;
            r.role_tags.push(tag.clone());
            let Some(pk) = slice.get(1).filter(|value| !value.is_empty()) else {
                continue;
            };
            let Ok(pk) = PublicKey::from_str(pk) else {
                continue;
            };
            if pk == event.pubkey {
                author_has_role_entry = true;
            }
            if role_entry_is_active(slice) {
                if name == "o" {
                    if !r.moderators.contains(&pk) {
                        r.moderators.push(pk);
                    }
                } else {
                    if name == "M" && r.lead.is_none() {
                        r.lead = Some(pk);
                    }
                    if !active_role_maintainers.contains(&pk) {
                        active_role_maintainers.push(pk);
                    }
                }
            }
        }
        if role_tags_present {
            // per NIP-34 an author who appears in no role tag is implicitly a
            // maintainer for the repository's entire history. An author with
            // a role entry is exactly what it records: a maintainer, a
            // moderator (never a maintainer via the implicit rule), or — when
            // every entry has ended — a member who left.
            if !author_has_role_entry {
                r.maintainers.push(event.pubkey);
            }
            for pk in active_role_maintainers {
                if !r.maintainers.contains(&pk) {
                    r.maintainers.push(pk);
                }
            }
        }

        for tag in event.tags.iter() {
            match tag.as_slice() {
                [t, id, ..] if t == "d" => r.identifier = id.clone(),
                [t, name, ..] if t == "name" => r.name = name.clone(),
                [t, description, ..] if t == "description" => r.description = description.clone(),
                [t, clone @ ..] if t == "clone" => {
                    for git_server in clone {
                        if !r.git_server.contains(git_server) {
                            r.git_server.push(git_server.clone());
                        }
                    }
                    r.git_server = clone.to_vec();
                }
                [t, web @ ..] if t == "web" => {
                    r.web = web.to_vec();
                }
                [t, upstream @ ..] if t == "u" && !upstream.is_empty() => {
                    r.upstream.push(upstream.to_vec());
                }
                [t, commit_id]
                    if t == "r"
                        && commit_id.len() == 40
                        && git2::Oid::from_str(commit_id).is_ok() =>
                {
                    r.root_commit = commit_id.clone();
                }
                [t, commit_id, marker]
                    if t == "r"
                        && marker == "euc"
                        && commit_id.len() == 40
                        && git2::Oid::from_str(commit_id).is_ok() =>
                {
                    r.root_commit = commit_id.clone();
                }
                [t, relays @ ..] if t == "relays" => {
                    for relay in relays {
                        if let Ok(relay_url) = RelayUrl::parse(relay) {
                            if !r.relays.contains(&relay_url) {
                                r.relays.push(relay_url);
                            }
                        }
                    }
                }
                [t, hashtag, ..] if t == "t" => r.hashtags.push(hashtag.clone()),
                [t, value] if t == "private" && value == "true" => r.private = true,
                [t, ..] if t == "buzz-channel" => {
                    // Buzz uses this foreign tag as the repository ACL: every
                    // Smart HTTP operation requires channel membership and a
                    // repository-scoped NIP-98 credential. Preserve the tag
                    // verbatim while applying ngit's private transport and
                    // relay-routing policy.
                    r.private = true;
                    r.extra_tags.push(tag.clone());
                }
                [t, blossoms @ ..] if t == "blossoms" => {
                    for b in blossoms {
                        if let Ok(b) = Url::parse(b) {
                            if !r.blossoms.contains(&b) {
                                r.blossoms.push(b);
                            }
                        }
                    }
                }
                [t, ..] if is_role_tag_name(t) => {
                    // consumed by the role-tag pass above; re-emission is
                    // generated from the typed fields with `role_tags` as
                    // the history record (see `generate_role_tags`)
                }
                [t, maintainers @ ..] if t == "maintainers" => {
                    // deprecated per NIP-34: ignored entirely when indexed
                    // role tags are present
                    if !role_tags_present {
                        if !maintainers.contains(&event.pubkey.to_string()) {
                            r.maintainers.push(event.pubkey);
                        }
                        for pk in maintainers {
                            r.maintainers.push(
                                PublicKey::from_str(pk)
                                    .context(format!("failed to convert entry from maintainers tag {pk} into a valid nostr public key. it should be in hex format"))
                                    .context("invalid repository event")?,
                            );
                        }
                    }
                }
                _ => {
                    // Catch-all: any tag that didn't match a typed arm above.
                    //
                    // - If the first slot is a *known* tag name, drop it. Either the typed arm
                    //   already consumed an earlier occurrence (this is a duplicate that would
                    //   otherwise smuggle past ngit's "one tag per known name on emission"
                    //   invariant) or the tag is malformed for its known shape. Either way, ngit's
                    //   typed field is the single source of truth on republish.
                    // - Otherwise the tag is foreign — preserve it verbatim so a future ngit
                    //   version's or third-party tool's tag isn't silently stripped on the next
                    //   republish.
                    let first = tag.as_slice().first().map(String::as_str);
                    if !first.is_some_and(is_known_tag_name) {
                        r.extra_tags.push(tag.clone());
                    }
                }
            }
        }

        // If no maintainers were added, add the event's public key. With role
        // tags present an empty set is deliberate: the author's own entries
        // have all ended (they left) or record only moderatorship, and no
        // other maintainer entry is active.
        if r.maintainers.is_empty() && !role_tags_present {
            r.maintainers.push(event.pubkey);
        }
        r.events = HashMap::new();
        r.events.insert(
            Nip19Coordinate {
                coordinate: Coordinate {
                    kind: event.kind,
                    identifier: event.tags.identifier().unwrap().to_string(),
                    public_key: event.pubkey,
                },
                relays: vec![],
            },
            event,
        );
        Ok(r)
    }
}

impl RepoRef {
    /// Invalid self-`defer` intervals in the announcements retained for this
    /// resolved repository view. The result is deterministic for structured
    /// health output.
    pub fn invalid_self_defers(&self) -> Vec<InvalidSelfDefer> {
        let mut invalid = self
            .events
            .values()
            .flat_map(invalid_self_defer_records)
            .collect::<Vec<_>>();
        invalid.sort_by(|left, right| {
            left.author
                .to_hex()
                .cmp(&right.author.to_hex())
                .then_with(|| left.role.cmp(&right.role))
                .then_with(|| left.start.cmp(&right.start))
        });
        invalid
    }

    /// Whether `author` has an invalid self-`defer` with no ordered active
    /// successor. This gates only that author's role-dependent writes and
    /// announcement mutations.
    pub fn invalid_self_defer_blocks(&self, author: &PublicKey) -> bool {
        self.invalid_self_defers()
            .iter()
            .any(|invalid| invalid.author == *author && invalid.blocks_author())
    }

    /// Unparseable role records in the announcements retained for this
    /// resolved repository view, deterministic for structured health output.
    pub fn malformed_role_records(&self) -> Vec<MalformedRoleRecord> {
        let mut records = self
            .events
            .values()
            .flat_map(malformed_role_records_in)
            .collect::<Vec<_>>();
        records.sort_by(|left, right| {
            left.author
                .to_hex()
                .cmp(&right.author.to_hex())
                .then_with(|| left.role.cmp(&right.role))
        });
        records.dedup();
        records
    }

    /// Whether `author`'s own role records are exclusively malformed. Like
    /// [`RepoRef::invalid_self_defer_blocks`] this gates only that author's
    /// role-dependent writes and announcement mutations; no automated repair
    /// exists for these records.
    pub fn malformed_role_records_block(&self, author: &PublicKey) -> bool {
        self.malformed_role_records()
            .iter()
            .any(|record| record.author == *author && record.blocks_author)
    }

    pub async fn to_event(&self, signer: &Arc<crate::NgitSigner>) -> Result<nostr::prelude::Event> {
        let public_key = signer.get_public_key().await?;
        let implicit_sole = self.role_tags.is_empty()
            && self.moderators.is_empty()
            && self.lead.is_none()
            && self.maintainers.as_slice() == [public_key];
        let generated_role_tags = if implicit_sole {
            Vec::new()
        } else {
            self.generate_role_tags(&public_key, Timestamp::now().as_secs())
        };
        let compatibility_maintainers = active_maintainer_projection(&generated_role_tags);
        let compatibility_tag = (!implicit_sole)
            .then(|| {
                Tag::parse(
                    [
                        vec!["maintainers".to_string()],
                        compatibility_maintainers
                            .iter()
                            .map(PublicKey::to_string)
                            .collect::<Vec<_>>(),
                    ]
                    .concat(),
                )
                .unwrap()
            })
            .into_iter()
            .collect::<Vec<_>>();
        let builder =
            nostr::prelude::EventBuilder::new(nostr::event::Kind::GitRepoAnnouncement, "").tags(
                [
                    vec![
                        Tag::identifier(if self.identifier.to_string().is_empty() {
                            // fiatjaf thought a random string. its not in the draft nip.
                            // thread_rng()
                            //     .sample_iter(&Alphanumeric)
                            //     .take(15)
                            //     .map(char::from)
                            //     .collect()

                            // an identifier based on first commit is better so that users dont
                            // accidentally create two seperate identifiers for the same repo
                            // there is a hesitancy to use the commit id
                            // in another conversaion with fiatjaf he suggested the first 6
                            // character of the commit id
                            // here we are using 7 which is the standard for shorthand commit id
                            self.root_commit.to_string()[..7].to_string()
                        } else {
                            self.identifier.to_string()
                        }),
                        Tag::parse(["r", &self.root_commit, "euc"]).unwrap(),
                        Tag::parse(["name", &self.name]).unwrap(),
                        Tag::parse(["description", &self.description]).unwrap(),
                        Tag::parse([vec!["clone".to_string()], self.git_server.clone()].concat())
                            .unwrap(),
                        Tag::parse([vec!["web".to_string()], self.web.clone()].concat()).unwrap(),
                        Tag::parse(
                            [
                                vec!["relays".to_string()],
                                self.relays
                                    .iter()
                                    .map(|r| r.to_string())
                                    .collect::<Vec<_>>(),
                            ]
                            .concat(),
                        )
                        .unwrap(),
                        Tag::parse(["alt", &format!("git repository: {}", self.name)]).unwrap(),
                    ],
                    compatibility_tag,
                    self.hashtags
                        .iter()
                        .map(|h| Tag::parse(["t", h]).unwrap())
                        .collect(),
                    self.upstream
                        .iter()
                        .map(|upstream| {
                            Tag::parse([vec!["u".to_string()], upstream.clone()].concat()).unwrap()
                        })
                        .collect(),
                    if self.private {
                        vec![Tag::parse(["private", "true"]).unwrap()]
                    } else {
                        vec![]
                    },
                    if self.blossoms.is_empty() {
                        vec![]
                    } else {
                        vec![
                            Tag::parse(
                                [
                                    vec!["blossoms".to_string()],
                                    self.blossoms
                                        .iter()
                                        .map(|b| b.to_string_without_trailing_slash())
                                        .collect::<Vec<_>>(),
                                ]
                                .concat(),
                            )
                            .unwrap(),
                        ]
                    },
                    // NIP-34 indexed role tags: one tag per active
                    // maintainer, generated from the typed fields (`M` for
                    // the lead, `m` for everyone else). They are the primary
                    // maintainer listing; the `maintainers` tag emitted
                    // above degrades to the same current members for older
                    // clients. History boundaries come from the source
                    // announcement's role tags and moderator (`o`) tags are
                    // preserved verbatim. See [`RepoRef::generate_role_tags`].
                    generated_role_tags,
                    // Unknown tags carried over verbatim from the source
                    // announcement. See [`RepoRef::extra_tags`] and
                    // [`is_known_tag_name`]: ngit-known names never end up
                    // here (they round-trip through their typed field), so
                    // appending unconditionally cannot duplicate a typed
                    // tag emitted above.
                    self.extra_tags.clone(),
                    // code languages and hashtags
                ]
                .concat(),
            );
        crate::client::sign_draft_event(
            crate::event_ordering::finalize_ordered_unsigned(
                builder,
                public_key,
                crate::event_ordering::latest_event(self.events.values()),
                crate::event_ordering::OrderingPolicy::PreferSameTimestamp,
            )?,
            signer,
            "repo announcement".to_string(),
        )
        .await
        .context("failed to create repository reference event")
    }

    /// Generate the NIP-34 indexed role tags for this announcement.
    ///
    /// The typed `maintainers` field is the source of truth for *current*
    /// membership, mirroring the deprecated `maintainers` tag: every active
    /// maintainer gets an active role tag — the letter `M` for the pubkey
    /// in `self.lead`, `m` for everyone else. Without a lead no active `M`
    /// tag is emitted. `self.role_tags` (the source announcement's role
    /// tags) supplies each pubkey's per-letter start/end history — per
    /// NIP-34 a pubkey MAY appear in one `M`, one `m`, and one `o` tag to
    /// record transitions between roles:
    ///
    /// - first use of role tags (none on the source announcement): plain
    ///   untimed entries with no start time;
    /// - a pubkey with an active prior entry under the letter being emitted
    ///   keeps that entry's history verbatim;
    /// - a promotion or demotion between `M` and `m` records a per-letter
    ///   transition boundary: the old letter's active entry is closed with
    ///   `now` and the new letter's entry opens at `now`, restarting the
    ///   pubkey's ended record under that letter when one exists;
    /// - a pubkey whose prior entries all ended is started again by appending
    ///   `now` as a fresh start boundary to their record under the letter being
    ///   emitted; when their only ended record is under the other letter it is
    ///   kept verbatim and a new record opens at `now`;
    /// - a pubkey newly added while role tags are already in use starts at
    ///   `now`; the author is exempt because an author absent from prior role
    ///   tags was implicitly a member for the repository's entire history;
    /// - a removed pubkey's active entry is closed under its own letter by
    ///   appending `now` as an end boundary (inserting a `0` start when the
    ///   entry recorded no history), and already-ended records are kept so a
    ///   later re-add restarts them rather than forgetting they ever held the
    ///   role;
    /// - an invalid self-`defer` is preserved byte-for-byte for audit and is
    ///   never passed through the ordinary transition logic by an unrelated
    ///   edit;
    /// - every other unparseable record — malformed history boundaries or a
    ///   missing, empty, or non-hex subject — is likewise preserved
    ///   byte-for-byte: it can be neither opened nor closed, never enters the
    ///   active roster, and an unrelated edit must not silently rewrite or drop
    ///   signed history (replication into another author's view filters these
    ///   out instead, see [`RepoRef::role_history_for_replication`]);
    /// - moderator (`o`) tags are preserved verbatim — ngit does not yet assign
    ///   or end moderators.
    pub fn generate_role_tags(&self, author: &PublicKey, now: u64) -> Vec<Tag> {
        // Prior maintainer-role entries per pubkey, split per letter
        // (`[0]` = `M`, `[1]` = `m`) since a pubkey may appear in one tag of
        // each. Entries without a pubkey slot carry no information and are
        // dropped; moderator tags pass through untouched. Among duplicate
        // same-letter entries an active one wins, otherwise the first.
        fn upsert(slot: &mut Option<Vec<String>>, entry: Vec<String>) {
            match slot {
                Some(existing)
                    if role_entry_is_active(existing) || !role_entry_is_active(&entry) => {}
                _ => *slot = Some(entry),
            }
        }
        let mut prior: Vec<(String, [Option<Vec<String>>; 2])> = Vec::new();
        let mut moderator_tags: Vec<Tag> = Vec::new();
        let mut invalid_self_defer_tags: Vec<Tag> = Vec::new();
        let mut malformed_tags: Vec<Tag> = Vec::new();
        let author_hex = author.to_string();
        for tag in &self.role_tags {
            let slice = tag.as_slice();
            let Some(name) = slice.first() else { continue };
            if role_entry_is_self_defer(slice, &author_hex) {
                invalid_self_defer_tags.push(tag.clone());
                continue;
            }
            if name == "o" {
                moderator_tags.push(tag.clone());
                continue;
            }
            if role_boundaries(slice).is_none() {
                malformed_tags.push(tag.clone());
                continue;
            }
            let Some(pk) = slice.get(1).filter(|value| !value.is_empty()) else {
                malformed_tags.push(tag.clone());
                continue;
            };
            if PublicKey::from_str(pk).is_err() {
                malformed_tags.push(tag.clone());
                continue;
            }
            let index = usize::from(name != "M");
            if let Some((_, records)) = prior.iter_mut().find(|(p, _)| p == pk) {
                upsert(&mut records[index], slice.to_vec());
            } else {
                let mut records = [None, None];
                upsert(&mut records[index], slice.to_vec());
                prior.push((pk.clone(), records));
            }
        }

        let first_use_of_role_tags = self.role_tags.is_empty();
        let lead_hex = self.lead.map(|pk| pk.to_string());
        let mut tags: Vec<Tag> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        for pk in &self.maintainers {
            let pk_hex = pk.to_string();
            if !seen.insert(pk_hex.clone()) {
                continue;
            }
            let is_lead = lead_hex.as_deref() == Some(pk_hex.as_str());
            let letter = if is_lead { "M" } else { "m" };
            let (current_index, other_index) = if is_lead { (0, 1) } else { (1, 0) };
            let records = prior.iter().find(|(p, _)| *p == pk_hex).map(|(_, r)| r);
            let current_record = records.and_then(|r| r[current_index].clone());
            let other_record = records.and_then(|r| r[other_index].clone());

            let mut parts = vec![letter.to_string(), pk_hex.clone()];
            if let Some(entry) = &current_record {
                parts.extend(entry[2..].iter().cloned());
                if !role_entry_is_active(entry) {
                    // stopped record under this letter: start again now (a
                    // re-add, or a transition back to this letter)
                    restart_role_entry(&mut parts, now);
                }
            } else if other_record.is_some() || (!first_use_of_role_tags && pk_hex != author_hex) {
                // the record under this letter opens now: a per-letter
                // transition from the other letter, a re-add under a new
                // letter, or a pubkey newly added while role tags are in use
                parts.push(now.to_string());
            }
            tags.push(Tag::parse(parts).unwrap());

            // the other letter's record: a transition closes its active
            // entry; an already-ended one is kept so the transition history
            // survives
            if let Some(mut entry) = other_record {
                if role_entry_is_active(&entry) {
                    close_role_entry(&mut entry, now);
                }
                tags.push(Tag::parse(entry).unwrap());
            }
        }

        // removed maintainers: prior records whose pubkey is no longer in
        // the typed field are closed under their own letter; already-ended
        // records are kept
        for (pk_hex, records) in &prior {
            if !seen.insert(pk_hex.clone()) {
                continue;
            }
            for entry in records.iter().flatten() {
                let mut entry = entry.clone();
                if role_entry_is_active(&entry) {
                    close_role_entry(&mut entry, now);
                }
                tags.push(Tag::parse(entry).unwrap());
            }
        }

        tags.extend(moderator_tags);
        tags.extend(invalid_self_defer_tags);
        tags.extend(malformed_tags);
        tags
    }

    /// Role-history records for a republish of this announcement (the
    /// author's own prior announcement), feeding
    /// [`RepoRef::generate_role_tags`].
    ///
    /// Returns the announcement's role tags verbatim. When the announcement
    /// predates maintainer role tags — its members are listed only via the
    /// deprecated `maintainers` tag or the author's implicit membership —
    /// untimed entries are materialized from its maintainer listing so that
    /// a member dropped by the republish is closed with an end boundary
    /// rather than silently unlisted. Continuing members still emit the same
    /// untimed entries a first use of role tags would produce; only a member
    /// added in the same republish gains a start boundary, which is accurate
    /// since the prior listing proves they were not a member before.
    pub fn role_history_for_republish(&self) -> Vec<Tag> {
        self.role_history_for_republish_with_lead(self.lead)
    }

    /// Build republish history while classifying a pre-role-tag listing under
    /// the lead the replacement announcement will assert.
    ///
    /// Existing indexed history is always returned verbatim. The lead
    /// override matters only when materializing a legacy or implicit listing:
    /// it lets the first role-aware announcement describe the prior sole
    /// maintainer as the lead from the beginning instead of inventing and
    /// immediately closing a co-maintainer interval for them.
    pub fn role_history_for_republish_with_lead(&self, lead: Option<PublicKey>) -> Vec<Tag> {
        let mut tags = self.role_tags.clone();
        let has_maintainer_entries = tags
            .iter()
            .any(|tag| matches!(tag.as_slice().first().map(String::as_str), Some("M" | "m")));
        if !has_maintainer_entries {
            for pk in &self.maintainers {
                let letter = if lead == Some(*pk) { "M" } else { "m" };
                tags.push(Tag::parse([letter, &pk.to_string()]).unwrap());
            }
        }
        tags
    }

    /// Role history safe to copy from this announcement into another
    /// author's view. Invalid self-`defer` records stay on their source event
    /// for audit but are not laundered into valid-looking third-party history.
    /// Every other unparseable record — malformed history boundaries or a
    /// missing, empty, or non-hex subject, in `o` tags as much as `M`/`m` — is
    /// excluded too: the
    /// author's own announcement preserves it byte-for-byte for audit (see
    /// [`RepoRef::generate_role_tags`]), so a copy relying on the old
    /// silent-drop emission would otherwise replicate the corruption into
    /// every follower's announcement.
    fn role_history_for_replication(&self, source_author: PublicKey) -> Vec<Tag> {
        let source_author = source_author.to_string();
        self.role_history_for_republish()
            .into_iter()
            .filter(|tag| {
                let slice = tag.as_slice();
                !role_entry_is_self_defer(slice, &source_author)
                    && role_boundaries(slice).is_some()
                    && slice
                        .get(1)
                        .is_some_and(|subject| PublicKey::from_str(subject).is_ok())
            })
            .collect()
    }

    /// Build the accepting maintainer's first indexed role view.
    ///
    /// The relationships the accepter confirms start at `now`. Other role
    /// records from the resolved lead (or selected maintainer when there is
    /// no lead) are retained as history, but a currently-active record ends
    /// in `defer` so this announcement does not assign that third party.
    pub fn role_history_for_acceptance(
        &self,
        author: &PublicKey,
        maintainers: &[PublicKey],
        lead: Option<PublicKey>,
        now: u64,
    ) -> Vec<Tag> {
        let history_author = lead.unwrap_or(self.selected_maintainer);
        let source = self
            .events
            .values()
            .find(|event| event.pubkey == history_author)
            .and_then(|event| RepoRef::try_from((event.clone(), None)).ok());
        let source_history = source.as_ref().map_or_else(Vec::new, |source| {
            source.role_history_for_replication(history_author)
        });

        let active_subjects: HashSet<String> =
            maintainers.iter().map(PublicKey::to_string).collect();
        let author_hex = author.to_string();
        debug_assert!(maintainers.contains(author));
        let mut history = Vec::new();
        for tag in source_history {
            let slice = tag.as_slice();
            let Some(name @ ("M" | "m" | "o")) = slice.first().map(String::as_str) else {
                continue;
            };
            let Some(subject) = slice.get(1) else {
                continue;
            };
            if name == "o" && subject == &author_hex {
                continue;
            }
            if active_subjects.contains(subject) && name != "o" {
                continue;
            }
            let mut parts = slice.to_vec();
            if role_entry_is_active(&parts) {
                if parts.len().is_multiple_of(2) {
                    parts.push("0".to_string());
                }
                parts.push("defer".to_string());
            }
            history.push(Tag::parse(parts).unwrap());
        }

        for maintainer in maintainers {
            let letter = if lead == Some(*maintainer) { "M" } else { "m" };
            history.push(
                Tag::parse(vec![
                    letter.to_string(),
                    maintainer.to_string(),
                    now.to_string(),
                ])
                .unwrap(),
            );
        }
        history
    }

    /// Prepare an explicit role acceptance from an existing announcement
    /// whose self-role ended in invalid `defer`.
    ///
    /// A maintainer self-`defer` record is closed at its one signed successor
    /// when history supplies an unambiguous boundary, or at the acceptance
    /// boundary otherwise. The accepted role is then opened at the acceptance
    /// boundary by the ordinary role generator. Other malformed self-role
    /// records are preserved for a separate signer choice. This method is
    /// intentionally used only by an explicit acceptance command; unrelated
    /// edits preserve every malformed tag verbatim.
    fn self_defer_acceptance_repair_end(&self, author: &PublicKey, now: u64) -> Result<u64> {
        let author_hex = author.to_string();
        let invalid_maintainer_tags = self
            .role_tags
            .iter()
            .filter(|tag| {
                let slice = tag.as_slice();
                matches!(slice.first().map(String::as_str), Some("M" | "m"))
                    && role_entry_is_self_defer(slice, &author_hex)
            })
            .collect::<Vec<_>>();
        let invalid_self_defers = self.invalid_self_defers();
        let invalid_maintainer_records = invalid_self_defers
            .iter()
            .filter(|invalid| invalid.author == *author && invalid.role != "o")
            .collect::<Vec<_>>();
        if invalid_maintainer_records.is_empty() || invalid_maintainer_tags.is_empty() {
            bail!("maintainer acceptance requires an invalid maintainer self-defer record");
        }
        if invalid_maintainer_records.len() > 1 || invalid_maintainer_tags.len() > 1 {
            bail!(
                "maintainer acceptance cannot infer one prior role from multiple invalid self-defer records"
            );
        }
        let invalid_boundaries = role_boundaries(invalid_maintainer_tags[0].as_slice()).unwrap();
        if invalid_boundaries.len() != 2 {
            bail!(
                "maintainer acceptance can repair only a simple self-role start followed by defer"
            );
        }
        let has_other_historical_self_role = self.role_tags.iter().any(|tag| {
            let slice = tag.as_slice();
            slice.get(1) == Some(&author_hex)
                && !role_entry_is_self_defer(slice, &author_hex)
                && role_boundaries(slice).is_some_and(|boundaries| boundaries.len() >= 2)
        });
        if has_other_historical_self_role {
            bail!(
                "maintainer acceptance cannot safely combine repair with existing self-role history"
            );
        }
        if invalid_self_defers.iter().any(|invalid| {
            invalid.author == *author
                && invalid.role == "o"
                && !invalid.superseded
                && invalid.start >= now
        }) {
            bail!(
                "maintainer acceptance would leave another invalid self-defer without a later active self-role"
            );
        }
        let invalid = &invalid_maintainer_records[0];
        let repair_end = if invalid.superseded {
            invalid.suggested_end.context(
                "maintainer acceptance cannot infer one boundary from multiple signed self-role successors",
            )?
        } else {
            now
        };
        if invalid.start > repair_end {
            bail!(
                "the invalid self-defer start {} is later than its repair boundary {repair_end}",
                invalid.start
            );
        }
        if repair_end > now {
            bail!(
                "the invalid self-defer repair boundary {repair_end} is later than the acceptance boundary {now}"
            );
        }
        Ok(repair_end)
    }

    /// Return whether explicit maintainership acceptance can safely repair the
    /// author's invalid self-`defer` at `now` without importing prior history.
    /// Consolidated repository views resolve the author's retained event;
    /// standalone parsed announcements validate themselves.
    pub fn self_defer_acceptance_is_eligible(&self, author: &PublicKey, now: u64) -> bool {
        if self.selected_maintainer == *author {
            return self.self_defer_acceptance_repair_end(author, now).is_ok();
        }
        self.events
            .get(&self.announcement_coordinate(author))
            .and_then(|event| RepoRef::try_from((event.clone(), None)).ok())
            .is_some_and(|author_ref| {
                author_ref
                    .self_defer_acceptance_repair_end(author, now)
                    .is_ok()
            })
    }

    pub fn role_history_for_self_defer_acceptance(
        &self,
        author: &PublicKey,
        maintainers: &[PublicKey],
        lead: Option<PublicKey>,
        now: u64,
    ) -> Result<Vec<Tag>> {
        let repair_end = self.self_defer_acceptance_repair_end(author, now)?;
        let author_hex = author.to_string();
        let active_subjects: HashSet<String> =
            maintainers.iter().map(PublicKey::to_string).collect();
        let mut role_tags = Vec::with_capacity(self.role_tags.len());
        for tag in &self.role_tags {
            let slice = tag.as_slice();
            let is_maintainer_self_defer =
                matches!(slice.first().map(String::as_str), Some("M" | "m"))
                    && role_entry_is_self_defer(slice, &author_hex);
            if is_maintainer_self_defer {
                let mut parts = slice.to_vec();
                *parts.last_mut().unwrap() = repair_end.to_string();
                role_tags.push(Tag::parse(parts).unwrap());
                continue;
            }
            // Mirror [`RepoRef::role_history_for_acceptance`]'s third-party
            // handling: an active record naming a subject outside the
            // accepted roster is re-emitted with a trailing `defer` — "I no
            // longer assert this role" — instead of passing an `o` through
            // still active or letting the role generator close an `m` with a
            // fabricated numeric departure. Unparseable records fail
            // `role_entry_is_active` and stay byte-for-byte for audit.
            let is_active_third_party = slice.first().is_some_and(|name| is_role_tag_name(name))
                && slice.get(1).is_some_and(|subject| {
                    !subject.is_empty()
                        && subject != &author_hex
                        && !active_subjects.contains(subject)
                })
                && role_entry_is_active(slice);
            if is_active_third_party {
                let mut parts = slice.to_vec();
                if parts.len().is_multiple_of(2) {
                    parts.push("0".to_string());
                }
                parts.push("defer".to_string());
                role_tags.push(Tag::parse(parts).unwrap());
                continue;
            }
            role_tags.push(tag.clone());
        }

        let mut accepting = self.clone();
        accepting.role_tags = role_tags;
        accepting.maintainers = maintainers.to_vec();
        accepting.lead = lead;
        Ok(accepting.generate_role_tags(author, now))
    }

    /// Apply one signer-approved repair to an invalid self-`defer` record.
    ///
    /// `end` is `None` when the signer chooses to continue the role (remove
    /// the sentinel), or the chosen numeric end boundary otherwise. A signed,
    /// unambiguous successor fixes the only safe numeric boundary; ambiguous
    /// history requires the caller to supply a boundary explicitly. The
    /// repaired interval and a same-role successor are emitted as one
    /// multi-interval record, matching NIP-34's one-record-per-role shape.
    /// Any same-role history that cannot be merged without interpretation is
    /// refused.
    ///
    /// replacement timestamp bounds every repair so future-dated history
    /// cannot be normalized into an end that predates its start.
    pub fn repair_self_defer(
        &mut self,
        author: &PublicKey,
        role: &str,
        end: Option<u64>,
        replacement_at: u64,
    ) -> Result<()> {
        if !matches!(role, "M" | "m" | "o") {
            bail!("self-defer repair role must be M, m, or o");
        }
        let author_hex = author.to_string();
        let matching = self
            .role_tags
            .iter()
            .enumerate()
            .filter(|(_, tag)| {
                let slice = tag.as_slice();
                slice.first().map(String::as_str) == Some(role)
                    && role_entry_is_self_defer(slice, &author_hex)
            })
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        if matching.len() != 1 {
            bail!(
                "expected exactly one invalid self-{role} defer record, found {}",
                matching.len()
            );
        }
        let invalid = self
            .invalid_self_defers()
            .into_iter()
            .filter(|invalid| invalid.author == *author && invalid.role == role)
            .collect::<Vec<_>>();
        if invalid.len() != 1 {
            bail!(
                "expected exactly one invalid self-{role} defer health record, found {}",
                invalid.len()
            );
        }
        let invalid = &invalid[0];
        if invalid.start > replacement_at {
            bail!(
                "the invalid self-{role} start {} is later than the replacement boundary {replacement_at}",
                invalid.start
            );
        }
        if let Some(boundary) = end {
            if boundary < invalid.start || boundary > replacement_at {
                bail!(
                    "the self-{role} repair boundary must be between {} and {replacement_at}",
                    invalid.start
                );
            }
            if let Some(suggested) = invalid.suggested_end {
                if suggested != boundary {
                    bail!(
                        "the signed successor supplies {suggested} as the unambiguous repair boundary"
                    );
                }
            }
        } else if invalid.superseded {
            if let Some(suggested) = invalid.suggested_end {
                bail!("a later signed self-role supersedes this interval; end it at {suggested}");
            }
            bail!(
                "multiple later signed self-roles supersede this interval; choose a numeric end boundary"
            );
        }

        let valid_same_role = self
            .role_tags
            .iter()
            .enumerate()
            .filter(|(_, tag)| {
                let slice = tag.as_slice();
                slice.first().map(String::as_str) == Some(role)
                    && slice.get(1) == Some(&author_hex)
                    && !role_entry_is_self_defer(slice, &author_hex)
                    && role_boundaries(slice).is_some()
            })
            .collect::<Vec<_>>();
        if valid_same_role.len() > 1 {
            bail!("announcement has duplicate valid self-{role} records");
        }
        let successor = valid_same_role.first().map(|(index, tag)| {
            let boundaries = role_boundaries(tag.as_slice()).unwrap();
            (*index, tag.as_slice().to_vec(), boundaries)
        });
        if let Some((_, _, boundaries)) = &successor {
            if !matches!(
                (end, boundaries.as_slice()),
                (Some(boundary), [RoleBoundary::Timestamp(start)]) if boundary == *start
            ) {
                bail!("the valid self-{role} record cannot merge with this repair boundary");
            }
        }

        let index = matching[0];
        let mut parts = self.role_tags[index].as_slice().to_vec();
        if let Some(boundary) = end {
            *parts.last_mut().unwrap() = boundary.to_string();
            if let Some((_, successor_parts, _)) = &successor {
                parts.extend(successor_parts[2..].iter().cloned());
            }
        } else {
            parts.pop();
            if role == "o" {
                if !self.moderators.contains(author) {
                    self.moderators.push(*author);
                }
            } else {
                if !self.maintainers.contains(author) {
                    self.maintainers.push(*author);
                }
                if role == "M" {
                    self.lead = Some(*author);
                }
            }
        }
        self.role_tags[index] = Tag::parse(parts).unwrap();
        if let Some((successor_index, _, _)) = successor {
            self.role_tags.remove(successor_index);
        }
        Ok(())
    }

    /// Build the role-history source for a confirmed co-maintainer preparing
    /// to receive the lead.
    ///
    /// The current lead's moderator records are canonical for the active
    /// roster, including pending moderator invitations. They replace the
    /// candidate's deferred copies of the same records. Candidate-only ended
    /// moderator history is retained so preparation does not erase a signed
    /// historical view.
    pub fn role_history_for_prepared_lead(&self, current_lead: &RepoRef) -> Vec<Tag> {
        let candidate = self.selected_maintainer.to_string();
        let lead_history =
            current_lead.role_history_for_replication(current_lead.selected_maintainer);
        let lead_moderator_subjects: HashSet<String> = lead_history
            .iter()
            .filter_map(|tag| {
                let slice = tag.as_slice();
                (slice.first().map(String::as_str) == Some("o") && slice.get(1) != Some(&candidate))
                    .then(|| slice.get(1).cloned())
                    .flatten()
            })
            .collect();
        let mut history: Vec<Tag> = self
            .role_history_for_republish()
            .into_iter()
            .filter(|tag| {
                let slice = tag.as_slice();
                slice.first().map(String::as_str) != Some("o")
                    || slice
                        .get(1)
                        .is_none_or(|subject| !lead_moderator_subjects.contains(subject))
            })
            .collect();
        history.extend(lead_history.into_iter().filter(|tag| {
            let slice = tag.as_slice();
            slice.first().map(String::as_str) == Some("o") && slice.get(1) != Some(&candidate)
        }));
        history
    }

    /// Retain all known role history while delegating current third-party
    /// assignments to a lead.
    ///
    /// Active maintainer records naming `author` or `lead` remain available
    /// for the normal role-transition generator. Every other active role is
    /// changed to a `defer`-ended copy so it carries history without making
    /// an assignment from this announcement. A legacy listing is classified
    /// under the destination lead before deferral, so an existing relationship
    /// to that lead materializes directly as untimed `M` rather than as an
    /// `m`-to-`M` transition at publication time.
    pub fn defer_third_party_roles(&mut self, author: PublicKey, lead: PublicKey) {
        self.role_tags = self.role_history_for_republish_with_lead(Some(lead));
        let author = author.to_string();
        let lead = lead.to_string();
        for tag in &mut self.role_tags {
            let slice = tag.as_slice();
            let is_active_relationship =
                matches!(slice.first().map(String::as_str), Some("M" | "m" | "o"))
                    && role_entry_is_active(slice);
            let keep_active = slice.get(1).is_some_and(|subject| {
                subject == &author
                    || (subject == &lead
                        && matches!(slice.first().map(String::as_str), Some("M" | "m")))
            });
            if !is_active_relationship || keep_active {
                continue;
            }
            let mut parts = slice.to_vec();
            if parts.len().is_multiple_of(2) {
                parts.push("0".to_string());
            }
            parts.push("defer".to_string());
            *tag = Tag::parse(parts).unwrap();
        }
    }

    /// Merge the resolved lead's retained history into this maintainer's
    /// view before following a new lead.
    ///
    /// The author's own role and their previous direct `M` relationship stay
    /// active long enough for [`RepoRef::generate_role_tags`] to perform the
    /// numeric transition. Other current assignments become `defer` copies.
    /// For a maintainer removed by the lead, the lead's numeric self-role end
    /// replaces the stale active self record.
    pub fn role_history_for_follow_lead(
        &self,
        canonical_lead: &RepoRef,
        author: PublicKey,
        old_lead: PublicKey,
        new_lead: PublicKey,
        author_is_active: bool,
    ) -> Result<Vec<Tag>> {
        fn key(parts: &[String]) -> Option<(String, String)> {
            let name = parts.first()?;
            let subject = parts.get(1)?;
            is_role_tag_name(name).then(|| (name.clone(), subject.clone()))
        }

        let author_hex = author.to_string();
        let old_lead_hex = old_lead.to_string();
        let new_lead_hex = new_lead.to_string();
        let author_declined = self.events.values().any(|event| {
            event.pubkey == author && announcement_author_declines_maintainership(event)
        }) || (!self.maintainers.contains(&author)
            && self.role_tags.iter().any(|tag| {
                let slice = tag.as_slice();
                slice.get(1) == Some(&author_hex)
                    && matches!(slice.first().map(String::as_str), Some("M" | "m"))
            }));

        let mut records: Vec<(Vec<String>, bool)> = self
            .role_history_for_republish_with_lead(Some(new_lead))
            .into_iter()
            .map(|tag| (tag.as_slice().to_vec(), true))
            .collect();
        for tag in canonical_lead.role_history_for_replication(canonical_lead.selected_maintainer) {
            let parts = tag.as_slice().to_vec();
            let Some(record_key) = key(&parts) else {
                continue;
            };
            let subject = &record_key.1;
            if record_key.0 == "o" && subject == &author_hex {
                continue;
            }
            let relationship_subject = [
                author_hex.as_str(),
                old_lead_hex.as_str(),
                new_lead_hex.as_str(),
            ]
            .contains(&subject.as_str());
            let replace_author = subject == &author_hex && !author_is_active && !author_declined;
            if let Some(index) = records
                .iter()
                .position(|(existing, _)| key(existing).as_ref() == Some(&record_key))
            {
                if replace_author || !relationship_subject {
                    records[index] = (parts, false);
                }
            } else if subject != &new_lead_hex || !role_entry_is_active(&parts) {
                // The lead's view can supply replicated history, including
                // ended intervals and an active old-lead role that this
                // publisher will defer. It cannot supply evidence for a
                // missing active publisher-to-new-lead relationship: that
                // direct pointer is genuinely new and generate_role_tags
                // starts it at the replacement timestamp.
                records.push((parts, false));
            }
        }

        for (parts, from_author) in &mut records {
            if !role_entry_is_active(parts) {
                continue;
            }
            let name = parts.first().map(String::as_str);
            let subject = parts.get(1).map(String::as_str);
            let keep_active = (*from_author && name == Some("o") && subject == Some(&author_hex))
                || (*from_author
                    && matches!(name, Some("M" | "m"))
                    && ((author_is_active && subject == Some(&author_hex))
                        || (name == Some("M")
                            && matches!(subject, Some(value) if value == old_lead_hex || value == new_lead_hex))));
            if keep_active {
                continue;
            }
            if parts.len().is_multiple_of(2) {
                parts.push("0".to_string());
            }
            parts.push("defer".to_string());
        }

        if !author_is_active {
            let has_numeric_self_end = records.iter().any(|(parts, _)| {
                parts.get(1) == Some(&author_hex)
                    && matches!(parts.first().map(String::as_str), Some("M" | "m"))
                    && role_boundaries(parts).is_some_and(|boundaries| {
                        boundaries.len().is_multiple_of(2)
                            && matches!(boundaries.last(), Some(RoleBoundary::Timestamp(_)))
                    })
            });
            if !has_numeric_self_end {
                bail!("the lead view has no numeric end for your maintainer role");
            }
        }

        Ok(records
            .into_iter()
            .map(|(parts, _)| Tag::parse(parts).unwrap())
            .collect())
    }

    /// Record the target author's signed acceptance or departure boundary in
    /// this announcement's existing relationship to them.
    ///
    /// Active local assignments remain active when an acceptance start is
    /// adopted. A local `defer` copy remains inactive. A signed departure
    /// closes either form and removes only that target from the typed active
    /// roster.
    pub fn acknowledge_maintainer_event(
        &mut self,
        target_event: &nostr::prelude::Event,
    ) -> Result<MaintainerAcknowledgement> {
        let target = target_event.pubkey;
        let target_hex = target.to_string();
        let target_self_records: Vec<Vec<String>> = target_event
            .tags
            .iter()
            .map(|tag| tag.as_slice())
            .filter(|slice| {
                matches!(slice.first().map(String::as_str), Some("M" | "m"))
                    && slice.get(1) == Some(&target_hex)
                    && role_boundaries(slice).is_some()
            })
            .map(<[String]>::to_vec)
            .collect();
        let active_self_records: Vec<&Vec<String>> = target_self_records
            .iter()
            .filter(|record| role_entry_is_active(record))
            .collect();
        if active_self_records.len() > 1 {
            bail!("the target announcement has conflicting active self roles");
        }

        let observation = if let Some(record) = active_self_records.first() {
            let at = role_boundaries(record)
                .and_then(|boundaries| boundaries.last().copied())
                .and_then(|boundary| match boundary {
                    RoleBoundary::Timestamp(timestamp) => Some(timestamp),
                    RoleBoundary::Defer => None,
                })
                .unwrap_or_else(|| target_event.created_at.as_secs());
            (true, at)
        } else if announcement_author_declines_maintainership(target_event) {
            let at = target_self_records
                .iter()
                .filter_map(|record| role_boundaries(record))
                .filter_map(|boundaries| match boundaries.last() {
                    Some(RoleBoundary::Timestamp(timestamp)) if boundaries.len() % 2 == 0 => {
                        Some(*timestamp)
                    }
                    _ => None,
                })
                .max()
                .context("the target departure has no signed numeric end boundary")?;
            (false, at)
        } else if target_self_records.is_empty() {
            (true, target_event.created_at.as_secs())
        } else {
            bail!("the target announcement records no active maintainer self role");
        };

        self.role_tags = self.role_history_for_republish();
        let mut candidates: Vec<usize> = self
            .role_tags
            .iter()
            .enumerate()
            .filter_map(|(index, tag)| {
                let slice = tag.as_slice();
                (matches!(slice.first().map(String::as_str), Some("M" | "m"))
                    && slice.get(1) == Some(&target_hex)
                    && role_boundaries(slice).is_some())
                .then_some(index)
            })
            .collect();
        candidates.sort_by_key(|index| {
            let slice = self.role_tags[*index].as_slice();
            if role_entry_is_active(slice) {
                0
            } else if slice.last().is_some_and(|value| value == "defer") {
                1
            } else {
                2
            }
        });
        let index = candidates
            .first()
            .copied()
            .context("your announcement has no relationship to that maintainer")?;
        let mut parts = self.role_tags[index].as_slice().to_vec();
        let boundaries = role_boundaries(&parts).unwrap();
        let (accepted, at) = observation;
        let changed = if accepted {
            if !role_entry_is_active(&parts) && parts.last().is_none_or(|value| value != "defer") {
                bail!("your relationship to that maintainer has already ended");
            }
            let prior_start = boundaries
                .iter()
                .rev()
                .find_map(|boundary| match boundary {
                    RoleBoundary::Timestamp(timestamp) => Some(*timestamp),
                    RoleBoundary::Defer => None,
                })
                .unwrap_or(0);
            if at < prior_start {
                bail!("the signed acceptance predates your invitation boundary");
            }
            let start_index = if parts.last().is_some_and(|value| value == "defer") {
                parts.len() - 2
            } else if boundaries.is_empty() {
                parts.push(at.to_string());
                parts.len() - 1
            } else {
                parts.len() - 1
            };
            let changed = parts[start_index] != at.to_string();
            parts[start_index] = at.to_string();
            changed
        } else {
            let start_boundary = if boundaries.len().is_multiple_of(2) {
                boundaries
                    .len()
                    .checked_sub(2)
                    .and_then(|index| boundaries.get(index))
            } else {
                boundaries.last()
            };
            let start = match start_boundary {
                Some(RoleBoundary::Timestamp(timestamp)) => *timestamp,
                Some(RoleBoundary::Defer) | None => 0,
            };
            if at < start {
                bail!("the signed departure predates your relationship start");
            }
            if role_entry_is_active(&parts) {
                if boundaries.is_empty() {
                    parts.push("0".to_string());
                }
                parts.push(at.to_string());
                true
            } else {
                let end = at.to_string();
                let changed = parts.last() != Some(&end);
                *parts.last_mut().unwrap() = end;
                changed
            }
        };
        self.role_tags[index] = Tag::parse(parts).unwrap();

        if accepted {
            Ok(MaintainerAcknowledgement::Accepted { at, changed })
        } else {
            self.maintainers.retain(|maintainer| *maintainer != target);
            if self.lead == Some(target) {
                self.lead = None;
            }
            Ok(MaintainerAcknowledgement::Departed { at, changed })
        }
    }

    /// End the author's own self-role in this announcement, per NIP-34's "a
    /// member MAY leave by ending their self-role": every active role entry
    /// naming `author` — `M`, `m` and `o` alike — is closed with `now` as an
    /// end boundary, and the author is removed from the typed membership
    /// fields so a republish emits the closed records instead of an active
    /// listing. The self-declaration takes precedence over maintainer
    /// assignments in other members' announcements.
    ///
    /// History is first materialized via
    /// [`RepoRef::role_history_for_republish`], and an author who was only
    /// implicitly a member next to existing role tags gains an untimed `m`
    /// entry to close — without a closed self-entry the republished event
    /// would carry no record of the author and NIP-34 would make them an
    /// implicit maintainer again.
    ///
    /// Returns whether an active role was ended; `false` means the author
    /// held no active role in this announcement (nothing to leave), and the
    /// announcement is left unchanged apart from the history
    /// materialization.
    pub fn end_self_role(&mut self, author: &PublicKey, now: u64) -> bool {
        self.role_tags = self.role_history_for_republish();
        let author_hex = author.to_string();
        if self.maintainers.contains(author)
            && !self.role_tags.iter().any(|tag| {
                let slice = tag.as_slice();
                matches!(slice.first().map(String::as_str), Some("M" | "m"))
                    && slice.get(1) == Some(&author_hex)
            })
        {
            // implicitly a member while role tags are already in use:
            // materialize the untimed self-entry the closure below ends
            self.role_tags.push(Tag::parse(["m", &author_hex]).unwrap());
        }
        let mut ended = false;
        for tag in &mut self.role_tags {
            let slice = tag.as_slice();
            if slice.get(1) == Some(&author_hex) && role_entry_is_active(slice) {
                let mut parts = slice.to_vec();
                close_role_entry(&mut parts, now);
                *tag = Tag::parse(parts).unwrap();
                ended = true;
            }
        }
        if !ended {
            return false;
        }
        self.maintainers.retain(|pk| pk != author);
        self.moderators.retain(|pk| pk != author);
        if self.lead == Some(*author) {
            self.lead = None;
        }
        true
    }

    /// Confirmed member coordinates without relay hints.
    ///
    /// Role subjects are fetched separately while resolving the repository
    /// graph. This set is used for repository-scoped event discovery, so an
    /// invitation must not make the invitee's pre-existing state, issues or
    /// proposals part of the repository before they acknowledge it.
    pub fn coordinates(&self) -> HashSet<Nip19Coordinate> {
        let mut res = HashSet::new();
        for member in self.confirmed_members() {
            res.insert(self.announcement_coordinate(&member));
        }
        res
    }

    /// Members in announcement-tag order.
    ///
    /// Confirmed maintainers are followed by confirmed moderators. Invited
    /// maintainers and assigned-but-unacknowledged moderators are excluded:
    /// tagging an invitation would make the invitee's pre-existing
    /// same-identifier events appear to belong to this repository.
    pub fn members_for_announcement_tags(&self) -> Vec<PublicKey> {
        self.confirmed_members()
    }

    /// Directed maintainer relationships from the announcements we know.
    pub fn maintainer_edges(&self) -> Vec<MaintainerEdge> {
        let mut edges = Vec::new();
        let mut seen = HashSet::new();
        for event in self.events.values() {
            let Ok(event_ref) = RepoRef::try_from((event.clone(), None)) else {
                continue;
            };
            for to in event_ref.maintainers {
                if to != event.pubkey && seen.insert((event.pubkey, to)) {
                    edges.push(MaintainerEdge {
                        from: event.pubkey,
                        to,
                    });
                }
            }
        }
        edges.sort_by_key(|edge| (edge.from.to_hex(), edge.to.to_hex()));
        edges
    }

    /// Maintainers in the selected coordinate's reciprocally connected group.
    ///
    /// Per NIP-34 a listed pubkey is only invited until their own announcement
    /// makes the relationship reciprocal, and an invited pubkey's events MUST
    /// NOT be treated as authoritative. Confirmed maintainers are therefore
    /// the authoritative set: see [`RepoRef::is_authorized_maintainer`].
    ///
    /// An explicit `M` path is rooted at its terminal self-`M` lead; a
    /// leadless or legacy graph is rooted at the selected maintainer. A
    /// candidate is confirmed only when an already-confirmed member's
    /// announcement lists them *and* their own announcement lists an
    /// already-confirmed member. Mere reachability is not enough: in a cycle
    /// of unconfirmed invitees (A lists B, B lists C, C lists A) every
    /// invitee can reach the selected maintainer without any of them ever
    /// having acknowledged a confirmed member, so none is confirmed.
    pub fn confirmed_maintainers(&self) -> Vec<PublicKey> {
        let edges = self.maintainer_edges();
        // A member's own announcement takes precedence over assignments in
        // other announcements: no active `M`/`m` self-entry (they left, or
        // acknowledge only moderatorship) removes them from the candidate
        // set even when another member still lists them as a maintainer.
        let declined: HashSet<PublicKey> = self
            .events
            .values()
            .filter(|event| announcement_author_declines_maintainership(event))
            .map(|event| event.pubkey)
            .collect();
        self.resolve_confirmed_maintainers(&self.maintainers, &edges, &declined)
    }

    fn resolve_confirmed_maintainers(
        &self,
        candidates: &[PublicKey],
        edges: &[MaintainerEdge],
        declined: &HashSet<PublicKey>,
    ) -> Vec<PublicKey> {
        let mut confirmed: HashSet<PublicKey> = HashSet::new();
        if let Some(seed) = self.confirmation_seed(declined) {
            confirmed.insert(seed);
        }
        loop {
            let mut changed = false;
            for candidate in candidates {
                if confirmed.contains(candidate) || declined.contains(candidate) {
                    continue;
                }
                let listed_by_member = edges
                    .iter()
                    .any(|edge| edge.to == *candidate && confirmed.contains(&edge.from));
                let acknowledges_member = edges
                    .iter()
                    .any(|edge| edge.from == *candidate && confirmed.contains(&edge.to));
                if listed_by_member && acknowledges_member {
                    confirmed.insert(*candidate);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        candidates
            .iter()
            .copied()
            .filter(|maintainer| confirmed.contains(maintainer))
            .collect()
    }

    /// Choose the authority seed without granting authority merely because a
    /// coordinate was selected. An indexed `M` path must terminate at one
    /// active self-`M`; missing, conflicting, and cyclic paths seed nobody.
    /// Announcements without an active `M` retain the legacy/leadless selected
    /// coordinate seed.
    fn confirmation_seed(&self, declined: &HashSet<PublicKey>) -> Option<PublicKey> {
        let mut current = self.selected_maintainer;
        let mut followed_explicit_lead = false;
        let mut visited = HashSet::new();

        loop {
            if !visited.insert(current) {
                return None;
            }
            let Some(event) = self.events.values().find(|event| event.pubkey == current) else {
                return (!followed_explicit_lead && !declined.contains(&current))
                    .then_some(current);
            };
            let mut leads = Vec::new();
            for (letter, target) in active_role_entries(event) {
                if letter == "M" && !leads.contains(&target) {
                    leads.push(target);
                }
            }
            if leads.is_empty() {
                return (!followed_explicit_lead && !declined.contains(&current))
                    .then_some(current);
            }
            if leads.len() != 1 {
                return None;
            }
            let target = leads[0];
            followed_explicit_lead = true;
            if target == current {
                return (!declined.contains(&target)).then_some(target);
            }
            current = target;
        }
    }

    /// Whether `pubkey` holds maintainer authority.
    ///
    /// True only for confirmed maintainers: authoritative repository state
    /// (kind 30618) and maintainer-only actions such as merging are gated
    /// here. Invited maintainers do not qualify until they publish an
    /// announcement that makes the relationship reciprocal, and moderators
    /// (`o` role tags, [`RepoRef::moderators`]) never do: per NIP-34 they
    /// cannot publish authoritative repository state, so a moderator-only
    /// pubkey is excluded from the maintainer set this check is built on.
    /// Member actions — status (kinds 1630-1633), label, subject and
    /// cover-note events — are gated by [`RepoRef::is_authorized_member`]
    /// instead, which also counts confirmed moderators.
    pub fn is_authorized_maintainer(&self, pubkey: &PublicKey) -> bool {
        self.confirmed_maintainers().contains(pubkey)
    }

    /// Listed maintainers not reciprocally connected to the selected group.
    /// Their events are not authoritative until they accept; see
    /// [`RepoRef::is_authorized_maintainer`].
    pub fn invited_maintainers(&self) -> Vec<PublicKey> {
        let confirmed: HashSet<_> = self.confirmed_maintainers().into_iter().collect();
        self.maintainers
            .iter()
            .copied()
            .filter(|maintainer| !confirmed.contains(maintainer))
            .collect()
    }

    /// This announcement's coordinate for `public_key`, without relay hints.
    fn announcement_coordinate(&self, public_key: &PublicKey) -> Nip19Coordinate {
        Nip19Coordinate {
            coordinate: Coordinate {
                kind: Kind::GitRepoAnnouncement,
                public_key: *public_key,
                identifier: self.identifier.clone(),
            },
            relays: vec![],
        }
    }

    /// Moderators assigned by the confirmed maintainer group: pubkeys with an
    /// active `o` entry in a confirmed maintainer's announcement, in listing
    /// order.
    ///
    /// Per NIP-34 "An `o` role can only be assigned by an `M` or `m` member;
    /// the moderator's matching self-tag acknowledges rather than assigns
    /// it", so `o` entries in a moderator-only, invited-maintainer or
    /// outsider announcement assign nothing here.
    ///
    /// Assignment alone is an invitation, mirroring
    /// [`RepoRef::invited_maintainers`]: see
    /// [`RepoRef::confirmed_moderators`] for the acknowledged subset whose
    /// member actions are authorized. Self-leave precedence (an announcement
    /// recording only ended `o` self-entries) is applied by the consolidation
    /// in `get_repo_ref_from_cache`, which consults fetched announcements
    /// beyond this event map.
    pub fn assigned_moderators(&self) -> Vec<PublicKey> {
        let mut assigned = Vec::new();
        for maintainer in self.confirmed_maintainers() {
            let Some(event) = self.events.get(&self.announcement_coordinate(&maintainer)) else {
                continue;
            };
            for (letter, pk) in active_role_entries(event) {
                if letter == "o" && !assigned.contains(&pk) {
                    assigned.push(pk);
                }
            }
        }
        assigned
    }

    /// Moderators in the selected maintainer's reciprocally connected group:
    /// assigned an active `o` role by a confirmed maintainer *and*
    /// acknowledged by their own announcement.
    ///
    /// Per NIP-34 a pubkey is invited until their own announcement
    /// acknowledges the role and assigns a role to an existing member, so
    /// confirmation requires the moderator's announcement to carry an active
    /// `o` self-entry and an active role entry naming an already-confirmed
    /// member. That entry is read only as their acknowledgement of the
    /// group — a moderator's assignments assign nothing to others.
    /// Membership grows as a fixpoint so an acknowledgement toward another
    /// confirmed moderator also confirms.
    pub fn confirmed_moderators(&self) -> Vec<PublicKey> {
        let assigned = self.assigned_moderators();
        let confirmed_maintainers = self.confirmed_maintainers();
        let declined: HashSet<PublicKey> = self
            .events
            .values()
            .filter(|event| announcement_author_declines_moderatorship(event))
            .map(|event| event.pubkey)
            .collect();
        self.resolve_confirmed_moderators(&confirmed_maintainers, &assigned, &declined)
    }

    fn resolve_confirmed_moderators(
        &self,
        confirmed_maintainers: &[PublicKey],
        assigned: &[PublicKey],
        declined: &HashSet<PublicKey>,
    ) -> Vec<PublicKey> {
        let mut members: HashSet<PublicKey> = confirmed_maintainers.iter().copied().collect();
        let mut confirmed: Vec<PublicKey> = Vec::new();
        loop {
            let mut changed = false;
            for candidate in assigned {
                if confirmed.contains(candidate) || declined.contains(candidate) {
                    continue;
                }
                let Some(event) = self.events.get(&self.announcement_coordinate(candidate)) else {
                    continue;
                };
                let entries = active_role_entries(event);
                let acknowledges_role = entries
                    .iter()
                    .any(|(letter, pk)| letter == "o" && pk == candidate);
                let acknowledges_member = entries
                    .iter()
                    .any(|(_, pk)| pk != candidate && members.contains(pk));
                if acknowledges_role && acknowledges_member {
                    confirmed.push(*candidate);
                    members.insert(*candidate);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        confirmed
    }

    /// Resolve the membership that would result from replacing one author's
    /// active maintainer projection, without signing or publishing an event.
    ///
    /// `author_keeps_maintainership` is false for `repo leave`; an ordinary
    /// roster edit passes true. `author_keeps_moderatorship` is `None` when the
    /// edit preserves the author's current moderator self-role and
    /// `Some(false)` when leaving ends it. The author's third-party moderator
    /// assignments are unchanged, but cease to assign roles if the author is
    /// no longer a confirmed maintainer.
    pub fn membership_after_author_change(
        &self,
        author: PublicKey,
        replacement_maintainers: &[PublicKey],
        author_keeps_maintainership: bool,
        author_keeps_moderatorship: Option<bool>,
    ) -> (Vec<PublicKey>, Vec<PublicKey>) {
        let mut candidates = self.maintainers.clone();
        for candidate in replacement_maintainers {
            if !candidates.contains(candidate) {
                candidates.push(*candidate);
            }
        }

        let mut edges = self.maintainer_edges();
        edges.retain(|edge| edge.from != author);
        for target in replacement_maintainers {
            if *target != author
                && !edges
                    .iter()
                    .any(|edge| edge.from == author && edge.to == *target)
            {
                edges.push(MaintainerEdge {
                    from: author,
                    to: *target,
                });
            }
        }

        let mut declined_maintainers: HashSet<PublicKey> = self
            .events
            .values()
            .filter(|event| announcement_author_declines_maintainership(event))
            .map(|event| event.pubkey)
            .collect();
        if author_keeps_maintainership {
            declined_maintainers.remove(&author);
        } else {
            declined_maintainers.insert(author);
        }
        let maintainers =
            self.resolve_confirmed_maintainers(&candidates, &edges, &declined_maintainers);

        let mut assigned_moderators = Vec::new();
        for maintainer in &maintainers {
            let Some(event) = self.events.get(&self.announcement_coordinate(maintainer)) else {
                continue;
            };
            for (letter, pubkey) in active_role_entries(event) {
                if letter == "o" && !assigned_moderators.contains(&pubkey) {
                    assigned_moderators.push(pubkey);
                }
            }
        }
        let mut declined_moderators: HashSet<PublicKey> = self
            .events
            .values()
            .filter(|event| announcement_author_declines_moderatorship(event))
            .map(|event| event.pubkey)
            .collect();
        if let Some(keeps_role) = author_keeps_moderatorship {
            if keeps_role {
                declined_moderators.remove(&author);
            } else {
                declined_moderators.insert(author);
            }
        }
        let moderators = self.resolve_confirmed_moderators(
            &maintainers,
            &assigned_moderators,
            &declined_moderators,
        );

        (maintainers, moderators)
    }

    /// All current members: confirmed maintainers followed by confirmed
    /// moderators.
    ///
    /// Per NIP-34 all members can perform "other maintainer actions" —
    /// status (kinds 1630-1633), label, subject and cover-note events — but
    /// only maintainers may publish authoritative repository state, so
    /// state authority keeps using [`RepoRef::confirmed_maintainers`].
    pub fn confirmed_members(&self) -> Vec<PublicKey> {
        let mut members = self.confirmed_maintainers();
        for moderator in self.confirmed_moderators() {
            if !members.contains(&moderator) {
                members.push(moderator);
            }
        }
        members
    }

    /// Latest announcement from each confirmed member, ordered from oldest to
    /// newest using the NIP-01 addressable-event tie-break.
    ///
    /// The event map intentionally also retains invitations for reciprocal
    /// graph discovery. Consumers of shared repository metadata and personal
    /// infrastructure must use this filtered view so those discovery events
    /// do not become authoritative prematurely.
    pub(crate) fn confirmed_member_announcements(&self) -> Vec<&nostr::prelude::Event> {
        let members: HashSet<PublicKey> = self.confirmed_members().into_iter().collect();
        let mut events: Vec<&nostr::prelude::Event> = self
            .events
            .values()
            .filter(|event| members.contains(&event.pubkey))
            .collect();
        events.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        events
    }

    /// Whether `pubkey` may author member actions: status (kinds 1630-1633),
    /// label, subject and cover-note events. True for confirmed maintainers
    /// and confirmed moderators alike. Authoritative repository state (kind
    /// 30618) and maintainer-only actions such as merging remain gated by
    /// [`RepoRef::is_authorized_maintainer`].
    pub fn is_authorized_member(&self, pubkey: &PublicKey) -> bool {
        self.confirmed_members().contains(pubkey)
    }

    /// Resolve the lead by walking active `M` pointers from the selected
    /// coordinate, with legacy vote inference only when that rooted view has
    /// not adopted indexed roles.
    pub fn lead_resolution(&self) -> LeadResolution {
        fn event_for<'a>(repo_ref: &'a RepoRef, pubkey: &PublicKey) -> Option<&'a Event> {
            repo_ref
                .events
                .values()
                .find(|event| event.pubkey == *pubkey)
        }

        fn active_leads(event: &Event) -> Vec<PublicKey> {
            let mut leads = Vec::new();
            for tag in event.tags.iter() {
                let slice = tag.as_slice();
                if slice.first().map(String::as_str) != Some("M") || !role_entry_is_active(slice) {
                    continue;
                }
                if let Some(pubkey) = slice
                    .get(1)
                    .and_then(|value| PublicKey::from_str(value).ok())
                {
                    if !leads.contains(&pubkey) {
                        leads.push(pubkey);
                    }
                }
            }
            leads
        }

        fn has_indexed_roles(event: &Event) -> bool {
            event.tags.iter().any(|tag| {
                tag.as_slice()
                    .first()
                    .is_some_and(|name| is_role_tag_name(name))
            })
        }

        fn has_indexed_maintainer_role(event: &Event) -> bool {
            event
                .tags
                .iter()
                .any(|tag| matches!(tag.as_slice().first().map(String::as_str), Some("M" | "m")))
        }

        fn has_legacy_listing(event: &Event) -> bool {
            event
                .tags
                .iter()
                .any(|tag| tag.as_slice().first().map(String::as_str) == Some("maintainers"))
        }

        fn legacy_resolution(repo_ref: &RepoRef, confirmed: &HashSet<PublicKey>) -> LeadResolution {
            let selected = repo_ref.selected_maintainer;
            let mut votes: HashMap<PublicKey, usize> = HashMap::new();
            for event in repo_ref.events.values() {
                if !confirmed.contains(&event.pubkey) {
                    continue;
                }
                if has_indexed_roles(event) {
                    for target in active_leads(event) {
                        if target != event.pubkey && confirmed.contains(&target) {
                            *votes.entry(target).or_default() += 1;
                        }
                    }
                    continue;
                }
                for tag in event.tags.iter() {
                    let slice = tag.as_slice();
                    if slice.first().map(String::as_str) != Some("maintainers") {
                        continue;
                    }
                    for target in slice
                        .iter()
                        .skip(1)
                        .filter_map(|value| PublicKey::from_str(value).ok())
                    {
                        if target != event.pubkey && confirmed.contains(&target) {
                            *votes.entry(target).or_default() += 1;
                        }
                    }
                }
            }

            let Some(highest) = votes.values().copied().max() else {
                return LeadResolution {
                    lead: None,
                    source: LeadSource::None,
                    path: vec![selected],
                };
            };
            let winners: Vec<PublicKey> = votes
                .into_iter()
                .filter_map(|(pubkey, count)| (count == highest).then_some(pubkey))
                .collect();
            if winners.len() != 1 {
                return LeadResolution {
                    lead: None,
                    source: LeadSource::None,
                    path: vec![selected],
                };
            }
            let lead = winners[0];
            let mut path = vec![selected];
            if lead != selected {
                path.push(lead);
            }
            LeadResolution {
                lead: Some(lead),
                source: LeadSource::LegacyInferred,
                path,
            }
        }

        let selected = self.selected_maintainer;
        let confirmed: HashSet<PublicKey> = self.confirmed_maintainers().into_iter().collect();
        let Some(selected_event) = event_for(self, &selected) else {
            return LeadResolution {
                lead: None,
                source: LeadSource::Pending,
                path: vec![selected],
            };
        };

        let selected_leads = active_leads(selected_event);
        if selected_leads.is_empty() {
            if has_indexed_maintainer_role(selected_event) {
                return LeadResolution {
                    lead: None,
                    source: LeadSource::ExplicitNone,
                    path: vec![selected],
                };
            }
            if has_indexed_roles(selected_event) {
                return LeadResolution {
                    lead: None,
                    source: LeadSource::None,
                    path: vec![selected],
                };
            }
            if !has_legacy_listing(selected_event)
                && confirmed.len() == 1
                && confirmed.contains(&selected)
            {
                return LeadResolution {
                    lead: Some(selected),
                    source: LeadSource::ImplicitSole,
                    path: vec![selected],
                };
            }
            return legacy_resolution(self, &confirmed);
        }

        let mut path = vec![selected];
        let mut visited: HashSet<PublicKey> = HashSet::from([selected]);
        let mut current = selected;
        loop {
            let Some(event) = event_for(self, &current) else {
                return LeadResolution {
                    lead: None,
                    source: LeadSource::Pending,
                    path,
                };
            };
            let leads = active_leads(event);
            if leads.len() != 1 {
                return LeadResolution {
                    lead: None,
                    source: if leads.is_empty() {
                        LeadSource::Pending
                    } else {
                        LeadSource::Conflict
                    },
                    path,
                };
            }
            let target = leads[0];
            if target == current {
                return if confirmed.contains(&target) {
                    LeadResolution {
                        lead: Some(target),
                        source: LeadSource::Explicit,
                        path,
                    }
                } else {
                    LeadResolution {
                        lead: None,
                        source: LeadSource::Pending,
                        path,
                    }
                };
            }
            path.push(target);
            if !visited.insert(target) {
                return LeadResolution {
                    lead: None,
                    source: LeadSource::Conflict,
                    path,
                };
            }
            if event_for(self, &target).is_some_and(announcement_author_declines_maintainership) {
                return LeadResolution {
                    lead: None,
                    source: LeadSource::Conflict,
                    path,
                };
            }
            current = target;
        }
    }

    /// Terminal lead for callers which do not need source or path details.
    pub fn lead_maintainer(&self) -> Option<PublicKey> {
        self.lead_resolution().lead
    }

    /// How `pubkey`'s membership is recorded across the announcements in
    /// `events`. An active indexed role tag naming the pubkey takes
    /// precedence; failing that, a `maintainers` listing on a role-tag-free
    /// announcement counts as the deprecated fallback (per NIP-34 the
    /// deprecated tag is ignored when role tags are present, so such a
    /// listing never sources membership); otherwise the membership is
    /// implicit — the pubkey authored an announcement that names them in no
    /// tag. Provenance is informational and grants nothing: authorization
    /// stays with [`RepoRef::confirmed_maintainers`] and
    /// [`RepoRef::confirmed_members`].
    pub fn member_role_source(&self, pubkey: &PublicKey) -> RoleSource {
        let hex = pubkey.to_string();
        let mut listed_in_deprecated_tag = false;
        for event in self.events.values() {
            let mut event_has_role_tags = false;
            let mut in_maintainers_tag = false;
            for tag in event.tags.iter() {
                let slice = tag.as_slice();
                match slice.first().map(String::as_str) {
                    Some(name) if is_role_tag_name(name) => {
                        event_has_role_tags = true;
                        if slice.get(1) == Some(&hex) && role_entry_is_active(slice) {
                            return RoleSource::RoleTag;
                        }
                    }
                    Some("maintainers") if slice.iter().skip(1).any(|value| value == &hex) => {
                        in_maintainers_tag = true;
                    }
                    _ => {}
                }
            }
            if in_maintainers_tag && !event_has_role_tags {
                listed_in_deprecated_tag = true;
            }
        }
        if listed_in_deprecated_tag {
            RoleSource::MaintainersTag
        } else {
            RoleSource::Implicit
        }
    }

    /// coordinates without relay hints
    pub fn coordinate_with_hint(&self) -> Nip19Coordinate {
        Nip19Coordinate {
            coordinate: Coordinate {
                kind: Kind::GitRepoAnnouncement,
                public_key: self.selected_maintainer,
                identifier: self.identifier.clone(),
            },
            relays: if let Some(relay) = self.relays.first() {
                vec![relay.clone()]
            } else {
                vec![]
            },
        }
    }

    /// coordinates without relay hints
    pub fn coordinates_with_timestamps(&self) -> Vec<(Nip19Coordinate, Option<Timestamp>)> {
        self.coordinates()
            .iter()
            .map(|c| (c.clone(), self.events.get(c).map(|e| e.created_at)))
            .collect::<Vec<(Nip19Coordinate, Option<Timestamp>)>>()
    }

    pub fn set_nostr_git_url(&mut self, nostr_git_url: NostrUrlDecoded) {
        self.nostr_git_url = Some(nostr_git_url)
    }

    pub fn to_nostr_git_url(&self, git_repo: &Option<&Repo>) -> NostrUrlDecoded {
        if let Some(nostr_git_url) = &self.nostr_git_url {
            return nostr_git_url.clone();
        }
        let c = self.coordinate_with_hint();
        NostrUrlDecoded {
            original_string: String::new(),
            nip05: use_nip05_git_config_cache_to_find_nip05_from_public_key(
                &c.public_key,
                git_repo,
            )
            .unwrap_or_default(),
            coordinate: c,
            protocol: None,
            ssh_key_file: None,
        }
    }

    pub fn is_grasp_only(&self) -> bool {
        self.nostr_git_url
            .as_ref()
            .is_some_and(NostrUrlDecoded::is_grasp_only)
    }

    pub fn advertised_grasp_relay(&self, clone_url: &str) -> Option<RelayUrl> {
        if !self.git_server.iter().any(|url| url == clone_url) {
            return None;
        }
        paired_grasp_relay(clone_url, &self.identifier, &self.relays)
    }

    /// Limit the remote helper's working copy to the Git endpoints paired
    /// with a relay in the repository announcement.
    pub fn retain_paired_grasp_servers(&mut self) -> Result<()> {
        self.git_server
            .retain(|url| paired_grasp_relay(url, &self.identifier, &self.relays).is_some());
        anyhow::ensure!(
            !self.git_server.is_empty(),
            "grasp:// requires an advertised Grasp HTTP(S) clone URL paired with a repository relay"
        );
        Ok(())
    }

    pub fn grasp_servers(&self) -> Vec<String> {
        detect_existing_grasp_servers(Some(self), &[], &[], &self.identifier)
    }

    // returns false if already present so didn't need adding
    pub fn add_grasp_server(&mut self, clone_url: &str) -> Result<bool> {
        if !is_grasp_server_clone_url(clone_url) {
            bail!("invalid grasp server clone url. does not end with .git");
        }

        let relay_url = RelayUrl::parse(
            &format_grasp_server_url_as_relay_url(clone_url)
                .context("invalid grasp server clone url")?,
        )
        .context("invalid grasp server clone url")?;

        if !self.relays.contains(&relay_url) {
            self.relays.push(relay_url);
        }
        if !self.git_server.contains(&clone_url.to_string()) {
            self.git_server.push(clone_url.to_string());
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

/// Describes where the resolved repository coordinate came from. Used to
/// print a diagnostic line so operators can catch mis-targeting BEFORE a
/// repo-scoped event is published (see suggested-fix 5 in the source issue).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoCoordinateSource {
    /// Explicit `--repo` argument that matched a configured remote name.
    RepoArgRemoteName(String),
    /// Explicit `--repo` argument parsed as an naddr.
    RepoArgNaddr,
    /// Explicit `--repo` argument parsed as a `nostr://` URL.
    RepoArgNostrUrl,
    /// `nostr.repo` git config value.
    NostrRepoConfig,
    /// The current branch's tracked upstream remote.
    TrackedUpstreamRemote(String),
    /// The `origin` remote.
    OriginRemote,
    /// A single remaining distinct coordinate among nostr:// remotes.
    SingleRemainingRemote(String),
    /// A deterministic user choice made in interactive mode.
    InteractiveSelection(String),
    /// The `maintainers.yaml` file (legacy).
    MaintainersYaml,
    /// A coordinate obtained by prompting the user (interactive fallback).
    UserPrompt,
    /// A new repository coordinate derived during `ngit init`.
    NewRepository,
}

impl RepoCoordinateSource {
    /// Short human-readable label for CLI diagnostic output.
    pub fn label(&self) -> String {
        match self {
            Self::RepoArgRemoteName(name) => format!("--repo {name} (git remote)"),
            Self::RepoArgNaddr => "--repo <naddr>".to_string(),
            Self::RepoArgNostrUrl => "--repo <nostr:// url>".to_string(),
            Self::NostrRepoConfig => "git config nostr.repo".to_string(),
            Self::TrackedUpstreamRemote(name) => {
                format!("tracked upstream of current branch ({name})")
            }
            Self::OriginRemote => "origin remote".to_string(),
            Self::SingleRemainingRemote(name) => {
                format!("sole remaining nostr:// remote ({name})")
            }
            Self::InteractiveSelection(name) => format!("interactive selection ({name})"),
            Self::MaintainersYaml => "maintainers.yaml".to_string(),
            Self::UserPrompt => "interactive prompt".to_string(),
            Self::NewRepository => "new repository".to_string(),
        }
    }
}

/// Result of resolving the target repository coordinate.
#[derive(Debug, Clone)]
pub struct ResolvedRepoCoordinate {
    pub coordinate: Nip19Coordinate,
    pub source: RepoCoordinateSource,
    /// Configured `nostr://` remote selected by the same resolution decision.
    /// Coordinate-only sources such as `nostr.repo` may leave this unset until
    /// a caller specifically needs a matching Git remote.
    pub remote: Option<ResolvedNostrRemote>,
}

impl ResolvedRepoCoordinate {
    /// Identify the selected input and how to inspect it without exposing
    /// protocol internals.
    pub fn lookup_diagnostic_source(&self, repo: &Repo) -> Result<(String, String, String)> {
        let address = || {
            self.coordinate
                .to_bech32()
                .context("failed to encode repository address")
        };
        match &self.source {
            RepoCoordinateSource::NostrRepoConfig => Ok((
                "Git setting `nostr.repo`".to_string(),
                repo.get_git_config_item("nostr.repo", Some(false))?
                    .context("nostr.repo is no longer configured")?,
                "Check its value and location with `git config --show-origin --get nostr.repo`."
                    .to_string(),
            )),
            RepoCoordinateSource::RepoArgNaddr | RepoCoordinateSource::RepoArgNostrUrl => Ok((
                "`--repo`".to_string(),
                std::env::var(NGIT_REPO_ENV)
                    .ok()
                    .map(Ok)
                    .unwrap_or_else(address)?,
                "Check the value supplied to `--repo`.".to_string(),
            )),
            RepoCoordinateSource::MaintainersYaml => Ok((
                "`maintainers.yaml`".to_string(),
                address()?,
                "Check the identifier, first maintainer and relays in `maintainers.yaml`."
                    .to_string(),
            )),
            _ => {
                if let Some(remote) = &self.remote {
                    Ok((
                        format!("Git remote {:?}", remote.name),
                        remote.decoded_url.original_string.clone(),
                        "Check the remote URL with `git remote -v`.".to_string(),
                    ))
                } else {
                    Ok((
                        self.source.label(),
                        address()?,
                        "Check the repository address.".to_string(),
                    ))
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedNostrRemote {
    pub name: String,
    pub decoded_url: NostrUrlDecoded,
}

/// Environment variable used to pass a global `--repo` override from the
/// binary layer into the lib without threading it through every subcommand.
pub const NGIT_REPO_ENV: &str = "NGIT_REPO";

/// Environment variable used to signal interactive mode (set by the binary
/// when `-i` is supplied). When absent, the resolver refuses to prompt.
pub const NGIT_INTERACTIVE_ENV: &str = "NGIT_INTERACTIVE_MODE";

#[derive(Debug, Clone, Default)]
struct RepoCoordinateResolutionOptions {
    repo_override: Option<String>,
    interactive: bool,
}

impl RepoCoordinateResolutionOptions {
    fn from_env() -> Self {
        Self {
            repo_override: std::env::var(NGIT_REPO_ENV)
                .ok()
                .filter(|value| !value.is_empty()),
            interactive: std::env::var(NGIT_INTERACTIVE_ENV).is_ok_and(|value| !value.is_empty()),
        }
    }
}

/// Resolve the target repository coordinate for a repo-scoped operation.
///
/// Documented priority (per repository-coordinate-resolution policy):
///
/// 1. Explicit `--repo <REMOTE|NADDR|NOSTR-URL>` (via the [`NGIT_REPO_ENV`] env
///    var). The value is first matched against configured remote names, then
///    parsed as an naddr, then as a `nostr://` URL.
/// 2. `nostr.repo` git config value (canonical naddr).
/// 3. The current branch's tracked upstream remote, when it is a valid
///    `nostr://` remote.
/// 4. The `origin` remote, when it is a valid `nostr://` remote.
/// 5. The sole distinct coordinate found among the remaining `nostr://`
///    remotes.
///
/// If multiple coordinates remain after applying these rules, this function
/// errors by default and explains how to disambiguate. Interactive selection
/// is only offered when `-i` was explicitly requested (via
/// [`NGIT_INTERACTIVE_ENV`]). There is no implicit prompt or "first remote
/// wins" fallback.
pub async fn resolve_repo_coordinate(git_repo: &Repo) -> Result<ResolvedRepoCoordinate> {
    resolve_repo_coordinate_with_options(git_repo, &RepoCoordinateResolutionOptions::from_env())
        .await
}

const NO_REPOSITORY_SELECTED: &str = "couldn't select a Nostr repository.\n\nCheck the repository setting and Git remotes:\n  git config --show-origin --get nostr.repo\n  git remote -v\n\nOr select one with `--repo <remote-name|naddr|nostr://URL>`.";

async fn resolve_repo_coordinate_with_options(
    git_repo: &Repo,
    options: &RepoCoordinateResolutionOptions,
) -> Result<ResolvedRepoCoordinate> {
    try_resolve_repo_coordinate_with_options(git_repo, options)
        .await?
        .context(NO_REPOSITORY_SELECTED)
}

pub async fn try_resolve_repo_coordinate(
    git_repo: &Repo,
) -> Result<Option<ResolvedRepoCoordinate>> {
    try_resolve_repo_coordinate_with_options(git_repo, &RepoCoordinateResolutionOptions::from_env())
        .await
}

async fn try_resolve_repo_coordinate_with_options(
    git_repo: &Repo,
    options: &RepoCoordinateResolutionOptions,
) -> Result<Option<ResolvedRepoCoordinate>> {
    // 1. Explicit --repo override.
    if let Some(raw) = options.repo_override.as_deref() {
        return resolve_repo_override(git_repo, raw).await.map(Some);
    }

    // 2. nostr.repo git config.
    if let Some(c) = get_repo_coordinates_from_git_config(git_repo)? {
        return Ok(Some(ResolvedRepoCoordinate {
            coordinate: c,
            source: RepoCoordinateSource::NostrRepoConfig,
            remote: None,
        }));
    }

    let nostr_remotes = get_nostr_remotes(git_repo).await?;

    if nostr_remotes.is_empty() {
        // Legacy fallback: maintainers.yaml.
        return Ok(get_repo_coordinates_from_maintainers_yaml(git_repo)
            .await
            .map(|c| ResolvedRepoCoordinate {
                coordinate: c,
                source: RepoCoordinateSource::MaintainersYaml,
                remote: None,
            })
            .ok());
    }

    // 3. Tracked upstream of the current branch, if it is a nostr:// remote.
    if let Some(remote) = find_tracked_upstream_nostr_remote(git_repo, &nostr_remotes) {
        return Ok(Some(ResolvedRepoCoordinate {
            coordinate: remote.decoded_url.coordinate.clone(),
            source: RepoCoordinateSource::TrackedUpstreamRemote(remote.name.clone()),
            remote: Some(remote),
        }));
    }

    // 4. `origin`, if it is a nostr:// remote.
    if let Some(decoded_url) = nostr_remotes.get("origin").cloned() {
        let remote = ResolvedNostrRemote {
            name: "origin".to_string(),
            decoded_url,
        };
        return Ok(Some(ResolvedRepoCoordinate {
            coordinate: remote.decoded_url.coordinate.clone(),
            source: RepoCoordinateSource::OriginRemote,
            remote: Some(remote),
        }));
    }

    // 5. Sole distinct coordinate among the remaining nostr:// remotes.
    let distinct_remotes = distinct_nostr_remotes(&nostr_remotes);
    if distinct_remotes.len() == 1 {
        let remote = distinct_remotes.into_iter().next().unwrap();
        return Ok(Some(ResolvedRepoCoordinate {
            coordinate: remote.decoded_url.coordinate.clone(),
            source: RepoCoordinateSource::SingleRemainingRemote(remote.name.clone()),
            remote: Some(remote),
        }));
    }

    // Ambiguous: multiple distinct coordinates and no explicit selection.
    if options.interactive {
        // Interactive: deterministic ordering (sorted by remote name), no
        // "first remote wins" fallback.
        let sorted = sorted_nostr_remotes(&nostr_remotes);
        let labels = get_nostr_git_remote_selection_labels_ordered(git_repo, &sorted).await?;
        let choice_index = Interactor::default().choice(
            PromptChoiceParms::default()
                .with_prompt("select nostr repository from those listed as git remotes")
                .with_default(0)
                .with_choices(labels),
        )?;
        let remote = sorted
            .get(choice_index)
            .context("invalid interactive choice index")?
            .clone();
        return Ok(Some(ResolvedRepoCoordinate {
            coordinate: remote.decoded_url.coordinate.clone(),
            source: RepoCoordinateSource::InteractiveSelection(remote.name.clone()),
            remote: Some(remote),
        }));
    }

    bail!(format_ambiguous_error(&nostr_remotes));
}

async fn resolve_repo_override(git_repo: &Repo, raw: &str) -> Result<ResolvedRepoCoordinate> {
    // 1a. Match against configured remote names.
    if let Ok(remote) = git_repo.git_repo.find_remote(raw) {
        let url = remote.url().context(
            "the selected Git remote has no readable URL; inspect it with `git remote -v`",
        )?;
        let decoded_url = NostrUrlDecoded::parse_and_resolve(url, &Some(git_repo)).await
            .with_context(|| format!("couldn't resolve Git remote {raw:?} selected by `--repo`.\nCheck its Nostr URL with `git remote -v`."))?;
        let remote = ResolvedNostrRemote {
            name: raw.to_string(),
            decoded_url,
        };
        return Ok(ResolvedRepoCoordinate {
            coordinate: remote.decoded_url.coordinate.clone(),
            source: RepoCoordinateSource::RepoArgRemoteName(raw.to_string()),
            remote: Some(remote),
        });
    }
    let nostr_remotes = get_nostr_remotes(git_repo).await?;
    // 1b. Parse as an naddr.
    if let Ok(c) = Nip19Coordinate::from_bech32(raw) {
        let remote = find_matching_nostr_remote(&nostr_remotes, &c);
        return Ok(ResolvedRepoCoordinate {
            coordinate: c,
            source: RepoCoordinateSource::RepoArgNaddr,
            remote,
        });
    }

    // 1c. Parse as a nostr:// URL.
    if crate::git::nostr_url::is_repository_url(raw) {
        let nostr_url = NostrUrlDecoded::parse_and_resolve(raw, &Some(git_repo)).await
            .context("couldn't resolve the repository URL supplied with `--repo`.\nCheck the address and the cause below.")?;
        let remote = find_matching_nostr_remote(&nostr_remotes, &nostr_url.coordinate);
        return Ok(ResolvedRepoCoordinate {
            coordinate: nostr_url.coordinate,
            source: RepoCoordinateSource::RepoArgNostrUrl,
            remote,
        });
    }

    bail!(
        "invalid `--repo` value.\nUse a remote name from `git remote -v`, an `naddr` repository address, or a `nostr://` URL."
    )
}

/// Return configured Nostr remotes sorted by name. This is the canonical
/// ordering for both interactive-prompt display and user-visible listings.
fn sorted_nostr_remotes(
    nostr_remotes: &HashMap<String, NostrUrlDecoded>,
) -> Vec<ResolvedNostrRemote> {
    let mut remotes: Vec<ResolvedNostrRemote> = nostr_remotes
        .iter()
        .map(|(name, decoded_url)| ResolvedNostrRemote {
            name: name.clone(),
            decoded_url: decoded_url.clone(),
        })
        .collect();
    remotes.sort_by(|a, b| a.name.cmp(&b.name));
    remotes
}

/// Collapse the remote map to at-most-one entry per distinct coordinate
/// (pubkey + identifier), keeping the lexicographically-first remote name
/// as the representative. Returned in deterministic order.
fn distinct_nostr_remotes(
    nostr_remotes: &HashMap<String, NostrUrlDecoded>,
) -> Vec<ResolvedNostrRemote> {
    let sorted = sorted_nostr_remotes(nostr_remotes);
    let mut seen: HashSet<(PublicKey, String)> = HashSet::new();
    let mut out = vec![];
    for remote in sorted {
        let coordinate = &remote.decoded_url.coordinate;
        let key = (coordinate.public_key, coordinate.identifier.clone());
        if seen.insert(key) {
            out.push(remote);
        }
    }
    out
}

fn coordinates_match(a: &Nip19Coordinate, b: &Nip19Coordinate) -> bool {
    a.coordinate == b.coordinate
}

fn find_matching_nostr_remote(
    nostr_remotes: &HashMap<String, NostrUrlDecoded>,
    coordinate: &Nip19Coordinate,
) -> Option<ResolvedNostrRemote> {
    sorted_nostr_remotes(nostr_remotes)
        .into_iter()
        .find(|remote| coordinates_match(&remote.decoded_url.coordinate, coordinate))
}

/// If the currently checked-out branch has a tracked upstream whose remote
/// resolves to a `nostr://` coordinate, return that remote.
fn find_tracked_upstream_nostr_remote(
    git_repo: &Repo,
    nostr_remotes: &HashMap<String, NostrUrlDecoded>,
) -> Option<ResolvedNostrRemote> {
    let branch = git_repo.get_checked_out_branch_name().ok()?;
    let remote = git_repo.get_upstream_remote_for_branch(&branch).ok()??;
    nostr_remotes
        .get(&remote)
        .cloned()
        .map(|decoded_url| ResolvedNostrRemote {
            name: remote,
            decoded_url,
        })
}

fn format_ambiguous_error(nostr_remotes: &HashMap<String, NostrUrlDecoded>) -> String {
    let sorted = sorted_nostr_remotes(nostr_remotes);
    let mut lines = vec![
        "multiple nostr:// git remotes disagree on the target repository and no explicit selection was made".to_string(),
        String::new(),
        "remotes and their coordinates:".to_string(),
    ];
    for remote in &sorted {
        let naddr = remote
            .decoded_url
            .coordinate
            .to_bech32()
            .unwrap_or_else(|_| "<invalid>".to_string());
        lines.push(format!("  {}: {naddr}", remote.name));
    }
    lines.push(String::new());
    lines.push("disambiguate by one of:".to_string());
    lines.push(
        "  * pass `--repo <REMOTE-NAME|naddr|nostr:// URL>` as a global argument".to_string(),
    );
    lines.push("  * set `git config nostr.repo <naddr>` in this repository".to_string());
    lines.push("  * remove or rename conflicting `nostr://` remotes".to_string());
    lines.push("  * re-run with `-i` for interactive selection".to_string());
    lines.join("\n")
}

async fn get_nostr_git_remote_selection_labels_ordered(
    git_repo: &Repo,
    ordered: &[ResolvedNostrRemote],
) -> Result<Vec<String>> {
    let mut res = vec![];
    for remote in ordered {
        let coordinate = &remote.decoded_url.coordinate;
        res.push(format!(
            "{} - {}/{}",
            remote.name,
            get_user_details(
                &coordinate.public_key,
                None,
                Some(git_repo.get_path()?),
                true,
                false
            )
            .await?
            .metadata
            .name,
            coordinate.identifier
        ));
    }
    Ok(res)
}

pub async fn get_resolved_repo_coordinate_when_remote_unknown(
    git_repo: &Repo,
    #[cfg(test)] client: &mut crate::client::MockConnect,
    #[cfg(not(test))] client: &mut Client,
) -> Result<ResolvedRepoCoordinate> {
    let options = RepoCoordinateResolutionOptions::from_env();
    match try_resolve_repo_coordinate_with_options(git_repo, &options).await? {
        Some(resolved) => Ok(resolved),
        None if options.interactive => {
            let private_discovery = {
                #[cfg(test)]
                {
                    PrivateGitRelayDiscovery::Absent
                }
                #[cfg(not(test))]
                {
                    if let Ok((signer, user_ref, _)) = load_existing_login(
                        &Some(git_repo),
                        &None,
                        &None,
                        &None,
                        None,
                        true,
                        false,
                        false,
                    )
                    .await
                    {
                        client.set_signer(signer.clone()).await;
                        let mut discovery_relays = user_ref.relays.read();
                        for relay in user_ref.relays.write() {
                            if !discovery_relays.contains(&relay) {
                                discovery_relays.push(relay);
                            }
                        }
                        if discovery_relays.is_empty() {
                            discovery_relays.extend(client.get_relay_default_set().iter().cloned());
                        }
                        discover_private_git_relay_list(client, discovery_relays, &signer).await
                    } else {
                        PrivateGitRelayDiscovery::Absent
                    }
                }
            };
            let c =
                get_repo_coordinate_from_user_prompt(git_repo, client, &private_discovery).await?;
            Ok(ResolvedRepoCoordinate {
                coordinate: c.clone(),
                source: RepoCoordinateSource::UserPrompt,
                remote: find_nostr_remote_for_coordinate(git_repo, &c).await?,
            })
        }
        None => bail!(NO_REPOSITORY_SELECTED),
    }
}

pub async fn get_repo_coordinates_when_remote_unknown(
    git_repo: &Repo,
    #[cfg(test)] client: &mut crate::client::MockConnect,
    #[cfg(not(test))] client: &mut Client,
) -> Result<Nip19Coordinate> {
    get_resolved_repo_coordinate_when_remote_unknown(git_repo, client)
        .await
        .map(|resolved| resolved.coordinate)
}

pub async fn get_repo_coordinates_for_publishing(
    git_repo: &Repo,
    #[cfg(test)] client: &mut crate::client::MockConnect,
    #[cfg(not(test))] client: &mut Client,
) -> Result<Nip19Coordinate> {
    get_resolved_repo_coordinate_for_publishing(git_repo, client)
        .await
        .map(|resolved| resolved.coordinate)
}

pub async fn get_resolved_repo_coordinate_for_publishing(
    git_repo: &Repo,
    #[cfg(test)] client: &mut crate::client::MockConnect,
    #[cfg(not(test))] client: &mut Client,
) -> Result<ResolvedRepoCoordinate> {
    let resolved = get_resolved_repo_coordinate_when_remote_unknown(git_repo, client).await?;
    print_selected_repo(&resolved);
    Ok(resolved)
}

pub async fn try_and_get_repo_coordinates_when_remote_unknown(
    git_repo: &Repo,
) -> Result<Nip19Coordinate> {
    resolve_repo_coordinate(git_repo)
        .await
        .map(|r| r.coordinate)
}

/// Print a single line identifying the selected target repository, so an
/// operator can immediately see if a repo-scoped event is about to be
/// published against the wrong coordinate.
pub fn print_selected_repo(resolved: &ResolvedRepoCoordinate) {
    // Suppress in test builds to keep unit tests deterministic; integration
    // tests can opt-in with NGIT_PRINT_SELECTED_REPO=1.
    if crate::output_mode::is_quiet()
        || (cfg!(test) && std::env::var("NGIT_PRINT_SELECTED_REPO").is_err())
    {
        return;
    }
    let dim = Style::new().color256(247);
    let naddr = resolved
        .coordinate
        .to_bech32()
        .unwrap_or_else(|_| "<invalid naddr>".to_string());
    crate::report_message!(
        "info",
        "repository_diagnostic",
        "{}",
        dim.apply_to(format!(
            "target repository: {} (source: {})",
            naddr,
            resolved.source.label(),
        ))
    );
}

fn get_repo_coordinates_from_git_config(git_repo: &Repo) -> Result<Option<Nip19Coordinate>> {
    git_repo
        .get_git_config_item("nostr.repo", Some(false))?
        .map(|value| {
            Nip19Coordinate::from_bech32(&value)
                .context("the repository address in `nostr.repo` is invalid.\n\nCheck the setting:\n  git config --show-origin --get nostr.repo\n\nExpected a repository address starting with `naddr`.")
        })
        .transpose()
}

async fn get_nostr_remotes(git_repo: &Repo) -> Result<HashMap<String, NostrUrlDecoded>> {
    let mut nostr_remotes = HashMap::new();
    for remote_name in git_repo
        .git_repo
        .remotes()?
        .iter()
        .filter_map(|r| r.ok().flatten())
    {
        if let Ok(remote_url) = git_repo.git_repo.find_remote(remote_name)?.url() {
            if let Ok(nostr_url_decoded) =
                NostrUrlDecoded::parse_and_resolve(remote_url, &Some(git_repo)).await
            {
                nostr_remotes.insert(remote_name.to_string(), nostr_url_decoded);
            }
        }
    }
    Ok(nostr_remotes)
}

async fn find_nostr_remote_for_coordinate(
    git_repo: &Repo,
    coordinate: &Nip19Coordinate,
) -> Result<Option<ResolvedNostrRemote>> {
    Ok(find_matching_nostr_remote(
        &get_nostr_remotes(git_repo).await?,
        coordinate,
    ))
}

pub async fn get_nostr_remote_for_resolved_coordinate(
    git_repo: &Repo,
    resolved: &ResolvedRepoCoordinate,
) -> Result<Option<ResolvedNostrRemote>> {
    if let Some(remote) = &resolved.remote {
        return Ok(Some(remote.clone()));
    }
    find_nostr_remote_for_coordinate(git_repo, &resolved.coordinate).await
}

async fn get_repo_coordinates_from_maintainers_yaml(git_repo: &Repo) -> Result<Nip19Coordinate> {
    let repo_config = get_repo_config_from_yaml(git_repo)?;

    Ok(Nip19Coordinate {
        coordinate: Coordinate {
            identifier: repo_config
                .identifier
                .context("maintainers.yaml doesnt list the identifier")?,
            kind: Kind::GitRepoAnnouncement,
            public_key: PublicKey::from_bech32(
                repo_config
                    .maintainers
                    .first()
                    .context("maintainers.yaml doesnt list any maintainers")?,
            )
            .context("maintainers.yaml doesn't list the first maintainer using a valid npub")?,
        },
        relays: repo_config
            .relays
            .iter()
            .filter_map(|url| RelayUrl::parse(url).ok())
            .collect(),
    })
}

async fn get_repo_coordinate_from_user_prompt(
    git_repo: &Repo,
    #[cfg(test)] client: &mut crate::client::MockConnect,
    #[cfg(not(test))] client: &mut Client,
    private_discovery: &PrivateGitRelayDiscovery,
) -> Result<Nip19Coordinate> {
    // TODO: present list of events filter by root_commit
    // TODO: fallback to search based on identifier
    let dim = Style::new().color256(247);
    crate::report_message!(
        "info",
        "repository_diagnostic",
        "{}",
        dim.apply_to(
            "hint: https://gitworkshop.dev/search lists repositories and their nostr address"
        ),
    );
    let git_repo_path = git_repo.get_path()?;
    let (coordinate, repo_ref) = {
        loop {
            let input = Interactor::default()
                .input(PromptInputParms::default().with_prompt("nostr repository"))?;
            let coordinate = if let Ok(c) = Nip19Coordinate::from_bech32(&input) {
                c
            } else if let Ok(nostr_url) =
                NostrUrlDecoded::parse_and_resolve(&input, &Some(git_repo)).await
            {
                nostr_url.coordinate
            } else {
                crate::report_message!(
                    "info",
                    "repository_diagnostic",
                    "not a valid naddr or git nostr remote URL starting nostr://"
                );
                continue;
            };
            let mut lookup = crate::repo_lookup::RepositoryLookup::new(
                coordinate.clone(),
                "your repository input".to_string(),
                input,
                "Check the repository address you entered.".to_string(),
            );
            let mut searches = crate::client::AnnouncementSearches::default();
            let term = console::Term::stderr();
            write_progress_line(&term, "searching for repository...")?;
            if let PrivateGitRelayDiscovery::Unavailable(error) = private_discovery {
                bail!("private Git relay discovery is unavailable: {error}");
            }
            let mut repository_relays_only = private_discovery.requires_repository_only_probe();
            let mut report = loop {
                let mut private_coordinate = coordinate.clone();
                private_coordinate.relays = private_discovery.relays().to_vec();
                let fetch_coordinate = if repository_relays_only {
                    &private_coordinate
                } else {
                    &coordinate
                };
                let (relay_reports, progress_reporter) = client
                    .fetch_all(
                        Some(git_repo_path),
                        Some(fetch_coordinate),
                        &HashSet::from_iter(vec![coordinate.public_key]),
                        &HashSet::new(),
                        repository_relays_only,
                    )
                    .await?;
                searches.merge(progress_reporter.announcement_searches.clone());
                finish_fetch_progress(&relay_reports, progress_reporter)?;
                let outcome = consolidate_fetch_outcome(relay_reports);
                if repository_relays_only {
                    let discovered_privacy =
                        get_repo_ref_from_cache(Some(git_repo_path), &coordinate)
                            .await
                            .ok()
                            .map(|repo_ref| repo_ref.private);
                    let private_probe_completed =
                        outcome.all_required_relays_completed(private_discovery.relays().len());
                    match private_relay_probe_decision(discovered_privacy, private_probe_completed)
                    {
                        PrivateRelayProbeDecision::UsePrivateResult => {}
                        PrivateRelayProbeDecision::RetryPublicDiscovery => {
                            repository_relays_only = false;
                            continue;
                        }
                        PrivateRelayProbeDecision::FailClosed => {
                            bail!(
                                "private repository relay probe failed; refusing to query public discovery relays"
                            );
                        }
                    }
                }
                break outcome.report;
            };
            report.announcement_searches.merge(searches);
            lookup.record(&report);
            match get_repo_ref_from_cache(Some(git_repo_path), &coordinate).await {
                Ok(repo_ref) => {
                    if !is_quiet() {
                        crate::report_message!("info", "repository_diagnostic", "repository found");
                    }
                    break (coordinate, repo_ref);
                }
                Err(error) if error.is::<crate::client::MissingRepoAnnouncement>() => {
                    crate::report_message!(
                        "info",
                        "repository_diagnostic",
                        "{}",
                        lookup.explain(error)
                    );
                }
                Err(error) => return Err(error),
            }
        }
    };

    if Interactor::default().confirm(
        PromptConfirmParms::default()
            .with_default(true)
            .with_prompt("set git remote \"origin\" to nostr repository url?"),
    )? {
        set_or_create_git_remote_with_nostr_url("origin", &repo_ref, git_repo)?;
    } else if Interactor::default().confirm(
        PromptConfirmParms::default()
            .with_default(true)
            .with_prompt("set up new git remote for the nostr repository?"),
    )? {
        let name =
            Interactor::default().input(PromptInputParms::default().with_prompt("remote name"))?;
        set_or_create_git_remote_with_nostr_url(&name, &repo_ref, git_repo)?;
    }
    git_repo.save_git_config_item("nostr.repo", &coordinate.to_bech32()?, false)?;
    Ok(coordinate)
}

fn set_or_create_git_remote_with_nostr_url(
    name: &str,
    repo_ref: &RepoRef,
    git_repo: &Repo,
) -> Result<()> {
    let url = repo_ref.to_nostr_git_url(&Some(git_repo)).to_string();
    if git_repo.git_repo.remote_set_url(name, &url).is_err() {
        git_repo.git_repo.remote(name, &url)?;
    }
    crate::report_message!(
        "info",
        "repository_diagnostic",
        "set git remote \"{name}\" to {url}"
    );
    Ok(())
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct RepoConfigYaml {
    pub identifier: Option<String>,
    pub maintainers: Vec<String>,
    pub relays: Vec<String>,
}

pub fn get_repo_config_from_yaml(git_repo: &Repo) -> Result<RepoConfigYaml> {
    let path = git_repo.get_path()?.join("maintainers.yaml");
    let file = File::open(path)
        .context("should open maintainers.yaml if it exists")
        .context("maintainers.yaml doesnt exist")?;
    let reader = BufReader::new(file);
    let repo_config_yaml: RepoConfigYaml =
        serde_saphyr::from_reader_with_options(reader, crate::yaml::options())
            .context("maintainers.yaml incorrectly formatted")?;
    Ok(repo_config_yaml)
}

pub fn extract_pks(pk_strings: Vec<String>) -> Result<Vec<PublicKey>> {
    let mut pks: Vec<PublicKey> = vec![];
    for s in pk_strings {
        pks.push(PublicKey::from_bech32(&s).context(format!(
            "failed to convert {s} into a valid nostr public key"
        ))?);
    }
    Ok(pks)
}

pub fn save_repo_config_to_yaml(
    git_repo: &Repo,
    identifier: String,
    maintainers: Vec<PublicKey>,
    relays: Vec<String>,
) -> Result<()> {
    let path = git_repo.get_path()?.join("maintainers.yaml");
    let mut file = if path.exists() {
        std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)
            .context("failed to open maintainers.yaml file with write and truncate options")?
    } else {
        std::fs::File::create(path).context("failed to create maintainers.yaml file")?
    };
    let mut maintainers_npubs = vec![];
    for m in maintainers {
        maintainers_npubs.push(
            m.to_bech32()
                .context("failed to convert public key into npub")?,
        );
    }
    serde_saphyr::to_io_writer(
        &mut file,
        &RepoConfigYaml {
            identifier: Some(identifier),
            maintainers: maintainers_npubs,
            relays,
        },
    )
    .context("failed to write maintainers to maintainers.yaml file")
}

fn paired_grasp_relay(clone_url: &str, identifier: &str, relays: &[RelayUrl]) -> Option<RelayUrl> {
    let mut url = crate::git::remote_helper::parse_grasp_http(clone_url).ok()?;
    let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
    let path = url.path().strip_suffix('/').unwrap_or(url.path());
    let (parent, name) = path.rsplit_once('/')?;
    let (_, npub) = parent.rsplit_once('/')?;
    if name != format!("{}.git", pct_encode(identifier)) || PublicKey::from_bech32(npub).is_err() {
        return None;
    }
    url.path_segments_mut().ok()?.pop_if_empty().pop().pop();
    url.set_scheme(scheme).ok()?;
    relays
        .iter()
        .find(|relay| relay.as_str().trim_end_matches('/') == url.as_str().trim_end_matches('/'))
        .cloned()
}

pub fn detect_existing_grasp_servers(
    repo_ref: Option<&RepoRef>,
    args_relays: &[String],
    args_clone_url: &[String],
    identifier: &str,
) -> Vec<String> {
    // Collect clone URLs from arguments or repo_ref
    let clone_urls: Vec<String> = if !args_clone_url.is_empty() {
        args_clone_url.to_vec()
    } else if let Some(repo) = repo_ref {
        repo.git_server.clone()
    } else {
        Vec::new()
    };

    // Collect relays from arguments or repo_ref
    let relays: Vec<RelayUrl> = if !args_relays.is_empty() {
        args_relays
            .iter()
            .filter_map(|r| RelayUrl::parse(r).ok())
            .collect()
    } else if let Some(repo) = repo_ref {
        repo.relays.clone()
    } else {
        Vec::new()
    };

    let mut existing_grasp_servers = Vec::new();
    for url in &clone_urls {
        let Ok(formatted_as_grasp_server_url) = normalize_grasp_server_url(url) else {
            continue;
        };
        if existing_grasp_servers.contains(&formatted_as_grasp_server_url) {
            continue;
        }

        let clone_url_is_grasp_server_format = if let Ok(npub) = extract_npub(url) {
            url.contains(&format!("/{npub}/{}.git", pct_encode(identifier)))
        } else {
            false
        };
        if !clone_url_is_grasp_server_format {
            continue;
        }

        let matches_relay = relays.iter().any(|r| {
            normalize_grasp_server_url(&r.to_string())
                .is_ok_and(|r| r.eq(&formatted_as_grasp_server_url))
        });
        if !matches_relay {
            continue;
        }

        existing_grasp_servers.push(formatted_as_grasp_server_url);
    }
    existing_grasp_servers
}

pub fn normalize_grasp_server_url(url: &str) -> Result<String> {
    // Parse the URL and handle errors
    let mut parsed = Url::parse(url)
        .or_else(|_| Url::parse(&format!("https://{url}")))
        .context(format!("{url} not a valid ngit relay URL"))?;
    if parsed.host_str().is_none() {
        // so sub.domain.org gets identifier as host in "sub.domain.org"
        parsed = Url::parse(&format!("https://{url}"))?;
    }

    // Extract the scheme, host, port, and path
    let scheme = parsed.scheme();
    let host = parsed.host_str().context(format!(
        "{url} not a ngit relay url reference: missing host in URL {parsed}"
    ))?;
    let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    let path = parsed.path();

    // Normalize the URL based on the scheme and path
    let mut normalized_url = match scheme {
        "ws" | "http" => format!("http://{host}{port}{path}"),
        _ => format!("{host}{port}{path}"),
    };

    // If the normalized URL contains "npub1", remove "npub1" and everything after
    // it
    if let Some(pos) = normalized_url.find("npub1") {
        normalized_url.truncate(pos); // Keep everything before "npub1"
    }
    // Return the normalized URL
    Ok(normalized_url.trim_end_matches('/').to_string())
}

pub fn extract_npub(s: &str) -> Result<&str> {
    // Find the starting index of "npub1"
    if let Some(start) = s.find("npub1") {
        let mut end = start + 5; // Start after "npub1"

        // Move the end index to include valid characters (0-9, a-z)
        while end < s.len() && s[end..=end].chars().all(|c| c.is_ascii_alphanumeric()) {
            end += 1;
        }
        // Extract the npub substring
        let npub = &s[start..end];
        // Attempt to create a PublicKey from the extracted npub
        PublicKey::from_bech32(npub).context("invalid npub")?;
        Ok(npub)
    } else {
        bail!("No npub found")
    }
}

pub fn is_grasp_server_in_list(url: &str, grasp_servers: &[String]) -> bool {
    if !grasp_servers.is_empty() {
        grasp_servers
            .iter()
            .any(|s| s.trim_end_matches('/') == url.trim_end_matches('/'))
    } else {
        false
    }
}

pub fn is_grasp_server_clone_url(url: &str) -> bool {
    // Must start with http:// or https://
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return false;
    }

    // Must end with .git or .git/
    if !url.ends_with(".git") && !url.ends_with(".git/") {
        return false;
    }

    // Must contain a valid npub
    let npub = match extract_npub(url) {
        Ok(npub) => npub,
        Err(_) => return false,
    };

    // Must have format: /{npub}/<repo-name>.git
    // The npub must be followed by a slash and then a non-empty repo name
    let npub_pattern = format!("/{}/", npub);
    if let Some(npub_pos) = url.find(&npub_pattern) {
        // Get the part after /{npub}/
        let after_npub = &url[npub_pos + npub_pattern.len()..];

        // Remove trailing slash if present
        let after_npub = after_npub.trim_end_matches('/');

        // Must have a non-empty repo name that ends with .git
        if after_npub.is_empty() || after_npub == ".git" {
            return false;
        }

        // Repo name must be at least 1 character before .git
        if !after_npub.ends_with(".git") {
            return false;
        }

        let repo_name = &after_npub[..after_npub.len() - 4]; // Remove .git
        !repo_name.is_empty()
    } else {
        false
    }
}

pub fn format_grasp_server_url_as_relay_url(url: &str) -> Result<String> {
    let grasp_server_url = normalize_grasp_server_url(url)?;
    if grasp_server_url.contains("http://") {
        return Ok(grasp_server_url.replace("http://", "ws://"));
    }
    // .onion hosts cannot terminate TLS, default to ws:// so the relay
    // can be reached over Tor.
    if crate::git::nostr_url::host_is_onion(&grasp_server_url) {
        return Ok(format!("ws://{grasp_server_url}"));
    }
    Ok(format!("wss://{grasp_server_url}"))
}

/// Relay URLs paired with the GRASP servers in `git_servers`,
/// deduplicated while preserving order. Non-GRASP entries and URLs
/// whose relay form cannot be derived are skipped.
pub fn grasp_server_relay_urls(git_servers: &[String]) -> Vec<RelayUrl> {
    git_servers
        .iter()
        .filter_map(|git_server_url| {
            if !is_grasp_server_clone_url(git_server_url) {
                return None;
            }
            format_grasp_server_url_as_relay_url(git_server_url)
                .ok()
                .and_then(|relay_url| RelayUrl::parse(&relay_url).ok())
        })
        .fold(Vec::new(), |mut relays, relay| {
            if !relays.iter().any(|existing| existing == &relay) {
                relays.push(relay);
            }
            relays
        })
}

pub fn format_grasp_server_url_as_clone_url(
    grasp_server: &str,
    public_key: &PublicKey,
    identifier: &str,
) -> Result<String> {
    let grasp_server_url = normalize_grasp_server_url(grasp_server)?;

    let prefix = if grasp_server_url.contains("http://") {
        ""
    } else if crate::git::nostr_url::host_is_onion(&grasp_server_url) {
        // .onion hosts cannot terminate TLS, default to http:// so the
        // clone URL can be reached over Tor.
        "http://"
    } else {
        "https://"
    };
    Ok(format!(
        "{prefix}{grasp_server_url}/{}/{}.git",
        public_key.to_bech32()?,
        pct_encode(identifier)
    ))
}

/// GRASP-06 `/prs/<signer-npub>/<percent-encoded-identifier>.git` endpoint URL
/// on `grasp_server`. The signer is the PR event signer (the contributor),
/// not a maintainer — ngit-grasp's policy rejects npub != signer.
///
/// Different from [`format_grasp_server_url_as_clone_url`], which builds the
/// GRASP-01 `/{npub}/{id}.git` repo-announcement endpoint.
///
/// See `/persistent/clones/grasp/06.md` § "Git Smart HTTP Service".
pub fn format_grasp_server_url_as_grasp06_prs_url(
    grasp_server: &str,
    signer: &PublicKey,
    identifier: &str,
) -> Result<String> {
    let grasp_server_url = normalize_grasp_server_url(grasp_server)?;

    let prefix = if grasp_server_url.contains("http://") {
        ""
    } else if crate::git::nostr_url::host_is_onion(&grasp_server_url) {
        // .onion hosts cannot terminate TLS, default to http:// so the
        // clone URL can be reached over Tor.
        "http://"
    } else {
        "https://"
    };
    Ok(format!(
        "{prefix}{grasp_server_url}/prs/{}/{}.git",
        signer.to_bech32()?,
        pct_encode(identifier)
    ))
}

/// Find the latest authoritative announcement across confirmed members and
/// parse it into a `RepoRef` for shared metadata (name, description, web,
/// etc.). Discovery-only invitee events are deliberately excluded.
pub fn latest_event_repo_ref(repo_ref: &RepoRef) -> Option<RepoRef> {
    repo_ref
        .confirmed_member_announcements()
        .last()
        .and_then(|e| RepoRef::try_from(((*e).clone(), None)).ok())
}

/// Derive clone-URLs and relay URLs from selected grasp servers.
///
/// For each grasp server, adds or replaces the corresponding clone URL in
/// `git_servers` and prepends a relay URL in `relays`. Grasp-derived
/// infrastructure always takes priority — the other lists contain *additional*
/// infrastructure beyond what grasp servers provide.
pub fn apply_grasp_infrastructure(
    grasp_servers: &[String],
    git_servers: &mut Vec<String>,
    relays: &mut Vec<String>,
    public_key: &PublicKey,
    identifier: &str,
) -> Result<()> {
    for (grasp_relay_insert_idx, grasp_server) in grasp_servers.iter().enumerate() {
        // Always add grasp-derived clone URL
        let clone_url = format_grasp_server_url_as_clone_url(grasp_server, public_key, identifier)?;

        let grasp_server_clone_root = if clone_url.contains("https://") {
            format!("https://{grasp_server}")
        } else {
            grasp_server.to_string()
        };

        let matching_positions: Vec<usize> = git_servers
            .iter()
            .enumerate()
            .filter_map(|(idx, url)| {
                if url.contains(&grasp_server_clone_root) {
                    Some(idx)
                } else {
                    None
                }
            })
            .collect();

        if matching_positions.is_empty() {
            git_servers.push(clone_url);
        } else {
            git_servers[matching_positions[0]] = clone_url;
            for &position in matching_positions.iter().skip(1).rev() {
                git_servers.remove(position);
            }
        }

        // Prepend grasp-derived relay in order (for relay hint) so that the
        // first grasp server in the list ends up at relays[0].
        let relay_url = format_grasp_server_url_as_relay_url(grasp_server)?;
        if !relays.contains(&relay_url) {
            relays.insert(grasp_relay_insert_idx, relay_url);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use once_cell::sync::Lazy;

    use super::*;

    #[test]
    fn grasp_clone_and_relay_must_share_the_repository_path() -> Result<()> {
        let npub = TEST_KEY_1_KEYS.public_key().to_bech32()?;
        let id = "my repo";
        let path = format!("/mount/{npub}/my%20repo.git");
        for (git_scheme, relay_scheme) in [("http", "ws"), ("https", "wss")] {
            let url = format!("{git_scheme}://example.org:8080{path}/");
            let relay = RelayUrl::parse(&format!("{relay_scheme}://example.org:8080/mount/"))?;
            assert_eq!(
                paired_grasp_relay(&url, id, std::slice::from_ref(&relay)),
                Some(relay)
            );
            assert!(
                paired_grasp_relay(&url, id, &[RelayUrl::parse("ws://example.org:8080")?])
                    .is_none()
            );
        }
        for url in [
            format!("https://example.org{path}.bak"),
            format!("https://example.org{path}/other.git"),
            format!("https://example.org{path}?mirror=1"),
            format!("https://user@example.org{path}"),
            format!("ssh://example.org{path}"),
            "https://example.org/mount/npub1invalid/my%20repo.git".to_owned(),
        ] {
            assert!(
                paired_grasp_relay(&url, id, &[RelayUrl::parse("wss://example.org/mount")?])
                    .is_none(),
                "{url}"
            );
        }
        Ok(())
    }

    #[test]
    fn yaml_compat_reads_legacy_config_and_round_trips_saved_values() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let repo = Repo {
            git_repo: git2::Repository::init(directory.path())?,
        };
        let path = directory.path().join("maintainers.yaml");
        std::fs::write(
            &path,
            "---\n# Legacy configuration\nmaintainers: &members [first, second]\nrelays: [wss://relay.example]\nextra: *members\n",
        )?;
        let legacy = get_repo_config_from_yaml(&repo)?;
        assert_eq!(legacy.identifier, None);
        assert_eq!(legacy.maintainers, ["first", "second"]);
        assert_eq!(legacy.relays, ["wss://relay.example"]);

        let key = TEST_KEY_1_KEYS.public_key();
        for identifier in ["true", "null", "123", "repo: café # release\nnext line"] {
            save_repo_config_to_yaml(
                &repo,
                identifier.into(),
                vec![key],
                vec!["wss://relay.example".into()],
            )?;
            assert_eq!(
                get_repo_config_from_yaml(&repo)?,
                RepoConfigYaml {
                    identifier: Some(identifier.into()),
                    maintainers: vec![key.to_bech32()?],
                    relays: vec!["wss://relay.example".into()],
                }
            );
        }
        Ok(())
    }

    #[test]
    fn yaml_compat_config_rejects_duplicates_and_multiple_documents() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let repo = Repo {
            git_repo: git2::Repository::init(directory.path())?,
        };
        for input in [
            "identifier: one\nidentifier: two\nmaintainers: []\nrelays: []\n",
            "maintainers: []\nrelays: []\n---\nmaintainers: []\nrelays: []\n",
        ] {
            std::fs::write(directory.path().join("maintainers.yaml"), input)?;
            let error = get_repo_config_from_yaml(&repo).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("maintainers.yaml incorrectly formatted")
            );
            assert!(error.source().is_some());
        }
        Ok(())
    }

    // Two stable nsec values are used so the public-key-ordered
    // `maintainers` tag is deterministic.
    static TEST_KEY_1_NSEC: &str =
        "nsec1ppsg5sm2aexq06juxmu9evtutr6jkwkhp98exxxvwamhru9lyx9s3rwseq";
    static TEST_KEY_2_NSEC: &str =
        "nsec1ypglg6nj6ep0g2qmyfqcv2al502gje3jvpwye6mthmkvj93tqkesknv6qm";

    static TEST_KEY_1_KEYS: Lazy<nostr::prelude::Keys> =
        Lazy::new(|| nostr::prelude::Keys::from_str(TEST_KEY_1_NSEC).unwrap());
    static TEST_KEY_2_KEYS: Lazy<nostr::prelude::Keys> =
        Lazy::new(|| nostr::prelude::Keys::from_str(TEST_KEY_2_NSEC).unwrap());

    static TEST_KEY_1_SIGNER: Lazy<Arc<crate::NgitSigner>> = Lazy::new(|| {
        Arc::new(crate::NgitSigner::Keys(
            nostr::prelude::Keys::from_str(TEST_KEY_1_NSEC).unwrap(),
        ))
    });

    async fn create() -> nostr::prelude::Event {
        RepoRef {
            identifier: "123412341".to_string(),
            name: "test name".to_string(),
            description: "test description".to_string(),
            root_commit: "5e664e5a7845cd1373c79f580ca4fe29ab5b34d2".to_string(),
            git_server: vec!["https://localhost:1000".to_string()],
            web: vec![
                "https://exampleproject.xyz".to_string(),
                "https://gitworkshop.dev/123".to_string(),
            ],
            upstream: vec![],
            relays: vec![
                RelayUrl::parse("ws://relay1.io").unwrap(),
                RelayUrl::parse("ws://relay2.io").unwrap(),
            ],
            blossoms: vec![],
            hashtags: vec![],
            private: false,
            selected_maintainer: TEST_KEY_1_KEYS.public_key(),
            maintainers_without_annoucnement: None,
            maintainers: vec![TEST_KEY_1_KEYS.public_key(), TEST_KEY_2_KEYS.public_key()],
            events: HashMap::new(),
            nostr_git_url: None,
            extra_tags: vec![],
            role_tags: vec![],
            moderators: vec![],
            lead: None,
        }
        .to_event(&TEST_KEY_1_SIGNER)
        .await
        .unwrap()
    }

    fn create_repo_ref_for_maintainer_order(
        maintainers: Vec<PublicKey>,
        requested: Vec<PublicKey>,
    ) -> RepoRef {
        RepoRef {
            identifier: "123412341".to_string(),
            name: "test name".to_string(),
            description: "test description".to_string(),
            root_commit: "5e664e5a7845cd1373c79f580ca4fe29ab5b34d2".to_string(),
            git_server: vec!["https://localhost:1000".to_string()],
            web: vec![],
            upstream: vec![],
            relays: vec![],
            blossoms: vec![],
            hashtags: vec![],
            private: false,
            selected_maintainer: TEST_KEY_1_KEYS.public_key(),
            maintainers_without_annoucnement: Some(requested),
            maintainers,
            events: HashMap::new(),
            nostr_git_url: None,
            extra_tags: vec![],
            role_tags: vec![],
            moderators: vec![],
            lead: None,
        }
    }

    mod maintainer_order {
        use nostr::prelude::{EventBuilder, event::FinalizeEvent};

        use super::*;

        #[tokio::test]
        async fn announcement_tags_include_only_confirmed_members() {
            let selected = TEST_KEY_1_KEYS.public_key();
            let accepted = TEST_KEY_2_KEYS.public_key();
            let requested = PublicKey::from_hex(
                "00000001505e7e48927046e9bbaa728b1f3b511227e2200c578d6e6bb0c77eb9",
            )
            .unwrap();

            let mut repo_ref = create_repo_ref_for_maintainer_order(
                vec![requested, selected, accepted],
                vec![requested],
            );
            insert_event(
                &mut repo_ref,
                announcement(&TEST_KEY_1_KEYS, vec![selected, accepted, requested]).await,
            );
            insert_event(
                &mut repo_ref,
                announcement(&TEST_KEY_2_KEYS, vec![accepted, selected]).await,
            );

            assert_eq!(
                repo_ref.members_for_announcement_tags(),
                vec![selected, accepted]
            );
        }

        async fn announcement(
            keys: &nostr::prelude::Keys,
            listed: Vec<PublicKey>,
        ) -> nostr::prelude::Event {
            let signer = Arc::new(crate::NgitSigner::Keys(keys.clone()));
            let mut repo_ref = create_repo_ref_for_maintainer_order(listed, vec![]);
            repo_ref.selected_maintainer = keys.public_key();
            repo_ref.to_event(&signer).await.unwrap()
        }

        fn insert_event(repo_ref: &mut RepoRef, event: nostr::prelude::Event) {
            repo_ref.events.insert(
                Nip19Coordinate {
                    coordinate: Coordinate {
                        kind: Kind::GitRepoAnnouncement,
                        public_key: event.pubkey,
                        identifier: repo_ref.identifier.clone(),
                    },
                    relays: vec![],
                },
                event,
            );
        }

        #[tokio::test]
        async fn announcement_does_not_confirm_an_unreciprocated_invitation() {
            let selected = TEST_KEY_1_KEYS.public_key();
            let invited = TEST_KEY_2_KEYS.public_key();
            let mut repo_ref =
                create_repo_ref_for_maintainer_order(vec![selected, invited], vec![]);
            insert_event(
                &mut repo_ref,
                announcement(&TEST_KEY_1_KEYS, vec![selected, invited]).await,
            );
            insert_event(
                &mut repo_ref,
                announcement(&TEST_KEY_2_KEYS, vec![invited]).await,
            );

            assert_eq!(repo_ref.confirmed_maintainers(), vec![selected]);
            assert_eq!(repo_ref.invited_maintainers(), vec![invited]);
        }

        #[tokio::test]
        async fn cycle_of_unreciprocated_invitees_confirms_no_one() {
            let selected = TEST_KEY_1_KEYS.public_key();
            let invitee_b_keys = &*TEST_KEY_2_KEYS;
            let invitee_b = invitee_b_keys.public_key();
            let invitee_c_keys = nostr::prelude::Keys::generate();
            let invitee_c = invitee_c_keys.public_key();

            // A lists B, B lists C, C lists A: both invitees can *reach* the
            // selected maintainer through the cycle, but B never acknowledged
            // an already-confirmed member and C was never listed by one, so
            // neither is confirmed.
            let mut repo_ref =
                create_repo_ref_for_maintainer_order(vec![selected, invitee_b, invitee_c], vec![]);
            insert_event(
                &mut repo_ref,
                announcement(&TEST_KEY_1_KEYS, vec![selected, invitee_b]).await,
            );
            insert_event(
                &mut repo_ref,
                announcement(invitee_b_keys, vec![invitee_b, invitee_c]).await,
            );
            insert_event(
                &mut repo_ref,
                announcement(&invitee_c_keys, vec![invitee_c, selected]).await,
            );

            assert_eq!(repo_ref.confirmed_maintainers(), vec![selected]);
            assert_eq!(repo_ref.invited_maintainers(), vec![invitee_b, invitee_c]);
            assert!(!repo_ref.is_authorized_maintainer(&invitee_b));
            assert!(!repo_ref.is_authorized_maintainer(&invitee_c));
        }

        #[tokio::test]
        async fn acceptance_toward_any_confirmed_member_confirms_recursively() {
            let selected = TEST_KEY_1_KEYS.public_key();
            let co_keys = &*TEST_KEY_2_KEYS;
            let co = co_keys.public_key();
            let third_keys = nostr::prelude::Keys::generate();
            let third = third_keys.public_key();

            // A and B are reciprocal; B lists C and C acknowledges B: C is
            // listed by a confirmed member and acknowledges one, so
            // confirmation grows through B without C ever listing A.
            let mut repo_ref =
                create_repo_ref_for_maintainer_order(vec![selected, co, third], vec![]);
            insert_event(
                &mut repo_ref,
                announcement(&TEST_KEY_1_KEYS, vec![selected, co]).await,
            );
            insert_event(
                &mut repo_ref,
                announcement(co_keys, vec![co, selected, third]).await,
            );
            insert_event(
                &mut repo_ref,
                announcement(&third_keys, vec![third, co]).await,
            );

            assert_eq!(repo_ref.confirmed_maintainers(), vec![selected, co, third]);
        }

        #[tokio::test]
        async fn only_confirmed_maintainers_are_authorized() {
            let selected = TEST_KEY_1_KEYS.public_key();
            let invited = TEST_KEY_2_KEYS.public_key();
            let mut repo_ref =
                create_repo_ref_for_maintainer_order(vec![selected, invited], vec![]);
            insert_event(
                &mut repo_ref,
                announcement(&TEST_KEY_1_KEYS, vec![selected, invited]).await,
            );

            assert!(repo_ref.is_authorized_maintainer(&selected));
            assert!(!repo_ref.is_authorized_maintainer(&invited));

            // acceptance makes the relationship reciprocal and authorizes the
            // previously invited maintainer
            insert_event(
                &mut repo_ref,
                announcement(&TEST_KEY_2_KEYS, vec![invited, selected]).await,
            );
            assert!(repo_ref.is_authorized_maintainer(&invited));
        }

        #[tokio::test]
        async fn reciprocal_relationship_confirms_both_maintainers() {
            let selected = TEST_KEY_1_KEYS.public_key();
            let other = TEST_KEY_2_KEYS.public_key();
            let mut repo_ref = create_repo_ref_for_maintainer_order(vec![selected, other], vec![]);
            insert_event(
                &mut repo_ref,
                announcement(&TEST_KEY_1_KEYS, vec![selected, other]).await,
            );
            insert_event(
                &mut repo_ref,
                announcement(&TEST_KEY_2_KEYS, vec![other, selected]).await,
            );

            assert_eq!(repo_ref.confirmed_maintainers(), vec![selected, other]);
            assert!(repo_ref.invited_maintainers().is_empty());
        }

        #[tokio::test]
        async fn simulated_removal_resolves_reciprocal_consequences() {
            let selected = TEST_KEY_1_KEYS.public_key();
            let bridge_keys = &*TEST_KEY_2_KEYS;
            let bridge = bridge_keys.public_key();
            let dependent_keys = nostr::prelude::Keys::generate();
            let dependent = dependent_keys.public_key();

            let mut repo_ref =
                create_repo_ref_for_maintainer_order(vec![selected, bridge, dependent], vec![]);
            insert_event(
                &mut repo_ref,
                announcement(&TEST_KEY_1_KEYS, vec![selected, bridge]).await,
            );
            insert_event(
                &mut repo_ref,
                announcement(bridge_keys, vec![bridge, selected, dependent]).await,
            );
            insert_event(
                &mut repo_ref,
                announcement(&dependent_keys, vec![dependent, bridge]).await,
            );
            assert_eq!(
                repo_ref.confirmed_maintainers(),
                vec![selected, bridge, dependent]
            );

            let (after, _) =
                repo_ref.membership_after_author_change(selected, &[selected], true, None);
            assert_eq!(after, vec![selected]);
        }

        #[tokio::test]
        async fn simulated_removal_detects_a_retaining_co_maintainer_edge() {
            let selected = TEST_KEY_1_KEYS.public_key();
            let co_keys = &*TEST_KEY_2_KEYS;
            let co = co_keys.public_key();
            let target_keys = nostr::prelude::Keys::generate();
            let target = target_keys.public_key();

            let mut repo_ref =
                create_repo_ref_for_maintainer_order(vec![selected, co, target], vec![]);
            insert_event(
                &mut repo_ref,
                announcement(&TEST_KEY_1_KEYS, vec![selected, co, target]).await,
            );
            insert_event(
                &mut repo_ref,
                announcement(co_keys, vec![co, selected, target]).await,
            );
            insert_event(
                &mut repo_ref,
                announcement(&target_keys, vec![target, selected]).await,
            );

            let (after, _) =
                repo_ref.membership_after_author_change(selected, &[selected, co], true, None);
            assert_eq!(after, vec![selected, co, target]);
        }

        async fn announcement_with_lead(
            keys: &nostr::prelude::Keys,
            listed: Vec<PublicKey>,
            lead: Option<PublicKey>,
        ) -> nostr::prelude::Event {
            let signer = Arc::new(crate::NgitSigner::Keys(keys.clone()));
            let mut repo_ref = create_repo_ref_for_maintainer_order(listed, vec![]);
            repo_ref.selected_maintainer = keys.public_key();
            repo_ref.lead = lead;
            repo_ref.to_event(&signer).await.unwrap()
        }

        fn raw_announcement(
            keys: &nostr::prelude::Keys,
            tags: Vec<Vec<String>>,
        ) -> nostr::prelude::Event {
            let mut event_tags = vec![Tag::identifier("123412341")];
            event_tags.extend(tags.into_iter().map(|tag| Tag::parse(tag).unwrap()));
            EventBuilder::new(Kind::GitRepoAnnouncement, "")
                .tags(event_tags)
                .finalize(keys)
                .unwrap()
        }

        fn legacy_announcement(
            keys: &nostr::prelude::Keys,
            listed: &[PublicKey],
        ) -> nostr::prelude::Event {
            raw_announcement(
                keys,
                vec![
                    [
                        vec!["maintainers".to_string()],
                        listed.iter().map(ToString::to_string).collect(),
                    ]
                    .concat(),
                ],
            )
        }

        #[tokio::test]
        async fn explicit_lead_is_pending_until_the_target_accepts() {
            let selected = TEST_KEY_1_KEYS.public_key();
            let lead = TEST_KEY_2_KEYS.public_key();
            let mut repo_ref = create_repo_ref_for_maintainer_order(vec![selected, lead], vec![]);
            insert_event(
                &mut repo_ref,
                announcement_with_lead(&TEST_KEY_1_KEYS, vec![selected, lead], Some(lead)).await,
            );

            assert_eq!(
                repo_ref.lead_resolution(),
                LeadResolution {
                    lead: None,
                    source: LeadSource::Pending,
                    path: vec![selected, lead],
                }
            );

            insert_event(
                &mut repo_ref,
                announcement_with_lead(&TEST_KEY_2_KEYS, vec![lead, selected], Some(lead)).await,
            );
            assert_eq!(
                repo_ref.lead_resolution(),
                LeadResolution {
                    lead: Some(lead),
                    source: LeadSource::Explicit,
                    path: vec![selected, lead],
                }
            );
        }

        #[tokio::test]
        async fn explicit_pointer_walk_resolves_from_the_selected_coordinate() {
            let selected = TEST_KEY_1_KEYS.public_key();
            let intermediate_keys = &*TEST_KEY_2_KEYS;
            let intermediate = intermediate_keys.public_key();
            let lead_keys = nostr::prelude::Keys::generate();
            let lead = lead_keys.public_key();
            let roster = vec![selected, intermediate, lead];
            let mut repo_ref = create_repo_ref_for_maintainer_order(roster.clone(), vec![]);
            insert_event(
                &mut repo_ref,
                announcement_with_lead(&TEST_KEY_1_KEYS, roster.clone(), Some(intermediate)).await,
            );
            insert_event(
                &mut repo_ref,
                announcement_with_lead(intermediate_keys, roster.clone(), Some(lead)).await,
            );
            insert_event(
                &mut repo_ref,
                announcement_with_lead(&lead_keys, roster, Some(lead)).await,
            );

            assert_eq!(
                repo_ref.lead_resolution(),
                LeadResolution {
                    lead: Some(lead),
                    source: LeadSource::Explicit,
                    path: vec![selected, intermediate, lead],
                }
            );
        }

        #[tokio::test]
        async fn legacy_listings_retain_the_unique_vote_winner() {
            let selected = TEST_KEY_1_KEYS.public_key();
            let winner_keys = &*TEST_KEY_2_KEYS;
            let winner = winner_keys.public_key();
            let third_keys = nostr::prelude::Keys::generate();
            let third = third_keys.public_key();
            let mut repo_ref =
                create_repo_ref_for_maintainer_order(vec![selected, winner, third], vec![]);
            insert_event(
                &mut repo_ref,
                legacy_announcement(&TEST_KEY_1_KEYS, &[winner, third]),
            );
            insert_event(&mut repo_ref, legacy_announcement(winner_keys, &[selected]));
            insert_event(&mut repo_ref, legacy_announcement(&third_keys, &[winner]));

            assert_eq!(
                repo_ref.lead_resolution(),
                LeadResolution {
                    lead: Some(winner),
                    source: LeadSource::LegacyInferred,
                    path: vec![selected, winner],
                }
            );
        }

        #[test]
        fn tied_legacy_votes_remain_leadless() {
            let selected = TEST_KEY_1_KEYS.public_key();
            let other = TEST_KEY_2_KEYS.public_key();
            let mut repo_ref = create_repo_ref_for_maintainer_order(vec![selected, other], vec![]);
            insert_event(
                &mut repo_ref,
                legacy_announcement(&TEST_KEY_1_KEYS, &[other]),
            );
            insert_event(
                &mut repo_ref,
                legacy_announcement(&TEST_KEY_2_KEYS, &[selected]),
            );

            assert_eq!(
                repo_ref.lead_resolution(),
                LeadResolution {
                    lead: None,
                    source: LeadSource::None,
                    path: vec![selected],
                }
            );
        }

        #[test]
        fn bare_sole_maintainer_is_the_implicit_lead() {
            let selected = TEST_KEY_1_KEYS.public_key();
            let mut repo_ref = create_repo_ref_for_maintainer_order(vec![selected], vec![]);
            insert_event(&mut repo_ref, raw_announcement(&TEST_KEY_1_KEYS, vec![]));

            assert_eq!(
                repo_ref.lead_resolution(),
                LeadResolution {
                    lead: Some(selected),
                    source: LeadSource::ImplicitSole,
                    path: vec![selected],
                }
            );
        }

        #[tokio::test]
        async fn indexed_m_without_an_active_m_uppercase_is_explicitly_leadless() {
            let selected = TEST_KEY_1_KEYS.public_key();
            let other = TEST_KEY_2_KEYS.public_key();
            let mut repo_ref = create_repo_ref_for_maintainer_order(vec![selected, other], vec![]);
            insert_event(
                &mut repo_ref,
                announcement(&TEST_KEY_1_KEYS, vec![selected, other]).await,
            );
            insert_event(
                &mut repo_ref,
                announcement(&TEST_KEY_2_KEYS, vec![other, selected]).await,
            );

            assert_eq!(
                repo_ref.lead_resolution(),
                LeadResolution {
                    lead: None,
                    source: LeadSource::ExplicitNone,
                    path: vec![selected],
                }
            );
        }

        #[tokio::test]
        async fn off_path_lead_views_do_not_override_the_selected_path() {
            let selected = TEST_KEY_1_KEYS.public_key();
            let other = TEST_KEY_2_KEYS.public_key();
            let mut repo_ref = create_repo_ref_for_maintainer_order(vec![selected, other], vec![]);
            insert_event(
                &mut repo_ref,
                announcement_with_lead(&TEST_KEY_1_KEYS, vec![selected, other], Some(selected))
                    .await,
            );
            insert_event(
                &mut repo_ref,
                announcement_with_lead(&TEST_KEY_2_KEYS, vec![other, selected], Some(other)).await,
            );

            assert_eq!(
                repo_ref.lead_resolution(),
                LeadResolution {
                    lead: Some(selected),
                    source: LeadSource::Explicit,
                    path: vec![selected],
                }
            );
        }

        #[test]
        fn multiple_active_leads_in_one_announcement_conflict() {
            let selected = TEST_KEY_1_KEYS.public_key();
            let other = TEST_KEY_2_KEYS.public_key();
            let third = nostr::prelude::Keys::generate().public_key();
            let mut repo_ref =
                create_repo_ref_for_maintainer_order(vec![selected, other, third], vec![]);
            insert_event(
                &mut repo_ref,
                raw_announcement(
                    &TEST_KEY_1_KEYS,
                    vec![
                        vec!["M".to_string(), other.to_string()],
                        vec!["M".to_string(), third.to_string()],
                        vec!["m".to_string(), selected.to_string()],
                    ],
                ),
            );

            assert_eq!(repo_ref.lead_resolution().source, LeadSource::Conflict);
        }

        #[tokio::test]
        async fn explicit_pointer_cycle_conflicts() {
            let selected = TEST_KEY_1_KEYS.public_key();
            let other = TEST_KEY_2_KEYS.public_key();
            let roster = vec![selected, other];
            let mut repo_ref = create_repo_ref_for_maintainer_order(roster.clone(), vec![]);
            insert_event(
                &mut repo_ref,
                announcement_with_lead(&TEST_KEY_1_KEYS, roster.clone(), Some(other)).await,
            );
            insert_event(
                &mut repo_ref,
                announcement_with_lead(&TEST_KEY_2_KEYS, roster, Some(selected)).await,
            );

            assert_eq!(
                repo_ref.lead_resolution(),
                LeadResolution {
                    lead: None,
                    source: LeadSource::Conflict,
                    path: vec![selected, other, selected],
                }
            );
        }

        #[test]
        fn pointer_to_a_maintainer_who_explicitly_left_conflicts() {
            let selected = TEST_KEY_1_KEYS.public_key();
            let former = TEST_KEY_2_KEYS.public_key();
            let mut repo_ref = create_repo_ref_for_maintainer_order(vec![selected, former], vec![]);
            insert_event(
                &mut repo_ref,
                raw_announcement(
                    &TEST_KEY_1_KEYS,
                    vec![
                        vec!["M".to_string(), former.to_string()],
                        vec!["m".to_string(), selected.to_string()],
                    ],
                ),
            );
            insert_event(
                &mut repo_ref,
                raw_announcement(
                    &TEST_KEY_2_KEYS,
                    vec![
                        vec!["M".to_string(), selected.to_string()],
                        vec![
                            "m".to_string(),
                            former.to_string(),
                            "1".to_string(),
                            "2".to_string(),
                        ],
                    ],
                ),
            );

            assert_eq!(
                repo_ref.lead_resolution(),
                LeadResolution {
                    lead: None,
                    source: LeadSource::Conflict,
                    path: vec![selected, former],
                }
            );
        }
    }

    mod try_from {
        use nostr::prelude::{Event, EventBuilder, event::FinalizeEvent};

        use super::*;

        async fn create_with_private_tag(values: &[&str]) -> Event {
            let base = create().await;
            let mut tags: Vec<Tag> = base.tags.iter().cloned().collect();
            tags.push(
                Tag::parse(
                    [
                        vec!["private".to_string()],
                        values.iter().map(ToString::to_string).collect(),
                    ]
                    .concat(),
                )
                .unwrap(),
            );
            EventBuilder::new(base.kind, base.content)
                .tags(tags)
                .finalize(&*TEST_KEY_1_KEYS)
                .unwrap()
        }

        #[tokio::test]
        async fn identifier() {
            assert_eq!(
                RepoRef::try_from((create().await, None))
                    .unwrap()
                    .identifier,
                "123412341",
            )
        }

        #[tokio::test]
        async fn name() {
            assert_eq!(
                RepoRef::try_from((create().await, None)).unwrap().name,
                "test name",
            )
        }

        #[tokio::test]
        async fn description() {
            assert_eq!(
                RepoRef::try_from((create().await, None))
                    .unwrap()
                    .description,
                "test description",
            )
        }

        #[tokio::test]
        async fn root_commit_is_r_tag() {
            assert_eq!(
                RepoRef::try_from((create().await, None))
                    .unwrap()
                    .root_commit,
                "5e664e5a7845cd1373c79f580ca4fe29ab5b34d2",
            )
        }

        mod root_commit_is_empty_if_no_r_tag_which_is_sha1_format {
            use super::*;
            async fn create_with_incorrect_first_commit_ref(s: &str) -> nostr::prelude::Event {
                nostr::prelude::Event::from_json(
                    create()
                        .await
                        .as_json()
                        .replace("5e664e5a7845cd1373c79f580ca4fe29ab5b34d2", s),
                )
                .unwrap()
            }

            #[tokio::test]
            async fn less_than_40_characters() {
                let s = "5e664e5a7845cd1373";
                assert_eq!(
                    RepoRef::try_from((create_with_incorrect_first_commit_ref(s).await, None))
                        .unwrap()
                        .root_commit,
                    "",
                )
            }

            #[tokio::test]
            async fn more_than_40_characters() {
                let s = "5e664e5a7845cd1373c79f580ca4fe29ab5b34d2111111111";
                assert_eq!(
                    RepoRef::try_from((create_with_incorrect_first_commit_ref(s).await, None))
                        .unwrap()
                        .root_commit,
                    "",
                )
            }

            #[tokio::test]
            async fn not_hex_characters() {
                let s = "xxx64e5a7845cd1373c79f580ca4fe29ab5b34d2";
                assert_eq!(
                    RepoRef::try_from((create_with_incorrect_first_commit_ref(s).await, None))
                        .unwrap()
                        .root_commit,
                    "",
                )
            }
        }

        #[tokio::test]
        async fn git_server() {
            assert_eq!(
                RepoRef::try_from((create().await, None))
                    .unwrap()
                    .git_server,
                vec!["https://localhost:1000"],
            )
        }

        #[tokio::test]
        async fn web() {
            assert_eq!(
                RepoRef::try_from((create().await, None)).unwrap().web,
                vec![
                    "https://exampleproject.xyz".to_string(),
                    "https://gitworkshop.dev/123".to_string()
                ],
            )
        }

        #[tokio::test]
        async fn upstream() {
            let base = create().await;
            let mut tags: Vec<Tag> = base.tags.iter().cloned().collect();
            tags.push(
                Tag::parse([
                    "u",
                    "30617:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa:upstream",
                    "wss://relay.example",
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                ])
                .unwrap(),
            );
            let event = nostr::prelude::EventBuilder::new(base.kind, base.content)
                .tags(tags)
                .finalize(&*TEST_KEY_1_KEYS)
                .unwrap();

            assert_eq!(
                RepoRef::try_from((event, None)).unwrap().upstream,
                vec![vec![
                    "30617:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa:upstream"
                        .to_string(),
                    "wss://relay.example".to_string(),
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                        .to_string(),
                ]],
            )
        }

        #[tokio::test]
        async fn relays() {
            assert_eq!(
                RepoRef::try_from((create().await, None)).unwrap().relays,
                vec![
                    RelayUrl::parse("ws://relay1.io").unwrap(),
                    RelayUrl::parse("ws://relay2.io").unwrap(),
                ],
            )
        }

        #[tokio::test]
        async fn maintainers() {
            assert_eq!(
                RepoRef::try_from((create().await, None))
                    .unwrap()
                    .maintainers,
                vec![TEST_KEY_1_KEYS.public_key(), TEST_KEY_2_KEYS.public_key()],
            )
        }

        #[tokio::test]
        async fn private_requires_exact_true_tag() {
            assert!(
                RepoRef::try_from((create_with_private_tag(&["true"]).await, None))
                    .unwrap()
                    .private
            );

            for values in [&["false"][..], &["TRUE"][..], &["true", "extra"][..]] {
                let parsed =
                    RepoRef::try_from((create_with_private_tag(values).await, None)).unwrap();
                assert!(!parsed.private);
                assert!(
                    parsed
                        .extra_tags
                        .iter()
                        .all(crate::event_ordering::is_ngit_nonce),
                    "malformed known private tag must not leak into extra_tags"
                );
            }
        }
    }

    /// NIP-34 indexed role tags (`M`/`m`): activeness by element count,
    /// precedence over the deprecated `maintainers` tag, implicit author
    /// membership, leaving via an ended self-entry, and re-emission generated
    /// from the typed maintainer set (see [`RepoRef::generate_role_tags`]).
    mod role_tags {
        use nostr::prelude::{EventBuilder, event::FinalizeEvent};

        use super::*;

        fn tag(parts: &[&str]) -> Vec<String> {
            parts.iter().map(ToString::to_string).collect()
        }

        fn role_event(
            keys: &nostr::prelude::Keys,
            tags: Vec<Vec<String>>,
        ) -> nostr::prelude::Event {
            let mut event_tags = vec![Tag::identifier("test-repo")];
            for t in tags {
                event_tags.push(Tag::parse(t).unwrap());
            }
            EventBuilder::new(Kind::GitRepoAnnouncement, "")
                .tags(event_tags)
                .finalize(keys)
                .unwrap()
        }

        #[test]
        fn entry_activeness_parses_numeric_history_and_defer() {
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();
            let other = nostr::prelude::Keys::generate().public_key();
            let other_hex = other.to_string();

            // History values after the pubkey and their expected current
            // activeness. `defer` is a valid final end but never an active
            // assignment. Malformed boundary sequences also fail closed.
            let cases: Vec<(Vec<&str>, bool)> = vec![
                (vec![], true),
                (vec!["100"], true),
                (vec!["100", "200"], false),
                (vec!["100", "200", "300"], true),
                (vec!["100", "200", "300", "400"], false),
                (vec!["100", "defer"], false),
                (vec!["defer"], false),
                (vec!["100", "defer", "300"], false),
                (vec!["100", "not-a-timestamp"], false),
            ];

            for (history, expected_active) in cases {
                let mut m_tag = vec!["m".to_string(), other_hex.clone()];
                m_tag.extend(history.iter().map(ToString::to_string));
                let event =
                    role_event(&keys, vec![tag(&["M", &author.to_string()]), m_tag.clone()]);
                let parsed = RepoRef::try_from((event, None)).unwrap();
                assert_eq!(
                    parsed.maintainers.contains(&other),
                    expected_active,
                    "history {history:?} expected active={expected_active}"
                );
            }
        }

        #[test]
        fn invalid_self_defer_does_not_accept_an_invitation() {
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();
            let lead = nostr::prelude::Keys::generate().public_key();

            let deferred_self = role_event(
                &keys,
                vec![
                    tag(&["M", &lead.to_string(), "100"]),
                    tag(&["m", &author.to_string(), "100", "defer"]),
                ],
            );
            assert!(announcement_author_declines_maintainership(&deferred_self));
            assert_eq!(
                announcement_invalid_self_defers(&deferred_self),
                vec![InvalidSelfDefer {
                    author,
                    role: "m".to_string(),
                    start: 100,
                    superseded: false,
                    successor_role: None,
                    suggested_end: None,
                }],
            );

            let deferred_lead = role_event(
                &keys,
                vec![
                    tag(&["M", &lead.to_string(), "100", "defer"]),
                    tag(&["m", &author.to_string(), "100"]),
                ],
            );
            assert_eq!(RepoRef::try_from((deferred_lead, None)).unwrap().lead, None);
        }

        #[test]
        fn only_a_later_timed_self_role_supersedes_invalid_self_defer() {
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();

            for successor in [
                tag(&["M", &author.to_string()]),
                tag(&["M", &author.to_string(), "50"]),
                tag(&["M", &author.to_string(), "100"]),
            ] {
                let event = role_event(
                    &keys,
                    vec![tag(&["m", &author.to_string(), "100", "defer"]), successor],
                );
                assert!(announcement_author_declines_maintainership(&event));
                assert!(announcement_invalid_self_defers(&event)[0].blocks_author());
            }

            let superseded = role_event(
                &keys,
                vec![
                    tag(&["m", &author.to_string(), "100", "defer"]),
                    tag(&["M", &author.to_string(), "200"]),
                ],
            );
            assert!(!announcement_author_declines_maintainership(&superseded));
            assert_eq!(
                announcement_invalid_self_defers(&superseded),
                vec![InvalidSelfDefer {
                    author,
                    role: "m".to_string(),
                    start: 100,
                    superseded: true,
                    successor_role: Some("M".to_string()),
                    suggested_end: Some(200),
                }],
            );
            let parsed = RepoRef::try_from((superseded, None)).unwrap();
            assert!(parsed.is_authorized_maintainer(&author));
            assert!(!parsed.invalid_self_defer_blocks(&author));
        }

        #[test]
        fn cross_role_successors_restore_their_role_without_guessing_ambiguous_boundaries() {
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();
            let wrong_role = role_event(
                &keys,
                vec![
                    tag(&["m", &author.to_string(), "100", "defer"]),
                    tag(&["o", &author.to_string(), "200"]),
                ],
            );
            assert!(!announcement_invalid_self_defers(&wrong_role)[0].blocks_author());
            assert!(announcement_author_declines_maintainership(&wrong_role));
            assert!(!announcement_author_declines_moderatorship(&wrong_role));

            let older_cross_role = role_event(
                &keys,
                vec![
                    tag(&["m", &author.to_string(), "100", "defer"]),
                    tag(&["o", &author.to_string(), "50"]),
                ],
            );
            assert!(announcement_invalid_self_defers(&older_cross_role)[0].blocks_author());
            assert!(announcement_author_declines_maintainership(
                &older_cross_role
            ));
            assert!(announcement_author_declines_moderatorship(
                &older_cross_role
            ));

            let ambiguous = role_event(
                &keys,
                vec![
                    tag(&["m", &author.to_string(), "100", "defer"]),
                    tag(&["M", &author.to_string(), "200"]),
                    tag(&["m", &author.to_string(), "300"]),
                ],
            );
            let invalid = &announcement_invalid_self_defers(&ambiguous)[0];
            assert!(invalid.superseded);
            assert!(!invalid.blocks_author());
            assert_eq!(invalid.successor_role, None);
            assert_eq!(invalid.suggested_end, None);

            let duplicate_same_role = role_event(
                &keys,
                vec![
                    tag(&["m", &author.to_string(), "100", "defer"]),
                    tag(&["m", &author.to_string(), "150", "defer"]),
                    tag(&["M", &author.to_string(), "200"]),
                ],
            );
            let invalid = announcement_invalid_self_defers(&duplicate_same_role);
            assert_eq!(invalid.len(), 2);
            assert!(invalid.iter().all(|record| record.superseded));
            assert!(invalid.iter().all(|record| record.successor_role.is_none()));
            assert!(invalid.iter().all(|record| record.suggested_end.is_none()));
        }

        #[test]
        fn numeric_departure_is_not_hidden_by_invalid_self_defer_in_another_role() {
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();
            let maintainer_departure = role_event(
                &keys,
                vec![
                    tag(&["m", &author.to_string(), "10", "20"]),
                    tag(&["o", &author.to_string(), "10", "defer"]),
                ],
            );
            assert!(announcement_author_validly_declines_maintainership(
                &maintainer_departure
            ));

            let moderator_departure = role_event(
                &keys,
                vec![
                    tag(&["M", &author.to_string(), "10", "defer"]),
                    tag(&["o", &author.to_string(), "10", "20"]),
                ],
            );
            assert!(announcement_author_validly_declines_moderatorship(
                &moderator_departure
            ));

            let repairable_maintainer = role_event(
                &keys,
                vec![
                    tag(&["m", &author.to_string(), "10", "defer"]),
                    tag(&["o", &author.to_string(), "5"]),
                ],
            );
            assert!(!announcement_author_validly_declines_maintainership(
                &repairable_maintainer
            ));
        }

        #[test]
        fn exclusively_malformed_self_records_block_without_recording_departure() {
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();
            let garbage_only = role_event(&keys, vec![tag(&["M", &author.to_string(), "abc"])]);

            assert!(announcement_author_has_only_malformed_self_records(
                &garbage_only
            ));
            assert!(!announcement_author_validly_declines_maintainership(
                &garbage_only
            ));
            assert!(announcement_author_declines_maintainership(&garbage_only));
            assert_eq!(
                announcement_malformed_role_records(&garbage_only),
                vec![MalformedRoleRecord {
                    author,
                    role: "M".to_string(),
                    blocks_author: true,
                }],
            );

            let parsed = RepoRef::try_from((garbage_only, None)).unwrap();
            assert!(parsed.confirmed_maintainers().is_empty());
            assert!(parsed.malformed_role_records_block(&author));
        }

        #[test]
        fn numeric_departure_wins_alongside_malformed_records() {
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();
            let event = role_event(
                &keys,
                vec![
                    tag(&["m", &author.to_string(), "10", "20"]),
                    tag(&["M", &author.to_string(), "abc"]),
                ],
            );

            assert!(announcement_author_validly_declines_maintainership(&event));
            assert!(!announcement_author_has_only_malformed_self_records(&event));
            let records = announcement_malformed_role_records(&event);
            assert_eq!(records.len(), 1);
            assert!(!records[0].blocks_author);
        }

        #[test]
        fn valid_active_self_role_is_not_blocked_by_a_malformed_record() {
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();
            let event = role_event(
                &keys,
                vec![
                    tag(&["m", &author.to_string(), "100"]),
                    tag(&["o", &author.to_string(), "abc"]),
                    tag(&["M", "not-a-pubkey", "200"]),
                ],
            );

            assert!(!announcement_author_has_only_malformed_self_records(&event));
            assert!(!announcement_author_declines_maintainership(&event));
            let parsed = RepoRef::try_from((event, None)).unwrap();
            assert!(!parsed.malformed_role_records_block(&author));
            assert_eq!(
                parsed
                    .malformed_role_records()
                    .iter()
                    .map(|record| (record.role.clone(), record.blocks_author))
                    .collect::<Vec<_>>(),
                vec![("M".to_string(), false), ("o".to_string(), false)],
            );
        }

        #[test]
        fn acknowledging_a_malformed_only_target_fails_closed() {
            let alice_keys = nostr::prelude::Keys::generate();
            let alice = alice_keys.public_key();
            let bob_keys = nostr::prelude::Keys::generate();
            let bob = bob_keys.public_key();
            let mut alice_ref = RepoRef::try_from((
                role_event(
                    &alice_keys,
                    vec![
                        tag(&["M", &alice.to_string(), "100"]),
                        tag(&["m", &bob.to_string(), "110"]),
                    ],
                ),
                None,
            ))
            .unwrap();
            let bob_event = role_event(&bob_keys, vec![tag(&["m", &bob.to_string(), "abc"])]);

            assert!(alice_ref.acknowledge_maintainer_event(&bob_event).is_err());
        }

        #[test]
        fn non_self_defer_remains_valid_inactive_history() {
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();
            let historical = nostr::prelude::Keys::generate().public_key();
            let event = role_event(
                &keys,
                vec![
                    tag(&["M", &author.to_string(), "100"]),
                    tag(&["m", &historical.to_string(), "100", "defer"]),
                ],
            );

            assert!(announcement_invalid_self_defers(&event).is_empty());
            assert!(!announcement_author_declines_maintainership(&event));
        }

        #[test]
        fn lead_and_co_maintainer_collapse_into_one_maintainer_set() {
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();
            let listed_as_lead = nostr::prelude::Keys::generate().public_key();
            let listed_as_co = nostr::prelude::Keys::generate().public_key();

            let event = role_event(
                &keys,
                vec![
                    tag(&["M", &author.to_string()]),
                    tag(&["M", &listed_as_lead.to_string()]),
                    tag(&["m", &listed_as_co.to_string()]),
                ],
            );
            let parsed = RepoRef::try_from((event, None)).unwrap();
            assert_eq!(
                parsed.maintainers,
                vec![author, listed_as_lead, listed_as_co]
            );
        }

        #[test]
        fn deprecated_maintainers_tag_is_ignored_when_role_tags_present() {
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();
            let legacy_listed = nostr::prelude::Keys::generate().public_key();

            let event = role_event(
                &keys,
                vec![
                    tag(&["M", &author.to_string()]),
                    tag(&["maintainers", &legacy_listed.to_string()]),
                ],
            );
            let parsed = RepoRef::try_from((event, None)).unwrap();
            assert_eq!(parsed.maintainers, vec![author]);
        }

        #[test]
        fn author_without_role_entry_is_implicitly_a_maintainer() {
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();
            let other = nostr::prelude::Keys::generate().public_key();

            let event = role_event(&keys, vec![tag(&["m", &other.to_string()])]);
            let parsed = RepoRef::try_from((event.clone(), None)).unwrap();
            assert_eq!(parsed.maintainers, vec![author, other]);
            assert!(!announcement_author_declines_maintainership(&event));
        }

        #[test]
        fn author_with_only_ended_entries_has_left() {
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();
            let lead = nostr::prelude::Keys::generate().public_key();

            let event = role_event(
                &keys,
                vec![
                    tag(&["M", &lead.to_string()]),
                    tag(&["m", &author.to_string(), "0", "1700000000"]),
                ],
            );
            let parsed = RepoRef::try_from((event.clone(), None)).unwrap();
            assert_eq!(parsed.maintainers, vec![lead]);
            assert!(announcement_author_declines_maintainership(&event));

            // an active self-entry means the author has not left
            let active = role_event(&keys, vec![tag(&["M", &author.to_string()])]);
            assert!(!announcement_author_declines_maintainership(&active));

            // the deprecated format never records leaving
            let legacy = role_event(&keys, vec![tag(&["maintainers", &lead.to_string()])]);
            assert!(!announcement_author_declines_maintainership(&legacy));
        }

        #[test]
        fn role_transition_is_active_while_either_entry_is_active() {
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();
            let demoted = nostr::prelude::Keys::generate().public_key();
            let gone = nostr::prelude::Keys::generate().public_key();

            // one `M` and one `m` tag for the same pubkey record a transition
            // between the roles: the pubkey is a maintainer while either
            // entry is active, and no longer one when both have ended
            let event = role_event(
                &keys,
                vec![
                    tag(&["M", &author.to_string()]),
                    tag(&["M", &demoted.to_string(), "0", "100"]),
                    tag(&["m", &demoted.to_string(), "100"]),
                    tag(&["M", &gone.to_string(), "0", "100"]),
                    tag(&["m", &gone.to_string(), "100", "200"]),
                ],
            );
            let parsed = RepoRef::try_from((event, None)).unwrap();
            assert!(parsed.maintainers.contains(&demoted));
            assert!(!parsed.maintainers.contains(&gone));
        }

        #[test]
        fn duplicate_same_letter_entries_are_consolidated() {
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();
            let returning = nostr::prelude::Keys::generate().public_key();
            let ended_twice = nostr::prelude::Keys::generate().public_key();

            let event = role_event(
                &keys,
                vec![
                    tag(&["M", &author.to_string()]),
                    tag(&["m", &returning.to_string(), "0", "100"]),
                    tag(&["m", &returning.to_string(), "200"]),
                    tag(&["m", &ended_twice.to_string(), "0", "100"]),
                    tag(&["m", &ended_twice.to_string(), "200", "300"]),
                ],
            );
            let parsed = RepoRef::try_from((event, None)).unwrap();
            assert!(parsed.maintainers.contains(&returning));
            assert!(!parsed.maintainers.contains(&ended_twice));
        }

        #[test]
        fn lead_field_follows_the_active_m_uppercase_entry() {
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();
            let lead = nostr::prelude::Keys::generate().public_key();

            let event = role_event(
                &keys,
                vec![
                    tag(&["M", &lead.to_string()]),
                    tag(&["m", &author.to_string()]),
                ],
            );
            assert_eq!(RepoRef::try_from((event, None)).unwrap().lead, Some(lead));

            // an ended `M` entry asserts no lead
            let event = role_event(
                &keys,
                vec![
                    tag(&["M", &lead.to_string(), "0", "100"]),
                    tag(&["m", &author.to_string()]),
                ],
            );
            assert_eq!(RepoRef::try_from((event, None)).unwrap().lead, None);

            // `m`-only announcements assert no lead
            let event = role_event(&keys, vec![tag(&["m", &author.to_string()])]);
            assert_eq!(RepoRef::try_from((event, None)).unwrap().lead, None);
        }

        #[test]
        fn moderators_are_parsed_and_supersede_the_maintainers_tag() {
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();
            let moderator = nostr::prelude::Keys::generate().public_key();
            let legacy_listed = nostr::prelude::Keys::generate().public_key();

            // an `o` tag alone counts as role-tag usage: the deprecated
            // `maintainers` tag is ignored and the author is implicitly the
            // sole maintainer
            let event = role_event(
                &keys,
                vec![
                    tag(&["o", &moderator.to_string()]),
                    tag(&["maintainers", &legacy_listed.to_string()]),
                ],
            );
            let parsed = RepoRef::try_from((event, None)).unwrap();
            assert_eq!(parsed.maintainers, vec![author]);
            assert_eq!(parsed.moderators, vec![moderator]);
        }

        #[test]
        fn ended_moderator_entries_are_ignored() {
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();
            let former = nostr::prelude::Keys::generate().public_key();

            let event = role_event(
                &keys,
                vec![
                    tag(&["M", &author.to_string()]),
                    tag(&["o", &former.to_string(), "0", "100"]),
                ],
            );
            let parsed = RepoRef::try_from((event, None)).unwrap();
            assert!(parsed.moderators.is_empty());
            assert!(!parsed.maintainers.contains(&former));
        }

        #[test]
        fn moderator_self_entry_does_not_assert_maintainership() {
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();
            let lead = nostr::prelude::Keys::generate().public_key();

            // a moderator's acknowledgement announcement: without `o` support
            // the author would appear in no known role tag and wrongly become
            // an implicit maintainer, making their state events authoritative
            let event = role_event(
                &keys,
                vec![
                    tag(&["M", &lead.to_string()]),
                    tag(&["o", &author.to_string()]),
                ],
            );
            let parsed = RepoRef::try_from((event.clone(), None)).unwrap();
            assert_eq!(parsed.maintainers, vec![lead]);
            assert_eq!(parsed.moderators, vec![author]);
            // an `o` self-entry acknowledges only moderatorship, which takes
            // precedence over maintainer assignments in other announcements
            assert!(announcement_author_declines_maintainership(&event));
        }

        #[test]
        fn author_with_only_ended_o_entries_declines_moderatorship() {
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();
            let lead = nostr::prelude::Keys::generate().public_key();

            // an ended `o` self-entry records leaving moderatorship, which
            // takes precedence over another member's active assignment
            let event = role_event(
                &keys,
                vec![
                    tag(&["M", &lead.to_string()]),
                    tag(&["o", &author.to_string(), "0", "100"]),
                ],
            );
            assert!(announcement_author_declines_moderatorship(&event));

            // an active `o` self-entry acknowledges the role
            let active = role_event(
                &keys,
                vec![
                    tag(&["M", &lead.to_string()]),
                    tag(&["o", &author.to_string()]),
                ],
            );
            assert!(!announcement_author_declines_moderatorship(&active));

            // no `o` self-entry makes no statement about moderatorship,
            // even when the announcement ends the author's maintainer role
            let maintainer_only = role_event(
                &keys,
                vec![
                    tag(&["M", &lead.to_string()]),
                    tag(&["m", &author.to_string(), "0", "100"]),
                ],
            );
            assert!(!announcement_author_declines_moderatorship(
                &maintainer_only
            ));

            // an `o` entry naming someone else is an assignment, not a
            // statement about the author's own moderatorship
            let other = nostr::prelude::Keys::generate().public_key();
            let assigns_other = role_event(
                &keys,
                vec![
                    tag(&["M", &author.to_string()]),
                    tag(&["o", &other.to_string(), "0", "100"]),
                ],
            );
            assert!(!announcement_author_declines_moderatorship(&assigns_other));
        }

        #[test]
        fn leave_produced_announcement_declines_both_roles() {
            // `end_self_role` closes every active self-entry, so the
            // republished announcement of a maintainer-and-moderator who
            // left declines maintainership and moderatorship alike
            let keys = nostr::prelude::Keys::generate();
            let author = keys.public_key();
            let lead = nostr::prelude::Keys::generate().public_key();

            let event = role_event(
                &keys,
                vec![
                    tag(&["M", &lead.to_string()]),
                    tag(&["m", &author.to_string(), "0", "100"]),
                    tag(&["o", &author.to_string(), "0", "100"]),
                ],
            );
            assert!(announcement_author_declines_maintainership(&event));
            assert!(announcement_author_declines_moderatorship(&event));
        }

        #[test]
        fn moderator_acknowledgement_does_not_confirm_maintainership() {
            let owner_keys = nostr::prelude::Keys::generate();
            let owner = owner_keys.public_key();
            let moderator_keys = nostr::prelude::Keys::generate();
            let moderator = moderator_keys.public_key();

            // the owner assigns `m` to the moderator's pubkey, but the
            // moderator's own announcement acknowledges only moderatorship:
            // the self-role takes precedence, so the acknowledgement edge
            // back to the owner must not confirm them as a maintainer with
            // authoritative state
            let owner_event = role_event(
                &owner_keys,
                vec![
                    tag(&["M", &owner.to_string()]),
                    tag(&["m", &moderator.to_string()]),
                ],
            );
            let moderator_event = role_event(
                &moderator_keys,
                vec![
                    tag(&["M", &owner.to_string()]),
                    tag(&["o", &moderator.to_string()]),
                ],
            );

            let mut repo_ref = RepoRef::try_from((owner_event, None)).unwrap();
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
            // as consolidated by get_repo_ref_from_cache before its
            // declines-maintainership retain
            repo_ref.maintainers = vec![owner, moderator];

            assert_eq!(repo_ref.confirmed_maintainers(), vec![owner]);
            assert!(repo_ref.is_authorized_maintainer(&owner));
            assert!(!repo_ref.is_authorized_maintainer(&moderator));
        }

        #[test]
        fn moderator_is_not_authorized_for_state_events() {
            let owner_keys = nostr::prelude::Keys::generate();
            let owner = owner_keys.public_key();
            let moderator = nostr::prelude::Keys::generate().public_key();

            let event = role_event(
                &owner_keys,
                vec![
                    tag(&["M", &owner.to_string()]),
                    tag(&["o", &moderator.to_string()]),
                ],
            );
            let repo_ref = RepoRef::try_from((event, None)).unwrap();
            assert!(repo_ref.is_authorized_maintainer(&owner));
            assert!(!repo_ref.is_authorized_maintainer(&moderator));
        }

        fn insert_announcement(repo_ref: &mut RepoRef, event: nostr::prelude::Event) {
            repo_ref.events.insert(
                Nip19Coordinate {
                    coordinate: Coordinate {
                        kind: Kind::GitRepoAnnouncement,
                        public_key: event.pubkey,
                        identifier: "test-repo".to_string(),
                    },
                    relays: vec![],
                },
                event,
            );
        }

        #[test]
        fn simulated_graph_change_reports_dependent_moderator_loss() {
            let owner_keys = nostr::prelude::Keys::generate();
            let owner = owner_keys.public_key();
            let bridge_keys = nostr::prelude::Keys::generate();
            let bridge = bridge_keys.public_key();
            let moderator_keys = nostr::prelude::Keys::generate();
            let moderator = moderator_keys.public_key();

            let owner_event = role_event(
                &owner_keys,
                vec![
                    tag(&["M", &owner.to_string()]),
                    tag(&["m", &bridge.to_string()]),
                ],
            );
            let mut repo_ref = RepoRef::try_from((owner_event, None)).unwrap();
            insert_announcement(
                &mut repo_ref,
                role_event(
                    &bridge_keys,
                    vec![
                        tag(&["M", &owner.to_string()]),
                        tag(&["m", &bridge.to_string()]),
                        tag(&["o", &moderator.to_string()]),
                    ],
                ),
            );
            insert_announcement(
                &mut repo_ref,
                role_event(
                    &moderator_keys,
                    vec![
                        tag(&["M", &bridge.to_string()]),
                        tag(&["o", &moderator.to_string()]),
                    ],
                ),
            );
            repo_ref.maintainers = vec![owner, bridge];
            repo_ref.moderators = vec![moderator];
            assert_eq!(repo_ref.confirmed_moderators(), vec![moderator]);

            let (maintainers, moderators) =
                repo_ref.membership_after_author_change(owner, &[owner], true, None);
            assert_eq!(maintainers, vec![owner]);
            assert!(moderators.is_empty());
        }

        #[test]
        fn o_assignment_by_a_moderator_or_invited_maintainer_assigns_nothing() {
            let owner_keys = nostr::prelude::Keys::generate();
            let owner = owner_keys.public_key();
            let moderator_keys = nostr::prelude::Keys::generate();
            let moderator = moderator_keys.public_key();
            let invited_keys = nostr::prelude::Keys::generate();
            let invited = invited_keys.public_key();
            let assigned_by_moderator = nostr::prelude::Keys::generate().public_key();
            let assigned_by_invited = nostr::prelude::Keys::generate().public_key();

            let owner_event = role_event(
                &owner_keys,
                vec![
                    tag(&["M", &owner.to_string()]),
                    tag(&["m", &invited.to_string()]),
                    tag(&["o", &moderator.to_string()]),
                ],
            );
            // the moderator acknowledges their role but also tries to assign
            // `o` to a third pubkey: only `M`/`m` members can assign `o`
            let moderator_event = role_event(
                &moderator_keys,
                vec![
                    tag(&["M", &owner.to_string()]),
                    tag(&["o", &moderator.to_string()]),
                    tag(&["o", &assigned_by_moderator.to_string()]),
                ],
            );
            // the invited maintainer never acknowledged a member, so their
            // announcement is not authoritative and assigns nothing either
            let invited_event = role_event(
                &invited_keys,
                vec![
                    tag(&["m", &invited.to_string()]),
                    tag(&["o", &assigned_by_invited.to_string()]),
                ],
            );

            let mut repo_ref = RepoRef::try_from((owner_event, None)).unwrap();
            insert_announcement(&mut repo_ref, moderator_event);
            insert_announcement(&mut repo_ref, invited_event);
            repo_ref.maintainers = vec![owner, invited];

            assert_eq!(repo_ref.assigned_moderators(), vec![moderator]);
            assert_eq!(repo_ref.confirmed_moderators(), vec![moderator]);
        }

        #[test]
        fn moderator_confirmation_requires_acknowledgement_toward_a_member() {
            let owner_keys = nostr::prelude::Keys::generate();
            let owner = owner_keys.public_key();
            let silent = nostr::prelude::Keys::generate().public_key();
            let moderator_keys = nostr::prelude::Keys::generate();
            let moderator = moderator_keys.public_key();

            let owner_event = role_event(
                &owner_keys,
                vec![
                    tag(&["M", &owner.to_string()]),
                    tag(&["o", &silent.to_string()]),
                    tag(&["o", &moderator.to_string()]),
                ],
            );
            let mut repo_ref = RepoRef::try_from((owner_event, None)).unwrap();

            // `silent` has no announcement and `moderator`'s self-`o` names
            // no member: both are assigned (invited) but unconfirmed
            insert_announcement(
                &mut repo_ref,
                role_event(&moderator_keys, vec![tag(&["o", &moderator.to_string()])]),
            );
            assert_eq!(repo_ref.assigned_moderators(), vec![silent, moderator]);
            assert!(repo_ref.confirmed_moderators().is_empty());

            // acknowledging the role and an existing member confirms
            insert_announcement(
                &mut repo_ref,
                role_event(
                    &moderator_keys,
                    vec![
                        tag(&["M", &owner.to_string()]),
                        tag(&["o", &moderator.to_string()]),
                    ],
                ),
            );
            assert_eq!(repo_ref.confirmed_moderators(), vec![moderator]);

            // an ended self-`o` records leaving, never an acknowledgement
            insert_announcement(
                &mut repo_ref,
                role_event(
                    &moderator_keys,
                    vec![
                        tag(&["M", &owner.to_string()]),
                        tag(&["o", &moderator.to_string(), "0", "100"]),
                    ],
                ),
            );
            assert!(repo_ref.confirmed_moderators().is_empty());
        }

        #[test]
        fn moderator_confirmation_grows_through_acknowledged_moderators() {
            let owner_keys = nostr::prelude::Keys::generate();
            let owner = owner_keys.public_key();
            let first_keys = nostr::prelude::Keys::generate();
            let first = first_keys.public_key();
            let second_keys = nostr::prelude::Keys::generate();
            let second = second_keys.public_key();

            let owner_event = role_event(
                &owner_keys,
                vec![
                    tag(&["M", &owner.to_string()]),
                    tag(&["o", &first.to_string()]),
                    tag(&["o", &second.to_string()]),
                ],
            );
            let mut repo_ref = RepoRef::try_from((owner_event, None)).unwrap();
            insert_announcement(
                &mut repo_ref,
                role_event(
                    &first_keys,
                    vec![
                        tag(&["M", &owner.to_string()]),
                        tag(&["o", &first.to_string()]),
                    ],
                ),
            );
            // the second moderator acknowledges toward the first — an
            // existing member once the fixpoint confirms the first
            insert_announcement(
                &mut repo_ref,
                role_event(
                    &second_keys,
                    vec![
                        tag(&["o", &second.to_string()]),
                        tag(&["o", &first.to_string()]),
                    ],
                ),
            );

            assert_eq!(repo_ref.confirmed_moderators(), vec![first, second]);
        }

        #[test]
        fn announcement_tags_and_coordinates_cover_confirmed_members_only() {
            let owner_keys = nostr::prelude::Keys::generate();
            let owner = owner_keys.public_key();
            let invited = nostr::prelude::Keys::generate().public_key();
            let moderator_keys = nostr::prelude::Keys::generate();
            let moderator = moderator_keys.public_key();
            let unacknowledged = nostr::prelude::Keys::generate().public_key();

            let owner_event = role_event(
                &owner_keys,
                vec![
                    tag(&["M", &owner.to_string()]),
                    tag(&["m", &invited.to_string()]),
                    tag(&["o", &moderator.to_string()]),
                    tag(&["o", &unacknowledged.to_string()]),
                ],
            );
            let mut repo_ref = RepoRef::try_from((owner_event, None)).unwrap();
            insert_announcement(
                &mut repo_ref,
                role_event(
                    &moderator_keys,
                    vec![
                        tag(&["M", &owner.to_string()]),
                        tag(&["o", &moderator.to_string()]),
                    ],
                ),
            );

            assert_eq!(
                repo_ref.members_for_announcement_tags(),
                vec![owner, moderator]
            );

            for pk in [owner, moderator] {
                assert!(
                    repo_ref
                        .coordinates()
                        .iter()
                        .any(|c| c.public_key == pk && c.identifier == "test-repo")
                );
            }
            for pk in [invited, unacknowledged] {
                assert!(
                    repo_ref.coordinates().iter().all(|c| c.public_key != pk),
                    "invited role subjects must not become repository event coordinates"
                );
            }
        }

        #[test]
        fn confirmed_moderators_are_authorized_members_but_not_maintainers() {
            let owner_keys = nostr::prelude::Keys::generate();
            let owner = owner_keys.public_key();
            let moderator_keys = nostr::prelude::Keys::generate();
            let moderator = moderator_keys.public_key();
            let outsider = nostr::prelude::Keys::generate().public_key();

            let owner_event = role_event(
                &owner_keys,
                vec![
                    tag(&["M", &owner.to_string()]),
                    tag(&["o", &moderator.to_string()]),
                ],
            );
            let mut repo_ref = RepoRef::try_from((owner_event, None)).unwrap();

            // assigned but unacknowledged: an invited moderator has no
            // member authority
            assert!(!repo_ref.is_authorized_member(&moderator));

            insert_announcement(
                &mut repo_ref,
                role_event(
                    &moderator_keys,
                    vec![
                        tag(&["M", &owner.to_string()]),
                        tag(&["o", &moderator.to_string()]),
                    ],
                ),
            );
            assert_eq!(repo_ref.confirmed_members(), vec![owner, moderator]);
            assert!(repo_ref.is_authorized_member(&owner));
            assert!(repo_ref.is_authorized_member(&moderator));
            assert!(!repo_ref.is_authorized_member(&outsider));
            // members are not maintainers: repository state stays barred
            assert!(!repo_ref.is_authorized_maintainer(&moderator));
        }

        #[tokio::test]
        async fn round_trip_emits_m_tags_for_active_maintainers_and_degrades() {
            let author = TEST_KEY_1_KEYS.public_key();
            let active = nostr::prelude::Keys::generate().public_key();
            let ended = nostr::prelude::Keys::generate().public_key();
            let moderator = nostr::prelude::Keys::generate().public_key();

            let source_tags = vec![
                tag(&["M", &author.to_string()]),
                tag(&["m", &active.to_string(), "100"]),
                tag(&["m", &ended.to_string(), "0", "100"]),
                tag(&["o", &moderator.to_string()]),
            ];
            let event = role_event(&TEST_KEY_1_KEYS, source_tags);
            let parsed = RepoRef::try_from((event, None)).unwrap();
            assert_eq!(parsed.maintainers, vec![author, active]);
            let re_emitted = parsed.to_event(&TEST_KEY_1_SIGNER).await.unwrap();

            // one role tag per active maintainer with its history carried
            // over (the author's lead entry is re-asserted as `M`), the
            // removed maintainer's ended record preserved, and the `o` tag
            // kept
            let emitted_role_tags: Vec<Vec<String>> = re_emitted
                .tags
                .iter()
                .map(|t| t.as_slice().to_vec())
                .filter(|s| {
                    s.first()
                        .is_some_and(|name| name == "M" || name == "m" || name == "o")
                })
                .collect();
            assert_eq!(
                emitted_role_tags,
                vec![
                    tag(&["M", &author.to_string()]),
                    tag(&["m", &active.to_string(), "100"]),
                    tag(&["m", &ended.to_string(), "0", "100"]),
                    tag(&["o", &moderator.to_string()]),
                ],
            );

            // the deprecated tag degrades to exactly the same current
            // members as the active `m` entries and never includes
            // moderators or ended records
            let maintainers_tag = re_emitted
                .tags
                .iter()
                .find(|t| t.as_slice()[0].eq("maintainers"))
                .unwrap();
            assert_eq!(
                maintainers_tag.as_slice()[1..].to_vec(),
                vec![author.to_string(), active.to_string()],
            );
        }

        /// The history rules of [`RepoRef::generate_role_tags`], pinned with
        /// a deterministic `now`.
        mod generation {
            use super::*;

            const NOW: u64 = 1_700_000_000;

            fn generate(
                role_tags: Vec<Vec<String>>,
                maintainers: Vec<PublicKey>,
                author: &PublicKey,
            ) -> Vec<Vec<String>> {
                generate_with_lead(role_tags, maintainers, None, author)
            }

            fn generate_with_lead(
                role_tags: Vec<Vec<String>>,
                maintainers: Vec<PublicKey>,
                lead: Option<PublicKey>,
                author: &PublicKey,
            ) -> Vec<Vec<String>> {
                let mut repo_ref = create_repo_ref_for_maintainer_order(maintainers, vec![]);
                repo_ref.lead = lead;
                repo_ref.role_tags = role_tags
                    .into_iter()
                    .map(|t| Tag::parse(t).unwrap())
                    .collect();
                repo_ref
                    .generate_role_tags(author, NOW)
                    .iter()
                    .map(|t| t.as_slice().to_vec())
                    .collect()
            }

            fn now() -> String {
                NOW.to_string()
            }

            #[test]
            fn first_use_of_role_tags_emits_untimed_entries() {
                let author = nostr::prelude::Keys::generate().public_key();
                let other = nostr::prelude::Keys::generate().public_key();
                assert_eq!(
                    generate(vec![], vec![author, other], &author),
                    vec![
                        tag(&["m", &author.to_string()]),
                        tag(&["m", &other.to_string()]),
                    ],
                );
            }

            #[test]
            fn newly_added_maintainer_starts_now_once_role_tags_are_in_use() {
                let author = nostr::prelude::Keys::generate().public_key();
                let added = nostr::prelude::Keys::generate().public_key();
                assert_eq!(
                    generate(
                        vec![tag(&["m", &author.to_string()])],
                        vec![author, added],
                        &author,
                    ),
                    vec![
                        tag(&["m", &author.to_string()]),
                        tag(&["m", &added.to_string(), &now()]),
                    ],
                );
            }

            #[test]
            fn author_without_prior_entry_was_implicit_and_stays_untimed() {
                let author = nostr::prelude::Keys::generate().public_key();
                let listed = nostr::prelude::Keys::generate().public_key();
                assert_eq!(
                    generate(
                        vec![tag(&["m", &listed.to_string()])],
                        vec![author, listed],
                        &author,
                    ),
                    vec![
                        tag(&["m", &author.to_string()]),
                        tag(&["m", &listed.to_string()]),
                    ],
                );
            }

            #[test]
            fn stopped_maintainer_is_started_again_now() {
                let author = nostr::prelude::Keys::generate().public_key();
                let returning = nostr::prelude::Keys::generate().public_key();
                assert_eq!(
                    generate(
                        vec![
                            tag(&["m", &author.to_string()]),
                            tag(&["m", &returning.to_string(), "0", "100"]),
                        ],
                        vec![author, returning],
                        &author,
                    ),
                    vec![
                        tag(&["m", &author.to_string()]),
                        tag(&["m", &returning.to_string(), "0", "100", &now()]),
                    ],
                );
            }

            #[test]
            fn removed_maintainer_is_ended_now_with_zero_start_fallback() {
                let author = nostr::prelude::Keys::generate().public_key();
                let untimed = nostr::prelude::Keys::generate().public_key();
                let timed = nostr::prelude::Keys::generate().public_key();
                assert_eq!(
                    generate(
                        vec![
                            tag(&["m", &author.to_string()]),
                            tag(&["m", &untimed.to_string()]),
                            tag(&["m", &timed.to_string(), "50"]),
                        ],
                        vec![author],
                        &author,
                    ),
                    vec![
                        tag(&["m", &author.to_string()]),
                        tag(&["m", &untimed.to_string(), "0", &now()]),
                        tag(&["m", &timed.to_string(), "50", &now()]),
                    ],
                );
            }

            #[test]
            fn already_ended_records_are_preserved() {
                let author = nostr::prelude::Keys::generate().public_key();
                let former = nostr::prelude::Keys::generate().public_key();
                assert_eq!(
                    generate(
                        vec![
                            tag(&["m", &author.to_string()]),
                            tag(&["m", &former.to_string(), "0", "100"]),
                        ],
                        vec![author],
                        &author,
                    ),
                    vec![
                        tag(&["m", &author.to_string()]),
                        tag(&["m", &former.to_string(), "0", "100"]),
                    ],
                );
            }

            #[test]
            fn deferred_records_are_preserved_while_inactive() {
                let author = nostr::prelude::Keys::generate().public_key();
                let historical = nostr::prelude::Keys::generate().public_key();
                assert_eq!(
                    generate(
                        vec![
                            tag(&["m", &author.to_string()]),
                            tag(&["m", &historical.to_string(), "100", "defer"]),
                        ],
                        vec![author],
                        &author,
                    ),
                    vec![
                        tag(&["m", &author.to_string()]),
                        tag(&["m", &historical.to_string(), "100", "defer"]),
                    ],
                );
            }

            #[test]
            fn unrelated_edit_preserves_superseded_self_defer_verbatim() {
                let author = nostr::prelude::Keys::generate().public_key();
                let invalid = tag(&["m", &author.to_string(), "100", "defer"]);
                let generated = generate_with_lead(
                    vec![invalid.clone(), tag(&["M", &author.to_string(), "200"])],
                    vec![author],
                    Some(author),
                    &author,
                );

                assert!(generated.contains(&invalid));
                assert!(generated.contains(&tag(&["M", &author.to_string(), "200"])));
                assert!(!generated.contains(&tag(&[
                    "m",
                    &author.to_string(),
                    "100",
                    &now(),
                    &now(),
                ])));
            }

            #[test]
            fn unrelated_edit_preserves_malformed_role_records_verbatim() {
                let author = nostr::prelude::Keys::generate().public_key();
                let subject = nostr::prelude::Keys::generate().public_key();
                let garbage_boundary = tag(&["m", &subject.to_string(), "abc"]);
                let defer_not_final = tag(&["m", &subject.to_string(), "100", "defer", "200"]);
                let invalid_subject = tag(&["m", "not-a-pubkey", "100"]);
                assert_eq!(
                    generate(
                        vec![
                            tag(&["m", &author.to_string()]),
                            garbage_boundary.clone(),
                            defer_not_final.clone(),
                            invalid_subject.clone(),
                        ],
                        vec![author],
                        &author,
                    ),
                    vec![
                        tag(&["m", &author.to_string()]),
                        garbage_boundary,
                        defer_not_final,
                        invalid_subject,
                    ],
                );
            }

            #[test]
            fn active_projection_excludes_malformed_role_records() {
                let author = nostr::prelude::Keys::generate().public_key();
                let subject = nostr::prelude::Keys::generate().public_key();
                let tags = vec![
                    Tag::parse(["m", &author.to_string()]).unwrap(),
                    Tag::parse(["m", &subject.to_string(), "abc"]).unwrap(),
                    Tag::parse(["m", &subject.to_string(), "100", "defer", "200"]).unwrap(),
                    Tag::parse(["m", "not-a-pubkey", "100"]).unwrap(),
                ];
                assert_eq!(active_maintainer_projection(&tags), vec![author]);
            }

            #[test]
            fn restarting_a_deferred_record_closes_and_reopens_it_now() {
                let author = nostr::prelude::Keys::generate().public_key();
                let returning = nostr::prelude::Keys::generate().public_key();
                assert_eq!(
                    generate(
                        vec![
                            tag(&["m", &author.to_string()]),
                            tag(&["m", &returning.to_string(), "100", "defer"]),
                        ],
                        vec![author, returning],
                        &author,
                    ),
                    vec![
                        tag(&["m", &author.to_string()]),
                        tag(&["m", &returning.to_string(), "100", &now(), &now()]),
                    ],
                );
            }

            #[test]
            fn moderator_tags_are_preserved_verbatim() {
                let author = nostr::prelude::Keys::generate().public_key();
                let moderator = nostr::prelude::Keys::generate().public_key();
                let former = nostr::prelude::Keys::generate().public_key();
                assert_eq!(
                    generate(
                        vec![
                            tag(&["m", &author.to_string()]),
                            tag(&["o", &moderator.to_string()]),
                            tag(&["o", &former.to_string(), "0", "100"]),
                        ],
                        vec![author],
                        &author,
                    ),
                    vec![
                        tag(&["m", &author.to_string()]),
                        tag(&["o", &moderator.to_string()]),
                        tag(&["o", &former.to_string(), "0", "100"]),
                    ],
                );
            }

            #[test]
            fn the_lead_gets_the_uppercase_m_tag() {
                let author = nostr::prelude::Keys::generate().public_key();
                let other = nostr::prelude::Keys::generate().public_key();
                assert_eq!(
                    generate_with_lead(vec![], vec![author, other], Some(author), &author),
                    vec![
                        tag(&["M", &author.to_string()]),
                        tag(&["m", &other.to_string()]),
                    ],
                );
            }

            #[test]
            fn newly_designated_lead_starts_now_once_role_tags_are_in_use() {
                let author = nostr::prelude::Keys::generate().public_key();
                let lead = nostr::prelude::Keys::generate().public_key();
                assert_eq!(
                    generate_with_lead(
                        vec![tag(&["m", &author.to_string()])],
                        vec![author, lead],
                        Some(lead),
                        &author,
                    ),
                    vec![
                        tag(&["m", &author.to_string()]),
                        tag(&["M", &lead.to_string(), &now()]),
                    ],
                );
            }

            #[test]
            fn promotion_and_demotion_record_per_letter_boundaries() {
                // the lead moves from the author to the other maintainer:
                // each old letter's active entry is closed and the new
                // letter's entry opens now, so a pubkey's record of each
                // role survives the transition (a pubkey MAY appear in one
                // `M` and one `m` tag)
                let author = nostr::prelude::Keys::generate().public_key();
                let promoted = nostr::prelude::Keys::generate().public_key();
                assert_eq!(
                    generate_with_lead(
                        vec![
                            tag(&["M", &author.to_string()]),
                            tag(&["m", &promoted.to_string(), "100"]),
                        ],
                        vec![author, promoted],
                        Some(promoted),
                        &author,
                    ),
                    vec![
                        tag(&["m", &author.to_string(), &now()]),
                        tag(&["M", &author.to_string(), "0", &now()]),
                        tag(&["M", &promoted.to_string(), &now()]),
                        tag(&["m", &promoted.to_string(), "100", &now()]),
                    ],
                );
            }

            #[test]
            fn restart_of_a_returning_lead_continues_the_m_uppercase_record() {
                let author = nostr::prelude::Keys::generate().public_key();
                let returning = nostr::prelude::Keys::generate().public_key();
                assert_eq!(
                    generate_with_lead(
                        vec![
                            tag(&["m", &author.to_string()]),
                            tag(&["M", &returning.to_string(), "0", "100"]),
                            tag(&["m", &returning.to_string(), "100", "200"]),
                        ],
                        vec![author, returning],
                        Some(returning),
                        &author,
                    ),
                    vec![
                        tag(&["m", &author.to_string()]),
                        tag(&["M", &returning.to_string(), "0", "100", &now()]),
                        tag(&["m", &returning.to_string(), "100", "200"]),
                    ],
                );
            }

            #[test]
            fn demotion_closes_the_lead_record_and_opens_a_co_maintainer_one() {
                // no lead asserted any more: the author's active `M` entry
                // is closed with its recorded start preserved and their `m`
                // record opens now
                let author = nostr::prelude::Keys::generate().public_key();
                assert_eq!(
                    generate(
                        vec![tag(&["M", &author.to_string(), "100"])],
                        vec![author],
                        &author,
                    ),
                    vec![
                        tag(&["m", &author.to_string(), &now()]),
                        tag(&["M", &author.to_string(), "100", &now()]),
                    ],
                );
            }

            #[test]
            fn restart_continues_the_co_maintainer_record_over_a_former_lead() {
                let author = nostr::prelude::Keys::generate().public_key();
                let returning = nostr::prelude::Keys::generate().public_key();
                assert_eq!(
                    generate(
                        vec![
                            tag(&["m", &author.to_string()]),
                            tag(&["M", &returning.to_string(), "0", "100"]),
                            tag(&["m", &returning.to_string(), "100", "200"]),
                        ],
                        vec![author, returning],
                        &author,
                    ),
                    vec![
                        tag(&["m", &author.to_string()]),
                        tag(&["m", &returning.to_string(), "100", "200", &now()]),
                        tag(&["M", &returning.to_string(), "0", "100"]),
                    ],
                );
            }

            #[test]
            fn removed_maintainers_are_closed_under_their_own_letter() {
                // a removed lead's record closes as `M`, not `m`, and a
                // removed pubkey with records under both letters keeps both
                let author = nostr::prelude::Keys::generate().public_key();
                let former_lead = nostr::prelude::Keys::generate().public_key();
                let former_both = nostr::prelude::Keys::generate().public_key();
                assert_eq!(
                    generate(
                        vec![
                            tag(&["m", &author.to_string()]),
                            tag(&["M", &former_lead.to_string()]),
                            tag(&["M", &former_both.to_string(), "0", "100"]),
                            tag(&["m", &former_both.to_string(), "100"]),
                        ],
                        vec![author],
                        &author,
                    ),
                    vec![
                        tag(&["m", &author.to_string()]),
                        tag(&["M", &former_lead.to_string(), "0", &now()]),
                        tag(&["M", &former_both.to_string(), "0", "100"]),
                        tag(&["m", &former_both.to_string(), "100", &now()]),
                    ],
                );
            }
        }

        /// [`RepoRef::role_history_for_republish`]: verbatim pass-through
        /// once maintainer role tags exist, and materialization of untimed
        /// entries from a deprecated-listing announcement so a member
        /// dropped on republish closes with an end boundary instead of
        /// silently vanishing.
        mod republish_history {
            use super::*;

            const NOW: u64 = 1_700_000_000;

            fn history_of(repo_ref: &RepoRef) -> Vec<Vec<String>> {
                repo_ref
                    .role_history_for_republish()
                    .iter()
                    .map(|t| t.as_slice().to_vec())
                    .collect()
            }

            fn history_of_with_lead(repo_ref: &RepoRef, lead: PublicKey) -> Vec<Vec<String>> {
                repo_ref
                    .role_history_for_republish_with_lead(Some(lead))
                    .iter()
                    .map(|t| t.as_slice().to_vec())
                    .collect()
            }

            #[test]
            fn existing_maintainer_role_tags_pass_through_verbatim() {
                let keys = nostr::prelude::Keys::generate();
                let author = keys.public_key();
                let former = nostr::prelude::Keys::generate().public_key();
                let moderator = nostr::prelude::Keys::generate().public_key();
                let source = vec![
                    tag(&["m", &author.to_string(), "100"]),
                    tag(&["m", &former.to_string(), "0", "100"]),
                    tag(&["o", &moderator.to_string()]),
                ];
                let parsed = RepoRef::try_from((role_event(&keys, source.clone()), None)).unwrap();
                assert_eq!(history_of(&parsed), source);
            }

            #[test]
            fn deprecated_listing_materializes_untimed_entries() {
                let keys = nostr::prelude::Keys::generate();
                let author = keys.public_key();
                let other = nostr::prelude::Keys::generate().public_key();
                let event = role_event(
                    &keys,
                    vec![tag(&[
                        "maintainers",
                        &author.to_string(),
                        &other.to_string(),
                    ])],
                );
                let parsed = RepoRef::try_from((event, None)).unwrap();
                assert_eq!(
                    history_of(&parsed),
                    vec![
                        tag(&["m", &author.to_string()]),
                        tag(&["m", &other.to_string()]),
                    ],
                );
            }

            #[test]
            fn moderator_only_role_tags_still_materialize_the_implicit_author() {
                let keys = nostr::prelude::Keys::generate();
                let author = keys.public_key();
                let moderator = nostr::prelude::Keys::generate().public_key();
                let event = role_event(&keys, vec![tag(&["o", &moderator.to_string()])]);
                let parsed = RepoRef::try_from((event, None)).unwrap();
                // an `o`-only announcement never asserted the author as a
                // maintainer via role tags, but they are one implicitly
                assert_eq!(
                    history_of(&parsed),
                    vec![
                        tag(&["o", &moderator.to_string()]),
                        tag(&["m", &author.to_string()]),
                    ],
                );
            }

            #[test]
            fn implicit_sole_maintainer_materializes_as_the_requested_lead() {
                let keys = nostr::prelude::Keys::generate();
                let author = keys.public_key();
                let parsed = RepoRef::try_from((role_event(&keys, vec![]), None)).unwrap();

                assert_eq!(
                    history_of_with_lead(&parsed, author),
                    vec![tag(&["M", &author.to_string()])],
                );
            }

            #[test]
            fn dropping_a_deprecated_maintainer_closes_their_materialized_entry() {
                // the init republish pipeline: source history from the prior
                // deprecated-listing announcement, drop a member from the
                // typed field, and the generated role tags record the
                // removal instead of unlisting them
                let keys = nostr::prelude::Keys::generate();
                let author = keys.public_key();
                let dropped = nostr::prelude::Keys::generate().public_key();
                let event = role_event(
                    &keys,
                    vec![tag(&[
                        "maintainers",
                        &author.to_string(),
                        &dropped.to_string(),
                    ])],
                );
                let mut parsed = RepoRef::try_from((event, None)).unwrap();
                parsed.role_tags = parsed.role_history_for_republish();
                parsed.maintainers = vec![author];
                assert_eq!(
                    parsed
                        .generate_role_tags(&author, NOW)
                        .iter()
                        .map(|t| t.as_slice().to_vec())
                        .collect::<Vec<_>>(),
                    vec![
                        tag(&["m", &author.to_string()]),
                        tag(&["m", &dropped.to_string(), "0", &NOW.to_string()]),
                    ],
                );
            }
        }

        mod acceptance_history {
            use super::*;

            const NOW: u64 = 1_700_000_000;

            #[test]
            fn confirms_self_and_lead_while_deferring_other_current_roles() {
                let lead_keys = nostr::prelude::Keys::generate();
                let lead = lead_keys.public_key();
                let accepter = nostr::prelude::Keys::generate().public_key();
                let other = nostr::prelude::Keys::generate().public_key();
                let former = nostr::prelude::Keys::generate().public_key();
                let moderator = nostr::prelude::Keys::generate().public_key();
                let event = role_event(
                    &lead_keys,
                    vec![
                        tag(&["M", &lead.to_string(), "100"]),
                        tag(&["m", &accepter.to_string(), "110"]),
                        tag(&["m", &other.to_string(), "120"]),
                        tag(&["m", &former.to_string(), "0", "90"]),
                        tag(&["o", &accepter.to_string(), "115"]),
                        tag(&["o", &moderator.to_string()]),
                    ],
                );
                let parsed = RepoRef::try_from((event, None)).unwrap();

                let history = parsed
                    .role_history_for_acceptance(&accepter, &[accepter, lead], Some(lead), NOW)
                    .iter()
                    .map(|role| role.as_slice().to_vec())
                    .collect::<Vec<_>>();

                assert_eq!(
                    history,
                    vec![
                        tag(&["m", &other.to_string(), "120", "defer"]),
                        tag(&["m", &former.to_string(), "0", "90"]),
                        tag(&["o", &moderator.to_string(), "0", "defer"]),
                        tag(&["m", &accepter.to_string(), &NOW.to_string()]),
                        tag(&["M", &lead.to_string(), &NOW.to_string()]),
                    ],
                );
            }

            #[test]
            fn explicit_acceptance_repairs_self_defer_at_the_new_role_boundary() {
                let author_keys = nostr::prelude::Keys::generate();
                let author = author_keys.public_key();
                let lead = nostr::prelude::Keys::generate().public_key();
                let parsed = RepoRef::try_from((
                    role_event(
                        &author_keys,
                        vec![
                            tag(&["M", &lead.to_string(), "100"]),
                            tag(&["m", &author.to_string(), "100", "defer"]),
                        ],
                    ),
                    None,
                ))
                .unwrap();

                let history = parsed
                    .role_history_for_self_defer_acceptance(
                        &author,
                        &[author, lead],
                        Some(lead),
                        NOW,
                    )
                    .unwrap()
                    .iter()
                    .map(|role| role.as_slice().to_vec())
                    .collect::<Vec<_>>();

                assert!(history.contains(&tag(&[
                    "m",
                    &author.to_string(),
                    "100",
                    &NOW.to_string(),
                    &NOW.to_string(),
                ])));
                assert!(history.contains(&tag(&["M", &lead.to_string(), "100"])));
            }

            #[test]
            fn explicit_acceptance_repair_defers_third_party_roles_like_normal_acceptance() {
                let author_keys = nostr::prelude::Keys::generate();
                let author = author_keys.public_key();
                let lead = nostr::prelude::Keys::generate().public_key();
                let other = nostr::prelude::Keys::generate().public_key();
                let moderator = nostr::prelude::Keys::generate().public_key();
                let parsed = RepoRef::try_from((
                    role_event(
                        &author_keys,
                        vec![
                            tag(&["M", &lead.to_string(), "100"]),
                            tag(&["m", &author.to_string(), "100", "defer"]),
                            tag(&["m", &other.to_string(), "120"]),
                            tag(&["o", &moderator.to_string(), "115"]),
                        ],
                    ),
                    None,
                ))
                .unwrap();

                let history = parsed
                    .role_history_for_self_defer_acceptance(
                        &author,
                        &[author, lead],
                        Some(lead),
                        NOW,
                    )
                    .unwrap()
                    .iter()
                    .map(|role| role.as_slice().to_vec())
                    .collect::<Vec<_>>();

                assert!(
                    history.contains(&tag(&["m", &other.to_string(), "120", "defer"])),
                    "an active third-party `m` must be re-emitted as deferred \
                     history, not closed with a fabricated numeric departure: \
                     {history:?}",
                );
                assert!(
                    history.contains(&tag(&["o", &moderator.to_string(), "115", "defer"])),
                    "an active third-party `o` must be deferred, not \
                     re-asserted still active: {history:?}",
                );
                assert_eq!(
                    history
                        .iter()
                        .filter(|entry| entry.get(1) == Some(&other.to_string())
                            || entry.get(1) == Some(&moderator.to_string()))
                        .count(),
                    2,
                    "no other record may keep asserting the third parties: {history:?}",
                );
                assert!(history.contains(&tag(&[
                    "m",
                    &author.to_string(),
                    "100",
                    &NOW.to_string(),
                    &NOW.to_string(),
                ])));
                assert!(history.contains(&tag(&["M", &lead.to_string(), "100"])));
            }

            #[test]
            fn explicit_acceptance_uses_one_signed_cross_role_successor_boundary() {
                let author_keys = nostr::prelude::Keys::generate();
                let author = author_keys.public_key();
                let lead = nostr::prelude::Keys::generate().public_key();
                let parsed = RepoRef::try_from((
                    role_event(
                        &author_keys,
                        vec![
                            tag(&["M", &lead.to_string(), "100"]),
                            tag(&["m", &author.to_string(), "100", "defer"]),
                            tag(&["o", &author.to_string(), "200"]),
                        ],
                    ),
                    None,
                ))
                .unwrap();

                let history = parsed
                    .role_history_for_self_defer_acceptance(
                        &author,
                        &[author, lead],
                        Some(lead),
                        NOW,
                    )
                    .unwrap()
                    .iter()
                    .map(|role| role.as_slice().to_vec())
                    .collect::<Vec<_>>();

                assert!(history.contains(&tag(&[
                    "m",
                    &author.to_string(),
                    "100",
                    "200",
                    &NOW.to_string(),
                ])));
                assert!(history.contains(&tag(&["o", &author.to_string(), "200"])));
            }

            #[test]
            fn acceptance_refuses_future_or_multiple_invalid_maintainer_intervals() {
                let author_keys = nostr::prelude::Keys::generate();
                let author = author_keys.public_key();
                let lead = nostr::prelude::Keys::generate().public_key();
                let future = RepoRef::try_from((
                    role_event(
                        &author_keys,
                        vec![tag(&[
                            "m",
                            &author.to_string(),
                            &(NOW + 1).to_string(),
                            "defer",
                        ])],
                    ),
                    None,
                ))
                .unwrap();
                assert!(
                    future
                        .role_history_for_self_defer_acceptance(
                            &author,
                            &[author, lead],
                            Some(lead),
                            NOW,
                        )
                        .unwrap_err()
                        .to_string()
                        .contains("later than its repair boundary")
                );

                let multiple = RepoRef::try_from((
                    role_event(
                        &author_keys,
                        vec![
                            tag(&["M", &author.to_string(), "100", "defer"]),
                            tag(&["m", &author.to_string(), "200", "defer"]),
                        ],
                    ),
                    None,
                ))
                .unwrap();
                assert!(
                    multiple
                        .role_history_for_self_defer_acceptance(
                            &author,
                            &[author, lead],
                            Some(lead),
                            NOW,
                        )
                        .unwrap_err()
                        .to_string()
                        .contains("multiple invalid self-defer records")
                );

                let ambiguous_successors = RepoRef::try_from((
                    role_event(
                        &author_keys,
                        vec![
                            tag(&["m", &author.to_string(), "100", "defer"]),
                            tag(&["o", &author.to_string(), "200"]),
                            tag(&["M", &author.to_string(), "300"]),
                        ],
                    ),
                    None,
                ))
                .unwrap();
                assert!(
                    ambiguous_successors
                        .role_history_for_self_defer_acceptance(
                            &author,
                            &[author, lead],
                            Some(author),
                            NOW,
                        )
                        .unwrap_err()
                        .to_string()
                        .contains("multiple signed self-role successors")
                );

                let future_successor = RepoRef::try_from((
                    role_event(
                        &author_keys,
                        vec![
                            tag(&["m", &author.to_string(), "100", "defer"]),
                            tag(&["o", &author.to_string(), &(NOW + 1).to_string()]),
                        ],
                    ),
                    None,
                ))
                .unwrap();
                assert!(
                    future_successor
                        .role_history_for_self_defer_acceptance(
                            &author,
                            &[author, lead],
                            Some(lead),
                            NOW,
                        )
                        .unwrap_err()
                        .to_string()
                        .contains("later than the acceptance boundary")
                );

                for remaining_start in [NOW, NOW + 1] {
                    let remaining_invalid_moderator = RepoRef::try_from((
                        role_event(
                            &author_keys,
                            vec![
                                tag(&["m", &author.to_string(), "100", "defer"]),
                                tag(&[
                                    "o",
                                    &author.to_string(),
                                    &remaining_start.to_string(),
                                    "defer",
                                ]),
                            ],
                        ),
                        None,
                    ))
                    .unwrap();
                    assert!(
                        !remaining_invalid_moderator
                            .self_defer_acceptance_is_eligible(&author, NOW)
                    );
                    assert!(
                        remaining_invalid_moderator
                            .role_history_for_self_defer_acceptance(
                                &author,
                                &[author, lead],
                                Some(lead),
                                NOW,
                            )
                            .unwrap_err()
                            .to_string()
                            .contains("leave another invalid self-defer")
                    );
                }

                let earlier_invalid_moderator = RepoRef::try_from((
                    role_event(
                        &author_keys,
                        vec![
                            tag(&["m", &author.to_string(), "100", "defer"]),
                            tag(&["o", &author.to_string(), "900", "defer"]),
                        ],
                    ),
                    None,
                ))
                .unwrap();
                assert!(earlier_invalid_moderator.self_defer_acceptance_is_eligible(&author, NOW));
                let accepted_roles = earlier_invalid_moderator
                    .role_history_for_self_defer_acceptance(
                        &author,
                        &[author, lead],
                        Some(lead),
                        NOW,
                    )
                    .unwrap();
                let accepted = RepoRef::try_from((
                    role_event(
                        &author_keys,
                        accepted_roles
                            .iter()
                            .map(|tag| tag.as_slice().to_vec())
                            .collect(),
                    ),
                    None,
                ))
                .unwrap();
                assert!(!accepted.invalid_self_defer_blocks(&author));

                let prior_self_history = RepoRef::try_from((
                    role_event(
                        &author_keys,
                        vec![
                            tag(&["m", &author.to_string(), "100", "defer"]),
                            tag(&["o", &author.to_string(), "20", "30"]),
                        ],
                    ),
                    None,
                ))
                .unwrap();
                assert!(
                    prior_self_history
                        .role_history_for_self_defer_acceptance(
                            &author,
                            &[author, lead],
                            Some(lead),
                            NOW,
                        )
                        .unwrap_err()
                        .to_string()
                        .contains("existing self-role history")
                );

                let embedded_history = RepoRef::try_from((
                    role_event(
                        &author_keys,
                        vec![tag(&["m", &author.to_string(), "1", "5", "100", "defer"])],
                    ),
                    None,
                ))
                .unwrap();
                assert!(
                    embedded_history
                        .role_history_for_self_defer_acceptance(
                            &author,
                            &[author, lead],
                            Some(lead),
                            NOW,
                        )
                        .unwrap_err()
                        .to_string()
                        .contains("simple self-role start followed by defer")
                );
            }

            #[test]
            fn explicit_self_defer_repair_requires_signed_successor_boundary() {
                let author_keys = nostr::prelude::Keys::generate();
                let author = author_keys.public_key();
                let mut parsed = RepoRef::try_from((
                    role_event(
                        &author_keys,
                        vec![
                            tag(&["m", &author.to_string(), "100", "defer"]),
                            tag(&["M", &author.to_string(), "200"]),
                        ],
                    ),
                    None,
                ))
                .unwrap();

                assert!(
                    parsed
                        .repair_self_defer(&author, "m", None, NOW)
                        .unwrap_err()
                        .to_string()
                        .contains("end it at 200")
                );
                assert!(
                    parsed
                        .repair_self_defer(&author, "m", Some(150), NOW)
                        .unwrap_err()
                        .to_string()
                        .contains("supplies 200")
                );
                parsed
                    .repair_self_defer(&author, "m", Some(200), NOW)
                    .unwrap();
                assert!(
                    parsed
                        .role_tags
                        .contains(&Tag::parse(["m", &author.to_string(), "100", "200",]).unwrap())
                );
                assert!(
                    parsed
                        .role_tags
                        .contains(&Tag::parse(["M", &author.to_string(), "200",]).unwrap())
                );
            }

            #[test]
            fn explicit_self_defer_repair_merges_same_role_successor() {
                for role in ["M", "m", "o"] {
                    let author_keys = nostr::prelude::Keys::generate();
                    let author = author_keys.public_key();
                    let mut parsed = RepoRef::try_from((
                        role_event(
                            &author_keys,
                            vec![
                                tag(&[role, &author.to_string(), "100", "defer"]),
                                tag(&[role, &author.to_string(), "200"]),
                            ],
                        ),
                        None,
                    ))
                    .unwrap();

                    parsed
                        .repair_self_defer(&author, role, Some(200), NOW)
                        .unwrap();
                    assert_eq!(
                        parsed
                            .role_tags
                            .iter()
                            .filter(|tag| {
                                let tag = tag.as_slice();
                                tag.first().map(String::as_str) == Some(role)
                                    && tag.get(1) == Some(&author.to_string())
                            })
                            .cloned()
                            .collect::<Vec<_>>(),
                        vec![
                            Tag::parse(tag(&[role, &author.to_string(), "100", "200", "200",]))
                                .unwrap()
                        ],
                        "same-role {role} history must become one multi-interval record",
                    );
                }
            }

            #[test]
            fn explicit_self_defer_repair_refuses_unmergeable_same_role_history() {
                let author_keys = nostr::prelude::Keys::generate();
                let author = author_keys.public_key();
                let mut parsed = RepoRef::try_from((
                    role_event(
                        &author_keys,
                        vec![
                            tag(&["m", &author.to_string(), "100", "defer"]),
                            tag(&["m", &author.to_string(), "150", "175"]),
                        ],
                    ),
                    None,
                ))
                .unwrap();

                assert!(
                    parsed
                        .repair_self_defer(&author, "m", Some(200), NOW)
                        .unwrap_err()
                        .to_string()
                        .contains("cannot merge")
                );
            }

            #[test]
            fn explicit_self_defer_repair_can_continue_ambiguous_role() {
                let author_keys = nostr::prelude::Keys::generate();
                let author = author_keys.public_key();
                let mut parsed = RepoRef::try_from((
                    role_event(
                        &author_keys,
                        vec![tag(&["M", &author.to_string(), "100", "defer"])],
                    ),
                    None,
                ))
                .unwrap();

                parsed.repair_self_defer(&author, "M", None, NOW).unwrap();
                assert!(
                    parsed
                        .role_tags
                        .contains(&Tag::parse(["M", &author.to_string(), "100",]).unwrap())
                );
                assert!(parsed.maintainers.contains(&author));
                assert_eq!(parsed.lead, Some(author));
            }

            #[test]
            fn acceptance_does_not_copy_the_leads_invalid_self_defer() {
                let lead_keys = nostr::prelude::Keys::generate();
                let lead = lead_keys.public_key();
                let accepter = nostr::prelude::Keys::generate().public_key();
                let invalid = tag(&["m", &lead.to_string(), "100", "defer"]);
                let parsed = RepoRef::try_from((
                    role_event(
                        &lead_keys,
                        vec![
                            invalid.clone(),
                            tag(&["M", &lead.to_string(), "200"]),
                            tag(&["m", &accepter.to_string(), "210"]),
                        ],
                    ),
                    None,
                ))
                .unwrap();

                let history = parsed
                    .role_history_for_acceptance(&accepter, &[accepter, lead], Some(lead), NOW)
                    .iter()
                    .map(|role| role.as_slice().to_vec())
                    .collect::<Vec<_>>();

                assert!(!history.contains(&invalid));
                assert!(history.contains(&tag(&["m", &accepter.to_string(), &NOW.to_string(),])));
                assert!(history.contains(&tag(&["M", &lead.to_string(), &NOW.to_string(),])));
            }

            #[test]
            fn acceptance_does_not_copy_malformed_source_records() {
                let lead_keys = nostr::prelude::Keys::generate();
                let lead = lead_keys.public_key();
                let accepter = nostr::prelude::Keys::generate().public_key();
                let stray = nostr::prelude::Keys::generate().public_key();
                let moderator = nostr::prelude::Keys::generate().public_key();
                let malformed_m = tag(&["m", &stray.to_string(), "abc"]);
                let malformed_o = tag(&["o", &moderator.to_string(), "100", "defer", "200"]);
                let parsed = RepoRef::try_from((
                    role_event(
                        &lead_keys,
                        vec![
                            tag(&["M", &lead.to_string(), "100"]),
                            tag(&["m", &accepter.to_string(), "110"]),
                            malformed_m.clone(),
                            malformed_o.clone(),
                        ],
                    ),
                    None,
                ))
                .unwrap();

                let history = parsed
                    .role_history_for_acceptance(&accepter, &[accepter, lead], Some(lead), NOW)
                    .iter()
                    .map(|role| role.as_slice().to_vec())
                    .collect::<Vec<_>>();

                assert!(!history.iter().any(|role| role.get(1) == malformed_m.get(1)));
                assert!(!history.iter().any(|role| role.get(1) == malformed_o.get(1)));
                assert!(history.contains(&tag(&["m", &accepter.to_string(), &NOW.to_string()])));
                assert!(history.contains(&tag(&["M", &lead.to_string(), &NOW.to_string()])));
            }

            #[test]
            fn prepared_lead_does_not_copy_the_leads_malformed_records() {
                let alice_keys = nostr::prelude::Keys::generate();
                let alice = alice_keys.public_key();
                let bob_keys = nostr::prelude::Keys::generate();
                let bob = bob_keys.public_key();
                let moderator = nostr::prelude::Keys::generate().public_key();
                let lead = RepoRef::try_from((
                    role_event(
                        &alice_keys,
                        vec![
                            tag(&["M", &alice.to_string(), "100"]),
                            tag(&["m", &bob.to_string(), "110"]),
                            tag(&["o", &moderator.to_string(), "abc"]),
                        ],
                    ),
                    None,
                ))
                .unwrap();
                let candidate = RepoRef::try_from((
                    role_event(
                        &bob_keys,
                        vec![
                            tag(&["M", &alice.to_string(), "110"]),
                            tag(&["m", &bob.to_string(), "110"]),
                            tag(&["o", &moderator.to_string(), "120", "defer"]),
                        ],
                    ),
                    None,
                ))
                .unwrap();

                let history = candidate
                    .role_history_for_prepared_lead(&lead)
                    .iter()
                    .map(|role| role.as_slice().to_vec())
                    .collect::<Vec<_>>();
                assert!(!history.contains(&tag(&["o", &moderator.to_string(), "abc"])));
                // the malformed lead copy no longer suppresses the
                // candidate's own valid deferred record
                assert!(history.contains(&tag(&["o", &moderator.to_string(), "120", "defer"])));
            }

            #[test]
            fn follow_lead_does_not_copy_malformed_lead_records() {
                let alice = nostr::prelude::Keys::generate().public_key();
                let bob_keys = nostr::prelude::Keys::generate();
                let bob = bob_keys.public_key();
                let carol_keys = nostr::prelude::Keys::generate();
                let carol = carol_keys.public_key();
                let stray = nostr::prelude::Keys::generate().public_key();
                let moderator = nostr::prelude::Keys::generate().public_key();
                let carol_event = role_event(
                    &carol_keys,
                    vec![
                        tag(&["M", &alice.to_string(), "200"]),
                        tag(&["m", &carol.to_string(), "200"]),
                    ],
                );
                let mut carol_ref = RepoRef::try_from((carol_event, None)).unwrap();
                let canonical_event = role_event(
                    &bob_keys,
                    vec![
                        tag(&["M", &bob.to_string(), "300"]),
                        tag(&["m", &alice.to_string(), "300"]),
                        tag(&["m", &carol.to_string(), "200"]),
                        tag(&["m", &stray.to_string(), "abc"]),
                        tag(&["o", &moderator.to_string(), "100", "defer", "200"]),
                    ],
                );
                let canonical = RepoRef::try_from((canonical_event, None)).unwrap();

                carol_ref.role_tags = carol_ref
                    .role_history_for_follow_lead(&canonical, carol, alice, bob, true)
                    .unwrap();
                carol_ref.maintainers = vec![carol, bob];
                carol_ref.lead = Some(bob);
                let generated = carol_ref
                    .generate_role_tags(&carol, NOW)
                    .iter()
                    .map(|role| role.as_slice().to_vec())
                    .collect::<Vec<_>>();

                assert!(
                    !generated
                        .iter()
                        .any(|role| role.get(1) == Some(&stray.to_string()))
                );
                assert!(
                    !generated
                        .iter()
                        .any(|role| role.get(1) == Some(&moderator.to_string()))
                );
                assert!(generated.contains(&tag(&["m", &carol.to_string(), "200"])));
            }

            #[test]
            fn prepared_lead_activates_canonical_moderators_and_keeps_ended_history() {
                let alice_keys = nostr::prelude::Keys::generate();
                let alice = alice_keys.public_key();
                let bob_keys = nostr::prelude::Keys::generate();
                let bob = bob_keys.public_key();
                let moderator = nostr::prelude::Keys::generate().public_key();
                let former = nostr::prelude::Keys::generate().public_key();
                let lead = RepoRef::try_from((
                    role_event(
                        &alice_keys,
                        vec![
                            tag(&["M", &alice.to_string(), "100"]),
                            tag(&["m", &bob.to_string(), "110"]),
                            tag(&["o", &bob.to_string(), "105", "defer"]),
                            tag(&["o", &moderator.to_string(), "120"]),
                        ],
                    ),
                    None,
                ))
                .unwrap();
                let candidate = RepoRef::try_from((
                    role_event(
                        &bob_keys,
                        vec![
                            tag(&["M", &alice.to_string(), "110"]),
                            tag(&["m", &bob.to_string(), "110"]),
                            tag(&["o", &bob.to_string(), "115"]),
                            tag(&["o", &moderator.to_string(), "120", "defer"]),
                            tag(&["o", &former.to_string(), "10", "20"]),
                        ],
                    ),
                    None,
                ))
                .unwrap();

                let history = candidate
                    .role_history_for_prepared_lead(&lead)
                    .iter()
                    .map(|role| role.as_slice().to_vec())
                    .collect::<Vec<_>>();
                assert!(history.contains(&tag(&["o", &moderator.to_string(), "120"])));
                assert!(history.contains(&tag(&["o", &bob.to_string(), "115"])));
                assert!(!history.contains(&tag(&["o", &bob.to_string(), "105", "defer"])));
                assert!(history.contains(&tag(&["o", &former.to_string(), "10", "20"])));
                assert!(!history.contains(&tag(&["o", &moderator.to_string(), "120", "defer",])));
            }

            #[test]
            fn handover_view_defers_every_active_third_party_role() {
                let alice_keys = nostr::prelude::Keys::generate();
                let alice = alice_keys.public_key();
                let bob = nostr::prelude::Keys::generate().public_key();
                let carol = nostr::prelude::Keys::generate().public_key();
                let moderator = nostr::prelude::Keys::generate().public_key();
                let event = role_event(
                    &alice_keys,
                    vec![
                        tag(&["M", &alice.to_string(), "100"]),
                        tag(&["o", &alice.to_string(), "105"]),
                        tag(&["m", &bob.to_string(), "110"]),
                        tag(&["m", &carol.to_string(), "120"]),
                        tag(&["o", &moderator.to_string(), "130"]),
                    ],
                );
                let mut parsed = RepoRef::try_from((event, None)).unwrap();

                parsed.defer_third_party_roles(alice, bob);
                let history = parsed
                    .role_tags
                    .iter()
                    .map(|role| role.as_slice().to_vec())
                    .collect::<Vec<_>>();

                assert!(history.contains(&tag(&["M", &alice.to_string(), "100"])));
                assert!(history.contains(&tag(&["o", &alice.to_string(), "105"])));
                assert!(history.contains(&tag(&["m", &bob.to_string(), "110"])));
                assert!(history.contains(&tag(&["m", &carol.to_string(), "120", "defer"])));
                assert!(history.contains(&tag(&["o", &moderator.to_string(), "130", "defer"])));
            }

            #[test]
            fn legacy_handover_classifies_the_existing_lead_before_deferring() {
                let bob_keys = nostr::prelude::Keys::generate();
                let bob = bob_keys.public_key();
                let alice = nostr::prelude::Keys::generate().public_key();
                let third = nostr::prelude::Keys::generate().public_key();
                let event = role_event(
                    &bob_keys,
                    vec![tag(&[
                        "maintainers",
                        &bob.to_string(),
                        &alice.to_string(),
                        &third.to_string(),
                    ])],
                );
                let mut parsed = RepoRef::try_from((event, None)).unwrap();

                parsed.defer_third_party_roles(bob, alice);
                parsed.maintainers = vec![bob, alice];
                parsed.lead = Some(alice);
                let generated = parsed
                    .generate_role_tags(&bob, NOW)
                    .iter()
                    .map(|role| role.as_slice().to_vec())
                    .collect::<Vec<_>>();

                assert_eq!(
                    generated,
                    vec![
                        tag(&["m", &bob.to_string()]),
                        tag(&["M", &alice.to_string()]),
                        tag(&["m", &third.to_string(), "0", "defer"]),
                    ],
                );
            }

            #[test]
            fn legacy_follow_preserves_an_existing_pointer_but_times_a_new_one() {
                fn followed_roles(
                    bob_keys: &nostr::prelude::Keys,
                    alice: PublicKey,
                    prior_maintainers: &[PublicKey],
                    canonical: &RepoRef,
                ) -> Vec<Vec<String>> {
                    let bob = bob_keys.public_key();
                    let mut legacy_listing = vec!["maintainers".to_string()];
                    legacy_listing.extend(prior_maintainers.iter().map(PublicKey::to_string));
                    let mut source =
                        RepoRef::try_from((role_event(bob_keys, vec![legacy_listing]), None))
                            .unwrap();
                    source.role_tags = source
                        .role_history_for_follow_lead(canonical, bob, bob, alice, true)
                        .unwrap();
                    source.maintainers = vec![bob, alice];
                    source.lead = Some(alice);
                    source
                        .generate_role_tags(&bob, NOW)
                        .iter()
                        .map(|role| role.as_slice().to_vec())
                        .collect()
                }

                let bob_keys = nostr::prelude::Keys::generate();
                let bob = bob_keys.public_key();
                let alice_keys = nostr::prelude::Keys::generate();
                let alice = alice_keys.public_key();
                let canonical = RepoRef::try_from((
                    role_event(
                        &alice_keys,
                        vec![
                            tag(&["M", &alice.to_string()]),
                            tag(&["m", &bob.to_string()]),
                        ],
                    ),
                    None,
                ))
                .unwrap();

                assert_eq!(
                    followed_roles(&bob_keys, alice, &[bob, alice], &canonical),
                    vec![
                        tag(&["m", &bob.to_string()]),
                        tag(&["M", &alice.to_string()]),
                    ],
                );
                assert_eq!(
                    followed_roles(&bob_keys, alice, &[bob], &canonical),
                    vec![
                        tag(&["m", &bob.to_string()]),
                        tag(&["M", &alice.to_string(), &NOW.to_string()]),
                    ],
                );
            }

            #[test]
            fn follower_keeps_self_and_old_lead_for_numeric_transition() {
                let alice = nostr::prelude::Keys::generate().public_key();
                let bob_keys = nostr::prelude::Keys::generate();
                let bob = bob_keys.public_key();
                let carol_keys = nostr::prelude::Keys::generate();
                let carol = carol_keys.public_key();
                let dave = nostr::prelude::Keys::generate().public_key();
                let carol_event = role_event(
                    &carol_keys,
                    vec![
                        tag(&["M", &alice.to_string(), "200"]),
                        tag(&["m", &carol.to_string(), "200"]),
                        tag(&["o", &carol.to_string(), "210"]),
                    ],
                );
                let mut carol_ref = RepoRef::try_from((carol_event, None)).unwrap();
                let canonical_event = role_event(
                    &bob_keys,
                    vec![
                        tag(&["M", &bob.to_string(), "300"]),
                        tag(&["m", &bob.to_string(), "100", "300"]),
                        tag(&["m", &alice.to_string(), "300"]),
                        tag(&["m", &carol.to_string(), "200"]),
                        tag(&["m", &dave.to_string(), "250"]),
                        tag(&["o", &carol.to_string(), "190", "defer"]),
                    ],
                );
                let canonical = RepoRef::try_from((canonical_event, None)).unwrap();

                carol_ref.role_tags = carol_ref
                    .role_history_for_follow_lead(&canonical, carol, alice, bob, true)
                    .unwrap();
                carol_ref.maintainers = vec![carol, bob];
                carol_ref.lead = Some(bob);
                let generated = carol_ref
                    .generate_role_tags(&carol, NOW)
                    .iter()
                    .map(|role| role.as_slice().to_vec())
                    .collect::<Vec<_>>();

                assert!(generated.contains(&tag(&["m", &carol.to_string(), "200"])));
                assert!(generated.contains(&tag(&["o", &carol.to_string(), "210"])));
                assert!(!generated.contains(&tag(&["o", &carol.to_string(), "190", "defer",])));
                assert!(generated.contains(&tag(&[
                    "M",
                    &alice.to_string(),
                    "200",
                    &NOW.to_string()
                ])));
                assert!(generated.contains(&tag(&["m", &alice.to_string(), "300", "defer"])));
                assert!(
                    generated.contains(&tag(&["M", &bob.to_string(), &NOW.to_string()])),
                    "{generated:?}"
                );
                assert!(
                    generated.contains(&tag(&["m", &bob.to_string(), "100", "300"])),
                    "{generated:?}"
                );
                assert!(generated.contains(&tag(&["m", &dave.to_string(), "250", "defer"])));
            }

            #[test]
            fn removed_follower_adopts_the_leads_numeric_self_end() {
                let alice = nostr::prelude::Keys::generate().public_key();
                let bob_keys = nostr::prelude::Keys::generate();
                let bob = bob_keys.public_key();
                let carol_keys = nostr::prelude::Keys::generate();
                let carol = carol_keys.public_key();
                let carol_event = role_event(
                    &carol_keys,
                    vec![
                        tag(&["M", &alice.to_string(), "200"]),
                        tag(&["m", &carol.to_string(), "200"]),
                    ],
                );
                let mut carol_ref = RepoRef::try_from((carol_event, None)).unwrap();
                let canonical_event = role_event(
                    &bob_keys,
                    vec![
                        tag(&["M", &bob.to_string(), "300"]),
                        tag(&["m", &alice.to_string(), "300"]),
                        tag(&["m", &carol.to_string(), "200", "400"]),
                    ],
                );
                let canonical = RepoRef::try_from((canonical_event, None)).unwrap();

                carol_ref.role_tags = carol_ref
                    .role_history_for_follow_lead(&canonical, carol, alice, bob, false)
                    .unwrap();
                carol_ref.maintainers = vec![bob];
                carol_ref.lead = Some(bob);
                let generated = carol_ref
                    .generate_role_tags(&carol, NOW)
                    .iter()
                    .map(|role| role.as_slice().to_vec())
                    .collect::<Vec<_>>();

                assert!(generated.contains(&tag(&["m", &carol.to_string(), "200", "400"])));
                assert!(!generated.iter().any(|role| {
                    role.get(1) == Some(&carol.to_string()) && role.len() % 2 == 1
                }));
            }
        }

        mod acknowledge_maintainer_event {
            use super::*;

            fn history(repo_ref: &RepoRef) -> Vec<Vec<String>> {
                repo_ref
                    .role_tags
                    .iter()
                    .map(|role| role.as_slice().to_vec())
                    .collect()
            }

            #[test]
            fn replaces_an_active_invitation_start_with_the_acceptance_start() {
                let alice_keys = nostr::prelude::Keys::generate();
                let alice = alice_keys.public_key();
                let bob_keys = nostr::prelude::Keys::generate();
                let bob = bob_keys.public_key();
                let mut alice_ref = RepoRef::try_from((
                    role_event(
                        &alice_keys,
                        vec![
                            tag(&["M", &alice.to_string(), "100"]),
                            tag(&["m", &bob.to_string(), "110"]),
                        ],
                    ),
                    None,
                ))
                .unwrap();
                let bob_event = role_event(
                    &bob_keys,
                    vec![
                        tag(&["M", &alice.to_string(), "200"]),
                        tag(&["m", &bob.to_string(), "200"]),
                    ],
                );

                assert_eq!(
                    alice_ref.acknowledge_maintainer_event(&bob_event).unwrap(),
                    MaintainerAcknowledgement::Accepted {
                        at: 200,
                        changed: true,
                    },
                );
                assert!(history(&alice_ref).contains(&tag(&["m", &bob.to_string(), "200"])));
                assert!(alice_ref.maintainers.contains(&bob));
            }

            #[test]
            fn a_deferred_copy_stays_deferred_when_acceptance_is_recorded() {
                let alice_keys = nostr::prelude::Keys::generate();
                let alice = alice_keys.public_key();
                let bob_keys = nostr::prelude::Keys::generate();
                let bob = bob_keys.public_key();
                let mut alice_ref = RepoRef::try_from((
                    role_event(
                        &alice_keys,
                        vec![
                            tag(&["m", &alice.to_string(), "100"]),
                            tag(&["m", &bob.to_string(), "110", "defer"]),
                        ],
                    ),
                    None,
                ))
                .unwrap();
                let bob_event = role_event(
                    &bob_keys,
                    vec![
                        tag(&["M", &alice.to_string(), "200"]),
                        tag(&["m", &bob.to_string(), "200"]),
                    ],
                );

                alice_ref.acknowledge_maintainer_event(&bob_event).unwrap();
                assert!(history(&alice_ref).contains(&tag(&[
                    "m",
                    &bob.to_string(),
                    "200",
                    "defer"
                ])));
                assert!(!alice_ref.maintainers.contains(&bob));
            }

            #[test]
            fn adopts_a_signed_departure_end_without_changing_other_roles() {
                let alice_keys = nostr::prelude::Keys::generate();
                let alice = alice_keys.public_key();
                let bob_keys = nostr::prelude::Keys::generate();
                let bob = bob_keys.public_key();
                let carol = nostr::prelude::Keys::generate().public_key();
                let mut alice_ref = RepoRef::try_from((
                    role_event(
                        &alice_keys,
                        vec![
                            tag(&["M", &alice.to_string(), "100"]),
                            tag(&["m", &bob.to_string(), "200"]),
                            tag(&["m", &carol.to_string(), "210"]),
                        ],
                    ),
                    None,
                ))
                .unwrap();
                let bob_event = role_event(
                    &bob_keys,
                    vec![
                        tag(&["M", &alice.to_string(), "200"]),
                        tag(&["m", &bob.to_string(), "200", "300"]),
                    ],
                );

                assert_eq!(
                    alice_ref.acknowledge_maintainer_event(&bob_event).unwrap(),
                    MaintainerAcknowledgement::Departed {
                        at: 300,
                        changed: true,
                    },
                );
                let history = history(&alice_ref);
                assert!(history.contains(&tag(&["m", &bob.to_string(), "200", "300"])));
                assert!(history.contains(&tag(&["m", &carol.to_string(), "210"])));
                assert!(!alice_ref.maintainers.contains(&bob));
                assert!(alice_ref.maintainers.contains(&carol));
            }

            #[test]
            fn refuses_an_acceptance_that_predates_the_invitation() {
                let alice_keys = nostr::prelude::Keys::generate();
                let alice = alice_keys.public_key();
                let bob_keys = nostr::prelude::Keys::generate();
                let bob = bob_keys.public_key();
                let mut alice_ref = RepoRef::try_from((
                    role_event(
                        &alice_keys,
                        vec![
                            tag(&["M", &alice.to_string(), "100"]),
                            tag(&["m", &bob.to_string(), "200"]),
                        ],
                    ),
                    None,
                ))
                .unwrap();
                let bob_event = role_event(
                    &bob_keys,
                    vec![
                        tag(&["M", &alice.to_string(), "150"]),
                        tag(&["m", &bob.to_string(), "150"]),
                    ],
                );

                assert!(alice_ref.acknowledge_maintainer_event(&bob_event).is_err());
            }
        }

        /// [`RepoRef::end_self_role`]: leaving closes every active self
        /// entry with an end boundary, removes the author from the typed
        /// membership, and the republished role tags carry the closed
        /// record instead of an active listing.
        mod end_self_role {
            use super::*;

            const NOW: u64 = 1_700_000_000;

            fn generated(repo_ref: &RepoRef, author: &PublicKey) -> Vec<Vec<String>> {
                repo_ref
                    .generate_role_tags(author, NOW)
                    .iter()
                    .map(|t| t.as_slice().to_vec())
                    .collect()
            }

            #[test]
            fn implicit_author_from_deprecated_listing_gains_a_closed_entry() {
                let keys = nostr::prelude::Keys::generate();
                let author = keys.public_key();
                let other = nostr::prelude::Keys::generate().public_key();
                let event = role_event(
                    &keys,
                    vec![tag(&[
                        "maintainers",
                        &author.to_string(),
                        &other.to_string(),
                    ])],
                );
                let mut parsed = RepoRef::try_from((event, None)).unwrap();
                assert!(parsed.end_self_role(&author, NOW));
                assert_eq!(parsed.maintainers, vec![other]);
                // without the closed self-entry the author would fall back
                // to being an implicit maintainer on the republished event
                assert_eq!(
                    generated(&parsed, &author),
                    vec![
                        tag(&["m", &other.to_string()]),
                        tag(&["m", &author.to_string(), "0", &NOW.to_string()]),
                    ],
                );
            }

            #[test]
            fn active_self_entry_is_closed_with_history_preserved() {
                let keys = nostr::prelude::Keys::generate();
                let author = keys.public_key();
                let other = nostr::prelude::Keys::generate().public_key();
                let event = role_event(
                    &keys,
                    vec![
                        tag(&["m", &author.to_string(), "100"]),
                        tag(&["m", &other.to_string()]),
                    ],
                );
                let mut parsed = RepoRef::try_from((event, None)).unwrap();
                assert!(parsed.end_self_role(&author, NOW));
                assert_eq!(parsed.maintainers, vec![other]);
                assert_eq!(
                    generated(&parsed, &author),
                    vec![
                        tag(&["m", &other.to_string()]),
                        tag(&["m", &author.to_string(), "100", &NOW.to_string()]),
                    ],
                );
            }

            #[test]
            fn leaving_lead_closes_the_m_uppercase_entry_and_clears_the_lead() {
                let keys = nostr::prelude::Keys::generate();
                let author = keys.public_key();
                let other = nostr::prelude::Keys::generate().public_key();
                let event = role_event(
                    &keys,
                    vec![
                        tag(&["M", &author.to_string()]),
                        tag(&["m", &other.to_string()]),
                    ],
                );
                let mut parsed = RepoRef::try_from((event, None)).unwrap();
                assert!(parsed.end_self_role(&author, NOW));
                assert_eq!(parsed.lead, None);
                assert_eq!(
                    generated(&parsed, &author),
                    vec![
                        tag(&["m", &other.to_string()]),
                        tag(&["M", &author.to_string(), "0", &NOW.to_string()]),
                    ],
                );
            }

            #[test]
            fn moderator_self_entry_is_closed_and_moderatorship_removed() {
                let keys = nostr::prelude::Keys::generate();
                let author = keys.public_key();
                let lead = nostr::prelude::Keys::generate().public_key();
                let event = role_event(
                    &keys,
                    vec![
                        tag(&["M", &lead.to_string()]),
                        tag(&["o", &author.to_string()]),
                    ],
                );
                let mut parsed = RepoRef::try_from((event, None)).unwrap();
                assert!(parsed.end_self_role(&author, NOW));
                assert!(parsed.moderators.is_empty());
                assert_eq!(
                    generated(&parsed, &author),
                    vec![
                        tag(&["M", &lead.to_string()]),
                        tag(&["o", &author.to_string(), "0", &NOW.to_string()]),
                    ],
                );
            }

            #[test]
            fn returns_false_when_the_author_holds_no_active_role() {
                let keys = nostr::prelude::Keys::generate();
                let author = keys.public_key();
                let other = nostr::prelude::Keys::generate().public_key();
                let event = role_event(
                    &keys,
                    vec![
                        tag(&["m", &author.to_string(), "0", "100"]),
                        tag(&["m", &other.to_string()]),
                    ],
                );
                let mut parsed = RepoRef::try_from((event, None)).unwrap();
                assert!(!parsed.end_self_role(&author, NOW));
                assert_eq!(parsed.maintainers, vec![other]);
            }
        }
    }

    mod member_role_source {
        use nostr::prelude::{EventBuilder, Keys, event::FinalizeEvent};

        use super::*;

        fn tag(parts: &[&str]) -> Vec<String> {
            parts.iter().map(ToString::to_string).collect()
        }

        fn announcement(keys: &Keys, tags: Vec<Vec<String>>) -> nostr::prelude::Event {
            let mut event_tags = vec![Tag::identifier("test-repo")];
            for t in tags {
                event_tags.push(Tag::parse(t).unwrap());
            }
            EventBuilder::new(Kind::GitRepoAnnouncement, "")
                .tags(event_tags)
                .finalize(keys)
                .unwrap()
        }

        /// Consolidate `events` into one `RepoRef` view rooted on the first
        /// event's author, mirroring the events map the cache consolidation
        /// builds.
        fn view_of(events: Vec<nostr::prelude::Event>) -> RepoRef {
            let mut iter = events.into_iter();
            let mut repo_ref = RepoRef::try_from((iter.next().unwrap(), None)).unwrap();
            for event in iter {
                let author = event.pubkey;
                repo_ref
                    .events
                    .insert(repo_ref.announcement_coordinate(&author), event);
            }
            repo_ref
        }

        #[test]
        fn active_role_entry_names_the_member() {
            let keys = Keys::generate();
            let owner = keys.public_key();
            let co = Keys::generate().public_key();
            let moderator = Keys::generate().public_key();

            let repo_ref = view_of(vec![announcement(
                &keys,
                vec![
                    tag(&["M", &owner.to_string()]),
                    tag(&["m", &co.to_string()]),
                    tag(&["o", &moderator.to_string()]),
                ],
            )]);

            assert_eq!(repo_ref.member_role_source(&owner), RoleSource::RoleTag);
            assert_eq!(repo_ref.member_role_source(&co), RoleSource::RoleTag);
            assert_eq!(repo_ref.member_role_source(&moderator), RoleSource::RoleTag);
        }

        #[test]
        fn deprecated_listing_sources_membership_only_without_role_tags() {
            let keys = Keys::generate();
            let owner = keys.public_key();
            let listed = Keys::generate().public_key();

            let repo_ref = view_of(vec![announcement(
                &keys,
                vec![tag(&[
                    "maintainers",
                    &owner.to_string(),
                    &listed.to_string(),
                ])],
            )]);

            assert_eq!(
                repo_ref.member_role_source(&owner),
                RoleSource::MaintainersTag
            );
            assert_eq!(
                repo_ref.member_role_source(&listed),
                RoleSource::MaintainersTag
            );
        }

        #[test]
        fn author_named_in_no_tag_is_implicit() {
            let keys = Keys::generate();
            let author = keys.public_key();
            let other = Keys::generate().public_key();

            // role-tag announcement that names only someone else
            let with_role_tags = view_of(vec![announcement(
                &keys,
                vec![tag(&["m", &other.to_string()])],
            )]);
            assert_eq!(
                with_role_tags.member_role_source(&author),
                RoleSource::Implicit
            );

            // announcement without any membership tag at all
            let bare = view_of(vec![announcement(&keys, vec![])]);
            assert_eq!(bare.member_role_source(&author), RoleSource::Implicit);
        }

        #[test]
        fn role_tag_in_any_announcement_takes_precedence() {
            let legacy_keys = Keys::generate();
            let indexed_keys = Keys::generate();
            let member = Keys::generate().public_key();

            let repo_ref = view_of(vec![
                announcement(
                    &legacy_keys,
                    vec![tag(&[
                        "maintainers",
                        &legacy_keys.public_key().to_string(),
                        &member.to_string(),
                    ])],
                ),
                announcement(
                    &indexed_keys,
                    vec![
                        tag(&["m", &indexed_keys.public_key().to_string()]),
                        tag(&["m", &member.to_string()]),
                    ],
                ),
            ]);

            assert_eq!(repo_ref.member_role_source(&member), RoleSource::RoleTag);
        }

        #[test]
        fn ended_role_entry_does_not_count_as_a_role_tag_listing() {
            let indexed_keys = Keys::generate();
            let legacy_keys = Keys::generate();
            let member = Keys::generate().public_key();

            let repo_ref = view_of(vec![
                announcement(
                    &indexed_keys,
                    vec![
                        tag(&["m", &indexed_keys.public_key().to_string()]),
                        tag(&["m", &member.to_string(), "0", "1700000000"]),
                    ],
                ),
                announcement(
                    &legacy_keys,
                    vec![tag(&[
                        "maintainers",
                        &legacy_keys.public_key().to_string(),
                        &member.to_string(),
                    ])],
                ),
            ]);

            assert_eq!(
                repo_ref.member_role_source(&member),
                RoleSource::MaintainersTag
            );
        }

        #[test]
        fn dead_maintainers_tag_on_a_role_tag_announcement_sources_nothing() {
            let keys = Keys::generate();
            let owner = keys.public_key();
            let listed = Keys::generate().public_key();

            let repo_ref = view_of(vec![announcement(
                &keys,
                vec![
                    tag(&["M", &owner.to_string()]),
                    tag(&["maintainers", &listed.to_string()]),
                ],
            )]);

            assert_eq!(
                repo_ref.member_role_source(&listed),
                RoleSource::Implicit,
                "a maintainers tag next to role tags is dead per NIP-34 and \
                 must not be reported as the listing's source"
            );
        }
    }

    mod to_event {
        use super::*;
        mod tags {
            use super::*;

            #[tokio::test]
            async fn identifier() {
                assert!(
                    create()
                        .await
                        .tags
                        .iter()
                        .any(|t| t.as_slice()[0].eq("d") && t.as_slice()[1].eq("123412341"))
                )
            }

            #[tokio::test]
            async fn name() {
                assert!(
                    create()
                        .await
                        .tags
                        .iter()
                        .any(|t| t.as_slice()[0].eq("name") && t.as_slice()[1].eq("test name"))
                )
            }

            #[tokio::test]
            async fn alt() {
                assert!(create().await.tags.iter().any(|t| t.as_slice()[0].eq("alt")
                    && t.as_slice()[1].eq("git repository: test name")))
            }

            #[tokio::test]
            async fn description() {
                assert!(
                    create()
                        .await
                        .tags
                        .iter()
                        .any(|t| t.as_slice()[0].eq("description")
                            && t.as_slice()[1].eq("test description"))
                )
            }

            #[tokio::test]
            async fn root_commit_as_reference() {
                assert!(create().await.tags.iter().any(|t| t.as_slice()[0].eq("r")
                    && t.as_slice()[1].eq("5e664e5a7845cd1373c79f580ca4fe29ab5b34d2")))
            }

            #[tokio::test]
            async fn git_server() {
                assert!(
                    create()
                        .await
                        .tags
                        .iter()
                        .any(|t| t.as_slice()[0].eq("clone")
                            && t.as_slice()[1].eq("https://localhost:1000"))
                )
            }

            #[tokio::test]
            async fn relays() {
                let event = create().await;
                let relays_tag: &nostr::prelude::Tag = event
                    .tags
                    .iter()
                    .find(|t| t.as_slice()[0].eq("relays"))
                    .unwrap();
                assert_eq!(relays_tag.as_slice().len(), 3);
                assert_eq!(relays_tag.as_slice()[1], "ws://relay1.io");
                assert_eq!(relays_tag.as_slice()[2], "ws://relay2.io");
            }

            #[tokio::test]
            async fn web() {
                let event = create().await;
                let web_tag: &nostr::prelude::Tag = event
                    .tags
                    .iter()
                    .find(|t| t.as_slice()[0].eq("web"))
                    .unwrap();
                assert_eq!(web_tag.as_slice().len(), 3);
                assert_eq!(web_tag.as_slice()[1], "https://exampleproject.xyz");
                assert_eq!(web_tag.as_slice()[2], "https://gitworkshop.dev/123");
            }

            #[tokio::test]
            async fn upstream() {
                let mut repo_ref = RepoRef::try_from((create().await, None)).unwrap();
                repo_ref.upstream = vec![vec![
                    "https://example.com/upstream.git".to_string(),
                    "wss://relay.example".to_string(),
                    TEST_KEY_2_KEYS.public_key().to_string(),
                ]];

                let event = repo_ref.to_event(&TEST_KEY_1_SIGNER).await.unwrap();
                let upstream_tag: &nostr::prelude::Tag =
                    event.tags.iter().find(|t| t.as_slice()[0].eq("u")).unwrap();
                assert_eq!(upstream_tag.as_slice().len(), 4);
                assert_eq!(
                    upstream_tag.as_slice()[1],
                    "https://example.com/upstream.git"
                );
                assert_eq!(upstream_tag.as_slice()[2], "wss://relay.example");
                assert_eq!(
                    upstream_tag.as_slice()[3],
                    TEST_KEY_2_KEYS.public_key().to_string()
                );
            }

            #[tokio::test]
            async fn upstream_is_not_emitted_by_default() {
                assert!(!create().await.tags.iter().any(|t| t.as_slice()[0].eq("u")))
            }

            #[tokio::test]
            async fn maintainers() {
                let event = create().await;
                let maintainers_tag: &nostr::prelude::Tag = event
                    .tags
                    .iter()
                    .find(|t| t.as_slice()[0].eq("maintainers"))
                    .unwrap();
                assert_eq!(maintainers_tag.as_slice().len(), 3);
                assert_eq!(
                    maintainers_tag.as_slice()[1],
                    TEST_KEY_1_KEYS.public_key().to_string()
                );
                assert_eq!(
                    maintainers_tag.as_slice()[2],
                    TEST_KEY_2_KEYS.public_key().to_string()
                );
            }

            #[tokio::test]
            async fn implicit_sole_maintainer_emits_no_membership_tags() {
                let author = TEST_KEY_1_KEYS.public_key();
                let repo_ref = create_repo_ref_for_maintainer_order(vec![author], vec![]);

                let event = repo_ref.to_event(&TEST_KEY_1_SIGNER).await.unwrap();

                assert!(!event.tags.iter().any(|tag| {
                    matches!(
                        tag.as_slice().first().map(String::as_str),
                        Some("M" | "m" | "o" | "maintainers")
                    )
                }));
            }

            #[tokio::test]
            async fn maintainers_tag_is_the_active_role_projection() {
                let author = TEST_KEY_1_KEYS.public_key();
                let historical = TEST_KEY_2_KEYS.public_key();
                let mut repo_ref = create_repo_ref_for_maintainer_order(vec![author], vec![]);
                repo_ref.lead = Some(author);
                repo_ref.role_tags = vec![
                    Tag::parse(["M", &author.to_string(), "100"]).unwrap(),
                    Tag::parse(["m", &historical.to_string(), "100", "defer"]).unwrap(),
                ];

                let event = repo_ref.to_event(&TEST_KEY_1_SIGNER).await.unwrap();
                let maintainers = event
                    .tags
                    .iter()
                    .find(|tag| {
                        tag.as_slice()
                            .first()
                            .is_some_and(|name| name == "maintainers")
                    })
                    .unwrap()
                    .as_slice();

                assert_eq!(
                    maintainers,
                    &["maintainers".to_string(), author.to_string()]
                );
            }

            #[tokio::test]
            async fn role_aware_departure_emits_an_empty_compatibility_roster() {
                let author = TEST_KEY_1_KEYS.public_key();
                let mut repo_ref = create_repo_ref_for_maintainer_order(Vec::new(), vec![]);
                repo_ref.role_tags =
                    vec![Tag::parse(["m", &author.to_string(), "100", "200"]).unwrap()];

                let event = repo_ref.to_event(&TEST_KEY_1_SIGNER).await.unwrap();
                let maintainers = event
                    .tags
                    .iter()
                    .find(|tag| {
                        tag.as_slice()
                            .first()
                            .is_some_and(|name| name == "maintainers")
                    })
                    .unwrap()
                    .as_slice();

                assert_eq!(maintainers, &["maintainers".to_string()]);
            }

            #[tokio::test]
            async fn private_is_emitted_only_when_enabled() {
                let mut repo_ref = RepoRef::try_from((create().await, None)).unwrap();
                assert!(
                    !repo_ref
                        .to_event(&TEST_KEY_1_SIGNER)
                        .await
                        .unwrap()
                        .tags
                        .iter()
                        .any(|tag| tag.as_slice().first().is_some_and(|name| name == "private"))
                );

                repo_ref.private = true;
                let event = repo_ref.to_event(&TEST_KEY_1_SIGNER).await.unwrap();
                let private_tags: Vec<&[String]> = event
                    .tags
                    .iter()
                    .map(Tag::as_slice)
                    .filter(|tag| tag.first().is_some_and(|name| name == "private"))
                    .collect();
                assert_eq!(
                    private_tags,
                    vec![&["private".to_string(), "true".to_string()][..]]
                );
            }

            #[tokio::test]
            async fn maintainer_role_tags() {
                let event = create().await;
                let m_tags: Vec<&[String]> = event
                    .tags
                    .iter()
                    .map(Tag::as_slice)
                    .filter(|tag| tag.first().is_some_and(|name| name == "m"))
                    .collect();
                // first use of role tags on this announcement: one untimed
                // `m` tag per maintainer, same members as the deprecated
                // `maintainers` tag
                assert_eq!(
                    m_tags,
                    vec![
                        &["m".to_string(), TEST_KEY_1_KEYS.public_key().to_string()][..],
                        &["m".to_string(), TEST_KEY_2_KEYS.public_key().to_string()][..],
                    ],
                );
            }

            #[tokio::test]
            async fn lead_maintainer_gets_the_uppercase_m_role_tag() {
                let mut repo_ref = create_repo_ref_for_maintainer_order(
                    vec![TEST_KEY_1_KEYS.public_key(), TEST_KEY_2_KEYS.public_key()],
                    vec![],
                );
                repo_ref.lead = Some(TEST_KEY_2_KEYS.public_key());
                let event = repo_ref.to_event(&TEST_KEY_1_SIGNER).await.unwrap();
                let role_tags: Vec<&[String]> = event
                    .tags
                    .iter()
                    .map(Tag::as_slice)
                    .filter(|tag| tag.first().is_some_and(|name| name == "M" || name == "m"))
                    .collect();
                assert_eq!(
                    role_tags,
                    vec![
                        &["m".to_string(), TEST_KEY_1_KEYS.public_key().to_string()][..],
                        &["M".to_string(), TEST_KEY_2_KEYS.public_key().to_string()][..],
                    ],
                );
            }

            #[tokio::test]
            async fn no_other_tags() {
                assert_eq!(
                    create()
                        .await
                        .tags
                        .iter()
                        .filter(|tag| !crate::event_ordering::is_ngit_nonce(tag))
                        .count(),
                    11
                )
            }
        }
    }

    /// Round-trip behaviour of [`RepoRef::extra_tags`]: unknown tags on the
    /// source event survive `try_from` → `to_event`, known-name duplicates
    /// do not, and the [`is_known_tag_name`] allowlist matches what
    /// [`RepoRef::to_event`] actually emits.
    ///
    /// CLI-level behaviour (`--clean` flag, yellow warning, inheritance from
    /// the latest event across maintainers) is tested separately in
    /// `tests/init_preserves_unknown_tags.rs`. These tests pin only the
    /// library-level invariant the CLI relies on.
    mod extra_tags_round_trip {
        use nostr::prelude::{EventBuilder, event::FinalizeEvent};

        use super::*;

        /// Build the canonical fixture event from [`create`], then re-sign a
        /// copy with `extra` appended after its existing tags. Uses
        /// [`EventBuilder`] (not [`nostr::prelude::Event::from_json`] string
        /// surgery) so the new tags land on a valid signed event the
        /// same shape ngit itself produces.
        async fn create_with_extra_tags(extra: Vec<Tag>) -> nostr::prelude::Event {
            let base = create().await;
            let mut tags: Vec<Tag> = base.tags.iter().cloned().collect();
            tags.extend(extra);
            EventBuilder::new(base.kind, base.content)
                .tags(tags)
                .finalize(&*TEST_KEY_1_KEYS)
                .unwrap()
        }

        /// `is_known_tag_name` returns true for every tag name
        /// [`RepoRef::to_event`] emits. If a future change adds a new
        /// typed tag without updating the allowlist, that tag would end up
        /// in `extra_tags` on round-trip and get emitted twice — once from
        /// the typed field, once from `extra_tags`. This test catches that
        /// drift by parsing the canonical fixture event and asserting no
        /// emitted tag name leaks into `extra_tags`.
        #[tokio::test]
        async fn allowlist_matches_emitted_tag_names() {
            let parsed = RepoRef::try_from((create().await, None)).unwrap();
            let leaked: Vec<&str> = parsed
                .extra_tags
                .iter()
                // The finalizer replaces its own nonce instead of round-tripping it.
                .filter(|tag| !crate::event_ordering::is_ngit_nonce(tag))
                .filter_map(|t| t.as_slice().first().map(String::as_str))
                .collect();
            assert!(
                leaked.is_empty(),
                "tag name(s) {leaked:?} leaked into extra_tags from the \
                 canonical fixture — every tag name `to_event` emits must \
                 be in `is_known_tag_name`",
            );
        }

        /// A single-value unknown tag (`["example", "value"]`) survives
        /// parse → re-emit verbatim.
        #[tokio::test]
        async fn preserves_single_value_unknown_tag() {
            let extras = vec![Tag::parse(["example", "value"]).unwrap()];
            let event = create_with_extra_tags(extras).await;
            let parsed = RepoRef::try_from((event, None)).unwrap();
            let re_emitted = parsed.to_event(&TEST_KEY_1_SIGNER).await.unwrap();
            let matching: Vec<&[String]> = re_emitted
                .tags
                .iter()
                .map(nostr::prelude::Tag::as_slice)
                .filter(|s| s.first().map(String::as_str) == Some("example"))
                .collect();
            assert_eq!(matching.len(), 1);
            assert_eq!(
                matching[0],
                &["example".to_string(), "value".to_string()][..],
            );
        }

        /// A multi-value unknown tag (`["multi", "v1", "v2"]`) survives as
        /// one tag with both values, not split or truncated.
        #[tokio::test]
        async fn preserves_multi_value_unknown_tag() {
            let extras = vec![Tag::parse(["multi", "v1", "v2"]).unwrap()];
            let event = create_with_extra_tags(extras).await;
            let parsed = RepoRef::try_from((event, None)).unwrap();
            let re_emitted = parsed.to_event(&TEST_KEY_1_SIGNER).await.unwrap();
            let matching: Vec<&[String]> = re_emitted
                .tags
                .iter()
                .map(nostr::prelude::Tag::as_slice)
                .filter(|s| s.first().map(String::as_str) == Some("multi"))
                .collect();
            assert_eq!(matching.len(), 1);
            assert_eq!(
                matching[0],
                &["multi".to_string(), "v1".to_string(), "v2".to_string()][..],
            );
        }

        #[tokio::test]
        async fn buzz_channel_acl_requires_private_transport_and_round_trips() {
            let buzz_channel =
                Tag::parse(["buzz-channel", "11111111-1111-4111-8111-111111111111"]).unwrap();
            let event = create_with_extra_tags(vec![buzz_channel.clone()]).await;
            let parsed = RepoRef::try_from((event, None)).unwrap();
            assert!(parsed.private);
            assert!(parsed.extra_tags.contains(&buzz_channel));

            let re_emitted = parsed.to_event(&TEST_KEY_1_SIGNER).await.unwrap();
            assert_eq!(
                re_emitted
                    .tags
                    .iter()
                    .filter(|tag| {
                        tag.as_slice().first().map(String::as_str) == Some("buzz-channel")
                    })
                    .count(),
                1,
            );
        }

        /// Two separate tags with the *same* unknown name survive as two
        /// distinct tags. Required by any schema that uses repeated tags
        /// of the same name (NIP-style `t`/`r`/etc. shape).
        #[tokio::test]
        async fn preserves_repeated_unknown_tag_name() {
            let extras = vec![
                Tag::parse(["repeat", "v1"]).unwrap(),
                Tag::parse(["repeat", "v2"]).unwrap(),
            ];
            let event = create_with_extra_tags(extras).await;
            let parsed = RepoRef::try_from((event, None)).unwrap();
            let re_emitted = parsed.to_event(&TEST_KEY_1_SIGNER).await.unwrap();
            let matching: Vec<&[String]> = re_emitted
                .tags
                .iter()
                .map(nostr::prelude::Tag::as_slice)
                .filter(|s| s.first().map(String::as_str) == Some("repeat"))
                .collect();
            assert_eq!(matching.len(), 2);
            let values: Vec<&str> = matching
                .iter()
                .filter_map(|t| t.get(1).map(String::as_str))
                .collect();
            assert!(values.contains(&"v1"));
            assert!(values.contains(&"v2"));
        }

        /// A duplicate of a *known* tag name on the source event must not
        /// leak into `extra_tags` — `to_event` would otherwise emit two
        /// `name` tags (one from the typed field, one from extras). The
        /// typed field is the single source of truth for known names.
        #[tokio::test]
        async fn drops_duplicate_known_name_tag_from_extras() {
            let extras = vec![Tag::parse(["name", "smuggled"]).unwrap()];
            let event = create_with_extra_tags(extras).await;
            let parsed = RepoRef::try_from((event, None)).unwrap();
            assert!(
                parsed
                    .extra_tags
                    .iter()
                    .all(crate::event_ordering::is_ngit_nonce),
                "duplicate `name` tag leaked into extra_tags: {:?}",
                parsed.extra_tags,
            );
            let re_emitted = parsed.to_event(&TEST_KEY_1_SIGNER).await.unwrap();
            let name_tags: Vec<&[String]> = re_emitted
                .tags
                .iter()
                .map(nostr::prelude::Tag::as_slice)
                .filter(|s| s.first().map(String::as_str) == Some("name"))
                .collect();
            assert_eq!(
                name_tags.len(),
                1,
                "expected exactly one `name` tag after round-trip; got {name_tags:?}",
            );
        }
    }

    #[test]
    fn normalize_grasp_server_url_all_checks() -> Result<()> {
        let test_cases = vec![
            ("https://sub.domain.org", "sub.domain.org"),
            ("wss://sub.domain.org", "sub.domain.org"),
            ("sub.domain.org", "sub.domain.org"),
            ("http://sub.domain.org", "http://sub.domain.org"),
            ("ws://sub.domain.org", "http://sub.domain.org"),
            ("http://localhost", "http://localhost"),
            ("localhost", "localhost"),
            ("https://sub.domain.org:8080", "sub.domain.org:8080"),
            ("http://sub.domain.org:8080", "http://sub.domain.org:8080"),
            ("sub.domain.org:8080", "sub.domain.org:8080"),
            ("https://sub.domain.org/path/to", "sub.domain.org/path/to"),
            (
                "https://sub.domain.org:8080/path/to",
                "sub.domain.org:8080/path/to",
            ),
            (
                "https://sub.domain.org/npub143675782648/to.git",
                "sub.domain.org",
            ),
            (
                "https://sub.domain.org/path/npub143675782648/to.git",
                "sub.domain.org/path",
            ),
            ("https://sub.domain.org/", "sub.domain.org"),
            ("http://sub.domain.org/", "http://sub.domain.org"),
        ];

        for (input, expected) in test_cases {
            let normalized = normalize_grasp_server_url(input)?;
            assert_eq!(normalized, expected);
        }
        Ok(())
    }

    mod is_grasp_server_in_list {
        use super::*;

        #[test]
        fn detects_in_list() {
            assert!(is_grasp_server_in_list(
                "https://relay.ngit.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/example-repo.git",
                &[
                    "https://relay.ngit.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/example-repo.git".to_string(),
                    "https://relay.ngit.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/example-repo2.git".to_string(),
                ],
            ))
        }

        #[test]
        fn ignores_not_in_list() {
            assert!(!is_grasp_server_in_list(
                "https://relay.ngit.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/example-repo3.git",
                &[
                    "https://relay.ngit.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/example-repo.git".to_string(),
                    "https://relay.ngit.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/example-repo2.git".to_string(),
                ],
            ))
        }
    }

    mod grasp_server_relay_urls {
        use super::*;

        const NPUB: &str = "npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr";

        #[test]
        fn derives_relay_scheme_from_clone_url_scheme() {
            let git_servers = vec![
                format!("https://relay.ngit.dev/{NPUB}/my-repo.git"),
                format!("http://localhost:8080/{NPUB}/my-repo.git"),
            ];

            assert_eq!(
                grasp_server_relay_urls(&git_servers),
                vec![
                    RelayUrl::parse("wss://relay.ngit.dev").unwrap(),
                    RelayUrl::parse("ws://localhost:8080").unwrap(),
                ]
            );
        }

        #[test]
        fn skips_non_grasp_git_servers() {
            let git_servers = vec![
                "https://github.com/user/my-repo.git".to_string(),
                format!("https://relay.ngit.dev/{NPUB}/my-repo.git"),
            ];

            assert_eq!(
                grasp_server_relay_urls(&git_servers),
                vec![RelayUrl::parse("wss://relay.ngit.dev").unwrap()]
            );
        }

        #[test]
        fn dedupes_servers_sharing_a_relay_preserving_order() {
            let git_servers = vec![
                format!("https://b.example/{NPUB}/my-repo.git"),
                format!("https://a.example/{NPUB}/my-repo.git"),
                format!("https://b.example/{NPUB}/other-repo.git"),
            ];

            assert_eq!(
                grasp_server_relay_urls(&git_servers),
                vec![
                    RelayUrl::parse("wss://b.example").unwrap(),
                    RelayUrl::parse("wss://a.example").unwrap(),
                ]
            );
        }

        #[test]
        fn empty_input_yields_no_relays() {
            assert!(grasp_server_relay_urls(&[]).is_empty());
        }
    }

    mod is_grasp_server_clone_url {
        use super::*;

        #[test]
        fn valid_https_url() {
            assert!(is_grasp_server_clone_url(
                "https://relay.ngit.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/my-repo.git"
            ));
        }

        #[test]
        fn valid_http_url() {
            assert!(is_grasp_server_clone_url(
                "http://localhost:8080/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/test-repo.git"
            ));
        }

        #[test]
        fn valid_with_trailing_slash() {
            assert!(is_grasp_server_clone_url(
                "https://relay.ngit.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/my-repo.git/"
            ));
        }

        #[test]
        fn valid_with_nested_path() {
            assert!(is_grasp_server_clone_url(
                "https://relay.ngit.dev/path/to/server/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/my-repo.git"
            ));
        }

        #[test]
        fn valid_with_port() {
            assert!(is_grasp_server_clone_url(
                "https://relay.ngit.dev:8080/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/my-repo.git"
            ));
        }

        #[test]
        fn invalid_missing_git_extension() {
            assert!(!is_grasp_server_clone_url(
                "https://relay.ngit.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/my-repo"
            ));
        }

        #[test]
        fn invalid_no_npub() {
            assert!(!is_grasp_server_clone_url(
                "https://relay.ngit.dev/my-repo.git"
            ));
        }

        #[test]
        fn invalid_npub_not_in_path() {
            // npub exists but not in the path structure (e.g., in query string or fragment)
            assert!(!is_grasp_server_clone_url(
                "https://relay.ngit.dev/my-repo.git?npub=npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr"
            ));
        }

        #[test]
        fn invalid_wrong_protocol() {
            assert!(!is_grasp_server_clone_url(
                "ftp://relay.ngit.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/my-repo.git"
            ));
        }

        #[test]
        fn invalid_no_protocol() {
            assert!(!is_grasp_server_clone_url(
                "relay.ngit.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/my-repo.git"
            ));
        }

        #[test]
        fn invalid_wss_protocol() {
            assert!(!is_grasp_server_clone_url(
                "wss://relay.ngit.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/my-repo.git"
            ));
        }

        #[test]
        fn invalid_npub_not_followed_by_slash() {
            // npub must be followed by a slash before the repo name
            assert!(!is_grasp_server_clone_url(
                "https://relay.ngit.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejrmy-repo.git"
            ));
        }

        #[test]
        fn invalid_no_repo_name_after_npub() {
            assert!(!is_grasp_server_clone_url(
                "https://relay.ngit.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/.git"
            ));
        }

        #[test]
        fn invalid_empty_repo_name() {
            assert!(!is_grasp_server_clone_url(
                "https://relay.ngit.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr.git"
            ));
        }

        #[test]
        fn invalid_malformed_npub() {
            assert!(!is_grasp_server_clone_url(
                "https://relay.ngit.dev/npub123invalid/my-repo.git"
            ));
        }

        #[test]
        fn valid_repo_name_with_hyphens() {
            assert!(is_grasp_server_clone_url(
                "https://relay.ngit.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/my-awesome-repo.git"
            ));
        }

        #[test]
        fn valid_repo_name_with_underscores() {
            assert!(is_grasp_server_clone_url(
                "https://relay.ngit.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/my_repo.git"
            ));
        }

        #[test]
        fn valid_repo_name_with_numbers() {
            assert!(is_grasp_server_clone_url(
                "https://relay.ngit.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/repo123.git"
            ));
        }

        // GRASP-06 /prs/{npub}/{id}.git form

        #[test]
        fn valid_grasp06_prs_http_url() {
            // /prs/<npub>/<id>.git should be accepted — uses same HTTP push path
            assert!(is_grasp_server_clone_url(
                "http://localhost:8080/prs/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/my-repo.git"
            ));
        }

        #[test]
        fn valid_grasp06_prs_https_url() {
            assert!(is_grasp_server_clone_url(
                "https://relay.ngit.dev/prs/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/my-repo.git"
            ));
        }
    }

    mod format_grasp_server_url_as_grasp06_prs_url {
        use nostr::key::Keys;

        use super::*;

        fn test_pk() -> PublicKey {
            Keys::parse("nsec1ppsg5sm2aexq06juxmu9evtutr6jkwkhp98exxxvwamhru9lyx9s3rwseq")
                .unwrap()
                .public_key()
        }

        #[test]
        fn ws_scheme_maps_to_http() {
            // ws:// grasp servers normalize to http://
            let url = format_grasp_server_url_as_grasp06_prs_url(
                "ws://127.0.0.1:8080",
                &test_pk(),
                "my-repo",
            )
            .unwrap();
            let npub = test_pk().to_bech32().unwrap();
            assert_eq!(url, format!("http://127.0.0.1:8080/prs/{npub}/my-repo.git"));
        }

        #[test]
        fn bare_host_maps_to_https() {
            // bare host (no scheme) → https://
            let url =
                format_grasp_server_url_as_grasp06_prs_url("relay.ngit.dev", &test_pk(), "my-repo")
                    .unwrap();
            let npub = test_pk().to_bech32().unwrap();
            assert_eq!(
                url,
                format!("https://relay.ngit.dev/prs/{npub}/my-repo.git")
            );
        }

        #[test]
        fn identifier_is_pct_encoded() {
            // spaces and special chars in identifier must be percent-encoded
            let url =
                format_grasp_server_url_as_grasp06_prs_url("relay.ngit.dev", &test_pk(), "my repo")
                    .unwrap();
            let npub = test_pk().to_bech32().unwrap();
            assert_eq!(
                url,
                format!("https://relay.ngit.dev/prs/{npub}/my%20repo.git")
            );
        }

        #[test]
        fn onion_host_maps_to_http() {
            // bare .onion host → http:// (Tor doesn't terminate TLS).
            let url = format_grasp_server_url_as_grasp06_prs_url(
                "nkkkrgkv3pov3hibjo7kjnc7raslwaqqvmvtzqy2mbsa7liqov6l5qid.onion",
                &test_pk(),
                "my-repo",
            )
            .unwrap();
            let npub = test_pk().to_bech32().unwrap();
            assert_eq!(
                url,
                format!(
                    "http://nkkkrgkv3pov3hibjo7kjnc7raslwaqqvmvtzqy2mbsa7liqov6l5qid.onion/prs/{npub}/my-repo.git"
                )
            );
        }
    }

    mod format_grasp_server_url_as_relay_url {
        use super::*;

        #[test]
        fn bare_host_maps_to_wss() {
            assert_eq!(
                format_grasp_server_url_as_relay_url("relay.ngit.dev").unwrap(),
                "wss://relay.ngit.dev".to_string(),
            );
        }

        #[test]
        fn http_scheme_maps_to_ws() {
            assert_eq!(
                format_grasp_server_url_as_relay_url("http://127.0.0.1:8080").unwrap(),
                "ws://127.0.0.1:8080".to_string(),
            );
        }

        #[test]
        fn onion_host_maps_to_ws() {
            // .onion hosts can't terminate TLS — must default to ws://.
            assert_eq!(
                format_grasp_server_url_as_relay_url(
                    "nkkkrgkv3pov3hibjo7kjnc7raslwaqqvmvtzqy2mbsa7liqov6l5qid.onion"
                )
                .unwrap(),
                "ws://nkkkrgkv3pov3hibjo7kjnc7raslwaqqvmvtzqy2mbsa7liqov6l5qid.onion".to_string(),
            );
        }
    }

    mod format_grasp_server_url_as_clone_url {
        use nostr::key::Keys;

        use super::*;

        fn test_pk() -> PublicKey {
            Keys::parse("nsec1ppsg5sm2aexq06juxmu9evtutr6jkwkhp98exxxvwamhru9lyx9s3rwseq")
                .unwrap()
                .public_key()
        }

        #[test]
        fn onion_host_maps_to_http() {
            let url = format_grasp_server_url_as_clone_url(
                "nkkkrgkv3pov3hibjo7kjnc7raslwaqqvmvtzqy2mbsa7liqov6l5qid.onion",
                &test_pk(),
                "my-repo",
            )
            .unwrap();
            let npub = test_pk().to_bech32().unwrap();
            assert_eq!(
                url,
                format!(
                    "http://nkkkrgkv3pov3hibjo7kjnc7raslwaqqvmvtzqy2mbsa7liqov6l5qid.onion/{npub}/my-repo.git"
                )
            );
        }
    }

    /// Unit tests for the repository-coordinate resolution priority policy.
    ///
    /// Documented priority under test:
    ///   1. `--repo` — remote name → naddr → nostr:// URL
    ///   2. `nostr.repo` git config
    ///   3. tracked upstream of current branch (nostr:// remote)
    ///   4. `origin` (nostr:// remote)
    ///   5. sole distinct nostr:// remote coordinate
    ///
    /// Ambiguous → error unless `-i` was passed (interactive).
    mod resolve_repo_coordinate_priority {
        use super::*;
        use crate::git::{Repo, RepoActions, test_helpers::GitTestRepo};

        // Distinct pubkeys for the different "maintainers" in each test
        // scenario. These are the actual bytes from the recently-reported
        // ngit repo-coordinate ambiguity incident:
        //   * Dan Conway (canonical ngit) —
        //     a008def15796fba9a0d6fab04e8fd57089285d9fd505da5a83fe8aad57a3564d
        //   * A second maintainer (fake canonical / co-maintainer / etc.)
        //     43185edecc31be95d78f2b5b7b8974bfc0fddfe6836d67ff09e2c5c78116b4f0
        //
        // The exact bytes don't matter for these tests; only that they are
        // distinct valid secp256k1 x-only public keys.
        const PUBKEY_A_HEX: &str =
            "a008def15796fba9a0d6fab04e8fd57089285d9fd505da5a83fe8aad57a3564d";
        const PUBKEY_B_HEX: &str =
            "43185edecc31be95d78f2b5b7b8974bfc0fddfe6836d67ff09e2c5c78116b4f0";

        fn pk(hex: &str) -> PublicKey {
            PublicKey::from_hex(hex).unwrap()
        }

        fn naddr(pubkey_hex: &str, identifier: &str) -> String {
            Nip19Coordinate {
                coordinate: Coordinate {
                    kind: Kind::GitRepoAnnouncement,
                    public_key: pk(pubkey_hex),
                    identifier: identifier.to_string(),
                },
                relays: vec![],
            }
            .to_bech32()
            .unwrap()
        }

        fn nostr_url(pubkey_hex: &str, identifier: &str) -> String {
            // The npub form is what NostrUrlDecoded::parse_and_resolve
            // accepts without any network calls.
            let npub = pk(pubkey_hex).to_bech32().unwrap();
            format!("nostr://{npub}/{identifier}")
        }

        /// Build a `Repo` around a `GitTestRepo`. The default `GitTestRepo`
        /// pre-seeds `nostr.repo` — we clear it here so tests that need to
        /// exercise other priority tiers see the expected "empty" state,
        /// and re-set it in tests that specifically exercise tier 2.
        fn setup_repo() -> (GitTestRepo, Repo) {
            let test_repo = GitTestRepo::default();
            let _ = test_repo.git_repo.config().unwrap().remove("nostr.repo");
            let repo = Repo::from_path(&test_repo.dir).unwrap();
            (test_repo, repo)
        }

        async fn resolve(
            repo: &Repo,
            repo_override: Option<String>,
        ) -> Result<ResolvedRepoCoordinate> {
            resolve_repo_coordinate_with_options(
                repo,
                &RepoCoordinateResolutionOptions {
                    repo_override,
                    interactive: false,
                },
            )
            .await
        }

        // ---- Tier 1: --repo override --------------------------------------

        #[tokio::test]
        async fn tier1_repo_arg_matches_remote_name() {
            let (test_repo, repo) = setup_repo();
            test_repo
                .add_remote("upstream", &nostr_url(PUBKEY_A_HEX, "my-repo"))
                .unwrap();
            test_repo
                .add_remote("origin", &nostr_url(PUBKEY_B_HEX, "my-repo"))
                .unwrap();
            let resolved = resolve(&repo, Some("upstream".to_string())).await.unwrap();
            assert_eq!(resolved.coordinate.public_key, pk(PUBKEY_A_HEX));
            assert_eq!(
                resolved.source,
                RepoCoordinateSource::RepoArgRemoteName("upstream".to_string())
            );
            assert_eq!(
                resolved.remote.as_ref().map(|remote| remote.name.as_str()),
                Some("upstream")
            );
        }

        #[tokio::test]
        async fn tier1_repo_arg_preserves_selected_alias_for_downstream_git_operations() {
            let (test_repo, repo) = setup_repo();
            let shared_coordinate = nostr_url(PUBKEY_A_HEX, "my-repo");
            test_repo.add_remote("origin", &shared_coordinate).unwrap();
            test_repo
                .add_remote("upstream", &shared_coordinate)
                .unwrap();

            let resolved = resolve(&repo, Some("upstream".to_string())).await.unwrap();
            assert_eq!(
                resolved.remote.as_ref().map(|remote| remote.name.as_str()),
                Some("upstream"),
                "an explicit remote must not be replaced by another alias of the same coordinate"
            );
        }

        #[tokio::test]
        async fn tier1_repo_arg_parses_as_naddr() {
            let (test_repo, repo) = setup_repo();
            // Add a conflicting remote — it must be ignored because --repo
            // took the naddr path.
            test_repo
                .add_remote("origin", &nostr_url(PUBKEY_B_HEX, "my-repo"))
                .unwrap();
            let resolved = resolve(&repo, Some(naddr(PUBKEY_A_HEX, "my-repo")))
                .await
                .unwrap();
            assert_eq!(resolved.coordinate.public_key, pk(PUBKEY_A_HEX));
            assert_eq!(resolved.source, RepoCoordinateSource::RepoArgNaddr);
            assert!(
                resolved.remote.is_none(),
                "a coordinate-only override must not borrow a disagreeing remote"
            );
        }

        #[tokio::test]
        async fn tier1_repo_arg_parses_as_nostr_url() {
            let (test_repo, repo) = setup_repo();
            test_repo
                .add_remote("origin", &nostr_url(PUBKEY_B_HEX, "my-repo"))
                .unwrap();
            let url = nostr_url(PUBKEY_A_HEX, "my-repo");
            for target in [url.replacen("nostr://", "grasp://", 1), url] {
                let resolved = resolve(&repo, Some(target)).await.unwrap();
                assert_eq!(resolved.coordinate.public_key, pk(PUBKEY_A_HEX));
                assert_eq!(resolved.source, RepoCoordinateSource::RepoArgNostrUrl);
            }
        }

        #[tokio::test]
        async fn tier1_repo_arg_invalid_returns_error() {
            let (_test_repo, repo) = setup_repo();

            let err = resolve(&repo, Some("not-a-remote-nor-naddr-nor-url".to_string()))
                .await
                .err()
                .unwrap();
            let msg = format!("{err}");
            assert!(
                msg.contains("--repo") && msg.contains("git remote -v"),
                "unexpected error: {msg}"
            );
        }

        #[tokio::test]
        async fn tier1_invalid_repo_arg_still_errors_in_interactive_mode() {
            let (_test_repo, repo) = setup_repo();
            let err = resolve_repo_coordinate_with_options(
                &repo,
                &RepoCoordinateResolutionOptions {
                    repo_override: Some("not-a-remote-nor-naddr-nor-url".to_string()),
                    interactive: true,
                },
            )
            .await
            .unwrap_err();

            assert!(
                err.to_string().contains("--repo"),
                "unexpected error: {err}"
            );
        }

        // ---- Tier 2: nostr.repo config ------------------------------------

        #[tokio::test]
        async fn explicit_broken_remote_preserves_resolution_failure() {
            let (test_repo, repo) = setup_repo();
            test_repo.add_remote("broken", "nostr://").unwrap();
            test_repo
                .add_remote("origin", &nostr_url(PUBKEY_A_HEX, "healthy"))
                .unwrap();
            let error = resolve(&repo, Some("broken".into())).await.unwrap_err();
            assert!(error.to_string().contains("Git remote \"broken\""));
            assert!(
                error.chain().count() > 1,
                "the parse failure must remain available"
            );
            let url_error = resolve(&repo, Some("nostr://".into())).await.unwrap_err();
            assert!(url_error.to_string().contains("URL supplied with `--repo`"));
            assert!(url_error.chain().count() > 1);
        }

        #[tokio::test]
        async fn invalid_override_does_not_echo_a_possible_secret() {
            let (_test_repo, repo) = setup_repo();
            let secret = nostr::prelude::Keys::generate()
                .secret_key()
                .to_bech32()
                .unwrap();
            let error = resolve(&repo, Some(secret.clone())).await.unwrap_err();
            assert!(!format!("{error:#}").contains(&secret));
            assert!(error.to_string().contains("git remote -v"));
        }

        #[tokio::test]
        async fn tier2_nostr_repo_config_wins_over_remotes() {
            let (test_repo, repo) = setup_repo();
            // Configure two disagreeing nostr:// remotes so that without
            // `nostr.repo` the resolver would either be ambiguous or pick
            // a remote.
            test_repo
                .add_remote("origin", &nostr_url(PUBKEY_B_HEX, "my-repo"))
                .unwrap();
            test_repo
                .add_remote("upstream", &nostr_url(PUBKEY_A_HEX, "my-repo"))
                .unwrap();
            // Explicit config → PUBKEY_A_HEX (upstream's coordinate).
            repo.save_git_config_item("nostr.repo", &naddr(PUBKEY_A_HEX, "my-repo"), false)
                .unwrap();

            let resolved = resolve(&repo, None).await.unwrap();
            assert_eq!(resolved.coordinate.public_key, pk(PUBKEY_A_HEX));
            assert_eq!(resolved.source, RepoCoordinateSource::NostrRepoConfig);
            let remote = get_nostr_remote_for_resolved_coordinate(&repo, &resolved)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                remote.name, "upstream",
                "downstream Git operations must use the remote matching nostr.repo"
            );
        }

        #[tokio::test]
        async fn tier2_invalid_nostr_repo_config_does_not_fall_through() {
            let (test_repo, repo) = setup_repo();
            test_repo
                .add_remote("origin", &nostr_url(PUBKEY_A_HEX, "my-repo"))
                .unwrap();
            repo.save_git_config_item("nostr.repo", "not-an-naddr", false)
                .unwrap();

            let err = resolve(&repo, None).await.unwrap_err();
            assert!(
                err.to_string()
                    .contains("git config --show-origin --get nostr.repo"),
                "unexpected error: {err}"
            );
        }

        #[tokio::test]
        async fn tier2_config_without_matching_remote_does_not_borrow_origin() {
            let (test_repo, repo) = setup_repo();
            test_repo
                .add_remote("origin", &nostr_url(PUBKEY_B_HEX, "my-repo"))
                .unwrap();
            repo.save_git_config_item("nostr.repo", &naddr(PUBKEY_A_HEX, "my-repo"), false)
                .unwrap();

            let resolved = resolve(&repo, None).await.unwrap();
            assert!(
                get_nostr_remote_for_resolved_coordinate(&repo, &resolved)
                    .await
                    .unwrap()
                    .is_none(),
                "downstream Git operations must not borrow a remote for another coordinate"
            );
        }

        // ---- Tier 3: tracked upstream remote ------------------------------

        #[tokio::test]
        async fn tier3_tracked_upstream_remote_wins_over_origin() {
            let (test_repo, repo) = setup_repo();
            // Two disagreeing nostr remotes: origin and upstream.
            test_repo
                .add_remote("origin", &nostr_url(PUBKEY_B_HEX, "my-repo"))
                .unwrap();
            test_repo
                .add_remote("upstream", &nostr_url(PUBKEY_A_HEX, "my-repo"))
                .unwrap();

            // Populate & make current branch track `upstream/main`.
            test_repo.populate().unwrap();
            // Create a matching upstream/main remote-tracking ref by copying
            // the local main ref.
            let head_oid = test_repo
                .git_repo
                .head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .id();
            test_repo
                .git_repo
                .reference(
                    "refs/remotes/upstream/main",
                    head_oid,
                    true,
                    "seed upstream/main for test",
                )
                .unwrap();
            // Set the local `main` branch to track `upstream/main`.
            {
                let mut branch = test_repo
                    .git_repo
                    .find_branch("main", git2::BranchType::Local)
                    .unwrap();
                branch.set_upstream(Some("upstream/main")).unwrap();
            }

            let resolved = resolve(&repo, None).await.unwrap();
            assert_eq!(resolved.coordinate.public_key, pk(PUBKEY_A_HEX));
            assert_eq!(
                resolved.source,
                RepoCoordinateSource::TrackedUpstreamRemote("upstream".to_string())
            );
        }

        #[tokio::test]
        async fn tier3_configured_remote_wins_without_remote_tracking_ref() {
            let (test_repo, repo) = setup_repo();
            test_repo
                .add_remote("origin", &nostr_url(PUBKEY_B_HEX, "my-repo"))
                .unwrap();
            test_repo
                .add_remote("upstream", &nostr_url(PUBKEY_A_HEX, "my-repo"))
                .unwrap();

            test_repo.populate().unwrap();
            let mut config = test_repo.git_repo.config().unwrap();
            config.set_str("branch.main.remote", "upstream").unwrap();
            config
                .set_str("branch.main.merge", "refs/heads/main")
                .unwrap();
            assert!(
                test_repo
                    .git_repo
                    .find_reference("refs/remotes/upstream/main")
                    .is_err(),
                "regression setup must not create the remote-tracking ref"
            );

            let resolved = resolve(&repo, None).await.unwrap();
            assert_eq!(resolved.coordinate.public_key, pk(PUBKEY_A_HEX));
            assert_eq!(
                resolved.source,
                RepoCoordinateSource::TrackedUpstreamRemote("upstream".to_string())
            );
        }

        #[tokio::test]
        async fn tier3_tracked_upstream_remote_name_with_slash_wins_over_origin() {
            let (test_repo, repo) = setup_repo();
            test_repo
                .add_remote("origin", &nostr_url(PUBKEY_B_HEX, "my-repo"))
                .unwrap();
            test_repo
                .add_remote("team/upstream", &nostr_url(PUBKEY_A_HEX, "my-repo"))
                .unwrap();

            test_repo.populate().unwrap();
            let head_oid = test_repo
                .git_repo
                .head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .id();
            test_repo
                .git_repo
                .reference(
                    "refs/remotes/team/upstream/main",
                    head_oid,
                    true,
                    "seed team/upstream/main for test",
                )
                .unwrap();
            let mut branch = test_repo
                .git_repo
                .find_branch("main", git2::BranchType::Local)
                .unwrap();
            branch.set_upstream(Some("team/upstream/main")).unwrap();

            let resolved = resolve(&repo, None).await.unwrap();
            assert_eq!(resolved.coordinate.public_key, pk(PUBKEY_A_HEX));
            assert_eq!(
                resolved.source,
                RepoCoordinateSource::TrackedUpstreamRemote("team/upstream".to_string())
            );
        }

        // ---- Tier 4: origin remote ----------------------------------------

        #[tokio::test]
        async fn tier4_origin_wins_when_no_tracked_upstream() {
            let (test_repo, repo) = setup_repo();
            test_repo
                .add_remote("origin", &nostr_url(PUBKEY_A_HEX, "my-repo"))
                .unwrap();
            test_repo
                .add_remote("upstream", &nostr_url(PUBKEY_B_HEX, "my-repo"))
                .unwrap();

            let resolved = resolve(&repo, None).await.unwrap();
            assert_eq!(resolved.coordinate.public_key, pk(PUBKEY_A_HEX));
            assert_eq!(resolved.source, RepoCoordinateSource::OriginRemote);
        }

        // ---- Tier 5: sole remaining distinct coordinate -------------------

        #[tokio::test]
        async fn tier5_single_remaining_remote_wins() {
            let (test_repo, repo) = setup_repo();
            test_repo
                .add_remote("upstream", &nostr_url(PUBKEY_A_HEX, "my-repo"))
                .unwrap();

            let resolved = resolve(&repo, None).await.unwrap();
            assert_eq!(resolved.coordinate.public_key, pk(PUBKEY_A_HEX));
            assert_eq!(
                resolved.source,
                RepoCoordinateSource::SingleRemainingRemote("upstream".to_string())
            );
        }

        #[tokio::test]
        async fn tier5_multiple_remotes_same_coordinate_collapses_to_single() {
            let (test_repo, repo) = setup_repo();
            // Two remotes, SAME coordinate — must resolve unambiguously.
            test_repo
                .add_remote("upstream", &nostr_url(PUBKEY_A_HEX, "my-repo"))
                .unwrap();
            test_repo
                .add_remote("mirror", &nostr_url(PUBKEY_A_HEX, "my-repo"))
                .unwrap();

            let resolved = resolve(&repo, None).await.unwrap();
            assert_eq!(resolved.coordinate.public_key, pk(PUBKEY_A_HEX));
            // Deterministic representative: lex-first remote name ("mirror").
            assert_eq!(
                resolved.source,
                RepoCoordinateSource::SingleRemainingRemote("mirror".to_string())
            );
        }

        // ---- Ambiguity: multiple distinct coordinates, no --repo, no -i ---

        #[tokio::test]
        async fn ambiguous_multiple_remotes_no_origin_errors_by_default() {
            let (test_repo, repo) = setup_repo();
            test_repo
                .add_remote("upstream", &nostr_url(PUBKEY_A_HEX, "my-repo"))
                .unwrap();
            test_repo
                .add_remote("co", &nostr_url(PUBKEY_B_HEX, "my-repo"))
                .unwrap();

            let err = resolve(&repo, None).await.err().unwrap();
            let msg = format!("{err}");
            assert!(
                msg.contains("multiple nostr:// git remotes disagree")
                    && msg.contains("--repo")
                    && msg.contains("nostr.repo"),
                "unexpected error:\n{msg}"
            );
        }

        // ---- Regression: the exact incident that motivated this policy ---

        #[tokio::test]
        async fn regression_two_disagreeing_remotes_no_config_no_origin_errors() {
            // Recreates the amethyst NIP-05 Namecoin PR mis-target incident:
            // - `nostr` remote → maintainer A (canonical)
            // - `origin` remote → maintainer B (fork)
            // - no nostr.repo, no tracked-upstream ambiguity resolver
            // With the pre-fix HashMap-random-first-wins logic, either
            // could have been picked. With the new policy, `origin` (tier 4)
            // is chosen when it is nostr://; here we deliberately name the
            // remotes such that neither tier 3 nor 4 matches.
            let (test_repo, repo) = setup_repo();
            test_repo
                .add_remote("nostr", &nostr_url(PUBKEY_A_HEX, "amethyst"))
                .unwrap();
            test_repo
                .add_remote("co-maintainer", &nostr_url(PUBKEY_B_HEX, "amethyst"))
                .unwrap();

            let err = resolve(&repo, None).await.err().unwrap();
            let msg = format!("{err}");
            assert!(
                msg.contains("multiple nostr:// git remotes disagree"),
                "expected ambiguity error, got:\n{msg}"
            );
        }
    }
}
