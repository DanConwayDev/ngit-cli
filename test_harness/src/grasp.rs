//! ngit-grasp subprocess fixture.
//!
//! Spawns the real `ngit-grasp` binary in in-memory test mode on a loopback
//! port and waits for it to start accepting connections. Modelled on
//! ngit-grasp's own `tests/common/relay.rs` — same env-var configuration,
//! same HTTP readiness probe, same drop-based shutdown.
//!
//! We deliberately do **not** link against `ngit_grasp` as a library: it pulls
//! in `clap`, `dotenvy`, `tracing-subscriber`, etc., none of which are wanted
//! in a test crate. Subprocess management is the same model used in
//! production and exercises the actual wire protocol.
//!
//! ## Binary discovery
//!
//! 1. `$NGIT_GRASP_BIN` — explicit override (preferred on CI).
//! 2. `<workspace_parent>/ngit-grasp/target/release/ngit-grasp` — convenient
//!    local-dev fallback for the sibling-clone layout assumed by the design
//!    doc.
//! 3. Fail with a clear error pointing at the design doc.
//!
//! ## Process lifecycle
//!
//! Subprocess startup uses [`std::process::Command`] — `wait_for_ready` uses
//! [`tokio::net::TcpStream`] so we don't block the test runtime. Shutdown
//! happens in `Drop`: `kill` + (blocking) `wait` to reap. The `wait` is
//! cheap because the process has already been signalled, but it does keep
//! drop synchronous, matching the ngit-grasp upstream pattern.

use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use nostr_sdk::prelude::*;
use tempfile::TempDir;
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::{JoinHandle, JoinSet},
    time::sleep,
};

use crate::{
    port::{self, PortReservation, UnavailableTcpEndpoint},
    query,
};

/// How long to wait for ngit-grasp to handle HTTP requests before giving up.
const READY_TIMEOUT: Duration = Duration::from_secs(15);
/// Poll interval for the readiness probe.
const READY_POLL: Duration = Duration::from_millis(100);
/// Per-attempt timeout for the HTTP readiness probe once TCP connects.
const READY_PROBE_TIMEOUT: Duration = Duration::from_secs(1);
/// Compatibility limit for older Grasp binaries that bind their own port.
/// Binaries supporting listener handoff retain the socket and never retry an
/// early exit: such an exit is a startup error, not a possible bind race.
const MAX_BIND_ATTEMPTS: usize = 5;

/// A spawned `ngit-grasp` subprocess plus the tempdir holding its git data.
///
/// Drop the value to terminate the subprocess and reclaim the tempdir.
#[derive(Debug)]
pub struct GraspServer {
    role: String,
    /// `http://127.0.0.1:<port><base-path>` — the form
    /// `Params::default()`'s `grasp_default_set` and `--grasp-server` flag
    /// both accept after passing through `normalize_grasp_server_url`.
    url: String,
    /// Public mount point passed to ngit-grasp as `NGIT_BASE_PATH`.
    /// Root-mounted fixtures store `/`; path-mounted fixtures store the
    /// normalized prefix, for example `/services/grasp`.
    base_path: String,
    port: u16,
    process: Child,
    forwarder: Option<GraspForwarder>,
    /// Held purely to keep the tempdir alive — `git_data_path` shares its
    /// lifetime.
    _git_data_dir: TempDir,
    git_data_path: PathBuf,
}

/// Dropping the sender stops the accept loop even on early test teardown.
#[derive(Debug)]
struct GraspForwarder {
    stop: oneshot::Sender<()>,
    task: JoinHandle<std::io::Result<TcpListener>>,
}

impl GraspServer {
    /// Spawn ngit-grasp on the port held by `reservation`, wait for it to
    /// be ready, then return.
    ///
    /// New Grasp binaries inherit the reserved listener on Unix. Older binaries
    /// retain the bounded release-and-retry fallback for compatibility.
    pub(crate) async fn start(
        role: impl Into<String>,
        reservation: PortReservation,
    ) -> Result<Self> {
        Self::start_inner(role.into(), reservation, false, None, "/".to_string(), None).await
    }

