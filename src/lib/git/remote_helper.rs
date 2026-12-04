use std::{
    borrow::Cow,
    collections::HashMap,
    ffi::{OsStr, OsString},
    io::{self, Read},
    process::{Command, ExitStatus, Stdio},
    thread,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use console::Term;

use super::Repo;
use crate::output_mode::is_quiet;

/// Schemes that must never be delegated as Git remote helpers.
///
/// Installing a named `git-remote-<scheme>` helper is treated as consent for
/// repository announcements to invoke it. These schemes are exceptions:
///
/// - `nostr` and `grasp` would recursively launch ngit;
/// - `fd` is Git's internal bridge to inherited file descriptors;
/// - `ws` and `wss` are reserved by ngit for GRASP server base URLs.
const BLOCKED_HELPER_SCHEMES: &[&str] = &["nostr", "grasp", "fd", "ws", "wss"];

/// Whether Git, rather than libgit2, should handle this URL.
///
/// Git dispatches unknown `<scheme>://` URLs to `git-remote-<scheme>` and
/// supports the explicit `<scheme>::<address>` helper form. Keeping that
/// dispatch in Git gives ngit every remote-helper capability without copying
/// Git's helper state machine. Git's `protocol.<scheme>.allow` policy remains
/// authoritative; notably, Git disables the command-executing `ext` helper by
/// default.
pub(crate) fn handles_url(url: &str) -> bool {
    helper_scheme(url).is_some()
}

/// Reject URLs that cannot be used as repository clone URLs.
pub(crate) fn validate_clone_url(url: &str) -> Result<()> {
    let Some(scheme) = blocked_helper_scheme(url) else {
        return Ok(());
    };

    match scheme.to_ascii_lowercase().as_str() {
        "nostr" | "grasp" => bail!(
            "`{scheme}` URLs cannot be used as git server clone URLs because they would recursively invoke git-remote-{scheme}"
        ),
        "fd" => bail!(
            "`fd` URLs cannot be used as git server clone URLs because git-remote-fd is an internal file-descriptor transport"
        ),
        "ws" | "wss" => bail!(
            "`{scheme}` URLs are reserved for GRASP server base URLs and cannot be used as git server clone URLs"
        ),
        _ => unreachable!("blocked helper scheme is covered"),
    }
}

/// Reject schemes that are invalid even where websocket GRASP bases are
/// accepted.
pub(crate) fn validate_git_server_argument(url: &str) -> Result<()> {
    if dispatch_scheme(url).is_some_and(|scheme| {
        matches!(
            scheme.to_ascii_lowercase().as_str(),
            "nostr" | "grasp" | "fd"
        )
    }) {
        validate_clone_url(url)?;
    }
    Ok(())
}

/// Whether a user-supplied PR server URL is a custom Git clone URL rather
/// than a GRASP base URL. ngit accepts `ws://` and `wss://` as GRASP bases,
/// even though Git could theoretically dispatch those schemes to helpers.
pub(crate) fn is_direct_pr_clone_url(url: &str) -> bool {
    handles_url(url)
        && !dispatch_scheme(url)
            .is_some_and(|scheme| matches!(scheme.to_ascii_lowercase().as_str(), "ws" | "wss"))
}

/// Git's HTTP transport supports SOCKS5 with proxy-side hostname resolution.
pub(crate) fn is_onion_http(url: &str) -> bool {
    nostr::prelude::Url::parse(url).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url
                .host_str()
                .is_some_and(|host| host.trim_end_matches('.').ends_with(".onion"))
    })
}

fn configure_onion_git(command: &mut Command, url: &str, proxy: std::net::SocketAddr) {
    command
        .arg(format!("--config-env=http.{url}.proxy=NGIT_GIT_PROXY"))
        .env("NGIT_GIT_PROXY", format!("socks5h://{proxy}"))
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("no_proxy", "")
        .env("NO_PROXY", "");
}

