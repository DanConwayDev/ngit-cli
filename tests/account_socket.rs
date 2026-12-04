//! Socket logins must not replace a selected account or its signing backend.
#![cfg(unix)]

use std::{
    collections::HashSet,
    path::Path,
    process::Output,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use nostr::prelude::*;
use serde_json::{Value, json};
use test_harness::{Harness, PublishRepoOpts, Repo};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
};

struct Socket {
    state: Arc<SocketState>,
    task: tokio::task::JoinHandle<()>,
}

struct SocketState {
    keys: Keys,
    other: Keys,
    /// The user picks `other` instead of `keys` when asked to log in.
    pick_other: AtomicBool,
    /// The secret of the one client (ngit) the signer knows, and the accounts
    /// it is logged in to.
    secret: Mutex<Option<String>>,
    logins: Mutex<HashSet<String>>,
    locked: AtomicBool,
    signed: AtomicUsize,
    logins_asked: AtomicUsize,
    disconnects: AtomicUsize,
    refuse_disconnect: AtomicBool,
    connections: AtomicUsize,
    lock_after: AtomicUsize,
    stalled: AtomicBool,
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl SocketState {
    fn logged_in(&self, npub: &PublicKey) -> bool {
        self.logins.lock().unwrap().contains(&npub.to_hex())
    }

    /// Answer one request from a client that presented `client_secret`.
    fn answer(&self, client_secret: &mut Option<String>, method: &str, params: &[Value]) -> Value {
        let error = |code: i64, message: &str| json!({"error": {"code": code, "message": message}});
        let recognized = client_secret.is_some() && *client_secret == *self.secret.lock().unwrap();
        let account = params.last().and_then(Value::as_str);
        if method != "get_public_key" && account.is_some_and(|account| account.len() != 64) {
            return error(3, "invalid params");
        }
        let logged_in = |account: &str| recognized && self.logins.lock().unwrap().contains(account);
        match method {
            "ping" => match account {
                None => json!({"result": "pong"}),
                Some(account) if logged_in(account) => json!({"result": "pong"}),
                Some(_) => error(4, "not logged in"),
            },
            "get_public_key" => {
                self.logins_asked.fetch_add(1, Ordering::SeqCst);
                let keys = if self.pick_other.load(Ordering::SeqCst) {
                    &self.other
                } else {
                    &self.keys
                };
                let pubkey = keys.public_key().to_hex();
                let mut response = json!({"result": pubkey});
                if !recognized {
                    let secret = Keys::generate().public_key().to_hex();
                    *self.secret.lock().unwrap() = Some(secret.clone());
                    self.logins.lock().unwrap().clear();
                    *client_secret = Some(secret.clone());
                    response["secret"] = json!(secret);
                }
                self.logins.lock().unwrap().insert(pubkey);
                response
            }
            "disconnect" => {
                self.disconnects.fetch_add(1, Ordering::SeqCst);
                if self.refuse_disconnect.load(Ordering::SeqCst) {
                    return json!({"result": false});
                }
                if recognized {
                    self.logins
                        .lock()
                        .unwrap()
                        .remove(account.unwrap_or_default());
                }
                json!({"result": true})
            }
            "sign_event" => {
                let account = account.unwrap_or_default();
                if !logged_in(account) {
                    return error(4, "not logged in");
                }
                let mut fields = params[0]
                    .as_object()
                    .expect("template must be an object")
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>();
                fields.sort();
                assert_eq!(fields, ["content", "created_at", "kind", "tags"]);
                let keys = [&self.keys, &self.other]
                    .into_iter()
                    .find(|keys| keys.public_key().to_hex() == account)
                    .unwrap();
                let mut unsigned = params[0].clone();
                unsigned["pubkey"] = json!(account);
                let unsigned = UnsignedEvent::from_json(unsigned.to_string()).unwrap();
                self.signed.fetch_add(1, Ordering::SeqCst);
                json!({"result": keys.sign_event(unsigned).unwrap()})
            }
            _ => panic!("unexpected socket method: {method}"),
        }
    }
}

impl Socket {
    async fn start(path: &Path) -> Result<Self> {
        Self::start_with_keys(path, Keys::generate()).await
    }

