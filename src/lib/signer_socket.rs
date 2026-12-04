//! A signer reached over a local Unix socket speaking NIP-5F, such as nostrd
//! or Amber Desktop.
//!
//! The signer holds the account keys; ngit only asks it for signatures and
//! NIP-44 ciphertexts. It has no default account: ngit logs in with
//! `get_public_key`, which always asks the user to pick an account, saves the
//! npub it gets like any other login, and names that account in every
//! request. `ping` checks a saved login without asking, and `disconnect` logs
//! out. A signer may give ngit a client secret, which ngit keeps in a
//! user-only file and presents whenever it connects.
//!
//! The socket is `nostr.signer-socket` from Git config, `$NOSTR_SIGNER_SOCKET`,
//! or `~/.local/share/nostr/signer.sock`, where NIP-5F clients look. Setting
//! `nostr.signer-socket` to `false` turns this off.

use std::{path::PathBuf, time::Duration};

use anyhow::{Result, anyhow};
use nostr::prelude::PublicKey;
use tokio::time::timeout;
#[cfg(not(unix))]
pub use unsupported::{SocketSigner, disconnect, ping};
#[cfg(unix)]
use {
    crate::git::{RepoActions, get_git_config_item_global, get_git_config_item_system},
    anyhow::{Context, bail},
    nostr::prelude::{Event, ToBech32, UnsignedEvent},
    serde_json::{Value, json},
    std::{
        path::Path,
        sync::atomic::{AtomicU64, Ordering},
    },
    tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::{
            UnixStream,
            unix::{OwnedReadHalf, OwnedWriteHalf},
        },
        sync::Mutex,
    },
};

use crate::git::Repo;
// Compile the non-Unix implementation in Unix tests as well.
#[cfg(any(not(unix), test))]
#[cfg_attr(unix, allow(dead_code))]
mod unsupported;

/// How long to wait for the socket to accept and greet.
#[cfg(unix)]
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long to wait for an answer, including the user's approval.
#[cfg(unix)]
const CALL_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// NIP-5F caps a message at 1 MiB.
#[cfg(unix)]
const MAX_MESSAGE: usize = 1024 * 1024;

/// NIP-5F error codes ngit acts on. Unknown codes count as internal errors.
const ERROR_NOT_LOGGED_IN: i64 = 4;
#[cfg(unix)]
const ERROR_INTERNAL: i64 = 10;
#[cfg(unix)]
const KNOWN_ERRORS: [i64; 6] = [1, 2, 3, ERROR_NOT_LOGGED_IN, 5, ERROR_INTERNAL];

/// The socket ngit signs through in this context, if it exists.
pub fn socket_path(git_repo: &Option<&Repo>) -> Result<Option<PathBuf>> {
    Ok(socket_location(git_repo)?.filter(|path| path.exists()))
}

/// Where the socket is configured to be, whether or not a signer is there;
/// `None` when socket signing is off. Test processes may use an explicit
/// isolated socket, never the default or one from the environment.
#[cfg(unix)]
pub fn socket_location(git_repo: &Option<&Repo>) -> Result<Option<PathBuf>> {
    const KEY: &str = "nostr.signer-socket";
    let configured = match git_repo {
        Some(repo) => repo.get_git_config_item(KEY, None)?,
        None => match get_git_config_item_global(git_repo, KEY)? {
            Some(value) => Some(value),
            None => get_git_config_item_system(KEY)?,
        },
    };
    let path = match configured.as_deref().map(str::trim) {
        Some("false" | "no" | "off" | "0" | "") => return Ok(None),
        Some(path) => expand_home(path),
        None if std::env::var("NGITTEST").is_ok() => return Ok(None),
        None => match std::env::var_os("NOSTR_SIGNER_SOCKET").filter(|path| !path.is_empty()) {
            Some(path) => PathBuf::from(path),
            None => match default_socket() {
                Some(path) => path,
                None => return Ok(None),
            },
        },
    };
    Ok(Some(path))
}

/// Socket discovery is disabled on platforms without the Unix transport.
#[cfg(not(unix))]
pub fn socket_location(_git_repo: &Option<&Repo>) -> Result<Option<PathBuf>> {
    Ok(None)
}

/// One name for a socket however it was written: absolute, with symlinks
/// resolved when it exists. A relative `signer.sock` means a different socket
/// in each directory.
pub fn canonical_path(path: &std::path::Path) -> PathBuf {
    std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Live signing uses the transport's normal deadlines. Inventory shares a
/// bounded snapshot, including failures, for the lifetime of one command.
/// Probes only `ping`, so they never ask the user anything; only a probe
/// made with [`SocketProbe::signing`] or [`SocketProbe::deferred_login`]
/// lets selection log in.
#[derive(Default)]
pub struct SocketProbe {
    snapshot: Option<ProbeSnapshot>,
    login: SocketLogin,
}

/// Whether selecting an npub that nothing can sign for yet may log in to the
/// socket.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SocketLogin {
    #[default]
    Never,
    /// Log in during selection, as a command about to sign.
    Now,
    /// Return the socket account for the login command to authorize after
    /// its local checks.
    Deferred,
}