fn configure_git_http_authorization(command: &mut Command, url: &str) {
    if let Some(header) = crate::git_http_auth::authorization_for_url(url) {
        command
            .arg(format!(
                "--config-env=http.{url}.extraHeader=NGIT_GIT_AUTH_HEADER"
            ))
            .env("NGIT_GIT_AUTH_HEADER", header);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transport {
    Git,
    Anonymous,
    Grasp,
}

impl Transport {
    fn clone_url(self, url: &str) -> Result<Cow<'_, str>> {
        if self == Self::Grasp {
            // Git and the announcement pairing check must use the same
            // canonical path, including when the URL contains dot segments.
            Ok(Cow::Owned(parse_grasp_http(url)?.into()))
        } else {
            Ok(Cow::Borrowed(url))
        }
    }

    pub(crate) fn onion(dont_authenticate: bool) -> Self {
        if dont_authenticate {
            Self::Anonymous
        } else {
            Self::Git
        }
    }
}

pub(crate) fn parse_grasp_http(url: &str) -> Result<nostr::prelude::Url> {
    let parsed = nostr::prelude::Url::parse(url).context("invalid Grasp HTTP clone URL")?;
    ensure!(
        matches!(parsed.scheme(), "http" | "https")
            && parsed.has_host()
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.query().is_none()
            && parsed.fragment().is_none()
            && !url.contains('\\')
            && !url.chars().any(char::is_whitespace)
            && url
                .split_once("://")
                .is_some_and(|(_, rest)| !rest.starts_with('/')
                    && !rest.split('/').next().unwrap_or_default().contains('@')),
        "grasp:// requires an HTTP(S) clone URL without credentials, query or fragment"
    );
    Ok(parsed)
}

pub(crate) fn list(
    repo: &Repo,
    url: &str,
    transport: Transport,
) -> Result<HashMap<String, String>> {
    let endpoint = transport.clone_url(url)?;
    let url = endpoint.as_ref();
    let mut args = vec!["ls-remote", "--symref"];
    if is_quiet() {
        args.push("--quiet");
    }
    args.extend(["--", url]);
    let output = run_git(repo, url, args, None, transport)?;
    ensure_success("list", url, &output)?;
    parse_ls_remote(std::str::from_utf8(&output.stdout).context("Git returned non-UTF-8 refs")?)
}

pub(crate) fn fetch(
    repo: &Repo,
    url: &str,
    refspecs: &[String],
    term: &Term,
    transport: Transport,
) -> Result<()> {
    let endpoint = transport.clone_url(url)?;
    let url = endpoint.as_ref();
    let mut args = vec![
        OsString::from("fetch"),
        OsString::from("--no-tags"),
        OsString::from("--no-write-fetch-head"),
        OsString::from("--no-recurse-submodules"),
        OsString::from("--"),
        OsString::from(url),
    ];
    if transport == Transport::Grasp {
        // Git's infinite depth requests full history through upload-pack.
        // Dumb HTTP refuses depth before it can follow remote object alternates.
        args.insert(1, OsString::from("--depth=2147483647"));
    }
    if is_quiet() {
        args.insert(1, OsString::from("--quiet"));
    }
    args.extend(refspecs.iter().map(OsString::from));

    let output = run_git(repo, url, args, Some(term), transport)?;
    ensure_success("fetch", url, &output)
}

pub(crate) fn push(
    repo: &Repo,
    url: &str,
    refspecs: &[String],
    term: &Term,
    push_options: &[&str],
    ssh_key_file: Option<&str>,
    transport: Transport,
) -> Result<HashMap<String, Option<String>>> {
    let endpoint = transport.clone_url(url)?;
    let url = endpoint.as_ref();
    let mut args = vec![];
    if let Some(ssh_key_file) = ssh_key_file {
        // Mirror libgit2's `add_ssh_key_from_file` override: use only the
        // key from the nostr URL's `ssh_key_file` rather than whatever the
        // user's ssh config or agent would offer.
        args.push(OsString::from("-c"));
        args.push(OsString::from(format!(
            "core.sshCommand=ssh -o IdentitiesOnly=yes -i {}",
            posix_shell_quote(ssh_key_file)
        )));
    }
    let push_command_index = args.len();
    args.extend([
        OsString::from("push"),
        OsString::from("--porcelain"),
        OsString::from("--no-verify"),
    ]);
    if is_quiet() {
        args.insert(push_command_index + 1, OsString::from("--quiet"));
    }
    args.extend(
        push_options
            .iter()
            .map(|option| OsString::from(format!("--push-option={option}"))),
    );
    args.push(OsString::from("--"));
    args.push(OsString::from(url));
    for refspec in refspecs {
        if transport == Transport::Grasp {
            // The isolated HTTP client shares objects, but its refs are private.
            let (force, refs) = refspec
                .strip_prefix('+')
                .map_or(("", refspec.as_str()), |s| ("+", s));
            let (src, dst) = refs
                .split_once(':')
                .context("expected a push source and destination")?;
            if !src.is_empty() {
                let oid = repo.git_repo.revparse_single(src)?.id();
                args.push(format!("{force}{oid}:{dst}").into());
                continue;
            }
        }
        args.push(refspec.into());
    }

    let output = run_git(repo, url, args, Some(term), transport)?;
    let stdout =
        std::str::from_utf8(&output.stdout).context("Git returned non-UTF-8 push status")?;
    let updates = parse_push_porcelain(stdout, refspecs);
    if output.status.success() || updates.values().any(Option::is_some) {
        Ok(updates)
    } else {
        Err(command_error("push", url, &output))
    }
}

/// Quote a string for the POSIX shell that git uses to run
/// `core.sshCommand`, so key paths containing spaces or quotes survive.
fn posix_shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

struct GitOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Use Git's HTTP client with an isolated config and credential home. The
/// original object directory remains the destination for fetched packs and
/// the source for pushes, including in bare repositories and linked worktrees.
fn configure_grasp_git(command: &mut Command, repo: &Repo, temp: &std::path::Path) -> Result<()> {
    let dir = temp.join("repo.git");
    let mut options = git2::RepositoryInitOptions::new();
    options
        .bare(true)
        .external_template(false)
        .object_format(repo.git_repo.object_format());
    git2::Repository::init_opts(&dir, &options)?;
    if let Some(oid) = repo.git_repo.head().ok().and_then(|head| head.target()) {
        // Preserve the current tip for fetch negotiation.
        std::fs::write(dir.join("HEAD"), format!("{oid}\n"))?;
    }

    super::detach_from_inherited_repository(command)
        .current_dir(temp)
        .env("GIT_DIR", &dir)
        .env(
            "GIT_OBJECT_DIRECTORY",
            repo.git_repo.commondir().join("objects"),
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", temp.join("gitconfig"))
        .env("HOME", temp)
        .env("USERPROFILE", temp)
        .env("XDG_CONFIG_HOME", temp)
        .env("NETRC", temp.join("netrc"))
        .env("GIT_ALLOW_PROTOCOL", "http:https")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_ASKPASS")
        .env_remove("SSH_ASKPASS")
        .env_remove("GIT_SSL_CERT")
        .env_remove("GIT_SSL_KEY")
        .args([
            "-c",
            "credential.helper=",
            "-c",
            "credential.interactive=false",
            "-c",
            "http.followRedirects=false",
        ]);
    if repo.git_repo.is_shallow() {
        std::fs::copy(
            repo.git_repo.commondir().join("shallow"),
            dir.join("shallow"),
        )?;
    }
    Ok(())
}

fn run_git<I, S>(
    repo: &Repo,
    url: &str,
    args: I,
    term: Option<&Term>,
    transport: Transport,
) -> Result<GitOutput>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let git_dir = repo.git_repo.path();
    let current_dir = repo.git_repo.workdir().unwrap_or(git_dir);
    let mut command = Command::new("git");
    let private_dir;
    if transport == Transport::Grasp {
        private_dir = tempfile::tempdir()?;
        configure_grasp_git(&mut command, repo, private_dir.path())?;
    } else {
        command
            .current_dir(current_dir)
            .env("GIT_DIR", git_dir)
            .env_remove("GIT_COMMON_DIR");
        if let Some(worktree) = repo.git_repo.workdir() {
            command.env("GIT_WORK_TREE", worktree);
        } else {
            command.env_remove("GIT_WORK_TREE");
        }
    }
    let onion = is_onion_http(url);
    if transport == Transport::Grasp || onion {
        configure_git_http_authorization(&mut command, url);
    }
    if onion {
        let addr = crate::client::tor_socks5_proxy_addr().context(
            "no Tor SOCKS5 proxy available for onion Git server; start Tor or set NGIT_TOR_PROXY",
        )?;
        configure_onion_git(&mut command, url, addr);
        if transport == Transport::Anonymous {
            command
                .args([
                    "-c",
                    "credential.helper=",
                    "-c",
                    "credential.interactive=false",
                ])
                .env("GIT_ASKPASS", "")
                .env("SSH_ASKPASS", "")
                .args(["-c", "core.askPass="]);
        }
    }
    command
        // A transport operation should not trigger unrelated background work.
        .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .context("failed to run Git for the remote helper; ensure git is installed and on PATH")?;
    let stdout = child
        .stdout
        .take()
        .context("failed to capture Git stdout")?;
    let stderr = child
        .stderr
        .take()
        .context("failed to capture Git stderr")?;
    let stdout_reader = thread::spawn(move || read_pipe(stdout, None));
    let stderr_reader = thread::spawn({
        let term = if is_quiet() { None } else { term.cloned() };
        move || read_pipe(stderr, term)
    });

    let status = child
        .wait()
        .context("failed waiting for Git remote helper")?;
    let stdout = stdout_reader
        .join()
        .map_err(|_| anyhow!("Git stdout reader panicked"))??;
    let stderr = stderr_reader
        .join()
        .map_err(|_| anyhow!("Git stderr reader panicked"))??;
    Ok(GitOutput {
        status,
        stdout,
        stderr,
    })
}

fn read_pipe(mut pipe: impl Read, term: Option<Term>) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let read = pipe.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        output.extend_from_slice(&buffer[..read]);
        if let Some(term) = &term {
            term.write_str(&String::from_utf8_lossy(&buffer[..read]))?;
            term.flush()?;
        }
    }
    Ok(output)
}