    /// Spawn ngit-grasp beneath a non-root public URL path.
    pub(crate) async fn start_at_base_path(
        role: impl Into<String>,
        reservation: PortReservation,
        base_path: String,
    ) -> Result<Self> {
        Self::start_inner(role.into(), reservation, false, None, base_path, None).await
    }

    /// Spawn ngit-grasp with GRASP-06 `/prs/` endpoint enabled
    /// (`NGIT_GRASP06_ENABLE=true`).
    ///
    /// Identical to [`start`][Self::start] in every other respect: same
    /// port reservation logic, same listener handoff, same GRASP-01
    /// relay surface. The only difference is the additional env var that
    /// opts the process into serving
    /// `/prs/<npub>/<percent-encoded-identifier>.git` as described in
    /// GRASP-06 (`/persistent/clones/grasp/06.md`).
    pub(crate) async fn start_grasp06(
        role: impl Into<String>,
        reservation: PortReservation,
    ) -> Result<Self> {
        Self::start_inner(role.into(), reservation, true, None, "/".to_string(), None).await
    }

    /// Spawn a path-mounted ngit-grasp with the GRASP-06 `/prs/` endpoint
    /// enabled beneath the same public prefix.
    pub(crate) async fn start_grasp06_at_base_path(
        role: impl Into<String>,
        reservation: PortReservation,
        base_path: String,
    ) -> Result<Self> {
        Self::start_inner(role.into(), reservation, true, None, base_path, None).await
    }

    /// Spawn a GRASP-08 private service whose static membership contains the
    /// supplied npub.
    pub(crate) async fn start_private(
        role: impl Into<String>,
        reservation: PortReservation,
        member: String,
    ) -> Result<Self> {
        Self::start_inner(
            role.into(),
            reservation,
            false,
            Some(member),
            "/".to_string(),
            None,
        )
        .await
    }