type ProbeResult = Result<(), (bool, String)>;

struct ProbeSnapshot {
    remaining: Duration,
    accounts: std::collections::HashMap<(PathBuf, Option<PublicKey>), ProbeResult>,
}

impl SocketProbe {
    pub fn inventory() -> Self {
        Self {
            snapshot: Some(ProbeSnapshot {
                remaining: Duration::from_secs(2),
                accounts: std::collections::HashMap::new(),
            }),
            login: SocketLogin::Never,
        }
    }

    /// For a command about to sign: an explicitly selected npub that nothing
    /// can sign for yet logs in to the socket.
    pub fn signing() -> Self {
        Self {
            snapshot: None,
            login: SocketLogin::Now,
        }
    }

    /// For `account login`, which logs in only after its own checks.
    pub fn deferred_login() -> Self {
        Self {
            snapshot: None,
            login: SocketLogin::Deferred,
        }
    }

    pub fn login(&self) -> SocketLogin {
        if self.snapshot.is_some() {
            SocketLogin::Never
        } else {
            self.login
        }
    }

    pub fn is_inventory(&self) -> bool {
        self.snapshot.is_some()
    }

    /// Whether ngit is logged in to `account` in the signer, or with `None`,
    /// whether the signer is up.
    pub async fn check(&mut self, path: PathBuf, account: Option<PublicKey>) -> Result<()> {
        let Some(snapshot) = &mut self.snapshot else {
            return ping(path, account).await;
        };
        let key = (path.clone(), account);
        if !snapshot.accounts.contains_key(&key) {
            let started = std::time::Instant::now();
            let result = if snapshot.remaining.is_zero() {
                Err(anyhow!("local signer inventory probe budget exhausted"))
            } else {
                match timeout(snapshot.remaining, ping(path, account)).await {
                    Ok(result) => result,
                    Err(_) => Err(anyhow!("local signer inventory probe budget exhausted")),
                }
            };
            snapshot.remaining = snapshot.remaining.saturating_sub(started.elapsed());
            let result = result.map_err(|error| (is_not_found(&error), format!("{error:#}")));
            snapshot.accounts.insert(key.clone(), result);
        }
        match &snapshot.accounts[&key] {
            Ok(()) => Ok(()),
            Err((true, message)) => Err(SignerSocketError {
                code: ERROR_NOT_LOGGED_IN,
                message: message.clone(),
            }
            .into()),
            Err((false, message)) => Err(anyhow!(message.clone())),
        }
    }
}

#[derive(Debug, serde::Serialize)]
pub struct SocketStatus {
    pub selected: bool,
    pub active: bool,
    pub state: &'static str,
    pub npub: Option<String>,
    pub error: Option<String>,
}

/// Account inventory must not wait for approval from an external application.
pub async fn status(git_repo: &Option<&Repo>) -> Result<SocketStatus> {
    status_with_probe(git_repo, &mut SocketProbe::inventory()).await
}

pub async fn status_with_probe(
    git_repo: &Option<&Repo>,
    probe: &mut SocketProbe,
) -> Result<SocketStatus> {
    use nostr::prelude::ToBech32;

    use crate::login::existing::SocketSelection;
    // Invalid saved selections are reported by account inventory. They must
    // never make an optional socket availability probe look selected.
    let selection =
        crate::login::existing::socket_selection(git_repo).unwrap_or(SocketSelection::OtherBackend);
    let account = match selection {
        SocketSelection::Prefer(account) | SocketSelection::Required(account) => Some(account),
        SocketSelection::Unselected | SocketSelection::OtherBackend => None,
    };
    let mut status = SocketStatus {
        selected: matches!(selection, SocketSelection::Required(_)),
        active: false,
        state: "unavailable",
        npub: None,
        error: None,
    };
    let Some(path) = socket_path(git_repo)? else {
        return Ok(status);
    };
    match probe.check(path, account).await {
        Ok(()) => {
            status.state = "available";
            if let Some(account) = account {
                status.active = true;
                status.selected = true;
                status.npub = Some(account.to_bech32()?);
            }
        }
        Err(error) if is_not_found(&error) => {
            // The signer answered, but ngit isn't logged in to this account.
            status.state = "available";
            if let Some(account) = account {
                status.error = Some(not_logged_in_message(&account.to_bech32()?));
            }
        }
        Err(error) => status.error = Some(format!("{error:#}")),
    }
    Ok(status)
}

impl SocketStatus {
    pub fn message(&self) -> String {
        if self.active {
            format!(
                "Using local socket signer ({}). The selected identity is using the socket backend.",
                self.npub.as_deref().unwrap_or("unknown account"),
            )
        } else if self.state == "available" {
            match &self.error {
                Some(error) => format!("Local socket signer available, but {error}"),
                None => "Local socket signer available. Log ngit in to one of its accounts: ngit account login --socket".to_string(),
            }
        } else {
            format!("Local socket signer unavailable{}. {}", if self.selected { " (selected)" } else { "" },
                self.error.as_deref().unwrap_or("Socket signing is disabled or no socket was found; check nostr.signer-socket and your signer application."))
        }
    }
}