fn ensure_success(operation: &str, url: &str, output: &GitOutput) -> Result<()> {
    if output.status.success() {
        Ok(())
    } else {
        Err(command_error(operation, url, output))
    }
}

fn command_error(operation: &str, url: &str, output: &GitOutput) -> anyhow::Error {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    let hints = failure_hints(url);
    let message = if detail.is_empty() {
        format!("Git failed to {operation} {url}")
    } else {
        format!("Git failed to {operation} {url}: {detail}")
    };
    if hints.is_empty() {
        anyhow!(message)
    } else {
        anyhow!("{message}. Hint: {}", hints.join("; "))
    }
}

fn failure_hints(url: &str) -> Vec<String> {
    let scheme = dispatch_scheme(url);
    let mut hints = Vec::new();
    if let Some(scheme) = scheme {
        hints.push(format!(
            "Git's protocol.{scheme}.allow setting controls whether this transport may run"
        ));
        if uses_external_helper_program(url, scheme) {
            hints.push(format!(
                "Git dispatches {scheme} URLs to git-remote-{scheme}; ensure that executable is installed and on PATH"
            ));
            if scheme.eq_ignore_ascii_case("htree") {
                hints.push(
                    "install the htree helper with `cargo install git-remote-htree`".to_string(),
                );
            }
        }
    }
    hints
}