    async fn start_with_keys(path: &Path, keys: Keys) -> Result<Self> {
        let listener = UnixListener::bind(path)?;
        let state = Arc::new(SocketState {
            keys,
            other: Keys::generate(),
            pick_other: AtomicBool::new(false),
            secret: Mutex::new(None),
            logins: Mutex::new(HashSet::new()),
            locked: AtomicBool::new(false),
            signed: AtomicUsize::new(0),
            logins_asked: AtomicUsize::new(0),
            disconnects: AtomicUsize::new(0),
            refuse_disconnect: AtomicBool::new(false),
            connections: AtomicUsize::new(0),
            lock_after: AtomicUsize::new(usize::MAX),
            stalled: AtomicBool::new(false),
        });
        let server = state.clone();
        let task = tokio::spawn(async move {
            let mut clients = tokio::task::JoinSet::new();
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let state = server.clone();
                let connection = state.connections.fetch_add(1, Ordering::SeqCst) + 1;
                clients.spawn(async move {
                    if state.stalled.load(Ordering::SeqCst) {
                        std::future::pending::<()>().await;
                    }
                    let (read, mut write) = stream.into_split();
                    write
                        .write_all(b"{\"name\":\"test\",\"supported_methods\":[\"get_public_key\",\"sign_event\",\"nip44_encrypt\",\"nip44_decrypt\",\"ping\",\"disconnect\"]}\n")
                        .await
                        .unwrap();
                    let mut client_secret = None;
                    let (mut hellos, mut requests) = (0, 0);
                    let mut lines = BufReader::new(read).lines();
                    while let Some(line) = lines.next_line().await.unwrap() {
                        let message: Value = serde_json::from_str(&line).unwrap();
                        let Some(method) = message["method"].as_str() else {
                            // The hello: at most once, before the first request.
                            hellos += 1;
                            assert!(hellos == 1 && requests == 0, "misplaced hello");
                            assert_eq!(message["client"], "ngit");
                            client_secret = message["secret"].as_str().map(str::to_string);
                            continue;
                        };
                        requests += 1;
                        let params = message["params"].as_array().cloned().unwrap_or_default();
                        let mut response = if state.locked.load(Ordering::SeqCst)
                            || connection > state.lock_after.load(Ordering::SeqCst)
                        {
                            json!({"error": {"code": 10, "message": "locked"}})
                        } else {
                            state.answer(&mut client_secret, method, &params)
                        };
                        response["id"] = message["id"].clone();
                        if write
                            .write_all(format!("{response}\n").as_bytes())
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });
        Ok(Self { state, task })
    }
}

async fn fixture() -> Result<(Harness, Repo, Socket)> {
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .with_relay("default")
    .with_grasp_server("repo")
    .build()
    .await?;
    let (mut repo, _) = harness.publish_repo(PublishRepoOpts::default()).await?;
    for key in [
        "nostr.nsec",
        "nostr.npub",
        "nostr.signer",
        "nostr.bunker-uri",
        "nostr.bunker-app-key",
    ] {
        repo.git(["config", "--unset-all", key]).output().await?;
    }
    repo.set_env("NGIT_SECRET_STORAGE", "file");
    repo.set_env(
        "NGIT_KEYRING_FILE",
        repo.dir().join("credentials.json").to_str().unwrap(),
    );
    let path = repo.dir().join("signer.sock");
    let socket = Socket::start(&path).await?;
    repo.git_ok(
        ["config", "nostr.signer-socket", path.to_str().unwrap()],
        "select isolated socket",
    )
    .await?;
    Ok((harness, repo, socket))
}

async fn run(repo: &Repo, args: &[&str]) -> Result<Output> {
    tokio::time::timeout(
        Duration::from_secs(30),
        repo.ngit(args).kill_on_drop(true).output(),
    )
    .await
    .context("account command exceeded its deadline")?
    .context("launch ngit")
}

fn success(output: &Output) {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn run_ok(repo: &Repo, args: &[&str]) -> Result<Output> {
    let output = run(repo, args).await?;
    success(&output);
    Ok(output)
}

async fn inventory(repo: &Repo) -> Result<Value> {
    let output = run_ok(repo, &["account", "whoami", "--offline", "--json"]).await?;
    Ok(serde_json::from_slice(&output.stdout)?)
}

async fn login(repo: &Repo, keys: &Keys, profile: &str) -> Result<()> {
    run_ok(
        repo,
        &[
            "account",
            "login",
            "--local",
            "--profile",
            profile,
            "--offline",
            "--nsec",
            &keys.secret_key().to_bech32()?,
        ],
    )
    .await?;
    Ok(())
}

async fn socket_profile(repo: &Repo, npub: &str, profile: &str) -> Result<()> {
    run_ok(
        repo,
        &[
            "account",
            "login",
            npub,
            "--socket",
            "--profile",
            profile,
            "--no-activate",
            "--offline",
        ],
    )
    .await?;
    Ok(())
}

fn aliases_for<'a>(state: &'a Value, npub: &str) -> &'a Vec<Value> {
    state["accounts"]
        .as_array()
        .expect("missing accounts")
        .iter()
        .find(|account| account["npub"] == npub)
        .expect("missing account")["aliases"]
        .as_array()
        .expect("missing aliases")
}

async fn issue(repo: &Repo, subject: &str, selector: Option<&str>) -> Result<Output> {
    let mut args = vec![
        "issue",
        "create",
        "--subject",
        subject,
        "--body",
        "socket selection regression",
        "--json",
    ];
    if let Some(selector) = selector {
        args.extend(["--signer", selector]);
    }
    run(repo, &args).await
}

async fn signed_issue(
    harness: &Harness,
    repo: &Repo,
    subject: &str,
    selector: Option<&str>,
) -> Result<PublicKey> {
    success(&issue(repo, subject, selector).await?);
    let events = harness
        .grasp("repo")
        .events(Filter::new().kind(Kind::GitIssue))
        .await?;
    let event = events
        .iter()
        .find(|event| {
            event
                .tags
                .iter()
                .any(|tag| tag.as_slice() == ["subject", subject])
        })
        .context("issue was not published")?;
    event.verify()?;
    Ok(event.pubkey)
}

#[tokio::test]
async fn socket_login_is_saved_and_logout_disconnects_it() -> Result<()> {
    let (harness, repo, socket) = fixture().await?;
    let npub = socket.state.keys.public_key().to_bech32()?;
    // The signer has no default account: without a login, nothing signs.
    assert!(!issue(&repo, "no-login", None).await?.status.success());
    assert_eq!(socket.state.logins_asked.load(Ordering::SeqCst), 0);
    let state = inventory(&repo).await?;
    assert_eq!(state["socket"]["state"], "available");
    assert_eq!(state["socket"]["active"], false);
    assert_eq!(socket.state.logins_asked.load(Ordering::SeqCst), 0);

    // Logging in asks the signer once and saves the account the user picked.
    run_ok(
        &repo,
        &["account", "login", "--socket", "--local", "--offline"],
    )
    .await?;
    assert_eq!(socket.state.logins_asked.load(Ordering::SeqCst), 1);
    assert_eq!(
        repo.config("nostr.signer").await?.as_deref(),
        Some(npub.as_str())
    );
    // The client secret is kept apart from Git config.
    let secret = socket.state.secret.lock().unwrap().clone().unwrap();
    let saved = std::fs::read_to_string(repo.dir().join("credentials.json.signer-socket"))?;
    assert!(saved.contains(&secret));
    let config = std::fs::read_to_string(repo.dir().join(".git/config"))?;
    assert!(!config.contains(&secret));

    // Later commands present the secret and sign without asking again.
    assert_eq!(
        signed_issue(&harness, &repo, "socket-login", None).await?,
        socket.state.keys.public_key()
    );
    assert_eq!(socket.state.logins_asked.load(Ordering::SeqCst), 1);
    let state = inventory(&repo).await?;
    assert_eq!(state["socket"]["active"], true);
    assert_eq!(state["socket"]["npub"], npub);

    // Logout logs ngit out in the signer, without asking.
    run_ok(&repo, &["account", "logout", "--json"]).await?;
    assert_eq!(repo.config("nostr.signer").await?, None);
    assert_eq!(socket.state.disconnects.load(Ordering::SeqCst), 1);
    assert!(!socket.state.logged_in(&socket.state.keys.public_key()));
    assert!(!issue(&repo, "logged-out", None).await?.status.success());
    // Logging out with nothing selected is not an error.
    run_ok(&repo, &["account", "logout", "--json"]).await?;
    Ok(())
}

#[tokio::test]
async fn socket_logout_needs_no_credential_store() -> Result<()> {
    let (_harness, repo, socket) = fixture().await?;
    run_ok(
        &repo,
        &["account", "login", "--socket", "--local", "--offline"],
    )
    .await?;
    // A socket login holds no credential, so an unreachable OS store (no
    // session bus, say) must not stop logout.
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        repo.ngit(["account", "logout", "--json"])
            .env("NGIT_TEST_OS_STORE_UNAVAILABLE", "true")
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    success(&output);
    assert_eq!(repo.config("nostr.signer").await?, None);
    assert_eq!(socket.state.disconnects.load(Ordering::SeqCst), 1);
    assert!(!socket.state.logged_in(&socket.state.keys.public_key()));
    Ok(())
}

#[tokio::test]
async fn an_expired_socket_login_fails_with_guidance_and_keeps_the_selection() -> Result<()> {
    let (_harness, repo, socket) = fixture().await?;
    let npub = socket.state.keys.public_key().to_bech32()?;
    run_ok(
        &repo,
        &["account", "login", "--socket", "--local", "--offline"],
    )
    .await?;
    // The signer forgets the login, as when it expires.
    socket.state.logins.lock().unwrap().clear();
    let output = issue(&repo, "expired", None).await?;
    assert!(!output.status.success());
    let error: Value = serde_json::from_slice(&output.stdout)?;
    assert!(
        error["error"]
            .as_str()
            .context("missing error")?
            .contains("account login --socket")
    );
    // Saved selections only change when the user asks.
    assert_eq!(
        repo.config("nostr.signer").await?.as_deref(),
        Some(npub.as_str())
    );
    assert_eq!(socket.state.logins_asked.load(Ordering::SeqCst), 1);
    let state = inventory(&repo).await?;
    assert_eq!(state["socket"]["active"], false);
    assert!(
        state["socket"]["error"]
            .as_str()
            .unwrap()
            .contains("not logged in")
    );
    Ok(())
}

#[tokio::test]
async fn same_identity_profile_keeps_its_own_backend() -> Result<()> {
    let (harness, repo, socket) = fixture().await?;
    login(&repo, &socket.state.keys, "work").await?;
    assert_eq!(
        signed_issue(&harness, &repo, "same-identity", None).await?,
        socket.state.keys.public_key()
    );
    assert_eq!(socket.state.signed.load(Ordering::SeqCst), 0);
    // A broken explicit profile must not fall back, even to the same identity.
    repo.git_ok(
        ["config", "nostr.signer", "missing-profile"],
        "break selection",
    )
    .await?;
    assert!(!issue(&repo, "must-not-sign", None).await?.status.success());
    assert_eq!(socket.state.signed.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn explicit_npub_logs_in_once_then_prefers_the_socket_and_falls_back_when_logged_out()
-> Result<()> {
    let (harness, repo, socket) = fixture().await?;
    let npub = socket.state.other.public_key().to_bech32()?;
    // Asking for an account the signer isn't logged in to logs in, and the
    // user must pick that account.
    let output = issue(&repo, "picked-another", Some(&npub)).await?;
    assert!(!output.status.success());
    assert_eq!(socket.state.signed.load(Ordering::SeqCst), 0);
    socket.state.pick_other.store(true, Ordering::SeqCst);
    // The identity is usable without any ngit credentials.
    assert_eq!(
        signed_issue(&harness, &repo, "socket-only-npub", Some(&npub)).await?,
        socket.state.other.public_key()
    );
    let asked = socket.state.logins_asked.load(Ordering::SeqCst);
    assert_eq!(asked, 2);
    login(&repo, &socket.state.other, "work").await?;
    let count = socket.state.signed.load(Ordering::SeqCst);
    assert_eq!(
        signed_issue(&harness, &repo, "socket-first", Some(&npub)).await?,
        socket.state.other.public_key()
    );
    assert!(socket.state.signed.load(Ordering::SeqCst) > count);
    assert_eq!(socket.state.logins_asked.load(Ordering::SeqCst), asked);
    assert_eq!(repo.config("nostr.signer").await?.as_deref(), Some("work"));
    run_ok(&repo, &["account", "login", &npub, "--local", "--offline"]).await?;
    assert_eq!(
        repo.config("nostr.signer").await?.as_deref(),
        Some(npub.as_str())
    );
    assert_eq!(
        signed_issue(&harness, &repo, "saved-npub", None).await?,
        socket.state.other.public_key()
    );
    assert_eq!(inventory(&repo).await?["socket"]["active"], true);
    socket.state.locked.store(true, Ordering::SeqCst);
    let output = issue(&repo, "locked", Some(&npub)).await?;
    assert!(!output.status.success());
    let error: Value = serde_json::from_slice(&output.stdout)?;
    assert!(
        error["error"]
            .as_str()
            .context("missing error")?
            .contains("locked")
    );
    // A named local-key profile still works while the same socket is locked.
    assert_eq!(
        signed_issue(&harness, &repo, "profile-while-locked", Some("work")).await?,
        socket.state.other.public_key()
    );
    socket.state.locked.store(false, Ordering::SeqCst);
    repo.git_ok(["config", "nostr.signer-socket", "false"], "disable socket")
        .await?;
    assert_eq!(
        signed_issue(&harness, &repo, "disabled-fallback", Some(&npub)).await?,
        socket.state.other.public_key()
    );
    repo.git_ok(
        [
            "config",
            "nostr.signer-socket",
            repo.dir().join("signer.sock").to_str().unwrap(),
        ],
        "restore socket",
    )
    .await?;
    // Saved credentials sign for an account ngit is logged out of in the
    // socket, without asking it to log in.
    let outside = Keys::generate();
    login(&repo, &outside, "outside").await?;
    let asked = socket.state.logins_asked.load(Ordering::SeqCst);
    assert_eq!(
        signed_issue(
            &harness,
            &repo,
            "not-logged-in-fallback",
            Some(&outside.public_key().to_bech32()?)
        )
        .await?,
        outside.public_key()
    );
    assert_eq!(socket.state.logins_asked.load(Ordering::SeqCst), asked);
    Ok(())
}

#[tokio::test]
async fn socket_profiles_pin_an_account_and_logout_removes_only_the_binding() -> Result<()> {
    let (harness, repo, socket) = fixture().await?;
    socket.state.pick_other.store(true, Ordering::SeqCst);
    let npub = socket.state.other.public_key().to_bech32()?;
    // socket is now an ordinary profile name. Save without selecting it.
    socket_profile(&repo, &npub, "socket").await?;
    assert_eq!(repo.config("nostr.signer").await?, None);
    assert_eq!(inventory(&repo).await?["socket"]["npub"], Value::Null);
    login(&repo, &socket.state.other, "work").await?;
    run_ok(
        &repo,
        &["account", "login", "socket", "--local", "--offline"],
    )
    .await?;
    assert_eq!(
        repo.config("nostr.signer").await?.as_deref(),
        Some("socket")
    );
    assert_eq!(inventory(&repo).await?["socket"]["npub"], npub);
    assert_eq!(
        signed_issue(&harness, &repo, "pinned-profile", None).await?,
        socket.state.other.public_key()
    );
    repo.git_ok(
        ["config", "nostr.signer-socket", "false"],
        "disable profile backend",
    )
    .await?;
    assert!(!issue(&repo, "strict-profile", None).await?.status.success());
    // Removal needs no live signer and does not touch its keys.
    run_ok(&repo, &["account", "logout", "--json"]).await?;
    assert_eq!(repo.config("nostr.signer").await?, None);
    let state = inventory(&repo).await?;
    assert_eq!(state["socket"]["active"], false);
    assert!(aliases_for(&state, &npub).contains(&json!("work")));
    assert_eq!(
        signed_issue(&harness, &repo, "retained-local-profile", Some("work")).await?,
        socket.state.other.public_key()
    );
    let stored: Value =
        serde_json::from_slice(&std::fs::read(repo.dir().join("credentials.json"))?)?;
    assert!(stored.get("nostr/alias:socket").is_none());
    Ok(())
}

#[tokio::test]
async fn inventory_reuses_socket_results_and_bounds_total_probe_time() -> Result<()> {
    let (_harness, repo, socket) = fixture().await?;
    socket.state.pick_other.store(true, Ordering::SeqCst);
    let npub = socket.state.other.public_key().to_bech32()?;
    login(&repo, &socket.state.other, "work").await?;
    for alias in ["desktop", "backup"] {
        socket_profile(&repo, &npub, alias).await?;
    }
    repo.git_ok(["config", "nostr.signer", &npub], "select socket identity")
        .await?;
    let before = socket.state.connections.load(Ordering::SeqCst);
    socket.state.lock_after.store(before + 1, Ordering::SeqCst);

    // One successful probe must serve the scope, status, aliases and signers,
    // even if a subsequent connection would fail.
    let state = inventory(&repo).await?;
    assert_eq!(socket.state.connections.load(Ordering::SeqCst), before + 1);
    assert_eq!(state["socket"]["active"], true);
    assert_eq!(state["socket"]["npub"], npub);
    for alias in ["desktop", "backup", "work"] {
        assert!(aliases_for(&state, &npub).contains(&json!(alias)));
    }

    // Failures are shared too, but each invocation takes a fresh snapshot.
    let state = inventory(&repo).await?;
    assert_eq!(socket.state.connections.load(Ordering::SeqCst), before + 2);
    assert_eq!(state["socket"]["active"], false);
    assert!(
        state["socket"]["error"]
            .as_str()
            .unwrap()
            .contains("locked")
    );
    assert!(aliases_for(&state, &npub).contains(&json!("work")));

    // A stalled daemon consumes one shared budget, even for distinct accounts.
    // The timeout is a test deadline; no wall-clock sleep drives the fixture.
    repo.git_ok(
        [
            "config",
            "nostr.signer",
            &socket.state.keys.public_key().to_bech32()?,
        ],
        "select another socket identity",
    )
    .await?;
    socket.state.stalled.store(true, Ordering::SeqCst);
    let state = tokio::time::timeout(Duration::from_secs(5), inventory(&repo))
        .await
        .context("inventory exceeded its shared probe budget")??;
    assert_eq!(socket.state.connections.load(Ordering::SeqCst), before + 3);
    assert_eq!(state["socket"]["active"], false);
    assert!(
        state["socket"]["error"]
            .as_str()
            .unwrap()
            .contains("budget exhausted")
    );
    Ok(())
}

#[tokio::test]
async fn unavailable_socket_profile_retains_its_metadata_and_error() -> Result<()> {
    let (_harness, repo, socket) = fixture().await?;
    socket.state.pick_other.store(true, Ordering::SeqCst);
    let npub = socket.state.other.public_key().to_bech32()?;
    socket_profile(&repo, &npub, "desktop").await?;
    assert!(aliases_for(&inventory(&repo).await?, &npub).contains(&json!("desktop")));
    socket.state.locked.store(true, Ordering::SeqCst);
    let state = inventory(&repo).await?;
    let profile = state["unavailable_profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|profile| profile["profile"] == "desktop")
        .expect("saved profile vanished");
    assert_eq!(profile["npub"], npub);
    assert_eq!(profile["type"], "socket");
    assert!(profile["error"].as_str().unwrap().contains("locked"));
    let account = state["unavailable_accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|account| account["npub"] == npub)
        .expect("missing unavailable account");
    assert!(account["error"].as_str().unwrap().contains("locked"));

    // An alternative local backend must not hide the failed socket profile.
    login(&repo, &socket.state.other, "work").await?;
    let state = inventory(&repo).await?;
    assert!(aliases_for(&state, &npub).contains(&json!("work")));
    assert!(
        state["unavailable_profiles"]
            .as_array()
            .unwrap()
            .iter()
            .any(|profile| profile["profile"] == "desktop")
    );
    run_ok(
        &repo,
        &["account", "logout", "--profile", "desktop", "--json"],
    )
    .await?;
    assert!(
        inventory(&repo).await?["unavailable_profiles"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    Ok(())
}

/// Run ngit with extra environment changes, bounded like `run`.
async fn run_with(repo: &Repo, args: &[&str], env: &[(&str, Option<&str>)]) -> Result<Output> {
    let mut command = repo.ngit(args);
    for (key, value) in env {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    tokio::time::timeout(Duration::from_secs(30), command.kill_on_drop(true).output())
        .await
        .context("account command exceeded its deadline")?
        .context("launch ngit")
}

#[tokio::test]
async fn logout_while_the_signer_is_locked_deletes_nothing() -> Result<()> {
    let (harness, repo, socket) = fixture().await?;
    let npub = socket.state.keys.public_key().to_bech32()?;
    // The same npub has a saved key and a socket login; the bare npub is
    // selected, so it signs through the socket.
    login(&repo, &socket.state.keys, "work").await?;
    run_ok(
        &repo,
        &[
            "account",
            "login",
            "--socket",
            &npub,
            "--local",
            "--offline",
        ],
    )
    .await?;
    assert_eq!(
        repo.config("nostr.signer").await?.as_deref(),
        Some(npub.as_str())
    );
    socket.state.locked.store(true, Ordering::SeqCst);
    // A locked signer can't say whether the socket or the key signs, so
    // logout must stop before deleting anything.
    let output = run(&repo, &["account", "logout", "--forget", "--json"]).await?;
    assert!(!output.status.success());
    assert_eq!(
        repo.config("nostr.signer").await?.as_deref(),
        Some(npub.as_str())
    );
    socket.state.locked.store(false, Ordering::SeqCst);
    repo.git_ok(["config", "nostr.signer-socket", "false"], "disable socket")
        .await?;
    assert_eq!(
        signed_issue(&harness, &repo, "key-kept", Some("work")).await?,
        socket.state.keys.public_key()
    );
    Ok(())
}

#[tokio::test]
async fn cached_release_reads_use_the_selected_author_without_a_socket_grant() -> Result<()> {
    let (_harness, repo, socket) = fixture().await?;
    let npub = socket.state.keys.public_key().to_bech32()?;
    for args in [
        vec!["release", "list", "--offline"],
        vec!["release", "app", "list", "--mine", "--offline"],
    ] {
        let mut command = vec!["--signer", &npub, "--json"];
        command.extend(args);
        let output = run_ok(&repo, &command).await?;
        let state: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(
            state["authority"]["current_signer"],
            socket.state.keys.public_key().to_hex()
        );
    }
    assert_eq!(socket.state.connections.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn offline_repo_info_identifies_the_maintainer_without_contacting_the_socket() -> Result<()> {
    let (_harness, repo, socket) = fixture().await?;
    let view = run_ok(&repo, &["repo", "--offline", "--json"]).await?;
    let state: Value = serde_json::from_slice(&view.stdout)?;
    let npub = state["selected_maintainer"]
        .as_str()
        .context("missing maintainer")?;
    repo.git_ok(
        ["config", "nostr.signer-alias.work", npub],
        "name the maintainer",
    )
    .await?;
    repo.git_ok(["config", "nostr.signer", "work"], "select the maintainer")
        .await?;
    for args in [
        vec!["--signer", npub, "repo", "--offline"],
        vec!["--signer", "work", "repo", "--offline"],
        vec!["repo", "--offline"],
    ] {
        let view = run_ok(&repo, &args).await?;
        assert!(String::from_utf8(view.stdout)?.contains("(you)"));
    }
    assert_eq!(socket.state.connections.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn global_socket_login_honors_a_system_disable_before_the_environment() -> Result<()> {
    let (harness, repo, socket) = fixture().await?;
    let system = harness.home().join("system.gitconfig");
    std::fs::write(&system, "[nostr]\n signer-socket = false\n")?;
    let path = repo.dir().join("signer.sock");
    let env = [
        ("NGITTEST", None),
        ("GIT_CONFIG_SYSTEM", system.to_str()),
        ("GIT_CONFIG_NOSYSTEM", None),
        ("NOSTR_SIGNER_SOCKET", path.to_str()),
    ];
    let output = run_with(&repo, &["account", "login", "--socket", "--offline"], &env).await?;
    assert_eq!(socket.state.connections.load(Ordering::SeqCst), 0);
    assert!(!output.status.success());
    Ok(())
}

#[tokio::test]
async fn global_socket_login_reads_both_user_git_configs() -> Result<()> {
    let (harness, repo, socket) = fixture().await?;
    let xdg = harness.home().join(".config/git/config");
    std::fs::create_dir_all(xdg.parent().unwrap())?;
    std::fs::write(&xdg, "[nostr]\n signer-socket = false\n")?;
    let path = repo.dir().join("signer.sock");
    repo.git_ok(
        [
            "config",
            "--global",
            "nostr.signer-socket",
            path.to_str().unwrap(),
        ],
        "select the signer in ~/.gitconfig",
    )
    .await?;
    repo.git_ok(
        [
            "config",
            "--global",
            "nostr.signer",
            &socket.state.other.public_key().to_bech32()?,
        ],
        "select a previous global account",
    )
    .await?;
    let env = [
        ("NGITTEST", None),
        ("GIT_CONFIG_GLOBAL", None),
        ("NOSTR_SIGNER_SOCKET", None),
    ];
    success(&run_with(&repo, &["account", "login", "--socket", "--offline"], &env).await?);
    assert!(socket.state.logged_in(&socket.state.keys.public_key()));
    let output = run_with(&repo, &["account", "whoami", "--offline", "--json"], &env).await?;
    success(&output);
    let state: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(state["socket"]["active"], true);
    assert_eq!(
        state["socket"]["npub"],
        socket.state.keys.public_key().to_bech32()?
    );
    // A different credential in the lower-precedence file must survive logout.
    let dormant = Keys::generate();
    let mut lower = git2::Config::open(&xdg)?;
    lower.set_str("nostr.nsec", &dormant.secret_key().to_bech32()?)?;
    drop(lower);
    success(&run_with(&repo, &["account", "logout", "--global"], &env).await?);
    assert!(!socket.state.logged_in(&socket.state.keys.public_key()));
    assert!(git2::Config::open(&xdg)?.get_entry("nostr.nsec").is_ok());
    Ok(())
}

#[tokio::test]
async fn global_logout_disconnects_the_global_scopes_signer() -> Result<()> {
    check_global_logout(&[]).await
}

#[tokio::test]
async fn global_profile_logout_disconnects_only_the_global_scopes_signer() -> Result<()> {
    check_global_logout(&["--profile", "desktop"]).await
}

async fn check_global_logout(profile_args: &[&str]) -> Result<()> {
    let (_harness, repo, local) = fixture().await?;
    let other_dir = tempfile::tempdir()?;
    let global_path = other_dir.path().join("signer.sock");
    let global = Socket::start(&global_path).await?;
    let global_config = other_dir.path().join("gitconfig");
    std::fs::write(&global_config, "")?;
    let env = [
        ("NGITTEST", None),
        ("NOSTR_SIGNER_SOCKET", None),
        ("GIT_CONFIG_GLOBAL", Some(global_config.to_str().unwrap())),
    ];
    // Keep the repository override active through both global operations.
    let git_global = |args: &[&str]| {
        let mut command = std::process::Command::new("git");
        command
            .args(["config", "--file"])
            .arg(&global_config)
            .args(args);
        assert!(command.status().unwrap().success());
    };
    git_global(&["nostr.signer-socket", global_path.to_str().unwrap()]);
    let mut login = vec!["account", "login", "--socket", "--offline"];
    login.extend_from_slice(profile_args);
    success(&run_with(&repo, &login, &env).await?);
    let npub = global.state.keys.public_key().to_bech32()?;
    assert!(std::fs::read_to_string(&global_config)?.contains(&npub));
    assert_eq!(global.state.logins_asked.load(Ordering::SeqCst), 1);
    assert_eq!(local.state.logins_asked.load(Ordering::SeqCst), 0);
    let mut logout = vec!["account", "logout", "--global", "--json"];
    logout.extend_from_slice(profile_args);
    success(&run_with(&repo, &logout, &env).await?);
    let selected = std::process::Command::new("git")
        .args(["config", "--file"])
        .arg(&global_config)
        .args(["--get", "nostr.signer"])
        .output()?;
    assert_eq!(selected.status.code(), Some(1));
    assert_eq!(global.state.disconnects.load(Ordering::SeqCst), 1);
    assert_eq!(local.state.disconnects.load(Ordering::SeqCst), 0);
    assert!(!global.state.logged_in(&global.state.keys.public_key()));
    Ok(())
}

#[tokio::test]
async fn global_account_activation_uses_the_destination_socket_for_an_npub() -> Result<()> {
    check_global_socket_activation(None).await
}

#[tokio::test]
async fn global_account_activation_uses_the_destination_socket_for_a_profile() -> Result<()> {
    check_global_socket_activation(Some("desktop")).await
}

async fn check_global_socket_activation(profile: Option<&str>) -> Result<()> {
    let (_harness, repo, local) = fixture().await?;
    let dir = tempfile::tempdir()?;
    let global_path = dir.path().join("signer.sock");
    let global = Socket::start_with_keys(&global_path, local.state.keys.clone()).await?;
    let global_config = dir.path().join("gitconfig");
    repo.git_ok(
        [
            "config",
            "--file",
            global_config.to_str().unwrap(),
            "nostr.signer-socket",
            global_path.to_str().unwrap(),
        ],
        "configure the global socket",
    )
    .await?;
    let env = [
        ("NGITTEST", None),
        ("NOSTR_SIGNER_SOCKET", None),
        ("GIT_CONFIG_GLOBAL", Some(global_config.to_str().unwrap())),
    ];
    let account = local.state.keys.public_key();
    let npub = account.to_bech32()?;
    let selector = profile.unwrap_or(&npub);
    let mut setup = vec!["account", "login", "--socket", "--local", "--offline"];
    if let Some(profile) = profile {
        setup.extend(["--profile", profile]);
    }
    success(&run_with(&repo, &setup, &env).await?);
    success(
        &run_with(
            &repo,
            &["account", "logout", "--local", "--keep-credentials"],
            &env,
        )
        .await?,
    );
    assert!(local.state.logged_in(&account));
    assert!(!global.state.logged_in(&account));

    // A saved profile can be activated elsewhere even while its previous
    // socket is locked. The same npub on each socket has independent grants.
    if profile.is_some() {
        local.state.locked.store(true, Ordering::SeqCst);
    }
    success(&run_with(&repo, &["account", "login", selector, "--offline"], &env).await?);
    assert!(global.state.logged_in(&account));
    assert_eq!(global.state.logins_asked.load(Ordering::SeqCst), 1);
    assert_eq!(local.state.logins_asked.load(Ordering::SeqCst), 1);
    let selected = repo
        .git([
            "config",
            "--file",
            global_config.to_str().unwrap(),
            "--get",
            "nostr.signer",
        ])
        .output()
        .await?;
    assert!(selected.status.success());
    assert_eq!(std::str::from_utf8(&selected.stdout)?.trim(), selector);

    repo.git_ok(
        ["config", "--unset", "nostr.signer-socket"],
        "use only the global socket configuration",
    )
    .await?;
    let whoami = ["account", "whoami", "--offline", "--json"];
    let view = run_with(&repo, &whoami, &env).await?;
    success(&view);
    let state: Value = serde_json::from_slice(&view.stdout)?;
    assert_eq!(state["socket"]["active"], true);
    assert_eq!(state["socket"]["npub"], npub);

    // Only the explicit login above may ask for a new grant. Once revoked,
    // inventory and normal signing through the saved selector leave it revoked.
    global.state.logins.lock().unwrap().clear();
    let view = run_with(&repo, &whoami, &env).await?;
    success(&view);
    let state: Value = serde_json::from_slice(&view.stdout)?;
    assert_eq!(state["socket"]["active"], false);
    let signing = run_with(
        &repo,
        &[
            "issue",
            "create",
            "--subject",
            "revoked socket grant",
            "--body",
            "regression test",
            "--json",
        ],
        &env,
    )
    .await?;
    assert!(!signing.status.success());
    assert_eq!(global.state.logins_asked.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn sockets_with_the_same_relative_path_keep_separate_secrets() -> Result<()> {
    let (harness, first, first_socket) = fixture().await?;
    let (_other_harness, mut second, second_socket) = fixture().await?;
    // Both repositories name `signer.sock`, meaning their own sockets, and
    // share ngit's data.
    second.set_env(
        "NGIT_KEYRING_FILE",
        first.dir().join("credentials.json").to_str().unwrap(),
    );
    for repo in [&first, &second] {
        repo.git_ok(
            ["config", "nostr.signer-socket", "signer.sock"],
            "relative socket",
        )
        .await?;
        run_ok(
            repo,
            &["account", "login", "--socket", "--local", "--offline"],
        )
        .await?;
    }
    // The second login must not replace the first signer's secret.
    assert_eq!(
        signed_issue(&harness, &first, "first-still-logged-in", None).await?,
        first_socket.state.keys.public_key()
    );
    assert_eq!(first_socket.state.logins_asked.load(Ordering::SeqCst), 1);
    assert_eq!(second_socket.state.logins_asked.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn a_broken_profile_store_is_reported_before_requesting_a_socket_grant() -> Result<()> {
    let (_harness, repo, socket) = fixture().await?;
    std::fs::write(repo.dir().join("credentials.json"), b"{")?;
    let result = run(
        &repo,
        &[
            "account",
            "login",
            "--socket",
            "--local",
            "--profile",
            "work",
            "--offline",
        ],
    )
    .await?;
    assert!(!result.status.success());
    assert_eq!(socket.state.logins_asked.load(Ordering::SeqCst), 0);
    assert!(repo.config("nostr.signer").await?.is_none());
    Ok(())
}

#[tokio::test]
async fn an_invalid_socket_login_sends_no_login_request() -> Result<()> {
    let (_harness, repo, socket) = fixture().await?;
    let output = run(
        &repo,
        &[
            "account",
            "login",
            "--socket",
            "--profile",
            "desktop",
            "--no-activate",
            "--secret-storage",
            "git-config",
            "--offline",
        ],
    )
    .await?;
    assert!(!output.status.success());
    let output = run(
        &repo,
        &[
            "account",
            "login",
            "--socket",
            "--profile",
            "desktop",
            "--secret-storage",
            "git-config",
            "--offline",
        ],
    )
    .await?;
    assert!(!output.status.success());
    assert_eq!(socket.state.logins_asked.load(Ordering::SeqCst), 0);
    assert!(socket.state.secret.lock().unwrap().is_none());
    // A valid login for an npub only the socket can sign for still logs in,
    // once the checks pass.
    let npub = socket.state.keys.public_key().to_bech32()?;
    run_ok(&repo, &["account", "login", &npub, "--local", "--offline"]).await?;
    assert_eq!(socket.state.logins_asked.load(Ordering::SeqCst), 1);
    assert_eq!(
        repo.config("nostr.signer").await?.as_deref(),
        Some(npub.as_str())
    );
    Ok(())
}

#[tokio::test]
async fn skill_status_never_asks_the_signer_to_log_in() -> Result<()> {
    let (_harness, repo, socket) = fixture().await?;
    let npub = socket.state.keys.public_key().to_bech32()?;
    let output = run(&repo, &["--signer", &npub, "skill", "status", "--json"]).await?;
    success(&output);
    assert_eq!(socket.state.logins_asked.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn logout_warns_when_the_signer_does_not_confirm_disconnect() -> Result<()> {
    let (_harness, repo, socket) = fixture().await?;
    run_ok(
        &repo,
        &["account", "login", "--local", "--socket", "--offline"],
    )
    .await?;
    socket.state.refuse_disconnect.store(true, Ordering::SeqCst);
    let output = run_ok(&repo, &["account", "logout", "--local"]).await?;
    assert!(socket.state.logged_in(&socket.state.keys.public_key()));
    assert!(repo.config("nostr.signer").await?.is_none());
    assert!(String::from_utf8_lossy(&output.stderr).contains("revoke"));
    Ok(())
}

#[tokio::test]
async fn logout_with_the_signer_gone_warns_that_the_grant_remains() -> Result<()> {
    let (_harness, repo, socket) = fixture().await?;
    socket.state.pick_other.store(true, Ordering::SeqCst);
    let npub = socket.state.other.public_key().to_bech32()?;
    socket_profile(&repo, &npub, "desktop").await?;
    // The signer app quits and removes its socket.
    drop(socket);
    std::fs::remove_file(repo.dir().join("signer.sock"))?;
    let output = run_ok(&repo, &["account", "logout", "--profile", "desktop"]).await?;
    let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
    assert!(stderr.contains(&npub), "{stderr}");
    assert!(stderr.contains("revoke"), "{stderr}");
    Ok(())
}

#[tokio::test]
async fn removing_an_active_socket_profile_ends_its_last_grant() -> Result<()> {
    let (_harness, repo, socket) = fixture().await?;
    run_ok(
        &repo,
        &[
            "account",
            "login",
            "--socket",
            "--profile",
            "desktop",
            "--local",
            "--offline",
        ],
    )
    .await?;
    let account = socket.state.keys.public_key();
    assert!(socket.state.logged_in(&account));
    run_ok(&repo, &["account", "logout", "--local"]).await?;
    assert_eq!(repo.config("nostr.signer").await?, None);
    assert!(!socket.state.logged_in(&account));
    Ok(())
}