/// Guidance for an account the signer says ngit isn't logged in to.
pub fn not_logged_in_message(npub: &str) -> String {
    format!(
        "ngit is not logged in to {npub} in the local signer. Log in: ngit account login --socket {npub} (add --local or --profile NAME to match how it was selected)"
    )
}

#[cfg(unix)]
fn default_socket() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").filter(|home| !home.is_empty())?;
    Some(PathBuf::from(home).join(".local/share/nostr/signer.sock"))
}

#[cfg(unix)]
fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(path),
    }
}

/// What ngit asks to do without being asked each time, in NIP-55's format:
/// the events a push, a PR or an issue signs, relay and server
/// authentication, and the private Git relay list's encryption.
#[cfg(unix)]
fn login_permissions() -> Value {
    use nostr::prelude::Kind;

    use crate::git_events::{
        KIND_COMMENT, KIND_COVER_NOTE, KIND_LABEL, KIND_PRIVATE_GIT_RELAY_LIST, KIND_PULL_REQUEST,
        KIND_PULL_REQUEST_UPDATE, KIND_USER_GRASP_LIST,
    };
    let kinds = [
        Kind::GitRepoAnnouncement,
        Kind::RepoState,
        Kind::GitPatch,
        KIND_PULL_REQUEST,
        KIND_PULL_REQUEST_UPDATE,
        Kind::GitIssue,
        KIND_COVER_NOTE,
        Kind::GitStatusOpen,
        Kind::GitStatusApplied,
        Kind::GitStatusClosed,
        Kind::GitStatusDraft,
        KIND_COMMENT,
        KIND_LABEL,
        KIND_USER_GRASP_LIST,
        KIND_PRIVATE_GIT_RELAY_LIST,
        Kind::Authentication,
        Kind::BlossomAuth,
        Kind::HttpAuth,
    ];
    let mut permissions = kinds
        .iter()
        .map(|kind| json!({ "type": "sign_event", "kind": kind.as_u16() }))
        .collect::<Vec<_>>();
    permissions.push(json!({ "type": "nip44_encrypt" }));
    permissions.push(json!({ "type": "nip44_decrypt" }));
    Value::Array(permissions)
}

#[cfg(unix)]
struct Connection {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    /// What the signer's greeting says this connection may call.
    supported_methods: Vec<String>,
    /// The signer's name from its greeting, for display only.
    name: Option<String>,
}

#[cfg(unix)]
impl Connection {
    /// Connect, read the signer's greeting, and introduce ngit with its client
    /// secret, if it has one.
    async fn open(path: &Path, secret: Option<&str>) -> Result<Self> {
        let stream = timeout(CONNECT_TIMEOUT, UnixStream::connect(path))
            .await
            .context("timed out connecting to the signer socket")?
            .with_context(|| format!("failed to connect to the signer at {}", path.display()))?;
        let (read, writer) = stream.into_split();
        let mut connection = Self {
            reader: BufReader::new(read),
            writer,
            supported_methods: Vec::new(),
            name: None,
        };
        // The signer greets first, naming itself and its methods.
        let greeting = timeout(CONNECT_TIMEOUT, connection.read_message())
            .await
            .context("timed out waiting for the signer to greet")??;
        let Some(methods) = greeting.get("supported_methods").and_then(Value::as_array) else {
            bail!("the signer socket didn't greet as a NIP-5F signer");
        };
        connection.name = greeting
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string);
        connection.supported_methods = methods
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        let mut hello = json!({ "client": "ngit", "url": "https://ngit.dev" });
        if let Some(secret) = secret {
            hello["secret"] = json!(secret);
        }
        connection.write(&hello).await?;
        Ok(connection)
    }

    async fn write(&mut self, message: &Value) -> Result<()> {
        let mut line = message.to_string();
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .await
            .context("failed to write to the signer socket")
    }

    async fn read_message(&mut self) -> Result<Value> {
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = (&mut self.reader)
                .take(MAX_MESSAGE as u64 + 1)
                .read_until(b'\n', &mut line)
                .await
                .context("failed to read from the signer socket")?;
            if read == 0 {
                bail!("the signer closed the connection");
            }
            if line.len() > MAX_MESSAGE {
                bail!("the signer sent a message over NIP-5F's 1 MiB limit");
            }
            if !line.trim_ascii().is_empty() {
                return serde_json::from_slice(&line).context("the signer sent invalid JSON");
            }
        }
    }
}

/// Why ngit couldn't log out of an account in the signer, naming the signer
/// when its greeting did.
#[derive(Debug)]
pub struct DisconnectFailure {
    pub signer: Option<String>,
    pub error: anyhow::Error,
}

impl std::fmt::Display for DisconnectFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.error)
    }
}

impl std::error::Error for DisconnectFailure {}

/// An error the signer answered with.
#[derive(Debug)]
pub struct SignerSocketError {
    pub code: i64,
    pub message: String,
}

#[cfg(unix)]
impl SignerSocketError {
    fn from_response(error: &Value) -> Self {
        let code = error
            .get("code")
            .and_then(Value::as_i64)
            .filter(|code| KNOWN_ERRORS.contains(code))
            .unwrap_or(ERROR_INTERNAL);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error")
            .to_string();
        Self { code, message }
    }
}