fn parse_ls_remote(output: &str) -> Result<HashMap<String, String>> {
    let mut state = HashMap::new();
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        let (value, name) = line
            .split_once('\t')
            .with_context(|| format!("could not parse Git ls-remote line: {line}"))?;
        if name.ends_with("^{}") {
            continue;
        }
        if let Some(target) = value.strip_prefix("ref: ") {
            state.insert(name.to_string(), format!("ref: {target}"));
        } else if !state
            .get(name)
            .is_some_and(|value| value.starts_with("ref: "))
        {
            state.insert(name.to_string(), value.to_string());
        }
    }
    Ok(state)
}

fn parse_push_porcelain(output: &str, refspecs: &[String]) -> HashMap<String, Option<String>> {
    let mut updates = refspecs
        .iter()
        .filter_map(|refspec| destination_ref(refspec).map(|dst| (dst.to_string(), None)))
        .collect::<HashMap<_, _>>();

    for line in output.lines() {
        let mut fields = line.split('\t');
        let Some(flag) = fields.next().and_then(|field| field.chars().next()) else {
            continue;
        };
        if !matches!(flag, ' ' | '+' | '-' | '*' | '!' | '=') {
            continue;
        }
        let Some(destination) = fields
            .next()
            .and_then(|refs| refs.rsplit_once(':'))
            .map(|(_, destination)| destination)
        else {
            continue;
        };
        let summary = fields.next().unwrap_or("push rejected").trim();
        updates.insert(
            destination.to_string(),
            (flag == '!').then(|| summary.to_string()),
        );
    }
    updates
}