    /// Keep the advertised listener in the harness while a real GRASP process
    /// serves behind it. This also works when the subprocess binds its own
    /// port.
    pub(crate) async fn start_for_outage(role: String) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let public_port = listener.local_addr()?.port();
        let mut server = Self::start_inner(
            role,
            port::reserve_port()?,
            false,
            None,
            "/".to_string(),
            Some(public_port),
        )
        .await?;
        let backend_port = server.port;
        let (stop, mut stopping) = oneshot::channel();
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    _ = &mut stopping => {
                        connections.shutdown().await;
                        return Ok(listener);
                    }
                    accepted = listener.accept() => {
                        let (mut client, _) = accepted?;
                        connections.spawn(async move {
                            let mut upstream = TcpStream::connect(("127.0.0.1", backend_port)).await?;
                            tokio::io::copy_bidirectional(&mut client, &mut upstream).await
                        });
                    }
                    Some(_) = connections.join_next() => {}
                }
            }
        });
        server.forwarder = Some(GraspForwarder { stop, task });
        Ok(server)
    }

    /// Stop forwarding both Git and relay traffic, then stop the subprocess.
    /// The returned guard closes connections on the advertised address.
    pub(crate) async fn into_unavailable(mut self) -> Result<UnavailableTcpEndpoint> {
        let forwarder = self
            .forwarder
            .take()
            .context("GRASP server was not configured for an outage")?;
        drop(forwarder.stop);
        let listener = forwarder
            .task
            .await
            .context("GRASP forwarder stopped unexpectedly")??;
        UnavailableTcpEndpoint::from_listener(listener)
    }

    /// Common implementation for [`start`][Self::start] and
    /// [`start_grasp06`][Self::start_grasp06]. `grasp06` controls whether
    /// `NGIT_GRASP06_ENABLE=true` is passed to the subprocess.
    async fn start_inner(
        role: String,
        reservation: PortReservation,
        grasp06: bool,
        private_member: Option<String>,
        base_path: String,
        public_port: Option<u16>,
    ) -> Result<Self> {
        let binary = locate_binary()?;

        let mut reservation = Some(reservation);
        for attempt in 1..=MAX_BIND_ATTEMPTS {
            // Each attempt consumes the current reservation. On retry we
            // re-acquire from the kernel — which is guaranteed to give us
            // a port number different from any reservation currently held
            // elsewhere in this process.
            let r = reservation
                .take()
                .expect("reservation always present on attempt entry");
            match Self::try_start_once(
                role.clone(),
                &binary,
                r,
                grasp06,
                private_member.as_deref(),
                &base_path,
                public_port,
            )
            .await
            {
                Ok(server) => return Ok(server),
                Err(StartFailure::EarlyExit { status })
                    if attempt < MAX_BIND_ATTEMPTS && !supports_listener_handoff(&binary) =>
                {
                    eprintln!(
                        "[test_harness] ngit-grasp exited early on attempt \
                         {attempt}/{MAX_BIND_ATTEMPTS} (status: {status:?}); \
                         likely a port-bind race — retrying with a fresh port",
                    );
                    reservation = Some(port::reserve_port().context(
                        "failed to reserve replacement port after ngit-grasp early exit",
                    )?);
                    continue;
                }
                Err(StartFailure::EarlyExit { status }) => {
                    bail!(
                        "ngit-grasp subprocess exited early after {MAX_BIND_ATTEMPTS} attempts \
                         (last exit status: {status:?}). If this is not a port-bind race, \
                         check ngit-grasp logs by temporarily enabling stderr in grasp.rs."
                    );
                }
                Err(StartFailure::Other(e)) => return Err(e),
            }
        }
        unreachable!("MAX_BIND_ATTEMPTS loop terminated without returning")
    }

    /// One attempt at spawning and waiting for ngit-grasp on the given
    /// reservation. Returns `Err(StartFailure::EarlyExit)` specifically
    /// when the subprocess died before becoming ready — the caller may
    /// retry in that case.
    ///
    /// `grasp06` controls whether `NGIT_GRASP06_ENABLE=true` is injected
    /// into the subprocess environment, enabling the `/prs/` endpoint.
    async fn try_start_once(
        role: String,
        binary: &Path,
        reservation: PortReservation,
        grasp06: bool,
        private_member: Option<&str>,
        base_path: &str,
        public_port: Option<u16>,
    ) -> std::result::Result<Self, StartFailure> {
        let port = reservation.port();
        let bind_address = format!("127.0.0.1:{port}");
        let service_suffix = if base_path == "/" { "" } else { base_path };
        let public_address = format!("127.0.0.1:{}", public_port.unwrap_or(port));
        let url = format!("http://{public_address}{service_suffix}");

        let git_data_dir = TempDir::new()
            .context("failed to allocate tempdir for ngit-grasp git data")
            .map_err(StartFailure::Other)?;
        let git_data_path = git_data_dir.path().to_path_buf();
        let log = std::fs::File::create(git_data_path.join("fixture.log"))
            .context("create Grasp fixture log")
            .map_err(StartFailure::Other)?;
        let stderr = log
            .try_clone()
            .context("clone Grasp fixture log handle")
            .map_err(StartFailure::Other)?;

        // Build the Command *before* releasing the reservation so that
        // none of the env-setting allocations happen while the listener
        // is held. We then release immediately before `spawn`.
        let mut cmd = Command::new(binary);
        cmd
            // ngit-grasp writes `.relay-owner.nsec` into CWD on first start
            // if no key is supplied; point that at the tempdir so the file
            // is cleaned up with the rest of the fixture and doesn't litter
            // the test crate's working directory.
            .current_dir(&git_data_path)
            .env("NGIT_BIND_ADDRESS", &bind_address)
            .env("NGIT_DOMAIN", &public_address)
            .env("NGIT_BASE_PATH", base_path)
            .env("NGIT_GIT_DATA_PATH", &git_data_path)
            .env("NGIT_DATABASE_BACKEND", "memory")
            .env("NGIT_TEST", "1")
            .env("NGIT_SYNC_STARTUP_DELAY_SECS", "0")
            .env("NGIT_SYNC_STARTUP_JITTER_MS", "0")
            .env("NGIT_SYNC_DISCONNECT_CHECK_INTERVAL_SECS", "1")
            // Keep successful tests quiet, but retain diagnostics for callers
            // reporting a failure before the fixture's temporary data is gone.
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(stderr));

        // Opt the subprocess into GRASP-06 `/prs/` endpoint support when
        // requested. The env var is consumed by ngit-grasp's config layer
        // (`NGIT_GRASP06_ENABLE`) and is off by default — existing tests
        // that use plain `start()` are unaffected.
        if grasp06 {
            cmd.env("NGIT_GRASP06_ENABLE", "true");
        }
        if let Some(member) = private_member {
            cmd.env("NGIT_PRIVATE_MODE", "true")
                .env("NGIT_PRIVATE_MEMBERS", member)
                .env("NGIT_PRIVATE_PUBLIC_ORIGIN", &url);
        }

        // Keep the bound socket through exec when the binary supports it.
        // Only older binaries need the release-and-bind compatibility path.
        let inherited_listener = if supports_listener_handoff(binary) {
            Some(reservation.into_std_listener())
        } else {
            let _ = reservation.release();
            None
        };
        #[cfg(unix)]
        if let Some(listener) = &inherited_listener {
            use std::os::{fd::AsRawFd, unix::process::CommandExt};
            let fd = listener.as_raw_fd();
            cmd.env("NGIT_TEST_LISTENER_FD", fd.to_string());
            // SAFETY: fcntl is async-signal-safe and the listener stays owned
            // in the parent through spawn. Only the child's descriptor changes.
            unsafe {
                cmd.pre_exec(move || {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }

        let process = cmd
            .spawn()
            .with_context(|| format!("failed to spawn ngit-grasp binary at {}", binary.display()))
            .map_err(StartFailure::Other)?;

        let mut server = Self {
            role,
            url,
            base_path: base_path.to_string(),
            port,
            process,
            forwarder: None,
            _git_data_dir: git_data_dir,
            git_data_path,
        };
        server.wait_for_ready_or_early_exit().await?;
        Ok(server)
    }

    /// Probe the relay with a real HTTP request until it responds 200,
    /// while concurrently watching for the subprocess to exit early (the
    /// signature of a bind-collision). A raw TCP connect can succeed before
    /// Hyper has installed the service that accepts test clients, so HTTP
    /// readiness is the point where websocket REQs may safely begin racing
    /// the relay.
    ///
    /// Mirrors the pattern in ngit-grasp's own test harness, plus the
    /// early-exit detection that lets us retry instead of waiting the full
    /// 15s for a doomed process.
    async fn wait_for_ready_or_early_exit(&mut self) -> std::result::Result<(), StartFailure> {
        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            // Check whether the subprocess has already exited. If so no
            // readiness probe can succeed — bail immediately so the caller
            // can retry with a fresh port.
            match self.process.try_wait() {
                Ok(Some(status)) => return Err(StartFailure::EarlyExit { status }),
                Ok(None) => { /* still running */ }
                Err(e) => {
                    return Err(StartFailure::Other(anyhow::Error::from(e).context(
                        "failed to poll ngit-grasp subprocess status during readiness check",
                    )));
                }
            }

            match self.probe_http_ready().await {
                Ok(_) => {
                    // HTTP service handled a request successfully, so the
                    // accept loop, Hyper service, and relay wiring are ready.

                    return Ok(());
                }
                Err(_) if Instant::now() < deadline => {
                    sleep(READY_POLL).await;
                }
                Err(e) => {
                    return Err(StartFailure::Other(anyhow::anyhow!(
                        "ngit-grasp at 127.0.0.1:{} did not become ready within {:?}: {e}",
                        self.port,
                        READY_TIMEOUT,
                    )));
                }
            }
        }
    }

    async fn probe_http_ready(&self) -> std::io::Result<()> {
        let probe = async {
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", self.port)).await?;
            // Use the relay's HTTP handler rather than a bare TCP connect:
            // this verifies the accept loop and Hyper service are both live,
            // which is what the immediately-following websocket tests need.
            let request = format!(
                "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
                self.base_path, self.port
            );
            stream.write_all(request.as_bytes()).await?;

            let mut response = Vec::new();
            let mut reader = tokio::io::BufReader::new(stream);
            let read =
                tokio::io::AsyncBufReadExt::read_until(&mut reader, b'\n', &mut response).await?;
            if read == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "readiness probe got empty HTTP response",
                ));
            }

            let status = String::from_utf8_lossy(&response[..read]);
            if status.starts_with("HTTP/1.1 200") || status.starts_with("HTTP/1.0 200") {
                Ok(())
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("readiness probe got non-200 response: {status:?}"),
                ))
            }
        };

        tokio::time::timeout(READY_PROBE_TIMEOUT, probe)
            .await
            .unwrap_or_else(|_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "HTTP readiness probe timed out",
                ))
            })
    }

    /// Role label this server was registered under (e.g. `"repo"`).
    pub fn role(&self) -> &str {
        &self.role
    }

    /// `http://127.0.0.1:<port><base-path>` — accepted directly by ngit's
    /// `--grasp-server` flag and by `NGIT_GRASP_DEFAULT_SET`.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// `ws://127.0.0.1:<port><base-path>` — the relay endpoint of the grasp
    /// service. Useful for tests that publish a vanilla event directly (rare;
    /// usually you want [`events`] instead).
    pub fn relay_url(&self) -> String {
        self.url.replacen("http://", "ws://", 1)
    }

    /// Root path under which ngit-grasp creates bare repositories on receipt
    /// of an accepted kind-30617 announcement. Paths are laid out as
    /// `<root>/<npub>/<identifier>.git` (see ngit-grasp
    /// `nostr/policy/announcement.rs::ensure_bare_repository`).
    pub fn git_data_path(&self) -> &Path {
        &self.git_data_path
    }

    /// Last 64 KiB of subprocess output, for failure context rather than
    /// assertions.
    pub fn log_tail(&self) -> String {
        use std::io::{Read, Seek, SeekFrom};
        let tail = (|| -> std::io::Result<Vec<u8>> {
            let mut file = std::fs::File::open(self.git_data_path.join("fixture.log"))?;
            let start = file.metadata()?.len().saturating_sub(64 * 1024);
            file.seek(SeekFrom::Start(start))?;
            let mut bytes = Vec::new();
            file.take(64 * 1024).read_to_end(&mut bytes)?;
            Ok(bytes)
        })();
        match tail {
            Ok(bytes) => format!(
                "Grasp fixture {} log tail:\n{}",
                self.role,
                String::from_utf8_lossy(&bytes)
            ),
            Err(error) => format!("Could not read Grasp fixture {} log: {error}", self.role),
        }
    }

    /// Query ngit-grasp's nostr surface over a real websocket REQ. Identical
    /// shape to [`crate::VanillaRelay::events`]; the wire path is the same,
    /// only the server implementation differs.
    pub async fn events(&self, filter: Filter) -> Result<Vec<Event>> {
        query::fetch_events(&self.relay_url(), filter).await
    }

    /// Complete a NIP-42 handshake and return the relay's explicit decision.
    /// A disconnect, missing acknowledgement or timeout is an error, never a
    /// rejection. Match the acknowledgement to the signed AUTH event so an
    /// unrelated OK cannot satisfy a negative test.
    pub async fn authentication_accepted(&self, keys: &Keys) -> Result<bool> {
        use futures::SinkExt;
        use tokio_tungstenite::{connect_async, tungstenite::Message};

        tokio::time::timeout(
            Duration::from_secs(crate::RelayTimeout::Normal.seconds()),
            async {
                let relay_url = self.relay_url();
                let (mut socket, _) = connect_async(&relay_url).await?;
                let mut auth_id = None;
                while let Some(frame) = socket.next().await {
                    match frame? {
                        Message::Text(text) => match RelayMessage::from_json(text.as_bytes())? {
                            RelayMessage::Auth { challenge } if auth_id.is_none() => {
                                let event = ClientAuthentication::new(
                                    challenge.into_owned(),
                                    RelayUrl::parse(&relay_url)?,
                                )
                                .finalize(keys)?;
                                auth_id = Some(event.id);
                                socket
                                    .send(Message::Text(
                                        ClientMessage::auth(event).as_json().into(),
                                    ))
                                    .await?;
                            }
                            RelayMessage::Ok {
                                event_id, status, ..
                            } if Some(event_id) == auth_id => return Ok(status),
                            _ => {}
                        },
                        Message::Ping(payload) => socket.send(Message::Pong(payload)).await?,
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
                bail!("relay disconnected without acknowledging the AUTH event")
            },
        )
        .await
        .context("timed out waiting for the relay's AUTH acknowledgement")?
    }

    /// Query a GRASP-08 service as an authenticated member. The short-lived
    /// client answers the service's NIP-42 challenge before issuing its REQ.
    pub async fn events_as(&self, keys: &Keys, filter: Filter) -> Result<Vec<Event>> {
        query::fetch_events_as(&self.relay_url(), keys, filter).await
    }
    /// Read the OID that `refs/nostr/<event_id_hex>` resolves to inside the
    /// bare repository at
    /// `<git_data_path>/<npub>/<identifier>.git`.
    ///
    /// Folds the three-step lookup that `tests/send_pr.rs`,
    /// `tests/send_pr_update.rs`, and `tests/send_pr_update_rebase.rs` all
    /// reimplement:
    ///
    /// 1. Build the bare-repo path from `git_data_path()` + `npub` +
    ///    `<identifier>.git`.
    /// 2. Run `git for-each-ref refs/nostr/<event_id_hex>` in that dir.
    /// 3. Trim and return the OID string; error if empty (ref not found = the
    ///    push never landed).
    ///
    /// Returns an error if the ref does not exist — that is a genuine test
    /// failure: the PR data push did not reach this grasp server.
    pub async fn read_nostr_ref(
        &self,
        npub: &str,
        identifier: &str,
        event_id_hex: &str,
    ) -> Result<String> {
        let bare_repo = self
            .git_data_path
            .join(npub)
            .join(format!("{identifier}.git"));
        let refname = format!("refs/nostr/{event_id_hex}");
        let out = tokio::process::Command::new("git")
            .arg("for-each-ref")
            .arg(&refname)
            .arg("--format=%(objectname)")
            .current_dir(&bare_repo)
            .output()
            .await
            .with_context(|| {
                format!(
                    "failed to spawn `git for-each-ref {refname}` in {}",
                    bare_repo.display()
                )
            })?;
        if !out.status.success() {
            bail!(
                "`git for-each-ref {refname}` exited non-zero in {}: {}",
                bare_repo.display(),
                String::from_utf8_lossy(&out.stderr),
            );
        }
        let oid = String::from_utf8(out.stdout)
            .context("git for-each-ref output is not valid UTF-8")?
            .trim()
            .to_string();
        if oid.is_empty() {
            bail!(
                "ref {refname} not found in bare repo at {} — the push did not land",
                bare_repo.display(),
            );
        }
        Ok(oid)
    }

    /// Read the OID that `refs/nostr/<event_id_hex>` resolves to inside the
    /// GRASP-06 `/prs/` bare repository at
    /// `<git_data_path>/prs/<contributor_pubkey_hex>/<identifier>.git`.
    ///
    /// ngit-grasp stores the submitter pubkey as lowercase 64-char hex on disk
    /// even though the HTTP endpoint uses npub (`/prs/<npub>/<id>.git`);
    /// see ngit-grasp `src/grasp06/paths.rs::prs_repo_path`.
    ///
    /// Returns an error if the ref does not exist — that is a genuine test
    /// failure: the PR push to the GRASP-06 `/prs/` endpoint did not land.
    pub async fn read_nostr_ref_prs(
        &self,
        contributor_pubkey_hex: &str,
        identifier: &str,
        event_id_hex: &str,
    ) -> Result<String> {
        let bare_repo = self
            .git_data_path
            .join("prs")
            .join(contributor_pubkey_hex)
            .join(format!("{identifier}.git"));
        let refname = format!("refs/nostr/{event_id_hex}");
        let out = tokio::process::Command::new("git")
            .arg("for-each-ref")
            .arg(&refname)
            .arg("--format=%(objectname)")
            .current_dir(&bare_repo)
            .output()
            .await
            .with_context(|| {
                format!(
                    "failed to spawn `git for-each-ref {refname}` in {}",
                    bare_repo.display()
                )
            })?;
        if !out.status.success() {
            bail!(
                "`git for-each-ref {refname}` exited non-zero in {}: {}",
                bare_repo.display(),
                String::from_utf8_lossy(&out.stderr),
            );
        }
        let oid = String::from_utf8(out.stdout)
            .context("git for-each-ref output is not valid UTF-8")?
            .trim()
            .to_string();
        if oid.is_empty() {
            bail!(
                "ref {refname} not found in GRASP-06 prs bare repo at {} — the push did not land",
                bare_repo.display(),
            );
        }
        Ok(oid)
    }
}

impl Drop for GraspServer {
    fn drop(&mut self) {
        // Kill is best-effort — if the process already exited we don't care.
        // `wait` reaps the zombie; without it CI runs accumulate defunct
        // ngit-grasp entries.
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// Internal failure mode for a single [`GraspServer::try_start_once`] attempt.
///
/// `EarlyExit` is the retry-eligible case (subprocess died before
/// becoming ready — almost always a lost bind race); `Other` is anything
/// else and is propagated unchanged.
enum StartFailure {
    /// The subprocess exited before passing the readiness check.
    EarlyExit { status: std::process::ExitStatus },
    /// Any other error (tempdir, spawn, IO during probe, etc.). Propagated
    /// to the caller without retry.
    Other(anyhow::Error),
}

impl From<StartFailure> for anyhow::Error {
    fn from(value: StartFailure) -> Self {
        match value {
            StartFailure::EarlyExit { status } => anyhow::anyhow!(
                "ngit-grasp subprocess exited before becoming ready (status: {status:?})"
            ),
            StartFailure::Other(e) => e,
        }
    }
}

fn locate_binary() -> Result<PathBuf> {
    if let Ok(p) = std::env::var("NGIT_GRASP_BIN") {
        let path = PathBuf::from(&p);
        if path.exists() {
            return Ok(path);
        }
        bail!(
            "NGIT_GRASP_BIN points to `{p}` but no file exists there. \
             Build ngit-grasp or fix the path; see docs/architecture/test-harness.md."
        );
    }

    // Local-dev fallback:
    // `<workspace_parent>/ngit-grasp/target/release/ngit-grasp`.
    // `CARGO_MANIFEST_DIR` here is `<workspace_root>/test_harness`, so the
    // sibling ngit-grasp clone is two levels up + "ngit-grasp/...".
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .context("test_harness has no parent dir — corrupted layout?")?;
    let workspace_parent = workspace_root
        .parent()
        .context("workspace root has no parent dir — corrupted layout?")?;
    let sibling = workspace_parent.join("ngit-grasp/target/release/ngit-grasp");
    if sibling.exists() {
        return Ok(sibling);
    }

    bail!(
        "ngit-grasp binary not found. Either set NGIT_GRASP_BIN to the binary path, \
         or build a sibling clone at {} (cargo build --release inside ../ngit-grasp). \
         See docs/architecture/test-harness.md.",
        sibling.display()
    );
}

/// Probe the private protocol once per binary path. Older released binaries
/// reject this flag and continue to use the compatibility startup path.
fn supports_listener_handoff(binary: &Path) -> bool {
    if !cfg!(unix) {
        return false;
    }
    static SUPPORT: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, bool>>,
    > = std::sync::OnceLock::new();
    let mut cache = SUPPORT
        .get_or_init(Default::default)
        .lock()
        .expect("listener support cache");
    *cache.entry(binary.to_path_buf()).or_insert_with(|| {
        Command::new(binary)
            .arg("--internal-test-listener-support")
            .env_remove("NGIT_TEST_LISTENER_FD")
            .stdin(Stdio::null())
            .output()
            .is_ok_and(|output| {
                output.status.success() && output.stdout == b"ngit-test-listener-v1\n"
            })
    })
}