impl std::fmt::Display for SignerSocketError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the signer refused: {} (error {})",
            self.message, self.code
        )
    }
}

impl std::error::Error for SignerSocketError {}

/// A connection to the signer that comes back if it drops, carrying ngit's
/// client secret.
#[cfg(unix)]
struct Channel {
    path: PathBuf,
    connection: Mutex<Option<Connection>>,
    next_id: AtomicU64,
    /// The latest client secret the signer gave ngit.
    secret: std::sync::Mutex<Option<String>>,
}

#[cfg(unix)]
impl Channel {
    async fn open(path: PathBuf) -> Result<Self> {
        let secret = crate::login::credential_store::signer_socket_secret(&path)
            .context("failed to read ngit's client secret for the local signer")?;
        let connection = Connection::open(&path, secret.as_deref()).await?;
        Ok(Self {
            path,
            connection: Mutex::new(Some(connection)),
            next_id: AtomicU64::new(1),
            secret: std::sync::Mutex::new(secret),
        })
    }

    async fn ping(&self, account: Option<PublicKey>) -> Result<()> {
        let params = account
            .map(|account| vec![json!(account.to_hex())])
            .unwrap_or_default();
        match self.call("ping", params).await? {
            Value::String(pong) if pong == "pong" => Ok(()),
            _ => bail!("the signer answered ping with something other than \"pong\""),
        }
    }

    async fn signer_name(&self) -> Option<String> {
        self.connection
            .lock()
            .await
            .as_ref()
            .and_then(|connection| connection.name.clone())
    }

    fn secret(&self) -> Option<String> {
        self.secret.lock().expect("secret lock poisoned").clone()
    }

    /// Keep a secret the signer handed out, replacing the previous one.
    fn remember_secret(&self, response: &Value) -> Result<()> {
        let Some(secret) = response
            .get("secret")
            .and_then(Value::as_str)
            .filter(|secret| !secret.is_empty())
        else {
            return Ok(());
        };
        let mut current = self.secret.lock().expect("secret lock poisoned");
        if current.as_deref() == Some(secret) {
            return Ok(());
        }
        crate::login::credential_store::store_signer_socket_secret(&self.path, secret)
            .context("failed to save the client secret the local signer gave ngit; it may ask ngit to log in again")?;
        *current = Some(secret.to_string());
        Ok(())
    }

    /// Send one request and read its answer, reconnecting once if the
    /// connection went away (the signer restarted, say) before it was sent.
    async fn call(&self, method: &str, params: Vec<Value>) -> Result<Value> {
        let mut guard = self.connection.lock().await;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed).to_string();
        let request = json!({ "id": id, "method": method, "params": params });
        let exchange = async {
            let mut retried = false;
            loop {
                if guard.is_none() {
                    *guard = Some(Connection::open(&self.path, self.secret().as_deref()).await?);
                }
                let connection = guard.as_mut().expect("connected above");
                if !connection.supported_methods.iter().any(|m| m == method) {
                    bail!(
                        "the local signer doesn't offer {method}; it may implement an older NIP-5F draft, so update your signer application"
                    );
                }
                if let Err(error) = connection.write(&request).await {
                    *guard = None;
                    if retried {
                        return Err(error);
                    }
                    retried = true;
                    continue;
                }
                return read_response(connection, &id).await;
            }
        };
        // Include writes and reconnects: an unresponsive reader can fill the
        // socket buffer before ngit ever starts waiting for a response.
        let response = match timeout(CALL_TIMEOUT, exchange).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => {
                *guard = None;
                return Err(error);
            }
            Err(_) => {
                *guard = None;
                bail!("the signer didn't answer {method} in time");
            }
        };
        drop(guard);
        // A secret can come with any response, even one carrying an error.
        let saved = self.remember_secret(&response);
        if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
            return Err(anyhow!(SignerSocketError::from_response(error)));
        }
        saved?;
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }
}

/// One account in a socket signer that ngit is logged in to. Every request
/// names the account.
#[cfg(unix)]
pub struct SocketSigner {
    channel: Channel,
    account: PublicKey,
}

#[cfg(unix)]
impl SocketSigner {
    /// Use `account`, a saved login, checking with `ping` that the signer
    /// still has ngit logged in to it. Never asks the user.
    pub async fn connect(path: PathBuf, account: PublicKey) -> Result<Self> {
        let channel = Channel::open(path).await?;
        channel
            .ping(Some(account))
            .await
            .map_err(|error| with_login_guidance(error, &account))?;
        Ok(Self { channel, account })
    }

