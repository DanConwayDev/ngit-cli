use std::{
    collections::HashSet,
    fs::{self, create_dir, create_dir_all, remove_dir},
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use nostr::prelude::{
    Event, EventBuilder, Kind, PublicKey, RelayUrl, SingleLetterTag, Timestamp, ToBech32, Url,
    event::{FinalizeUnsignedEvent, Tag},
};
use serde::{self, Deserialize, Serialize};
use tempfile::NamedTempFile;

#[cfg(not(test))]
use crate::client::Client;
#[cfg(test)]
use crate::client::MockConnect;
#[cfg(not(test))]
use crate::{client::save_event_in_global_cache, get_dirs};
use crate::{
    client::{
        Connect, RelayProgressReporter, finish_fetch_progress, get_event_from_global_cache,
        sign_draft_event,
    },
    git_events::{KIND_PRIVATE_GIT_RELAY_LIST, KIND_USER_GRASP_LIST},
    output_mode::is_verbose,
};

const PRIVATE_RELAY_LIST_UPDATE_ATTEMPTS: usize = 3;
const PRIVATE_RELAY_LIST_LOCK_WAIT: Duration = Duration::from_secs(60);
const PRIVATE_RELAY_LIST_STALE_LOCK_AGE: Duration = Duration::from_secs(30 * 60);
const PRIVATE_RELAY_LIST_CACHE_DIR: &str = "private-git-relay-lists";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct UserRef {
    pub public_key: PublicKey,
    pub metadata: UserMetadata,
    pub relays: UserRelays,
    pub grasp_list: UserGraspList,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct UserMetadata {
    pub name: String,
    pub created_at: Timestamp,
    pub nip05: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct UserRelays {
    pub relays: Vec<UserRelayRef>,
    pub created_at: Timestamp,
}

impl UserRelays {
    pub fn write(&self) -> Vec<String> {
        self.relays
            .iter()
            .filter(|r| r.write)
            .map(|r| r.url.clone())
            .collect()
    }
    pub fn read(&self) -> Vec<String> {
        self.relays
            .iter()
            .filter(|r| r.read)
            .map(|r| r.url.clone())
            .collect()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct UserGraspList {
    /// Cached predecessor for ordering subsequent publications.
    #[serde(skip)]
    pub source_event: Option<Event>,
    pub urls: Vec<Url>,
    pub created_at: Timestamp,
}

impl UserGraspList {
    pub async fn to_event(
        &mut self,
        signer: &Arc<crate::NgitSigner>,
    ) -> Result<nostr::prelude::Event> {
        // Public relay lists advance by timestamp without adding mining tags.
        let now = Timestamp::now();
        let created_at =
            crate::event_ordering::strictly_later_timestamp(self.source_event.as_ref(), now)?
                .unwrap_or(now);
        let event = sign_draft_event(
            nostr::prelude::EventBuilder::new(KIND_USER_GRASP_LIST, "")
                .tags(
                    self.urls
                        .iter()
                        .map(|url| Tag::parse(["g", url.as_ref()]).unwrap())
                        .collect::<Vec<_>>(),
                )
                .custom_created_at(created_at)
                .finalize_unsigned(signer.get_public_key().await?),
            signer,
            "user grasp list".to_string(),
        )
        .await?;
        self.created_at = event.created_at;
        self.source_event = Some(event.clone());
        Ok(event)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PrivateGitRelayList {
    pub relays: Vec<RelayUrl>,
    pub created_at: Timestamp,
    #[serde(skip)]
    source_event: Option<Event>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrivateGitRelayDiscovery {
    Available(Vec<RelayUrl>),
    Absent,
    Unavailable(String),
}

impl PrivateGitRelayDiscovery {
    pub fn relays(&self) -> &[RelayUrl] {
        match self {
            Self::Available(relays) => relays,
            Self::Absent | Self::Unavailable(_) => &[],
        }
    }

    pub fn requires_repository_only_probe(&self) -> bool {
        matches!(self, Self::Available(relays) if !relays.is_empty())
    }
}

/// Why a kind-10318 event could not be decoded into a private Git relay list.
///
/// The distinction matters when walking candidate events from newest to
/// oldest: an `Invalid` event may be skipped so an older valid list can be
/// found, but a `Signer` failure (a NIP-46 bunker timeout, a refused
/// nip44_decrypt) leaves the state of the list unknown and must never be
/// treated as "no list exists".
#[derive(Debug)]
enum PrivateGitRelayListDecodeError {
    /// The event is structurally not a usable private git relay list.
    Invalid(anyhow::Error),
    /// The signer failed before the list content could be established.
    Signer(anyhow::Error),
}

impl PrivateGitRelayListDecodeError {
    fn into_error(self) -> anyhow::Error {
        match self {
            Self::Invalid(error) | Self::Signer(error) => error,
        }
    }
}

impl PrivateGitRelayList {
    pub fn new(relays: Vec<RelayUrl>) -> Result<Self> {
        Ok(Self {
            relays: validate_and_dedupe_private_git_relays(relays)?,
            created_at: Timestamp::from(0),
            source_event: None,
        })
    }

    pub async fn to_event(&mut self, signer: &Arc<crate::NgitSigner>) -> Result<Event> {
        Ok(self.sign_with_plaintext(signer).await?.0)
    }

    async fn sign_with_plaintext(
        &mut self,
        signer: &Arc<crate::NgitSigner>,
    ) -> Result<(Event, String)> {
        self.relays = validate_and_dedupe_private_git_relays(self.relays.clone())?;
        let private_items = self
            .relays
            .iter()
            .map(|relay| vec!["g".to_string(), relay.to_string()])
            .collect::<Vec<_>>();
        let plaintext = serde_json::to_string(&private_items)
            .context("failed to encode private git relay list")?;
        let public_key = signer.get_public_key().await?;
        let content = signer
            .nip44_encrypt(&public_key, &plaintext)
            .await
            .context("failed to encrypt private git relay list")?;
        // Kind 10318 forbids public tags, including ordering nonces. Its
        // replacements always advance by timestamp, so no ID mining is needed.
        let now = Timestamp::now();
        let created_at =
            crate::event_ordering::strictly_later_timestamp(self.source_event.as_ref(), now)?
                .unwrap_or(now);
        let event = sign_draft_event(
            EventBuilder::new(KIND_PRIVATE_GIT_RELAY_LIST, content)
                .custom_created_at(created_at)
                .finalize_unsigned(public_key),
            signer,
            "private git relay list".to_string(),
        )
        .await?;
        self.created_at = event.created_at;
        self.source_event = Some(event.clone());
        Ok((event, plaintext))
    }

    pub async fn from_event(event: &Event, signer: &Arc<crate::NgitSigner>) -> Result<Self> {
        Self::from_event_classified(event, signer)
            .await
            .map_err(PrivateGitRelayListDecodeError::into_error)
    }

    async fn from_event_classified(
        event: &Event,
        signer: &Arc<crate::NgitSigner>,
    ) -> Result<Self, PrivateGitRelayListDecodeError> {
        Self::from_event_with_cache_dir(event, signer, private_list_cache_dir().as_deref()).await
    }

    async fn from_event_with_cache_dir(
        event: &Event,
        signer: &Arc<crate::NgitSigner>,
        cache_dir: Option<&Path>,
    ) -> Result<Self, PrivateGitRelayListDecodeError> {
        use PrivateGitRelayListDecodeError::{Invalid, Signer};
        if event.kind != KIND_PRIVATE_GIT_RELAY_LIST {
            return Err(Invalid(anyhow::anyhow!(
                "event is not a private git relay list"
            )));
        }
        event
            .verify()
            .context("invalid private git relay list event")
            .map_err(Invalid)?;
        let public_key = signer
            .get_public_key()
            .await
            .context("signer failed to provide a public key for the private git relay list")
            .map_err(Signer)?;
        if event.pubkey != public_key {
            return Err(Invalid(anyhow::anyhow!(
                "private git relay list was not authored by the signer"
            )));
        }
        if !event.tags.is_empty() {
            return Err(Invalid(anyhow::anyhow!(
                "private git relay list must not contain public tags"
            )));
        }

        if let Some(cache_dir) = cache_dir {
            if let Ok(Some(plaintext)) = read_cached_private_git_relay_list(cache_dir, event) {
                if let Ok(list) = Self::from_plaintext(event, &plaintext) {
                    return Ok(list);
                }
            }
        }
        let plaintext = signer
            .nip44_decrypt(&event.pubkey, &event.content)
            .await
            .context("failed to decrypt private git relay list")
            .map_err(Signer)?;
        let list = Self::from_plaintext(event, &plaintext).map_err(Invalid)?;
        cache_private_list_plaintext(cache_dir, event, &plaintext);
        Ok(list)
    }

    fn from_plaintext(event: &Event, plaintext: &str) -> Result<Self> {
        let items: Vec<Vec<String>> = serde_json::from_str(plaintext)
            .context("private git relay list content is not a JSON array")?;
        let mut relays = Vec::with_capacity(items.len());
        for item in items {
            let [tag, relay] = item.as_slice() else {
                bail!("private git relay list items must be two-element arrays");
            };
            if tag != "g" {
                bail!("private git relay list items must be g tags");
            }
            relays.push(
                RelayUrl::parse(relay)
                    .with_context(|| format!("invalid private git relay URL: {relay}"))?,
            );
        }

        Ok(Self {
            relays: validate_and_dedupe_private_git_relays(relays)?,
            created_at: event.created_at,
            source_event: Some(event.clone()),
        })
    }
}

fn private_list_cache_dir() -> Option<PathBuf> {
    #[cfg(test)]
    let cache_dir: Option<PathBuf> = None;
    #[cfg(not(test))]
    let cache_dir = get_dirs()
        .ok()
        .map(|dirs| dirs.cache_dir().join(PRIVATE_RELAY_LIST_CACHE_DIR));
    cache_dir
}

fn cache_private_list_plaintext(cache_dir: Option<&Path>, event: &Event, plaintext: &str) {
    if let Some(cache_dir) = cache_dir {
        if let Err(error) = write_cached_private_git_relay_list(cache_dir, event, plaintext) {
            if crate::output_mode::is_verbose() {
                eprintln!("nostr: failed to cache decrypted private Git relay list: {error:#}");
            }
        }
    }
}

/// Cache entries are namespaced by author so lifecycle operations for one
/// account cannot disturb another account's entries in the shared directory.
fn private_git_relay_list_cache_file_name(event: &Event) -> String {
    format!("{}-{}.json", event.pubkey.to_hex(), event.id.to_hex())
}

fn private_git_relay_list_cache_path(cache_dir: &Path, event: &Event) -> PathBuf {
    cache_dir.join(private_git_relay_list_cache_file_name(event))
}

fn read_cached_private_git_relay_list(cache_dir: &Path, event: &Event) -> Result<Option<String>> {
    let path = private_git_relay_list_cache_path(cache_dir, event);
    match fs::read_to_string(&path) {
        Ok(plaintext) => Ok(Some(plaintext)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error)
            .with_context(|| format!("failed to read private relay-list cache {}", path.display())),
    }
}

/// Without unix permission tightening (0o700 directory, 0o600 files) we
/// refuse to persist decrypted plaintext at all: decryption still works, the
/// result is simply not cached.
#[cfg(not(unix))]
fn write_cached_private_git_relay_list(
    _cache_dir: &Path,
    _event: &Event,
    _plaintext: &str,
) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn write_cached_private_git_relay_list(
    cache_dir: &Path,
    event: &Event,
    plaintext: &str,
) -> Result<()> {
    if !cache_dir.exists() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(cache_dir).with_context(|| {
            format!(
                "failed to create private relay-list cache {}",
                cache_dir.display()
            )
        })?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(cache_dir, fs::Permissions::from_mode(0o700)).with_context(|| {
            format!(
                "failed to secure private relay-list cache {}",
                cache_dir.display()
            )
        })?;
    }

    let path = private_git_relay_list_cache_path(cache_dir, event);
    let mut temporary = NamedTempFile::new_in(cache_dir).with_context(|| {
        format!(
            "failed to create a temporary private relay-list cache file in {}",
            cache_dir.display()
        )
    })?;
    temporary
        .write_all(plaintext.as_bytes())
        .and_then(|()| temporary.as_file().sync_all())
        .with_context(|| {
            format!(
                "failed to write private relay-list cache {}",
                path.display()
            )
        })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .with_context(|| {
                format!(
                    "failed to secure private relay-list cache {}",
                    path.display()
                )
            })?;
    }
    temporary
        .persist(&path)
        .map_err(|error| error.error)
        .with_context(|| {
            format!(
                "failed to replace private relay-list cache {}",
                path.display()
            )
        })?;
    remove_superseded_private_git_relay_list_cache_entries(cache_dir, event);
    #[cfg(unix)]
    fs::File::open(cache_dir)
        .and_then(|directory| directory.sync_all())
        .with_context(|| {
            format!(
                "failed to sync private relay-list cache {}",
                cache_dir.display()
            )
        })?;
    Ok(())
}

/// The cache is keyed by concrete event id, so a superseded list (for
/// example one that still named a since-removed sensitive relay) would
/// otherwise remain on disk indefinitely. Removal is best-effort and only
/// touches entries belonging to the event's author; other accounts share the
/// directory.
#[cfg(unix)]
fn remove_superseded_private_git_relay_list_cache_entries(cache_dir: &Path, event: &Event) {
    let keep = private_git_relay_list_cache_file_name(event);
    let prefix = format!("{}-", event.pubkey.to_hex());
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.starts_with(&prefix) && name != keep {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Best-effort removal of every cached decrypted private Git relay list.
/// Logout and forget-keys call this so decrypted plaintext does not outlive
/// the credentials that produced it.
pub fn wipe_private_git_relay_list_cache() -> Result<()> {
    #[cfg(test)]
    {
        // The library's own tests must never touch the real user cache; they
        // exercise `wipe_private_git_relay_list_cache_dir` directly.
        Ok(())
    }
    #[cfg(not(test))]
    {
        wipe_private_git_relay_list_cache_dir(
            &get_dirs()?.cache_dir().join(PRIVATE_RELAY_LIST_CACHE_DIR),
        )
    }
}

fn wipe_private_git_relay_list_cache_dir(cache_dir: &Path) -> Result<()> {
    match fs::remove_dir_all(cache_dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| {
            format!(
                "failed to remove private relay-list cache {}",
                cache_dir.display()
            )
        }),
    }
}

/// Fetch and decrypt the newest valid private Git relay list from the user's
/// ordinary discovery relays.
pub async fn fetch_private_git_relay_list<C: Connect + Sync>(
    client: &C,
    relays: Vec<String>,
    signer: &Arc<crate::NgitSigner>,
) -> Result<Option<PrivateGitRelayList>> {
    if relays.is_empty() {
        bail!("no normal relay is available for private Git relay discovery");
    }
    let public_key = signer.get_public_key().await?;
    let mut events = client
        .get_events(
            relays,
            vec![
                nostr::prelude::Filter::new()
                    .kind(KIND_PRIVATE_GIT_RELAY_LIST)
                    .author(public_key)
                    .limit(10),
            ],
        )
        .await?;
    events.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    for event in events {
        match PrivateGitRelayList::from_event_classified(&event, signer).await {
            Ok(list) => {
                #[cfg(not(test))]
                let _ = save_event_in_global_cache(None, &event).await;
                return Ok(Some(list));
            }
            // A structurally unusable event is skipped so an older valid
            // list can still be found.
            Err(PrivateGitRelayListDecodeError::Invalid(_)) => {}
            // A signer/decrypt failure leaves the list state unknown; it
            // must never be reported as an absent list.
            Err(PrivateGitRelayListDecodeError::Signer(error)) => return Err(error),
        }
    }
    Ok(None)
}

/// Discover the account's private Git relays without treating a discovery
/// outage as proof that the list is absent.
pub async fn discover_private_git_relay_list<C: Connect + Sync>(
    client: &C,
    relays: Vec<String>,
    signer: &Arc<crate::NgitSigner>,
) -> PrivateGitRelayDiscovery {
    let discovery = match fetch_private_git_relay_list(client, relays, signer).await {
        Ok(Some(list)) if list.relays.is_empty() => PrivateGitRelayDiscovery::Absent,
        Ok(Some(list)) => PrivateGitRelayDiscovery::Available(list.relays),
        Ok(None) => match cached_private_git_relay_list(signer, None).await {
            Ok(Some(list)) if list.relays.is_empty() => PrivateGitRelayDiscovery::Absent,
            Ok(Some(list)) => PrivateGitRelayDiscovery::Available(list.relays),
            Ok(None) | Err(_) => PrivateGitRelayDiscovery::Absent,
        },
        Err(error) => match cached_private_git_relay_list(signer, None).await {
            Ok(Some(list)) if list.relays.is_empty() => PrivateGitRelayDiscovery::Absent,
            Ok(Some(list)) => PrivateGitRelayDiscovery::Available(list.relays),
            Ok(None) | Err(_) => PrivateGitRelayDiscovery::Unavailable(error.to_string()),
        },
    };
    register_private_git_relay_discovery(client, &discovery);
    discovery
}

/// Resolve private Git relay discovery after a combined account fetch has
/// already populated the encrypted kind-10318 event cache.
async fn discover_private_git_relay_list_from_cache<C: Connect + Sync>(
    client: &C,
    signer: &Arc<crate::NgitSigner>,
    git_repo_path: Option<&Path>,
) -> PrivateGitRelayDiscovery {
    let discovery = match cached_private_git_relay_list(signer, git_repo_path).await {
        Ok(Some(list)) if list.relays.is_empty() => PrivateGitRelayDiscovery::Absent,
        Ok(Some(list)) => PrivateGitRelayDiscovery::Available(list.relays),
        Ok(None) => PrivateGitRelayDiscovery::Absent,
        Err(error) => PrivateGitRelayDiscovery::Unavailable(error.to_string()),
    };
    register_private_git_relay_discovery(client, &discovery);
    discovery
}

fn register_private_git_relay_discovery<C: Connect + Sync>(
    client: &C,
    discovery: &PrivateGitRelayDiscovery,
) {
    if let PrivateGitRelayDiscovery::Available(relays) = discovery {
        // Decrypting kind 10318 is the trusted signal that these URLs are
        // account-private repository relays. The caller acquired `signer` to
        // decrypt the event before this classification is installed.
        client.nip42_register_private_repo_relays(relays.clone());
    }
}

async fn cached_private_git_relay_list(
    signer: &Arc<crate::NgitSigner>,
    git_repo_path: Option<&Path>,
) -> Result<Option<PrivateGitRelayList>> {
    #[cfg(test)]
    {
        let _ = (signer, git_repo_path);
        Ok(None)
    }
    #[cfg(not(test))]
    {
        let public_key = signer.get_public_key().await?;
        let events = get_event_from_global_cache(
            git_repo_path,
            vec![
                nostr::prelude::Filter::new()
                    .kind(KIND_PRIVATE_GIT_RELAY_LIST)
                    .author(public_key),
            ],
        )
        .await?;
        newest_valid_private_git_relay_list(events, signer).await
    }
}

/// Read only plaintext already cached for the newest known account list.
/// This path deliberately takes a public key, not a signer: cache misses
/// must never turn an initial repository lookup into a decryption request.
pub async fn cached_private_git_relay_discovery(
    git_repo_path: Option<&Path>,
    public_key: &PublicKey,
) -> PrivateGitRelayDiscovery {
    #[cfg(test)]
    {
        let _ = (git_repo_path, public_key);
        PrivateGitRelayDiscovery::Absent
    }
    #[cfg(not(test))]
    {
        let Ok(dirs) = get_dirs() else {
            return PrivateGitRelayDiscovery::Absent;
        };
        let events = get_event_from_global_cache(
            git_repo_path,
            vec![
                nostr::prelude::Filter::new()
                    .kind(KIND_PRIVATE_GIT_RELAY_LIST)
                    .author(*public_key),
            ],
        )
        .await
        .unwrap_or_default();
        plaintext_private_git_relay_list(
            events,
            public_key,
            &dirs.cache_dir().join(PRIVATE_RELAY_LIST_CACHE_DIR),
        )
        .filter(|list| !list.relays.is_empty())
        .map_or(PrivateGitRelayDiscovery::Absent, |list| {
            PrivateGitRelayDiscovery::Available(list.relays)
        })
    }
}

fn plaintext_private_git_relay_list(
    events: Vec<Event>,
    public_key: &PublicKey,
    cache_dir: &Path,
) -> Option<PrivateGitRelayList> {
    let event = events
        .iter()
        .filter(|event| {
            event.pubkey == *public_key
                && event.kind == KIND_PRIVATE_GIT_RELAY_LIST
                && event.tags.is_empty()
                && event.verify().is_ok()
        })
        .max_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| right.id.cmp(&left.id))
        })?;
    // Never revive an older list when a newer event has no cached plaintext.
    let plaintext = read_cached_private_git_relay_list(cache_dir, event).ok()??;
    PrivateGitRelayList::from_plaintext(event, &plaintext).ok()
}

/// Select the NIP-01 winner among candidate kind-10318 events, skipping
/// structurally invalid events but propagating signer/decrypt failures.
async fn newest_valid_private_git_relay_list(
    mut events: Vec<Event>,
    signer: &Arc<crate::NgitSigner>,
) -> Result<Option<PrivateGitRelayList>> {
    events.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    for event in events {
        match PrivateGitRelayList::from_event_classified(&event, signer).await {
            Ok(list) => return Ok(Some(list)),
            Err(PrivateGitRelayListDecodeError::Invalid(_)) => {}
            Err(PrivateGitRelayListDecodeError::Signer(error)) => return Err(error),
        }
    }
    Ok(None)
}

/// Add private relay-list entries to a repository coordinate and report
/// whether private discovery should be attempted before public discovery.
pub fn add_private_git_relay_hints(
    coordinate: &mut nostr::nips::nip19::Nip19Coordinate,
    relays: &[RelayUrl],
) -> bool {
    for relay in relays {
        if !coordinate.relays.contains(relay) {
            coordinate.relays.push(relay.clone());
        }
    }
    !relays.is_empty()
}

/// Publish an updated private Git relay list to the user's ordinary relays.
///
/// This list is account-scoped rather than repository-related, so GRASP-08
/// permits publishing it to the user's normal discovery relays.
pub async fn publish_private_git_relay_list<C: Connect + Sync>(
    client: &C,
    repository_relays: &[RelayUrl],
    user_ref: &UserRef,
    signer: &Arc<crate::NgitSigner>,
) -> Result<()> {
    let public_key = signer.get_public_key().await?;
    let _lock = PrivateRelayListUpdateLock::acquire(&public_key).await?;
    let mut discovery_relays = user_ref.relays.read();
    for relay in user_ref.relays.write() {
        if !discovery_relays.contains(&relay) {
            discovery_relays.push(relay);
        }
    }
    if discovery_relays.is_empty() {
        discovery_relays.extend(client.get_relay_default_set().iter().cloned());
    }
    let write_relays = {
        let configured = user_ref.relays.write();
        if configured.is_empty() {
            discovery_relays.clone()
        } else {
            configured
        }
    };
    for attempt in 0..PRIVATE_RELAY_LIST_UPDATE_ATTEMPTS {
        let mut private_relays =
            read_private_relay_list_replacement_base(client, &write_relays, public_key, signer)
                .await?
                .unwrap_or(PrivateGitRelayList::new(vec![])?);
        let original_len = private_relays.relays.len();
        for relay in repository_relays {
            if !private_relays.relays.contains(relay) {
                private_relays.relays.push(relay.clone());
            }
        }

        if private_relays.relays.len() != original_len {
            publish_changed_private_relay_list(
                client,
                &write_relays,
                &mut private_relays,
                signer,
                private_list_cache_dir().as_deref(),
            )
            .await?;
        } else if attempt == 0 {
            // On a retry a discovery relay already returned a conflicting list.
            // Recheck convergence below even if the outbox has our entries.
            #[cfg(not(test))]
            if let Some(event) = private_relays.source_event.as_ref() {
                let _ = save_event_in_global_cache(None, event).await;
            }
            return Ok(());
        }

        let canonical = fetch_private_git_relay_list(client, discovery_relays.clone(), signer)
            .await
            .context("failed to verify the updated private Git relay list")?;
        if canonical.as_ref().is_some_and(|list| {
            repository_relays
                .iter()
                .all(|relay| list.relays.contains(relay))
        }) {
            return Ok(());
        }
        if attempt + 1 == PRIVATE_RELAY_LIST_UPDATE_ATTEMPTS {
            break;
        }
    }
    bail!(
        "private Git relay list did not converge after {PRIVATE_RELAY_LIST_UPDATE_ATTEMPTS} attempts"
    )
}

async fn publish_changed_private_relay_list<C: Connect + Sync>(
    client: &C,
    write_relays: &[String],
    list: &mut PrivateGitRelayList,
    signer: &Arc<crate::NgitSigner>,
    cache_dir: Option<&Path>,
) -> Result<()> {
    let (event, plaintext) = list.sign_with_plaintext(signer).await?;
    let mut published = false;
    let mut last_error = None;
    for relay in write_relays {
        match client
            .send_event_to(None, relay, event.clone())
            .await
            .with_context(|| format!("failed to publish private relay list to {relay}"))
        {
            Ok(_) => published = true,
            Err(error) => last_error = Some(error),
        }
    }
    if !published {
        return Err(last_error.unwrap_or_else(|| {
            anyhow::anyhow!("no normal discovery relay is available for the private relay list")
        }));
    }
    cache_private_list_plaintext(cache_dir, &event, &plaintext);
    Ok(())
}

/// Read the current private Git relay list from the relays the replacement
/// will be published to, refusing to proceed unless at least one of them was
/// read successfully.
///
/// The events returned by these same per-relay reads are the replacement
/// base. A separate base fetch would let a write relay die between the
/// reachability check and the fetch — or let a reachable-but-empty relay mask
/// the canonical one — and reintroduce the clobber this guard exists to
/// prevent.
async fn read_private_relay_list_replacement_base<C: Connect + Sync>(
    client: &C,
    write_relays: &[String],
    public_key: PublicKey,
    signer: &Arc<crate::NgitSigner>,
) -> Result<Option<PrivateGitRelayList>> {
    if write_relays.is_empty() {
        bail!("no normal relay is available for the private relay list");
    }
    let relay_urls = write_relays
        .iter()
        .map(|relay| {
            RelayUrl::parse(relay)
                .with_context(|| format!("invalid private relay-list write relay URL: {relay}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let progress_reporter = RelayProgressReporter::fetching();
    let results = client
        .get_events_per_relay(
            relay_urls,
            vec![
                nostr::prelude::Filter::new()
                    .kind(KIND_PRIVATE_GIT_RELAY_LIST)
                    .author(public_key)
                    .limit(10),
            ],
            progress_reporter.handle(),
        )
        .await
        .context("failed to read the private Git relay list from its write relays")?;
    progress_reporter.finish(
        results.iter().any(Result::is_err),
        !results.is_empty() && results.iter().all(Result::is_err),
        None,
    )?;
    if !results.iter().any(Result::is_ok) {
        let errors = results
            .iter()
            .filter_map(|result| result.as_ref().err())
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        bail!(
            "refusing to replace the private Git relay list because none of its write relays were read successfully{}",
            if errors.is_empty() {
                String::new()
            } else {
                format!(": {errors}")
            }
        );
    }
    let events = results
        .into_iter()
        .filter_map(Result::ok)
        .flatten()
        .collect::<Vec<_>>();
    newest_valid_private_git_relay_list(events, signer)
        .await
        .context("failed to load the existing private Git relay list")
}

struct PrivateRelayListUpdateLock {
    path: PathBuf,
}

impl PrivateRelayListUpdateLock {
    async fn acquire(public_key: &PublicKey) -> Result<Self> {
        #[cfg(test)]
        let cache_dir = std::env::temp_dir().join("ngit-private-relay-list-test-locks");
        #[cfg(not(test))]
        let cache_dir = get_dirs()?.cache_dir().to_path_buf();
        create_dir_all(&cache_dir)
            .with_context(|| format!("failed to create cache directory {}", cache_dir.display()))?;
        let path = cache_dir.join(format!(
            "private-git-relay-list-{}.lock",
            public_key.to_hex()
        ));
        let started = tokio::time::Instant::now();
        loop {
            match create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let stale = path
                        .metadata()
                        .and_then(|metadata| metadata.modified())
                        .ok()
                        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                        .is_some_and(|age| age > PRIVATE_RELAY_LIST_STALE_LOCK_AGE);
                    if stale {
                        take_over_stale_private_relay_list_lock(&path);
                        continue;
                    }
                    if started.elapsed() >= PRIVATE_RELAY_LIST_LOCK_WAIT {
                        bail!(
                            "timed out waiting for another private Git relay list update to finish"
                        );
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "failed to acquire private relay list lock {}",
                            path.display()
                        )
                    });
                }
            }
        }
    }
}

impl Drop for PrivateRelayListUpdateLock {
    fn drop(&mut self) {
        let _ = remove_dir(&self.path);
    }
}

/// Retire a stale lock without racing other would-be takers: rename it to a
/// unique name first, so at most one process wins the takeover, then remove
/// the renamed directory. Losers fall back to the ordinary acquisition loop.
fn take_over_stale_private_relay_list_lock(path: &Path) -> bool {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since_epoch| since_epoch.as_nanos());
    let takeover = path.with_extension(format!("stale-{}-{nanos}", std::process::id()));
    if fs::rename(path, &takeover).is_ok() {
        let _ = remove_dir(&takeover);
        true
    } else {
        false
    }
}

fn validate_and_dedupe_private_git_relays(relays: Vec<RelayUrl>) -> Result<Vec<RelayUrl>> {
    let mut deduped = Vec::with_capacity(relays.len());
    for relay in relays {
        if !deduped.contains(&relay) {
            deduped.push(relay);
        }
    }
    Ok(deduped)
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct UserRelayRef {
    pub url: String,
    pub read: bool,
    pub write: bool,
}

pub async fn get_user_details(
    public_key: &PublicKey,
    #[cfg(test)] client: Option<&MockConnect>,
    #[cfg(not(test))] client: Option<&Client>,
    git_repo_path: Option<&Path>,
    cache_only: bool,
    fetch_profile_updates: bool,
) -> Result<UserRef> {
    get_user_details_with_private_relay_lists(
        public_key,
        client,
        git_repo_path,
        cache_only,
        fetch_profile_updates,
        &HashSet::new(),
    )
    .await
}

async fn get_user_details_with_private_relay_lists<C: Connect + Sync>(
    public_key: &PublicKey,
    client: Option<&C>,
    git_repo_path: Option<&Path>,
    cache_only: bool,
    fetch_profile_updates: bool,
    private_relay_list_authors: &HashSet<PublicKey>,
) -> Result<UserRef> {
    if let Ok(user_ref) = get_user_ref_from_cache(git_repo_path, public_key).await {
        if fetch_profile_updates {
            if let Some(client) = client {
                let term = console::Term::stderr();
                if is_verbose() {
                    term.write_line("searching for profile updates...")?;
                }
                let (reports, progress_reporter) = client
                    .fetch_all(
                        git_repo_path,
                        None,
                        &HashSet::from_iter(vec![*public_key]),
                        private_relay_list_authors,
                        false,
                    )
                    .await?;
                finish_fetch_progress(&reports, progress_reporter)?;
                return get_user_ref_from_cache(git_repo_path, public_key).await;
            }
        }
        Ok(user_ref)
    } else {
        // No cached profile found. Fall back to fetching from default relays
        // (bootstrapping).
        let empty = UserRef {
            public_key: public_key.to_owned(),
            metadata: extract_user_metadata(public_key, &[])?,
            relays: extract_user_relays(public_key, &[]),
            grasp_list: extract_user_grasp_list(public_key, &[]),
        };
        if cache_only {
            Ok(empty)
        } else if let Some(client) = client {
            let term = console::Term::stderr();
            if is_verbose() {
                term.write_line("searching for profile...")?;
            }
            let (reports, progress_reporter) = client
                .fetch_all(
                    git_repo_path,
                    None,
                    &HashSet::from_iter(vec![*public_key]),
                    private_relay_list_authors,
                    false,
                )
                .await?;
            finish_fetch_progress(&reports, progress_reporter)?;
            if let Ok(user_ref) = get_user_ref_from_cache(git_repo_path, public_key).await {
                Ok(user_ref)
            } else {
                Ok(empty)
            }
        } else {
            Ok(empty)
        }
    }
}

/// Refresh an account's public profile data and encrypted private Git relay
/// list in the same relay subscriptions, then resolve the private list from
/// the freshly populated cache.
pub async fn refresh_user_and_private_git_relays<C: Connect + Sync>(
    public_key: &PublicKey,
    client: &C,
    git_repo_path: Option<&Path>,
    signer: &Arc<crate::NgitSigner>,
) -> Result<(UserRef, PrivateGitRelayDiscovery)> {
    let private_relay_list_authors = HashSet::from_iter([*public_key]);
    let user_ref = get_user_details_with_private_relay_lists(
        public_key,
        Some(client),
        git_repo_path,
        false,
        true,
        &private_relay_list_authors,
    )
    .await?;
    let private_discovery =
        discover_private_git_relay_list_from_cache(client, signer, git_repo_path).await;
    Ok((user_ref, private_discovery))
}

pub async fn get_user_ref_from_cache(
    git_repo_path: Option<&Path>,
    public_key: &PublicKey,
) -> Result<UserRef> {
    let filters = vec![
        nostr::prelude::Filter::default()
            .author(*public_key)
            .kind(Kind::Metadata),
        nostr::prelude::Filter::default()
            .author(*public_key)
            .kind(Kind::RelayList),
        nostr::prelude::Filter::default()
            .author(*public_key)
            .kind(KIND_USER_GRASP_LIST),
    ];

    let events = get_event_from_global_cache(git_repo_path, filters.clone()).await?;

    if events.is_empty() {
        bail!("no metadata and profile list in cache for selected public key");
    }
    Ok(UserRef {
        public_key: public_key.to_owned(),
        metadata: extract_user_metadata(public_key, &events)?,
        relays: extract_user_relays(public_key, &events),
        grasp_list: extract_user_grasp_list(public_key, &events),
    })
}

pub fn extract_user_metadata(
    public_key: &nostr::prelude::PublicKey,
    events: &[nostr::prelude::Event],
) -> Result<UserMetadata> {
    let event = events
        .iter()
        .filter(|e| e.kind.eq(&nostr::prelude::Kind::Metadata) && e.pubkey.eq(public_key))
        .max_by_key(|e| e.created_at);

    let metadata: Option<nostr::prelude::Metadata> = if let Some(event) = event {
        Some(
            nostr::prelude::Metadata::from_json(event.content.clone())
                .context("metadata cannot be found in kind 0 event content")?,
        )
    } else {
        None
    };

    Ok(UserMetadata {
        name: if let Some(metadata) = metadata.clone() {
            if let Some(n) = metadata.name {
                n
            } else if let Some(n) = metadata.custom.get("displayName") {
                // strip quote marks that custom.get() adds
                let binding = n.to_string();
                let mut chars = binding.chars();
                chars.next();
                chars.next_back();
                chars.as_str().to_string()
            } else if let Some(n) = metadata.display_name {
                n
            } else {
                public_key.to_bech32()?
            }
        } else {
            public_key.to_bech32()?
        },
        nip05: if let Some(metadata) = metadata {
            metadata.nip05
        } else {
            None
        },
        created_at: if let Some(event) = event {
            event.created_at
        } else {
            Timestamp::from(0)
        },
    })
}

pub fn extract_user_relays(
    public_key: &nostr::prelude::PublicKey,
    events: &[nostr::prelude::Event],
) -> UserRelays {
    let event = events
        .iter()
        .filter(|e| e.kind.eq(&nostr::prelude::Kind::RelayList) && e.pubkey.eq(public_key))
        .max_by_key(|e| e.created_at);

    UserRelays {
        relays: if let Some(event) = event {
            event
                .tags
                .iter()
                .filter(|t| {
                    t.as_slice().len() > 1
                        && t.single_letter_tag() == Some(SingleLetterTag::LOWERCASE_R)
                })
                .map(|t| UserRelayRef {
                    url: t.as_slice()[1].clone(),
                    read: t.as_slice().len() == 2 || t.as_slice()[2].eq("read"),
                    write: t.as_slice().len() == 2 || t.as_slice()[2].eq("write"),
                })
                .collect()
        } else {
            vec![]
        },
        created_at: if let Some(event) = event {
            event.created_at
        } else {
            Timestamp::from(0)
        },
    }
}

pub fn extract_user_grasp_list(
    public_key: &nostr::prelude::PublicKey,
    events: &[nostr::prelude::Event],
) -> UserGraspList {
    let event = crate::event_ordering::latest_event(
        events
            .iter()
            .filter(|e| e.kind.eq(&KIND_USER_GRASP_LIST) && e.pubkey.eq(public_key)),
    );

    UserGraspList {
        source_event: event.cloned(),
        urls: if let Some(event) = event {
            event
                .tags
                .iter()
                .filter_map(|t| {
                    if t.as_slice().len() > 1 && t.as_slice()[0] == "g" {
                        Url::parse(&t.as_slice()[1]).ok()
                    } else {
                        None
                    }
                })
                .collect()
        } else {
            vec![]
        },
        created_at: if let Some(event) = event {
            event.created_at
        } else {
            Timestamp::from(0)
        },
    }
}

#[cfg(test)]
mod private_git_relay_list_tests {
    use std::sync::Mutex;

    use nostr::prelude::{
        Keys,
        event::{FinalizeUnsignedEvent, SignEvent},
    };

    use super::*;

    fn test_signer() -> (Keys, Arc<crate::NgitSigner>) {
        let keys = Keys::generate();
        let signer = Arc::new(crate::NgitSigner::Keys(keys.clone()));
        (keys, signer)
    }

    #[tokio::test]
    async fn public_grasp_list_rapid_edits_advance_past_future_predecessor() {
        let (keys, signer) = test_signer();
        let future = Timestamp::from_secs(Timestamp::now().as_secs() + 3600);
        let predecessor = keys
            .sign_event(
                EventBuilder::new(KIND_USER_GRASP_LIST, "")
                    .custom_created_at(future)
                    .finalize_unsigned(keys.public_key()),
            )
            .unwrap();
        let mut list = extract_user_grasp_list(&keys.public_key(), &[predecessor]);
        for offset in 1..=3 {
            list.urls = vec![Url::parse(&format!("wss://grasp{offset}.example")).unwrap()];
            let event = list.to_event(&signer).await.unwrap();
            assert_eq!(event.created_at.as_secs(), future.as_secs() + offset);
            assert_eq!(list.source_event.as_ref(), Some(&event));
            assert_eq!(
                event.tags.as_slice(),
                &[Tag::parse(["g", list.urls[0].as_str()]).unwrap()]
            );
            assert!(event.verify().is_ok());
        }
    }

    #[test]
    fn public_grasp_list_reads_lower_id_on_timestamp_ties() {
        let (keys, _) = test_signer();
        let events: Vec<_> = ["wss://one.example", "wss://two.example"]
            .into_iter()
            .map(|url| {
                keys.sign_event(
                    EventBuilder::new(KIND_USER_GRASP_LIST, "")
                        .tag(Tag::parse(["g", url]).unwrap())
                        .custom_created_at(Timestamp::from_secs(10))
                        .finalize_unsigned(keys.public_key()),
                )
                .unwrap()
            })
            .collect();
        let expected = events.iter().min_by_key(|event| event.id).unwrap().clone();
        for candidates in [events.clone(), events.into_iter().rev().collect()] {
            let list = extract_user_grasp_list(&keys.public_key(), &candidates);
            assert_eq!(list.source_event.as_ref(), Some(&expected));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn plaintext_discovery_never_decrypts_or_revives_a_superseded_list() {
        let (keys, signer) = test_signer();
        let plaintext = r#"[["g","wss://private.example"]]"#;
        let event = private_list_event_with_plaintext(&keys, &signer, plaintext, vec![]).await;
        let cache = tempfile::tempdir().unwrap();
        assert!(
            plaintext_private_git_relay_list(vec![event.clone()], &keys.public_key(), cache.path())
                .is_none(),
            "an encrypted event without plaintext must remain a cache miss"
        );
        write_cached_private_git_relay_list(cache.path(), &event, plaintext).unwrap();
        let cached =
            plaintext_private_git_relay_list(vec![event.clone()], &keys.public_key(), cache.path())
                .unwrap();
        assert_eq!(
            cached.relays,
            vec![RelayUrl::parse("wss://private.example").unwrap()]
        );
        assert!(
            plaintext_private_git_relay_list(
                vec![event.clone()],
                &Keys::generate().public_key(),
                cache.path()
            )
            .is_none(),
            "another account must not reuse this plaintext"
        );
        let newer = keys
            .sign_event(
                EventBuilder::new(KIND_PRIVATE_GIT_RELAY_LIST, "undecryptable")
                    .custom_created_at(Timestamp::from(event.created_at.as_secs() + 1))
                    .finalize_unsigned(keys.public_key()),
            )
            .unwrap();
        assert!(
            plaintext_private_git_relay_list(vec![event, newer], &keys.public_key(), cache.path())
                .is_none(),
            "a newer encrypted event must invalidate the older cached locations"
        );
    }

    async fn private_list_event_with_plaintext(
        keys: &Keys,
        signer: &Arc<crate::NgitSigner>,
        plaintext: &str,
        tags: Vec<Tag>,
    ) -> Event {
        let content = signer
            .nip44_encrypt(&keys.public_key(), plaintext)
            .await
            .unwrap();
        keys.sign_event(
            EventBuilder::new(KIND_PRIVATE_GIT_RELAY_LIST, content)
                .tags(tags)
                .finalize_unsigned(keys.public_key()),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn private_git_relay_list_round_trips_without_public_urls() {
        let (_keys, signer) = test_signer();
        let relay_a = RelayUrl::parse("wss://private-a.example").unwrap();
        let relay_b = RelayUrl::parse("ws://private-b.example").unwrap();
        let mut list =
            PrivateGitRelayList::new(vec![relay_a.clone(), relay_b.clone(), relay_a.clone()])
                .unwrap();

        assert_eq!(list.relays, vec![relay_a.clone(), relay_b.clone()]);
        let event = list.to_event(&signer).await.unwrap();
        assert_eq!(event.kind, KIND_PRIVATE_GIT_RELAY_LIST);
        assert!(event.tags.is_empty());
        assert!(!event.content.contains(relay_a.as_str()));
        assert!(!event.content.contains(relay_b.as_str()));

        let decoded = PrivateGitRelayList::from_event(&event, &signer)
            .await
            .unwrap();
        assert_eq!(decoded.relays, vec![relay_a, relay_b]);
        assert_eq!(decoded.created_at, event.created_at);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn private_git_relay_list_cache_is_keyed_by_author_and_concrete_event_id() {
        let (keys, signer) = test_signer();
        let event = private_list_event_with_plaintext(
            &keys,
            &signer,
            r#"[["g","wss://encrypted.example"]]"#,
            vec![],
        )
        .await;
        let temporary = tempfile::tempdir().unwrap();
        let cache_dir = temporary.path().join(PRIVATE_RELAY_LIST_CACHE_DIR);

        let decrypted =
            PrivateGitRelayList::from_event_with_cache_dir(&event, &signer, Some(&cache_dir))
                .await
                .unwrap();
        assert_eq!(
            decrypted.relays,
            vec![RelayUrl::parse("wss://encrypted.example").unwrap()]
        );
        let cache_path = private_git_relay_list_cache_path(&cache_dir, &event);
        assert_eq!(
            cache_path.file_name().unwrap(),
            format!("{}-{}.json", event.pubkey.to_hex(), event.id.to_hex()).as_str()
        );

        write_cached_private_git_relay_list(
            &cache_dir,
            &event,
            r#"[["g","wss://cached.example"]]"#,
        )
        .unwrap();
        let cached =
            PrivateGitRelayList::from_event_with_cache_dir(&event, &signer, Some(&cache_dir))
                .await
                .unwrap();
        assert_eq!(
            cached.relays,
            vec![RelayUrl::parse("wss://cached.example").unwrap()],
            "a valid concrete-event cache entry must avoid decrypting again"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&cache_dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(cache_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn invalid_private_git_relay_list_cache_is_replaced_after_decryption() {
        let (keys, signer) = test_signer();
        let plaintext = r#"[["g","wss://private.example"]]"#;
        let event = private_list_event_with_plaintext(&keys, &signer, plaintext, vec![]).await;
        let temporary = tempfile::tempdir().unwrap();
        let cache_dir = temporary.path().join(PRIVATE_RELAY_LIST_CACHE_DIR);
        write_cached_private_git_relay_list(&cache_dir, &event, "not JSON").unwrap();

        let decoded =
            PrivateGitRelayList::from_event_with_cache_dir(&event, &signer, Some(&cache_dir))
                .await
                .unwrap();
        assert_eq!(
            decoded.relays,
            vec![RelayUrl::parse("wss://private.example").unwrap()]
        );
        assert_eq!(
            fs::read_to_string(private_git_relay_list_cache_path(&cache_dir, &event)).unwrap(),
            plaintext
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn published_private_relay_list_is_cached_before_readback() {
        let (keys, signer) = test_signer();
        let cache = tempfile::tempdir().unwrap();
        let mut list =
            PrivateGitRelayList::new(vec![RelayUrl::parse("wss://private.example").unwrap()])
                .unwrap();
        let mut client = <MockConnect as Default>::default();
        client
            .expect_send_event_to()
            .once()
            .return_once(|_, _, event| Ok(event.id));
        publish_changed_private_relay_list(
            &client,
            &["wss://outbox.example".to_string()],
            &mut list,
            &signer,
            Some(cache.path()),
        )
        .await
        .unwrap();

        let cached = plaintext_private_git_relay_list(
            vec![list.source_event.clone().unwrap()],
            &keys.public_key(),
            cache.path(),
        );
        assert_eq!(cached, Some(list));
    }

    #[tokio::test]
    async fn publishing_private_relay_list_adds_acceptance_relays() {
        let (keys, signer) = test_signer();
        let normal_relay = "wss://normal.example".to_string();
        let repository_relay = RelayUrl::parse("wss://group.example").unwrap();
        let user_ref = UserRef {
            public_key: keys.public_key(),
            metadata: UserMetadata {
                name: String::new(),
                created_at: Timestamp::from(0),
                nip05: None,
            },
            relays: UserRelays {
                relays: vec![UserRelayRef {
                    url: normal_relay.clone(),
                    read: true,
                    write: true,
                }],
                created_at: Timestamp::from(0),
            },
            grasp_list: UserGraspList {
                source_event: None,
                urls: vec![],
                created_at: Timestamp::from(0),
            },
        };

        let published = Arc::new(Mutex::new(None));
        let published_for_mock = published.clone();
        let published_for_fetch = published.clone();
        let mut client = <MockConnect as Default>::default();
        client
            .expect_get_events_per_relay()
            .once()
            .return_once(|_, _, _| Ok(vec![Ok(vec![])]));
        client.expect_get_events().once().returning(move |_, _| {
            Ok(published_for_fetch
                .lock()
                .unwrap()
                .clone()
                .into_iter()
                .collect())
        });
        client
            .expect_send_event_to()
            .once()
            .withf(move |path, relay, _| path.is_none() && relay == normal_relay)
            .return_once(move |_, _, event| {
                let id = event.id;
                *published_for_mock.lock().unwrap() = Some(event);
                Ok(id)
            });

        publish_private_git_relay_list(
            &client,
            std::slice::from_ref(&repository_relay),
            &user_ref,
            &signer,
        )
        .await
        .unwrap();

        let event = published.lock().unwrap().clone().unwrap();
        let decoded = PrivateGitRelayList::from_event(&event, &signer)
            .await
            .unwrap();
        assert_eq!(decoded.relays, std::slice::from_ref(&repository_relay));
        assert!(event.tags.is_empty());

        // Another repository using the same relay needs only the outbox read.
        let mut client = <MockConnect as Default>::default();
        client
            .expect_get_events_per_relay()
            .once()
            .return_once(move |_, _, _| Ok(vec![Ok(vec![event])]));
        publish_private_git_relay_list(&client, &[repository_relay], &user_ref, &signer)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn unavailable_private_relay_discovery_is_not_treated_as_absent() {
        let (_keys, signer) = test_signer();
        let mut client = <MockConnect as Default>::default();
        client
            .expect_get_events()
            .once()
            .return_once(|_, _| Err(anyhow::anyhow!("all discovery relays failed")));

        assert!(matches!(
            discover_private_git_relay_list(
                &client,
                vec!["wss://offline.example".to_string()],
                &signer,
            )
            .await,
            PrivateGitRelayDiscovery::Unavailable(error)
                if error.contains("all discovery relays failed")
        ));
    }

    #[tokio::test]
    async fn publishing_private_relay_list_merges_a_concurrent_winner() {
        let (keys, signer) = test_signer();
        let normal_relay = "wss://normal.example".to_string();
        let requested_relay = RelayUrl::parse("wss://requested.example").unwrap();
        let concurrent_relay = RelayUrl::parse("wss://concurrent.example").unwrap();
        let user_ref = UserRef {
            public_key: keys.public_key(),
            metadata: UserMetadata {
                name: String::new(),
                created_at: Timestamp::from(0),
                nip05: None,
            },
            relays: UserRelays {
                relays: vec![UserRelayRef {
                    url: normal_relay,
                    read: true,
                    write: true,
                }],
                created_at: Timestamp::from(0),
            },
            grasp_list: UserGraspList {
                source_event: None,
                urls: vec![],
                created_at: Timestamp::from(0),
            },
        };
        let concurrent_event = PrivateGitRelayList::new(vec![concurrent_relay.clone()])
            .unwrap()
            .to_event(&signer)
            .await
            .unwrap();
        let base_call = Arc::new(Mutex::new(0usize));
        let verify_call = Arc::new(Mutex::new(0usize));
        let published = Arc::new(Mutex::new(None));
        let base_call_for_read = base_call.clone();
        let verify_call_for_fetch = verify_call.clone();
        let published_for_fetch = published.clone();
        let published_for_send = published.clone();
        let concurrent_for_base = concurrent_event.clone();
        let mut client = <MockConnect as Default>::default();
        client
            .expect_get_events_per_relay()
            .times(2)
            .returning(move |_, _, _| {
                let mut call = base_call_for_read.lock().unwrap();
                *call += 1;
                Ok(vec![Ok(if *call == 1 {
                    vec![]
                } else {
                    vec![concurrent_for_base.clone()]
                })])
            });
        client.expect_get_events().times(2).returning(move |_, _| {
            let mut call = verify_call_for_fetch.lock().unwrap();
            *call += 1;
            Ok(if *call == 1 {
                vec![concurrent_event.clone()]
            } else {
                published_for_fetch
                    .lock()
                    .unwrap()
                    .clone()
                    .into_iter()
                    .collect()
            })
        });
        client
            .expect_send_event_to()
            .times(2)
            .returning(move |_, _, event| {
                let id = event.id;
                *published_for_send.lock().unwrap() = Some(event);
                Ok(id)
            });

        publish_private_git_relay_list(
            &client,
            std::slice::from_ref(&requested_relay),
            &user_ref,
            &signer,
        )
        .await
        .unwrap();

        let event = published.lock().unwrap().clone().unwrap();
        let decoded = PrivateGitRelayList::from_event(&event, &signer)
            .await
            .unwrap();
        assert!(decoded.relays.contains(&requested_relay));
        assert!(decoded.relays.contains(&concurrent_relay));
    }

    #[tokio::test]
    async fn publishing_private_relay_list_requires_a_successful_outbox_read() {
        let (keys, signer) = test_signer();
        let inbox_relay = "wss://inbox.example".to_string();
        let outbox_relay = "wss://outbox.example".to_string();
        let repository_relay = RelayUrl::parse("wss://group.example").unwrap();
        let user_ref = UserRef {
            public_key: keys.public_key(),
            metadata: UserMetadata {
                name: String::new(),
                created_at: Timestamp::from(0),
                nip05: None,
            },
            relays: UserRelays {
                relays: vec![
                    UserRelayRef {
                        url: inbox_relay,
                        read: true,
                        write: false,
                    },
                    UserRelayRef {
                        url: outbox_relay.clone(),
                        read: false,
                        write: true,
                    },
                ],
                created_at: Timestamp::from(0),
            },
            grasp_list: UserGraspList {
                source_event: None,
                urls: vec![],
                created_at: Timestamp::from(0),
            },
        };

        let expected_outbox = RelayUrl::parse(&outbox_relay).unwrap();
        let mut client = <MockConnect as Default>::default();
        client
            .expect_get_events_per_relay()
            .once()
            .withf(move |relays, _, _| relays == std::slice::from_ref(&expected_outbox))
            .return_once(|_, _, _| Ok(vec![Err(anyhow::anyhow!("outbox unavailable"))]));
        client.expect_get_events().never();
        client.expect_send_event_to().never();

        let error = publish_private_git_relay_list(
            &client,
            std::slice::from_ref(&repository_relay),
            &user_ref,
            &signer,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("none of its write relays"));
    }

    #[tokio::test]
    async fn private_git_relay_list_rejects_non_websocket_and_malformed_items() {
        let (keys, signer) = test_signer();
        for plaintext in [
            r#"[["g","https://private.example"]]"#,
            r#"[["r","wss://private.example"]]"#,
            r#"[["g","wss://private.example","extra"]]"#,
            r#"{"g":"wss://private.example"}"#,
        ] {
            let event = private_list_event_with_plaintext(&keys, &signer, plaintext, vec![]).await;
            assert!(
                PrivateGitRelayList::from_event(&event, &signer)
                    .await
                    .is_err(),
                "unexpectedly accepted {plaintext}"
            );
        }
    }

    #[tokio::test]
    async fn private_git_relay_list_rejects_public_tags_and_other_authors() {
        let (keys, signer) = test_signer();
        let event = private_list_event_with_plaintext(
            &keys,
            &signer,
            r#"[["g","wss://private.example"]]"#,
            vec![Tag::parse(["g", "wss://leaked.example"]).unwrap()],
        )
        .await;
        assert!(
            PrivateGitRelayList::from_event(&event, &signer)
                .await
                .is_err()
        );

        let (_, other_signer) = test_signer();
        let private_event = private_list_event_with_plaintext(
            &keys,
            &signer,
            r#"[["g","wss://private.example"]]"#,
            vec![],
        )
        .await;
        assert!(
            PrivateGitRelayList::from_event(&private_event, &other_signer)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn private_git_relay_list_uses_nip01_id_tiebreak_and_orders_replacement() {
        let (keys, signer) = test_signer();
        let created_at = Timestamp::now();
        let relay_a = RelayUrl::parse("wss://private-a.example").unwrap();
        let relay_b = RelayUrl::parse("wss://private-b.example").unwrap();
        let event_a = private_list_event_with_plaintext(
            &keys,
            &signer,
            r#"[["g","wss://private-a.example"]]"#,
            vec![],
        )
        .await;
        let event_a = keys
            .sign_event(
                EventBuilder::new(KIND_PRIVATE_GIT_RELAY_LIST, event_a.content)
                    .custom_created_at(created_at)
                    .finalize_unsigned(keys.public_key()),
            )
            .unwrap();
        let event_b = private_list_event_with_plaintext(
            &keys,
            &signer,
            r#"[["g","wss://private-b.example"]]"#,
            vec![],
        )
        .await;
        let event_b = keys
            .sign_event(
                EventBuilder::new(KIND_PRIVATE_GIT_RELAY_LIST, event_b.content)
                    .custom_created_at(created_at)
                    .finalize_unsigned(keys.public_key()),
            )
            .unwrap();
        let (winner, loser, expected_relay) = if event_a.id < event_b.id {
            (event_a, event_b, relay_a)
        } else {
            (event_b, event_a, relay_b)
        };

        let winner_for_fetch = winner.clone();
        let mut client = <MockConnect as Default>::default();
        client
            .expect_get_events()
            .once()
            .return_once(move |_, _| Ok(vec![loser, winner_for_fetch]));
        let mut fetched = fetch_private_git_relay_list(
            &client,
            vec!["wss://discovery.example".to_string()],
            &signer,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(fetched.relays, vec![expected_relay]);

        let replacement = fetched.to_event(&signer).await.unwrap();
        assert!(
            replacement.tags.is_empty(),
            "ordered replacements must not expose a nonce or relay tag"
        );
        assert_eq!(
            crate::event_ordering::latest_event([&winner, &replacement])
                .unwrap()
                .id,
            replacement.id,
            "a newly signed kind-10318 replacement must win NIP-01 ordering"
        );
    }

    #[test]
    fn private_relay_hints_are_added_before_repository_discovery() {
        let keys = Keys::generate();
        let public_hint = RelayUrl::parse("wss://public-hint.example").unwrap();
        let private_hint = RelayUrl::parse("wss://private-hint.example").unwrap();
        let mut coordinate = nostr::nips::nip19::Nip19Coordinate {
            coordinate: nostr::nips::nip01::Coordinate {
                kind: Kind::GitRepoAnnouncement,
                public_key: keys.public_key(),
                identifier: "repo".to_string(),
            },
            relays: vec![public_hint.clone()],
        };

        assert!(add_private_git_relay_hints(
            &mut coordinate,
            std::slice::from_ref(&private_hint)
        ));
        assert_eq!(coordinate.relays, vec![public_hint, private_hint.clone()]);
        assert!(!add_private_git_relay_hints(&mut coordinate, &[]));
        assert!(
            !PrivateGitRelayDiscovery::Absent.requires_repository_only_probe(),
            "an ordinary naddr relay hint is not evidence of private discovery"
        );
        assert!(
            PrivateGitRelayDiscovery::Available(vec![private_hint])
                .requires_repository_only_probe()
        );
    }

    fn undecryptable_private_list_event(keys: &Keys) -> Event {
        // Content that is not valid NIP-44 ciphertext makes nip44_decrypt
        // fail, exercising the same classification as a refused or timed-out
        // remote signer.
        keys.sign_event(
            EventBuilder::new(KIND_PRIVATE_GIT_RELAY_LIST, "not nip44 ciphertext")
                .finalize_unsigned(keys.public_key()),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn failing_decrypt_is_an_error_rather_than_an_absent_list() {
        let (keys, signer) = test_signer();
        let event = undecryptable_private_list_event(&keys);
        let mut client = <MockConnect as Default>::default();
        client
            .expect_get_events()
            .once()
            .return_once(move |_, _| Ok(vec![event]));

        assert!(
            fetch_private_git_relay_list(
                &client,
                vec!["wss://normal.example".to_string()],
                &signer,
            )
            .await
            .is_err(),
            "a failing decrypt leaves the list state unknown and must not read as absent"
        );
    }

    #[tokio::test]
    async fn failing_decrypt_marks_discovery_unavailable_not_absent() {
        let (keys, signer) = test_signer();
        let event = undecryptable_private_list_event(&keys);
        let mut client = <MockConnect as Default>::default();
        client
            .expect_get_events()
            .once()
            .return_once(move |_, _| Ok(vec![event]));

        assert!(matches!(
            discover_private_git_relay_list(
                &client,
                vec!["wss://normal.example".to_string()],
                &signer,
            )
            .await,
            PrivateGitRelayDiscovery::Unavailable(_)
        ));
    }

    #[tokio::test]
    async fn structurally_invalid_events_are_skipped_during_fetch() {
        let (keys, signer) = test_signer();
        let event = private_list_event_with_plaintext(
            &keys,
            &signer,
            r#"[["g","wss://private.example"]]"#,
            vec![Tag::parse(["g", "wss://leaked.example"]).unwrap()],
        )
        .await;
        let mut client = <MockConnect as Default>::default();
        client
            .expect_get_events()
            .once()
            .return_once(move |_, _| Ok(vec![event]));

        assert!(
            fetch_private_git_relay_list(
                &client,
                vec!["wss://normal.example".to_string()],
                &signer,
            )
            .await
            .unwrap()
            .is_none(),
            "an event that is structurally not a list is skipped, not fatal"
        );
    }

    #[tokio::test]
    async fn replacement_base_is_derived_from_the_write_relay_reads() {
        let (keys, signer) = test_signer();
        let reachable_relay = "wss://reachable.example".to_string();
        let dead_relay = "wss://dead.example".to_string();
        let existing_relay = RelayUrl::parse("wss://existing.example").unwrap();
        let repository_relay = RelayUrl::parse("wss://group.example").unwrap();
        let user_ref = UserRef {
            public_key: keys.public_key(),
            metadata: UserMetadata {
                name: String::new(),
                created_at: Timestamp::from(0),
                nip05: None,
            },
            relays: UserRelays {
                relays: vec![
                    UserRelayRef {
                        url: reachable_relay,
                        read: true,
                        write: true,
                    },
                    UserRelayRef {
                        url: dead_relay,
                        read: true,
                        write: true,
                    },
                ],
                created_at: Timestamp::from(0),
            },
            grasp_list: UserGraspList {
                source_event: None,
                urls: vec![],
                created_at: Timestamp::from(0),
            },
        };
        let existing_event = PrivateGitRelayList::new(vec![existing_relay.clone()])
            .unwrap()
            .to_event(&signer)
            .await
            .unwrap();

        let published = Arc::new(Mutex::new(None));
        let published_for_send = published.clone();
        let published_for_fetch = published.clone();
        let mut client = <MockConnect as Default>::default();
        client
            .expect_get_events_per_relay()
            .once()
            .return_once(move |_, _, _| {
                Ok(vec![
                    Err(anyhow::anyhow!("dead relay")),
                    Ok(vec![existing_event]),
                ])
            });
        client.expect_get_events().once().returning(move |_, _| {
            Ok(published_for_fetch
                .lock()
                .unwrap()
                .clone()
                .into_iter()
                .collect())
        });
        client
            .expect_send_event_to()
            .times(2)
            .returning(move |_, _, event| {
                let id = event.id;
                *published_for_send.lock().unwrap() = Some(event);
                Ok(id)
            });

        publish_private_git_relay_list(
            &client,
            std::slice::from_ref(&repository_relay),
            &user_ref,
            &signer,
        )
        .await
        .unwrap();

        let event = published.lock().unwrap().clone().unwrap();
        let decoded = PrivateGitRelayList::from_event(&event, &signer)
            .await
            .unwrap();
        assert!(
            decoded.relays.contains(&existing_relay),
            "a dead or empty write relay must not mask the canonical list"
        );
        assert!(decoded.relays.contains(&repository_relay));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn superseded_private_relay_list_cache_entries_for_the_author_are_removed() {
        let (keys, signer) = test_signer();
        let temporary = tempfile::tempdir().unwrap();
        let cache_dir = temporary.path().join(PRIVATE_RELAY_LIST_CACHE_DIR);
        let old_event = private_list_event_with_plaintext(
            &keys,
            &signer,
            r#"[["g","wss://old.example"]]"#,
            vec![],
        )
        .await;
        write_cached_private_git_relay_list(
            &cache_dir,
            &old_event,
            r#"[["g","wss://old.example"]]"#,
        )
        .unwrap();
        let (other_keys, other_signer) = test_signer();
        let other_event = private_list_event_with_plaintext(
            &other_keys,
            &other_signer,
            r#"[["g","wss://other.example"]]"#,
            vec![],
        )
        .await;
        write_cached_private_git_relay_list(
            &cache_dir,
            &other_event,
            r#"[["g","wss://other.example"]]"#,
        )
        .unwrap();
        let new_event = private_list_event_with_plaintext(
            &keys,
            &signer,
            r#"[["g","wss://new.example"]]"#,
            vec![],
        )
        .await;

        write_cached_private_git_relay_list(
            &cache_dir,
            &new_event,
            r#"[["g","wss://new.example"]]"#,
        )
        .unwrap();

        assert!(
            !private_git_relay_list_cache_path(&cache_dir, &old_event).exists(),
            "superseded plaintext for the same account must not remain on disk"
        );
        assert!(private_git_relay_list_cache_path(&cache_dir, &new_event).exists());
        assert!(
            private_git_relay_list_cache_path(&cache_dir, &other_event).exists(),
            "another account's cache entries must be left alone"
        );
    }

    #[test]
    fn stale_lock_takeover_has_a_single_winner() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("private-git-relay-list-test.lock");
        fs::create_dir(&path).unwrap();

        assert!(take_over_stale_private_relay_list_lock(&path));
        assert!(!path.exists(), "the winner removes the stale lock");
        assert!(
            !take_over_stale_private_relay_list_lock(&path),
            "once the rename has happened every other taker loses"
        );
    }

    #[test]
    fn wiping_the_private_relay_list_cache_dir_is_idempotent() {
        let temporary = tempfile::tempdir().unwrap();
        let cache_dir = temporary.path().join(PRIVATE_RELAY_LIST_CACHE_DIR);
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(cache_dir.join("entry.json"), "plaintext").unwrap();

        wipe_private_git_relay_list_cache_dir(&cache_dir).unwrap();
        assert!(!cache_dir.exists());
        wipe_private_git_relay_list_cache_dir(&cache_dir).unwrap();
    }
}