fn destination_ref(refspec: &str) -> Option<&str> {
    refspec
        .strip_prefix('+')
        .unwrap_or(refspec)
        .rsplit_once(':')
        .map(|(_, destination)| destination)
        .filter(|destination| !destination.is_empty())
}

fn helper_scheme(url: &str) -> Option<&str> {
    let (scheme, suffix) = scheme_and_suffix(url)?;
    if BLOCKED_HELPER_SCHEMES
        .iter()
        .any(|blocked| scheme.eq_ignore_ascii_case(blocked))
    {
        return None;
    }
    let explicit_helper = suffix.starts_with(':');

    if explicit_helper
        || !matches!(
            scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "ssh" | "git" | "ftp"
        )
    {
        Some(scheme)
    } else {
        None
    }
}

fn blocked_helper_scheme(url: &str) -> Option<&str> {
    let scheme = dispatch_scheme(url)?;
    BLOCKED_HELPER_SCHEMES
        .iter()
        .any(|blocked| scheme.eq_ignore_ascii_case(blocked))
        .then_some(scheme)
}

fn dispatch_scheme(url: &str) -> Option<&str> {
    scheme_and_suffix(url).map(|(scheme, _)| scheme)
}

fn uses_external_helper_program(url: &str, scheme: &str) -> bool {
    scheme_and_suffix(url).is_some_and(|(_, suffix)| suffix.starts_with(':'))
        || !matches!(
            scheme.to_ascii_lowercase().as_str(),
            "file" | "ssh+git" | "git+ssh"
        )
}

fn scheme_and_suffix(url: &str) -> Option<(&str, &str)> {
    let (scheme, suffix) = url.split_once(':')?;
    (valid_scheme(scheme) && (suffix.starts_with(':') || suffix.starts_with("//")))
        .then_some((scheme, suffix))
}