    /// Log in: the signer asks the user to pick an account for ngit. With
    /// `expected`, fail unless the user picked that one.
    pub async fn login(path: PathBuf, expected: Option<PublicKey>) -> Result<Self> {
        // One login at a time, reading the secret only once it's ours: another
        // ngit may be logging in and about to save the first secret.
        let lock = crate::login::credential_store::signer_socket_login_lock()?;
        let _lock = timeout(
            CALL_TIMEOUT,
            tokio::task::spawn_blocking(move || lock.lock().map(|()| lock)),
        )
        .await
        .context("another ngit process is still logging in to the local signer; try again once it's done")?
        .context("failed to wait for another ngit login to the local signer")?
        .context("failed to lock ngit's local signer logins")?;
        let channel = Channel::open(path).await?;
        let result = channel
            .call("get_public_key", vec![login_permissions()])
            .await
            .context("failed to log in to the local signer")?;
        let account = result
            .as_str()
            .filter(|hex| {
                hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            })
            .and_then(|hex| PublicKey::from_hex(hex).ok())
            .context("the signer returned an invalid public key")?;
        if let Some(expected) = expected.filter(|expected| *expected != account) {
            bail!(
                "you picked {} in your signer, but ngit asked for {}; nothing was saved. Log in again and pick {}. Your signer may still list ngit as logged in to {}.",
                account.to_bech32()?,
                expected.to_bech32()?,
                expected.to_bech32()?,
                account.to_bech32()?,
            );
        }
        Ok(Self { channel, account })
    }

    pub fn path(&self) -> &Path {
        &self.channel.path
    }

    pub fn public_key(&self) -> PublicKey {
        self.account
    }

    pub async fn sign_event(&self, unsigned: UnsignedEvent) -> Result<Event> {
        if unsigned.pubkey != self.account {
            bail!("the event isn't for the signer's account");
        }
        // NIP-5F templates carry exactly these fields; the account is a param.
        let template = json!({
            "kind": unsigned.kind.as_u16(),
            "content": unsigned.content,
            "tags": unsigned.tags,
            "created_at": unsigned.created_at.as_secs(),
        });
        let result = self
            .channel
            .call("sign_event", vec![template, json!(self.account.to_hex())])
            .await
            .map_err(|error| with_login_guidance(error, &self.account))?;
        if !result.is_object() {
            bail!("the signer returned something other than an event object");
        }
        let event =
            Event::from_json(result.to_string()).context("the signer returned an invalid event")?;
        // The signer must sign exactly the template, as this account.
        if event.pubkey != self.account || event.id != unsigned.compute_id() {
            bail!("the signer returned a different event than the one ngit asked it to sign");
        }
        event
            .verify()
            .context("the signer returned an event with an invalid signature")?;
        Ok(event)
    }

    pub async fn nip44_encrypt(&self, public_key: &PublicKey, content: &str) -> Result<String> {
        self.string_call("nip44_encrypt", public_key, content).await
    }

    pub async fn nip44_decrypt(&self, public_key: &PublicKey, payload: &str) -> Result<String> {
        self.string_call("nip44_decrypt", public_key, payload).await
    }

    async fn string_call(
        &self,
        method: &str,
        public_key: &PublicKey,
        text: &str,
    ) -> Result<String> {
        let params = vec![
            json!(public_key.to_hex()),
            json!(text),
            json!(self.account.to_hex()),
        ];
        match self
            .channel
            .call(method, params)
            .await
            .map_err(|error| with_login_guidance(error, &self.account))?
        {
            Value::String(text) => Ok(text),
            _ => bail!("the signer's {method} returned something other than a string"),
        }
    }
}

/// Check a login without asking the user: whether ngit is logged in to
/// `account`, or with `None`, whether the signer is up.
#[cfg(unix)]
pub async fn ping(path: PathBuf, account: Option<PublicKey>) -> Result<()> {
    let channel = Channel::open(path).await?;
    channel.ping(account).await
}

/// Log ngit out of `account` in the signer. Never asks the user, and succeeds
/// whether or not ngit was logged in to it.
#[cfg(unix)]
pub async fn disconnect(path: PathBuf, account: PublicKey) -> Result<(), DisconnectFailure> {
    let channel = Channel::open(path)
        .await
        .map_err(|error| DisconnectFailure {
            signer: None,
            error,
        })?;
    let signer = channel.signer_name().await;
    channel
        .call("disconnect", vec![json!(account.to_hex())])
        .await
        .and_then(|result| {
            if result == Value::Bool(true) {
                Ok(())
            } else {
                bail!("the signer did not confirm disconnect")
            }
        })
        .map_err(|error| DisconnectFailure { signer, error })
}

/// Point a "not logged in" error at the command that logs in again.
#[cfg(unix)]
fn with_login_guidance(error: anyhow::Error, account: &PublicKey) -> anyhow::Error {
    if !is_not_found(&error) {
        return error;
    }
    match account.to_bech32() {
        Ok(npub) => error.context(not_logged_in_message(&npub)),
        Err(_) => error,
    }
}

/// The answer to request `id`, skipping lines without one. An error the
/// signer couldn't match to a request has `"id": null`; a channel sends one
/// request at a time, so it answers the one waiting.
#[cfg(unix)]
async fn read_response(connection: &mut Connection, id: &str) -> Result<Value> {
    loop {
        let message = connection.read_message().await?;
        match message.get("id") {
            Some(Value::String(got)) if got == id => return Ok(message),
            Some(Value::Number(got)) if got.to_string() == id => return Ok(message),
            Some(Value::Null) if message.get("error").is_some_and(Value::is_object) => {
                return Ok(message);
            }
            _ => {}
        }
    }
}

/// Whether `error` is the signer saying ngit isn't logged in to the account
/// (or that it doesn't exist; NIP-5F doesn't tell the two apart).
pub fn is_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<SignerSocketError>()
        .is_some_and(|error| error.code == ERROR_NOT_LOGGED_IN)
}

#[cfg(unix)]
impl std::fmt::Debug for SocketSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "SocketSigner({}, {})",
            self.path().display(),
            self.account
        )
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        collections::HashSet,
        sync::{Arc, Mutex as StdMutex},
    };

    use nostr::prelude::{EventBuilder, FinalizeUnsignedEvent, Keys, Kind, SignEvent};
    use tokio::net::UnixListener;

    use super::*;

    #[test]
    fn internal_errors_preserve_the_daemon_explanation() {
        for message in ["database corruption", "locked"] {
            let error = SignerSocketError {
                code: 10,
                message: message.to_string(),
            };
            let rendered = error.to_string();
            assert!(rendered.contains(message));
            assert!(rendered.contains("10"));
            assert!(!rendered.contains("Unlock"));
            assert!(!is_not_found(&anyhow!(error)));
        }
    }

    #[test]
    fn unknown_error_codes_count_as_internal() {
        for (code, expected) in [(4, 4), (5, 5), (3, 3), (42, 10), (-1, 10)] {
            let error = SignerSocketError::from_response(&json!({"code": code, "message": "x"}));
            assert_eq!(error.code, expected);
        }
        let error = SignerSocketError::from_response(&json!({"message": "no code"}));
        assert_eq!(error.code, ERROR_INTERNAL);
    }

    /// A NIP-5F signer holding `keys`, which the user picks when asked to log
    /// in. It issues a client secret with the first login and recognizes
    /// clients only by it.
    struct Signer {
        keys: Vec<Keys>,
        /// Which of `keys` the user picks at the next login.
        pick: StdMutex<usize>,
        /// Every secret issued; the last replaced the others.
        secrets: StdMutex<Vec<String>>,
        /// Accounts the client holding `secret` is logged in to.
        logins: StdMutex<HashSet<String>>,
        /// The secret each hello presented, in order.
        hellos: StdMutex<Vec<Option<String>>>,
        pong: StdMutex<Value>,
        /// Every request's method and params.
        requests: StdMutex<Vec<(String, Vec<Value>)>>,
    }

    impl Signer {
        fn secret(&self) -> Option<String> {
            self.secrets.lock().unwrap().last().cloned()
        }

        fn answer(&self, client_secret: Option<&str>, method: &str, params: &[Value]) -> Value {
            let recognized = client_secret.is_some() && client_secret == self.secret().as_deref();
            let logged_in =
                |account: &str| recognized && self.logins.lock().unwrap().contains(account);
            let error =
                |code: i64| json!({"result": null, "error": {"code": code, "message": "no"}});
            let account = params.last().and_then(Value::as_str);
            if account.is_some_and(|account| account.len() != 64) {
                return error(3);
            }
            match method {
                "get_public_key" => {
                    let keys = &self.keys[*self.pick.lock().unwrap()];
                    let pubkey = keys.public_key().to_hex();
                    if !recognized {
                        self.logins.lock().unwrap().clear();
                    }
                    self.logins.lock().unwrap().insert(pubkey.clone());
                    let mut response = json!({"result": pubkey, "error": null});
                    if !recognized {
                        // A client it doesn't know: a new one, with a new secret.
                        let mut secrets = self.secrets.lock().unwrap();
                        let secret = format!("client-secret-{}", secrets.len());
                        secrets.push(secret.clone());
                        response["secret"] = json!(secret);
                    }
                    response
                }
                "ping" => match account {
                    Some(account) if !logged_in(account) => error(4),
                    _ => json!({"result": *self.pong.lock().unwrap(), "error": null}),
                },
                "disconnect" => {
                    if recognized {
                        self.logins
                            .lock()
                            .unwrap()
                            .remove(account.unwrap_or_default());
                    }
                    json!({"result": true, "error": null})
                }
                "sign_event" => {
                    let account = account.unwrap_or_default();
                    if !logged_in(account) {
                        return error(4);
                    }
                    let template = params[0].as_object().unwrap();
                    let mut fields = template.keys().map(String::as_str).collect::<Vec<_>>();
                    fields.sort_unstable();
                    if fields != ["content", "created_at", "kind", "tags"] {
                        return error(3);
                    }
                    let keys = self
                        .keys
                        .iter()
                        .find(|k| k.public_key().to_hex() == account)
                        .unwrap();
                    let mut unsigned = params[0].clone();
                    unsigned["pubkey"] = json!(account);
                    let unsigned = UnsignedEvent::from_json(unsigned.to_string()).unwrap();
                    serde_json::to_value(keys.sign_event(unsigned).unwrap())
                        .map(|event| json!({"result": event, "error": null}))
                        .unwrap()
                }
                _ => error(2),
            }
        }
    }

    async fn serve(keys: Vec<Keys>) -> (tempfile::TempDir, PathBuf, Arc<Signer>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("signer.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let signer = Arc::new(Signer {
            keys,
            pick: StdMutex::new(0),
            pong: StdMutex::new(json!("pong")),
            secrets: StdMutex::new(Vec::new()),
            logins: StdMutex::new(HashSet::new()),
            hellos: StdMutex::new(Vec::new()),
            requests: StdMutex::new(Vec::new()),
        });
        let server = signer.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let signer = server.clone();
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut reader = BufReader::new(read);
                    write
                        .write_all(b"{\"name\":\"test\",\"supported_methods\":[\"get_public_key\",\"sign_event\",\"nip44_encrypt\",\"nip44_decrypt\",\"ping\",\"disconnect\"]}\n")
                        .await
                        .unwrap();
                    let mut client_secret = None;
                    let mut line = String::new();
                    while reader.read_line(&mut line).await.unwrap() > 0 {
                        let message: Value = serde_json::from_str(&line).unwrap();
                        line.clear();
                        let Some(method) = message.get("method").and_then(Value::as_str) else {
                            assert_eq!(message["client"], "ngit");
                            client_secret = message["secret"].as_str().map(str::to_string);
                            signer.hellos.lock().unwrap().push(client_secret.clone());
                            continue;
                        };
                        let params = message["params"].as_array().cloned().unwrap_or_default();
                        signer
                            .requests
                            .lock()
                            .unwrap()
                            .push((method.to_string(), params.clone()));
                        let mut response = signer.answer(client_secret.as_deref(), method, &params);
                        if let Some(secret) = response["secret"].as_str() {
                            client_secret = Some(secret.to_string());
                        }
                        response["id"] = message["id"].clone();
                        let mut out = response.to_string();
                        out.push('\n');
                        write.write_all(out.as_bytes()).await.unwrap();
                    }
                });
            }
        });
        (dir, path, signer)
    }

    /// Keep each test's client secrets in its own file. Tests run on a
    /// current-thread runtime, so the override covers all their tasks.
    fn isolate_secrets(dir: &tempfile::TempDir) {
        crate::login::credential_store::TEST_SIGNER_SOCKET_SECRETS.with(|path| {
            *path.borrow_mut() = Some(dir.path().join("signer-socket.json"));
        });
    }

    #[tokio::test(start_paused = true)]
    async fn blocked_request_write_times_out_and_discards_connection() -> Result<()> {
        use tokio::io::AsyncReadExt;

        // The peer stays open but never reads during the request.
        let (stream, mut peer) = UnixStream::pair()?;
        stream.writable().await?;
        let (read, writer) = stream.into_split();
        let channel = Channel {
            path: PathBuf::from("unused.sock"),
            connection: Mutex::new(Some(Connection {
                reader: BufReader::new(read),
                writer,
                supported_methods: vec!["sign_event".to_string()],
                name: None,
            })),
            next_id: AtomicU64::new(1),
            secret: std::sync::Mutex::new(None),
        };
        let payload = "x".repeat(8 * 1024 * 1024);
        let result = timeout(
            CALL_TIMEOUT + Duration::from_secs(1),
            channel.call("sign_event", vec![json!(payload)]),
        )
        .await
        .context("request write escaped the channel deadline")?;
        assert!(result.unwrap_err().to_string().contains("in time"));
        assert!(channel.connection.lock().await.is_none());

        // EOF proves the timed-out connection was closed; a partial payload
        // proves the timeout occurred during writing, not response reading.
        let mut received = Vec::new();
        timeout(Duration::from_secs(1), peer.read_to_end(&mut received)).await??;
        assert!(!received.is_empty());
        assert!(received.len() < payload.len());
        Ok(())
    }

    #[tokio::test]
    async fn an_unmatched_error_answers_the_waiting_request() -> Result<()> {
        let (stream, peer) = UnixStream::pair()?;
        let (read, writer) = stream.into_split();
        let channel = Channel {
            path: PathBuf::from("unused.sock"),
            connection: Mutex::new(Some(Connection {
                reader: BufReader::new(read),
                writer,
                supported_methods: vec!["ping".to_string()],
                name: None,
            })),
            next_id: AtomicU64::new(1),
            secret: std::sync::Mutex::new(None),
        };
        tokio::spawn(async move {
            let (read, mut write) = peer.into_split();
            let mut lines = BufReader::new(read).lines();
            lines.next_line().await.unwrap();
            // Lines without an id are ignored; a null id is an unmatched error.
            write
                .write_all(b"{\"event\":\"x\"}\n{\"id\":null,\"result\":null,\"error\":{\"code\":1,\"message\":\"invalid request\"}}\n")
                .await
                .unwrap();
            std::future::pending::<()>().await;
        });
        let error = timeout(Duration::from_secs(5), channel.call("ping", vec![]))
            .await?
            .unwrap_err();
        let error = error.downcast_ref::<SignerSocketError>().unwrap();
        assert_eq!(error.code, 1);
        Ok(())
    }

    #[tokio::test]
    async fn logs_in_keeps_the_secret_and_signs_on_a_later_connection() -> Result<()> {
        let keys = Keys::generate();
        let (dir, path, signer) = serve(vec![keys.clone()]).await;
        isolate_secrets(&dir);
        // A fresh client isn't logged in to anything.
        assert!(is_not_found(
            &SocketSigner::connect(path.clone(), keys.public_key())
                .await
                .unwrap_err()
        ));

        let login = SocketSigner::login(path.clone(), None).await?;
        assert_eq!(login.public_key(), keys.public_key());
        let permissions = signer.requests.lock().unwrap().last().unwrap().1.clone();
        assert!(
            permissions[0]
                .as_array()
                .unwrap()
                .contains(&json!({"type": "sign_event", "kind": Kind::GitPatch.as_u16()}))
        );
        assert_eq!(
            crate::login::credential_store::signer_socket_secret(&path)?,
            signer.secret()
        );
        let stored = dir.path().join("signer-socket.json");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&stored)?.permissions().mode() & 0o077, 0);

        // A later run presents the secret and is still logged in.
        let later = SocketSigner::connect(path.clone(), keys.public_key()).await?;
        assert_eq!(
            signer.hellos.lock().unwrap().last().unwrap(),
            &signer.secret()
        );
        let unsigned = EventBuilder::new(Kind::TextNote, "hi").finalize_unsigned(keys.public_key());
        let id = unsigned.compute_id();
        let event = later.sign_event(unsigned).await?;
        assert_eq!(event.id, id);
        let (method, params) = signer.requests.lock().unwrap().last().unwrap().clone();
        assert_eq!(method, "sign_event");
        assert_eq!(params[1], json!(keys.public_key().to_hex()));
        assert!(params[0].get("pubkey").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn malformed_ping_cannot_confirm_a_saved_login() -> Result<()> {
        let keys = Keys::generate();
        let account = keys.public_key();
        let (dir, path, signer) = serve(vec![keys]).await;
        isolate_secrets(&dir);
        SocketSigner::login(path.clone(), Some(account)).await?;
        *signer.pong.lock().unwrap() = json!(false);
        assert!(SocketSigner::connect(path.clone(), account).await.is_err());
        assert!(ping(path, Some(account)).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn a_dropped_connection_reconnects_with_the_secret() -> Result<()> {
        let keys = Keys::generate();
        let (dir, path, signer) = serve(vec![keys.clone()]).await;
        isolate_secrets(&dir);
        let login = SocketSigner::login(path, None).await?;
        // Drop the connection, as when the signer restarts.
        *login.channel.connection.lock().await = None;
        let unsigned =
            EventBuilder::new(Kind::TextNote, "again").finalize_unsigned(keys.public_key());
        login.sign_event(unsigned).await?.verify()?;
        let hellos = signer.hellos.lock().unwrap().clone();
        assert_eq!(hellos.len(), 2);
        assert_eq!(hellos[1], signer.secret());
        Ok(())
    }

    #[tokio::test]
    async fn login_for_a_particular_account_checks_what_the_user_picked() -> Result<()> {
        let (alice, bob) = (Keys::generate(), Keys::generate());
        let (dir, path, signer) = serve(vec![alice.clone(), bob.clone()]).await;
        isolate_secrets(&dir);
        *signer.pick.lock().unwrap() = 1;
        let error = SocketSigner::login(path.clone(), Some(alice.public_key()))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("you picked"));
        let login = SocketSigner::login(path, Some(bob.public_key())).await?;
        assert_eq!(login.public_key(), bob.public_key());
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_first_logins_share_one_secret() -> Result<()> {
        let (alice, bob) = (Keys::generate(), Keys::generate());
        let (dir, path, signer) = serve(vec![alice.clone(), bob.clone()]).await;
        isolate_secrets(&dir);
        let first = SocketSigner::login(path.clone(), None);
        let second = async {
            tokio::task::yield_now().await;
            *signer.pick.lock().unwrap() = 1;
            SocketSigner::login(path.clone(), None).await
        };
        let (first, second) = tokio::join!(first, second);
        let accounts = [first?.public_key(), second?.public_key()];
        assert_eq!(signer.secrets.lock().unwrap().len(), 1);
        // Both logins stay usable under the one saved secret.
        for account in accounts {
            SocketSigner::connect(path.clone(), account).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn ping_and_disconnect_never_ask_and_log_out() -> Result<()> {
        let keys = Keys::generate();
        let (dir, path, signer) = serve(vec![keys.clone()]).await;
        isolate_secrets(&dir);
        ping(path.clone(), None).await?;
        assert!(is_not_found(
            &ping(path.clone(), Some(keys.public_key()))
                .await
                .unwrap_err()
        ));
        SocketSigner::login(path.clone(), None).await?;
        ping(path.clone(), Some(keys.public_key())).await?;
        disconnect(path.clone(), keys.public_key()).await?;
        assert!(is_not_found(
            &ping(path.clone(), Some(keys.public_key()))
                .await
                .unwrap_err()
        ));
        // Logging out of an account ngit isn't logged in to also succeeds.
        disconnect(path, Keys::generate().public_key()).await?;
        let methods = signer
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|(method, _)| method.clone())
            .collect::<Vec<_>>();
        assert_eq!(methods.iter().filter(|m| *m == "get_public_key").count(), 1);
        Ok(())
    }
}