fn valid_scheme(scheme: &str) -> bool {
    let mut chars = scheme.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        path::{Path, PathBuf},
        process::Command,
    };

    use anyhow::{Context, Result, ensure};
    use nostr::prelude::{PublicKey, nip01::Coordinate, nip19::Nip19Coordinate};
    use tempfile::TempDir;

    use super::*;
    use crate::git::nostr_url::NostrUrlDecoded;

    struct Repositories {
        _temp: TempDir,
        source_path: PathBuf,
        remote_path: PathBuf,
        destination: Repo,
        oid: String,
    }

    impl Repositories {
        fn new() -> Result<Self> {
            let temp = tempfile::tempdir()?;
            let source_path = temp.path().join("source");
            let remote_path = temp.path().join("remote.git");
            let destination_path = temp.path().join("destination");

            run(
                temp.path(),
                ["init", "-q", "-b", "main", path(&source_path)],
            )?;
            run(&source_path, ["config", "user.name", "ngit test"])?;
            run(
                &source_path,
                ["config", "user.email", "ngit-test@example.invalid"],
            )?;
            run(
                &source_path,
                ["commit", "-q", "--allow-empty", "-m", "initial"],
            )?;
            let oid = run(&source_path, ["rev-parse", "HEAD"])?;

            run(temp.path(), ["init", "-q", "--bare", path(&remote_path)])?;
            run(
                &source_path,
                ["push", "-q", path(&remote_path), "main:refs/heads/main"],
            )?;
            run(
                temp.path(),
                [
                    "--git-dir",
                    path(&remote_path),
                    "symbolic-ref",
                    "HEAD",
                    "refs/heads/main",
                ],
            )?;

            run(
                temp.path(),
                ["init", "-q", "-b", "main", path(&destination_path)],
            )?;
            run(
                &destination_path,
                ["config", "protocol.ext.allow", "always"],
            )?;
            run(&source_path, ["config", "protocol.ext.allow", "always"])?;

            Ok(Self {
                _temp: temp,
                source_path,
                remote_path,
                destination: Repo::from_path(&destination_path)?,
                oid,
            })
        }

        fn helper_url(&self) -> String {
            format!("ext::%S {}", self.remote_path.display())
        }
    }

    fn path(path: &Path) -> &str {
        path.to_str().expect("test paths are UTF-8")
    }

    fn run<'a>(cwd: &Path, args: impl IntoIterator<Item = &'a str>) -> Result<String> {
        let mut command = Command::new("git");
        let output = crate::git::detach_from_inherited_repository(&mut command)
            .current_dir(cwd)
            .args(args)
            .output()?;
        ensure!(
            output.status.success(),
            "git command failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_string())
    }

    fn decoded_nostr_url() -> NostrUrlDecoded {
        NostrUrlDecoded {
            original_string: String::new(),
            coordinate: Nip19Coordinate {
                coordinate: Coordinate {
                    identifier: "remote-helper-test".to_string(),
                    public_key: PublicKey::parse(
                        "npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr",
                    )
                    .expect("valid public key"),
                    kind: nostr::prelude::Kind::GitRepoAnnouncement,
                },
                relays: vec![],
            },
            protocol: None,
            ssh_key_file: None,
            nip05: None,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grasp_transport_ignores_git_credentials_rewrites_redirects_and_alternates()
    -> Result<()> {
        use std::sync::{Arc, Mutex};

        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let base = format!("http://{}", listener.local_addr()?);
        let clone_url = format!("{base}/paired.git");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let (read, mut write) = socket.into_split();
                let mut lines = BufReader::new(read).lines();
                let mut request = Vec::new();
                while let Some(line) = lines.next_line().await.unwrap() {
                    if line.is_empty() {
                        break;
                    }
                    request.push(line);
                }
                let path = request.first().expect("Git sends an HTTP request");
                let (status, header, body) = if path.contains("/dumb.git/info/refs") {
                    (
                        "200 OK",
                        "Content-Type: text/plain",
                        "0123456789012345678901234567890123456789\trefs/heads/main\n",
                    )
                } else if path.contains("/dumb.git/HEAD") {
                    (
                        "200 OK",
                        "Content-Type: text/plain",
                        "ref: refs/heads/main\n",
                    )
                } else if path.contains("/paired.git/") {
                    ("302 Found", "Location: /other.git/info/refs", "")
                } else {
                    ("401 Unauthorized", "WWW-Authenticate: Basic realm=git", "")
                };
                observed.lock().unwrap().push(request);
                let response = format!(
                    "HTTP/1.1 {status}\r\n{header}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                write.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let repos = Repositories::new()?;
        let source = Repo::from_path(&repos.source_path)?;
        let mut config = source.git_repo.config()?;
        config.set_str("http.extraHeader", "Authorization: Basic arbitrary")?;
        config.set_str("http.followRedirects", "true")?;
        config.set_str(&format!("url.{base}/rewritten.git.insteadOf"), &clone_url)?;
        let credentials = repos._temp.path().join("credentials");
        std::fs::write(
            &credentials,
            format!("{}\n", base.replace("http://", "http://user:password@")),
        )?;
        config.set_str(
            "credential.helper",
            &format!("store --file {}", posix_shell_quote(path(&credentials))),
        )?;
        let term = Term::buffered_stderr();
        let strict = Transport::Grasp;
        let main = ["refs/heads/main".into()];
        list(&source, &format!("{base}/challenge.git"), strict).unwrap_err();
        list(&source, &format!("{base}/unused/%2e%2e/paired.git"), strict).unwrap_err();
        fetch(&source, &clone_url, &main, &term, strict).unwrap_err();
        let refspecs = ["HEAD:refs/heads/test".into()];
        push(&source, &clone_url, &refspecs, &term, &[], None, strict).unwrap_err();
        fetch(
            &repos.destination,
            &format!("{base}/dumb.git"),
            &main,
            &term,
            strict,
        )
        .unwrap_err();
        server.abort();

        let requests = requests.lock().unwrap();
        let (smart, dumb) = requests.split_at(4);
        assert!(
            dumb.iter()
                .any(|request| request[0].contains("/dumb.git/info/refs"))
        );
        assert!(
            dumb.iter()
                .all(|request| request[0].contains("/dumb.git/info/refs")
                    || request[0].contains("/dumb.git/HEAD"))
        );
        assert!(requests[0][0].contains("/challenge.git/info/refs"));
        assert!(
            smart[1..]
                .iter()
                .all(|request| request[0].contains("/paired.git/info/refs"))
        );
        for request in requests.iter() {
            assert!(
                !request
                    .iter()
                    .any(|line| line.to_lowercase().starts_with("authorization:"))
            );
        }
        Ok(())
    }

    #[test]
    fn onion_http_uses_proxy_side_dns() {
        let url = "https://example.onion:443/repo.git";
        assert!(is_onion_http(url));
        assert!(is_onion_http("http://EXAMPLE.ONION/repo.git"));
        assert!(!is_onion_http("https://example.org/example.onion"));
        assert!(!is_onion_http("ssh://example.onion/repo.git"));

        let mut command = Command::new("git");
        configure_onion_git(&mut command, url, "127.0.0.1:9050".parse().unwrap());
        let output = command
            .args(["config", "--get-urlmatch", "http.proxy", url])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "socks5h://127.0.0.1:9050"
        );
    }

    #[test]
    fn recognizes_urls_that_need_git_dispatch() {
        for url in [
            "htree://self/project",
            "ext::%S /tmp/project.git",
            "file:///tmp/project.git",
            "git+ssh://example.com/project.git",
            "custom.v1+git://example/project",
            "custom://[::1]/project",
        ] {
            assert!(handles_url(url), "{url}");
        }

        for url in [
            "https://example.com/project.git",
            "http://example.com/project.git",
            "ssh://example.com/project.git",
            "git://example.com/project.git",
            "ftp://example.com/project.git",
            "nostr://npub1example/project",
            "nostr::npub1example/project",
            "grasp://npub1example/project",
            "grasp::npub1example/project",
            "FD::0,1/project",
            "ws://relay.example.com",
            "WSS://relay.example.com",
            "git@example.com:project.git",
            "/tmp/project.git",
            "1invalid://project",
        ] {
            assert!(!handles_url(url), "{url}");
        }
    }

    #[test]
    fn distinguishes_custom_clone_urls_from_websocket_grasp_bases() {
        assert!(is_direct_pr_clone_url("htree://self/project"));
        assert!(is_direct_pr_clone_url("ext::%S /tmp/project.git"));
        assert!(!is_direct_pr_clone_url("ws://relay.example.com"));
        assert!(!is_direct_pr_clone_url("wss://relay.example.com"));
    }

    #[test]
    fn rejects_unsafe_or_reserved_clone_url_schemes() {
        for url in [
            "nostr://npub1example/project",
            "NoStR::npub1example/project",
            "fd::0,1/project",
            "ws://relay.example.com",
            "WSS://relay.example.com",
        ] {
            assert!(validate_clone_url(url).is_err(), "{url}");
        }

        for url in [
            "htree://self/project",
            "ext::%S /tmp/project.git",
            "file:///tmp/project.git",
        ] {
            assert!(validate_clone_url(url).is_ok(), "{url}");
        }
    }

    #[test]
    fn websocket_grasp_bases_remain_valid_server_arguments() {
        assert!(validate_git_server_argument("ws://relay.example.com").is_ok());
        assert!(validate_git_server_argument("wss://relay.example.com").is_ok());
        assert!(validate_git_server_argument("nostr://npub1example/project").is_err());
        assert!(validate_git_server_argument("fd::0,1/project").is_err());
    }

    #[test]
    fn lists_refs_and_preserves_symbolic_head_through_external_helper() -> Result<()> {
        let repos = Repositories::new()?;
        let term = Term::buffered_stderr();

        let state = crate::list::list_from_remote(
            &term,
            &repos.destination,
            &repos.helper_url(),
            &decoded_nostr_url(),
            false,
        )?;

        assert_eq!(
            state.get("HEAD").map(String::as_str),
            Some("ref: refs/heads/main")
        );
        assert_eq!(
            state.get("refs/heads/main").map(String::as_str),
            Some(repos.oid.as_str())
        );
        Ok(())
    }

    #[test]
    fn fetches_a_raw_object_without_creating_refs_or_fetch_head() -> Result<()> {
        let repos = Repositories::new()?;
        let term = Term::buffered_stderr();

        crate::fetch::fetch_from_git_server(
            &repos.destination,
            std::slice::from_ref(&repos.oid),
            &repos.helper_url(),
            &decoded_nostr_url(),
            &term,
            false,
        )?;

        let oid = git2::Oid::from_str(&repos.oid)?;
        assert!(repos.destination.git_repo.find_commit(oid).is_ok());
        assert!(repos.destination.git_repo.references()?.next().is_none());
        assert!(
            !repos
                .destination
                .git_repo
                .path()
                .join("FETCH_HEAD")
                .exists()
        );
        Ok(())
    }

    #[test]
    fn pushes_and_reports_each_destination_ref_through_external_helper() -> Result<()> {
        let repos = Repositories::new()?;
        let source = Repo::from_path(&repos.source_path)?;
        let term = Term::buffered_stderr();
        let refspec = "HEAD:refs/heads/helper-push".to_string();

        let updates = crate::push::push_to_remote(
            &source,
            &repos.helper_url(),
            &decoded_nostr_url(),
            std::slice::from_ref(&refspec),
            &term,
            false,
            &[],
        )?;

        assert_eq!(
            updates,
            HashMap::from([("refs/heads/helper-push".to_string(), None)])
        );
        let pushed = run(
            repos._temp.path(),
            [
                "--git-dir",
                path(&repos.remote_path),
                "rev-parse",
                "refs/heads/helper-push",
            ],
        )?;
        assert_eq!(pushed, repos.oid);
        Ok(())
    }

    #[test]
    fn returns_per_ref_rejection_instead_of_losing_git_push_status() -> Result<()> {
        let repos = Repositories::new()?;
        run(
            &repos.source_path,
            ["commit", "-q", "--allow-empty", "-m", "remote advances"],
        )?;
        run(
            &repos.source_path,
            [
                "push",
                "-q",
                path(&repos.remote_path),
                "main:refs/heads/main",
            ],
        )?;
        run(&repos.source_path, ["reset", "-q", "--hard", &repos.oid])?;
        let source = Repo::from_path(&repos.source_path)?;

        let updates = crate::push::push_to_remote(
            &source,
            &repos.helper_url(),
            &decoded_nostr_url(),
            &["HEAD:refs/heads/main".to_string()],
            &Term::buffered_stderr(),
            false,
            &[],
        )?;

        let error = updates
            .get("refs/heads/main")
            .and_then(Option::as_deref)
            .context("main push should be rejected")?;
        assert!(error.contains("non-fast-forward"));
        Ok(())
    }

    #[test]
    fn honors_git_protocol_policy() -> Result<()> {
        let repos = Repositories::new()?;
        let workdir = repos.destination.git_repo.workdir().context("workdir")?;
        run(workdir, ["config", "protocol.ext.allow", "never"])?;

        let error = list(&repos.destination, &repos.helper_url(), Transport::Git).unwrap_err();

        assert!(error.to_string().contains("protocol.ext.allow"));
        Ok(())
    }

    #[test]
    fn names_the_missing_helper_in_errors() -> Result<()> {
        let repos = Repositories::new()?;

        let error = list(
            &repos.destination,
            "ngit-missing-helper://example/project",
            Transport::Git,
        )
        .unwrap_err();

        assert!(error.to_string().contains("git-remote-ngit-missing-helper"));
        Ok(())
    }

    #[test]
    fn htree_failure_hint_names_the_install_command() {
        let hints = failure_hints("htree://self/project").join(" ");

        assert!(hints.contains("git-remote-htree"));
        assert!(hints.contains("cargo install git-remote-htree"));
    }

    #[test]
    fn shell_quotes_ssh_key_paths_with_spaces_and_quotes() {
        assert_eq!(
            posix_shell_quote("/home/me/.ssh/id_ed25519"),
            "'/home/me/.ssh/id_ed25519'"
        );
        assert_eq!(
            posix_shell_quote("/home/me/my keys/id"),
            "'/home/me/my keys/id'"
        );
        assert_eq!(posix_shell_quote("/home/me/it's"), r"'/home/me/it'\''s'");
    }

    #[test]
    fn parses_per_ref_push_rejections() {
        let output = concat!(
            "To example\n",
            "!\tHEAD:refs/heads/main\t[rejected] (non-fast-forward)\n",
            "*\tHEAD:refs/heads/new\t[new branch]\n",
            "Done\n",
        );
        let updates = parse_push_porcelain(
            output,
            &[
                "HEAD:refs/heads/main".to_string(),
                "HEAD:refs/heads/new".to_string(),
            ],
        );

        assert_eq!(
            updates.get("refs/heads/main").and_then(Option::as_deref),
            Some("[rejected] (non-fast-forward)")
        );
        assert_eq!(updates.get("refs/heads/new"), Some(&None));
    }
}
