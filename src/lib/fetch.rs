use std::{
    collections::HashSet,
    path::PathBuf,
    str::FromStr,
    sync::{Arc, Mutex},
    time::Instant,
};

use anyhow::{Context, Result, anyhow, bail};
use auth_git2::GitAuthenticator;
use git2::Progress;

use crate::{
    cli_interactor::count_lines_per_msg_vec,
    git::{
        Repo, RepoActions,
        nostr_url::{CloneUrl, NostrUrlDecoded, ServerProtocol},
        remote_helper,
        utils::check_ssh_keys,
    },
    git_http_auth::{authorization_for_url, prepare_private_git_auth},
    output_mode::{ProgressPolicy, is_quiet, progress_policy, write_progress_line},
    repo_ref::{RepoRef, is_grasp_server_in_list},
    signer::NgitSigner,
    utils::{
        Direction, get_read_protocols_to_try, join_with_and, onion_proxy_options_for_url,
        set_protocol_preference,
    },
};

/// Ensure a single commit OID is present locally, fetching from git servers
/// on demand if it isn't.
///
/// Short-circuits with `Ok(())` if the commit is already available locally — no
/// network traffic is generated in that case.
///
/// Otherwise it tries each server in turn (extras first, then the repo's
/// declared git servers, deduplicated). On the first server that returns the
/// commit, `Ok(())` is returned. If every server fails and the commit is still
/// not present, this bails.
///
/// `extras_to_try_first` is the slot for caller-provided URLs such as the
/// `clone` tag of a PR event. Callers that don't want to trust submitter-
/// supplied URLs simply pass `&[]`.
pub async fn ensure_commit_local(
    oid: &str,
    git_repo: &Repo,
    repo_ref: &RepoRef,
    extras_to_try_first: &[String],
    term: &console::Term,
    private_signer: Option<&Arc<NgitSigner>>,
) -> Result<()> {
    if git_repo.does_commit_exist(oid)? {
        return Ok(());
    }

    let nostr_url = repo_ref.to_nostr_git_url(&None);
    let grasp_servers = repo_ref.grasp_servers();

    let mut seen = HashSet::new();
    let ordered_servers = extras_to_try_first
        .iter()
        .chain(&repo_ref.git_server)
        .filter(|url| !nostr_url.is_grasp_only() || repo_ref.advertised_grasp_relay(url).is_some())
        .filter(|url| seen.insert(url.as_str()));

    let mut failures = Vec::new();
    for git_server_url in ordered_servers {
        if repo_ref.private {
            prepare_private_git_auth(
                std::slice::from_ref(git_server_url),
                private_signer
                    .context("private repository Git access requires a logged-in account")?,
            )
            .await?;
        }
        let result = fetch_from_git_server(
            git_repo,
            &[oid.to_string()],
            git_server_url,
            &nostr_url,
            term,
            is_grasp_server_in_list(git_server_url, &grasp_servers),
        );
        if result.is_ok() && git_repo.does_commit_exist(oid)? {
            let _ = write_progress_line(term, &format!("fetched git data from {git_server_url}"));
            return Ok(());
        }
        failures.push(match result {
            Ok(()) => format!("  {git_server_url}: the transfer completed, but commit {oid} is still unavailable locally"),
            Err(error) => format!("  {git_server_url}: {error:#}"),
        });
    }

    if !git_repo.does_commit_exist(oid)? {
        let short = if oid.len() >= 8 { &oid[..8] } else { oid };
        if failures.is_empty() {
            bail!(
                "couldn't download commit {short}: no Git servers were available to try.\nCheck the repository's Git servers with `ngit repo`."
            );
        }
        bail!(
            "couldn't download commit {short} from the Git servers tried:\n{}\n\nCheck the configured Git servers with `ngit repo`.",
            failures.join("\n")
        );
    }
    Ok(())
}

pub fn fetch_from_git_server(
    git_repo: &Repo,
    oids: &[String],
    git_server_url: &str,
    decoded_nostr_url: &NostrUrlDecoded,
    term: &console::Term,
    is_grasp_server: bool,
) -> Result<()> {
    remote_helper::validate_clone_url(git_server_url)?;

    // Check which OIDs are missing, invalid, or annotated tags
    let mut missing_oids: Vec<&String> = Vec::new();

    for oid in oids {
        // First check if it's a valid OID format
        if let Ok(oid_obj) = git2::Oid::from_str(oid) {
            // Skip annotated tags (they point to tag objects, not commits)
            if git_repo.git_repo.find_tag(oid_obj).is_err() {
                // Check if commit exists
                if let Ok(false) = git_repo.does_commit_exist(oid) {
                    missing_oids.push(oid)
                }
            }
        }
    }

    if missing_oids.is_empty() {
        return Ok(());
    }

    if decoded_nostr_url.is_grasp_only() {
        return remote_helper::fetch(
            git_repo,
            git_server_url,
            oids,
            term,
            remote_helper::Transport::Grasp,
        );
    }
    if remote_helper::handles_url(git_server_url) {
        write_progress_line(
            term,
            &format!("fetching {git_server_url} via Git remote helper..."),
        )?;
        return remote_helper::fetch(
            git_repo,
            git_server_url,
            oids,
            term,
            remote_helper::Transport::Git,
        );
    }

    let server_url = git_server_url.parse::<CloneUrl>()?;

    let protocols_to_attempt =
        get_read_protocols_to_try(git_repo, &server_url, decoded_nostr_url, is_grasp_server);

    let mut failed_protocols = vec![];
    let mut failure_reasons = Vec::new();
    let mut success = false;
    for protocol in &protocols_to_attempt {
        write_progress_line(
            term,
            format!("fetching {} over {protocol}...", server_url.short_name(),).as_str(),
        )?;

        let formatted_url = server_url.format_as(protocol)?;
        let res = fetch_from_git_server_url(
            git_repo,
            oids,
            &formatted_url,
            [ServerProtocol::UnauthHttps, ServerProtocol::UnauthHttp].contains(protocol),
            decoded_nostr_url.ssh_key_file_path().as_ref(),
            term,
        );
        if let Err(error) = res {
            write_progress_line(
                term,
                &format!(
                    "fetch: {formatted_url} failed over {protocol}{}: {error}",
                    if protocol == &ServerProtocol::Ssh {
                        if let Some(ssh_key_file) = &decoded_nostr_url.ssh_key_file_path() {
                            format!(" with ssh key from {ssh_key_file}")
                        } else {
                            String::new()
                        }
                    } else {
                        String::new()
                    }
                ),
            )?;
            failure_reasons.push(format!("  {protocol}: {error:#}"));
            failed_protocols.push(protocol);
        } else {
            success = true;
            if !failed_protocols.is_empty() {
                write_progress_line(term, format!("fetch: succeeded over {protocol}").as_str())?;
                let _ = set_protocol_preference(git_repo, protocol, &server_url, &Direction::Push);
            }
            break;
        }
    }
    if success {
        Ok(())
    } else {
        let error = anyhow!(
            "Git server {} could not be fetched over {}{}:\n{}",
            server_url.short_name(),
            join_with_and(&failed_protocols),
            if decoded_nostr_url.protocol.is_some() {
                " (the Nostr URL restricts which connection methods may be tried)"
            } else {
                ""
            },
            failure_reasons.join("\n"),
        );
        write_progress_line(term, format!("fetch: {error}").as_str())?;
        Err(error)
    }
}

/// Fetch the objects behind specific refs by name from a git server so
/// they are available locally. No local refs are created or updated —
/// server refs are dynamic in ngit, never tracked — the wants are
/// negotiated by ref name and the objects land in the odb only.
///
/// `refs` pairs each ref name with the oid the server listed for it. The
/// oids drive the local-presence check (refs whose objects are already
/// local are skipped; short-circuits without network traffic when
/// nothing is missing) and let remote-helper transports, which fetch by
/// oid, participate. Fetching by ref name rather than oid matters for
/// vanilla servers: most reject wants for arbitrary oids
/// (`uploadpack.allowAnySHA1InWant` defaults to off) but always serve
/// their advertised refs.
pub fn fetch_refs_from_git_server(
    git_repo: &Repo,
    refs: &[(String, String)],
    git_server_url: &str,
    decoded_nostr_url: &NostrUrlDecoded,
    term: &console::Term,
    is_grasp_server: bool,
) -> Result<()> {
    remote_helper::validate_clone_url(git_server_url)?;

    let missing: Vec<&(String, String)> = refs
        .iter()
        .filter(|(_, oid)| {
            git2::Oid::from_str(oid)
                .is_ok_and(|oid| git_repo.git_repo.find_object(oid, None).is_err())
        })
        .collect();

    if missing.is_empty() {
        return Ok(());
    }

    let ref_names: Vec<String> = missing.iter().map(|(name, _)| name.clone()).collect();
    if decoded_nostr_url.is_grasp_only() {
        return remote_helper::fetch(
            git_repo,
            git_server_url,
            &ref_names,
            term,
            remote_helper::Transport::Grasp,
        );
    }
    if remote_helper::handles_url(git_server_url) {
        write_progress_line(
            term,
            &format!("fetching {git_server_url} via Git remote helper..."),
        )?;
        let oids: Vec<String> = missing.iter().map(|(_, oid)| oid.clone()).collect();
        return remote_helper::fetch(
            git_repo,
            git_server_url,
            &oids,
            term,
            remote_helper::Transport::Git,
        );
    }

    let server_url = git_server_url.parse::<CloneUrl>()?;
    let protocols_to_attempt =
        get_read_protocols_to_try(git_repo, &server_url, decoded_nostr_url, is_grasp_server);

    let mut failed_protocols = vec![];
    let mut failure_reasons = Vec::new();
    let mut success = false;
    for protocol in &protocols_to_attempt {
        write_progress_line(
            term,
            format!("fetching {} over {protocol}...", server_url.short_name()).as_str(),
        )?;
        let formatted_url = server_url.format_as(protocol)?;
        let res = fetch_from_git_server_url(
            git_repo,
            &ref_names,
            &formatted_url,
            [ServerProtocol::UnauthHttps, ServerProtocol::UnauthHttp].contains(protocol),
            decoded_nostr_url.ssh_key_file_path().as_ref(),
            term,
        );
        if let Err(error) = res {
            write_progress_line(
                term,
                &format!("fetch: {formatted_url} failed over {protocol}: {error}"),
            )?;
            failure_reasons.push(format!("  {protocol}: {error:#}"));
            failed_protocols.push(protocol);
        } else {
            success = true;
            break;
        }
    }
    if success {
        Ok(())
    } else {
        let error = anyhow!(
            "Git server {} could not be fetched over {}:\n{}",
            server_url.short_name(),
            join_with_and(&failed_protocols),
            failure_reasons.join("\n"),
        );
        write_progress_line(term, format!("fetch: {error}").as_str())?;
        Err(error)
    }
}

/// `refspecs` entries may be bare oids or ref names: both are valid
/// wants for `download`, which writes objects to the odb without
/// creating or updating any local refs.
fn fetch_from_git_server_url(
    git_repo: &Repo,
    refspecs: &[String],
    git_server_url: &str,
    dont_authenticate: bool,
    ssh_key_file: Option<&String>,
    term: &console::Term,
) -> Result<()> {
    if remote_helper::is_onion_http(git_server_url) {
        return remote_helper::fetch(
            git_repo,
            git_server_url,
            refspecs,
            term,
            remote_helper::Transport::onion(dont_authenticate),
        );
    }
    let git_repo = &git_repo.git_repo;
    if git_server_url.parse::<CloneUrl>()?.protocol() == ServerProtocol::Ssh && !check_ssh_keys() {
        bail!("no default SSH key file found.\nCheck your Git SSH setup or use an HTTPS Git URL.");
    }
    let git_config = git_repo.config()?;
    let mut git_server_remote = git_repo.remote_anonymous(git_server_url)?;
    let auth = {
        if dont_authenticate {
            GitAuthenticator::default()
        } else if git_server_url.contains("git@") {
            if let Some(ssh_key_file) = ssh_key_file {
                GitAuthenticator::default()
                    .add_ssh_key_from_file(PathBuf::from_str(ssh_key_file)?, None)
            } else {
                GitAuthenticator::default()
            }
        } else {
            GitAuthenticator::default()
        }
    };
    let mut fetch_options = git2::FetchOptions::new();
    if let Some(proxy) = onion_proxy_options_for_url(git_server_url)? {
        fetch_options.proxy_options(proxy);
    }
    let mut remote_callbacks = git2::RemoteCallbacks::new();
    if !is_quiet() {
        let fetch_reporter = Arc::new(Mutex::new(FetchReporter::new(term)));
        remote_callbacks.sideband_progress({
            let fetch_reporter = Arc::clone(&fetch_reporter);
            move |data| {
                let mut reporter = fetch_reporter.lock().unwrap();
                reporter.process_remote_msg(data);
                true
            }
        });
        remote_callbacks.transfer_progress({
            let fetch_reporter = Arc::clone(&fetch_reporter);
            move |stats| {
                let mut reporter = fetch_reporter.lock().unwrap();
                reporter.process_transfer_progress_update(&stats);
                true
            }
        });
    }

    if !dont_authenticate {
        remote_callbacks.credentials(auth.credentials(&git_config));
    }
    fetch_options.remote_callbacks(remote_callbacks);
    let authorization = authorization_for_url(git_server_url);
    if let Some(header) = authorization.as_deref() {
        fetch_options.custom_headers(&[header]);
    }

    git_server_remote.download(refspecs, Some(&mut fetch_options))?;

    git_server_remote.disconnect()?;
    Ok(())
}

struct FetchReporter<'a> {
    remote_msgs: Vec<String>,
    transfer_progress_msgs: Vec<String>,
    policy: ProgressPolicy,
    logged: HashSet<String>,
    term: &'a console::Term,
    start_time: Option<Instant>,
    end_time: Option<Instant>,
}
impl<'a> FetchReporter<'a> {
    fn new(term: &'a console::Term) -> Self {
        Self {
            remote_msgs: vec![],
            transfer_progress_msgs: vec![],
            term,
            policy: progress_policy(),
            logged: HashSet::new(),
            start_time: None,
            end_time: None,
        }
    }
    fn write_all(&mut self, lines_to_clear: usize) {
        if self.policy.quiet {
            return;
        }
        if !self.policy.animate {
            self.write_log();
            return;
        }
        let _ = self.term.clear_last_lines(lines_to_clear);
        for msg in &self.remote_msgs {
            let _ = self.term.write_line(format!("remote: {msg}").as_str());
        }
        for msg in &self.transfer_progress_msgs {
            let _ = self.term.write_line(msg);
        }
    }
    fn write_log(&mut self) {
        if self.policy.detailed {
            for message in &self.remote_msgs {
                if !message.contains('%') && self.logged.insert(format!("remote:{message}")) {
                    let _ = self.term.write_line(&format!("remote: {message}"));
                }
            }
            for message in &self.transfer_progress_msgs {
                // Keep one completion per phase, not changing byte/speed samples.
                let phase = message.split('%').next().unwrap_or(message);
                if message.ends_with(", done.") && self.logged.insert(phase.to_owned()) {
                    let _ = self.term.write_line(message);
                }
            }
        }
    }

    fn count_all_existing_lines(&self) -> usize {
        let width = self.term.size().1;
        count_lines_per_msg_vec(width, &self.remote_msgs, "remote: ".len())
            + count_lines_per_msg_vec(width, &self.transfer_progress_msgs, 0)
    }
    fn just_write_transfer_progress(&mut self, lines_to_clear: usize) {
        if !self.policy.animate {
            self.write_log();
            return;
        }
        let _ = self.term.clear_last_lines(lines_to_clear);
        for msg in &self.transfer_progress_msgs {
            let _ = self.term.write_line(msg);
        }
    }
    fn just_count_transfer_progress(&self) -> usize {
        let width = self.term.size().1;
        count_lines_per_msg_vec(width, &self.transfer_progress_msgs, 0)
    }
    fn process_remote_msg(&mut self, data: &[u8]) {
        if let Ok(data) = str::from_utf8(data) {
            let data = data
                .split(['\n', '\r'])
                .map(str::trim)
                .filter(|line| !line.trim().is_empty())
                .collect::<Vec<&str>>();
            for data in data {
                let existing_lines = self.count_all_existing_lines();
                let msg = data.to_string();
                if let Some(last) = self.remote_msgs.last() {
                    // if previous line begins with x but doesnt finish with y then its part of the
                    // same msg
                    if (last.starts_with("Enume") && !last.ends_with(", done."))
                        || ((last.starts_with("Compre") || last.starts_with("Count"))
                            && !last.contains(')'))
                    {
                        let last = self.remote_msgs.pop().unwrap();
                        self.remote_msgs.push(format!("{last}{msg}"));
                    // if previous msg contains % and its not 100% then it
                    // should be overwritten
                    } else if (last.contains('%') && !last.contains("100%"))
                        // but also if the next message is identical with "", done." appended
                        || last == &msg.replace(", done.", "")
                    {
                        self.remote_msgs.pop();
                        self.remote_msgs.push(msg);
                    } else {
                        self.remote_msgs.push(msg);
                    }
                } else {
                    self.remote_msgs.push(msg);
                }
                self.write_all(existing_lines);
            }
        }
    }
    fn process_transfer_progress_update(&mut self, progress_stats: &git2::Progress<'_>) {
        if self.start_time.is_none() {
            self.start_time = Some(Instant::now());
        }
        let existing_lines = self.just_count_transfer_progress();
        let updated = report_on_transfer_progress(
            progress_stats,
            &self.start_time.unwrap(),
            self.end_time.as_ref(),
        );
        if self.transfer_progress_msgs.len() <= updated.len() {
            if self.end_time.is_none() && updated.first().is_some_and(|f| f.contains("100%")) {
                self.end_time = Some(Instant::now());
            }
            // once "Resolving Deltas" is complete, deltas get reset to 0 and it stops
            // reporting on it so we want to keep the old report
            self.transfer_progress_msgs = updated;
        }
        self.just_write_transfer_progress(existing_lines);
    }
}

#[allow(clippy::cast_precision_loss)]
#[allow(clippy::float_cmp)]
#[allow(clippy::needless_pass_by_value)]
fn report_on_transfer_progress(
    progress_stats: &Progress<'_>,
    start_time: &Instant,
    end_time: Option<&Instant>,
) -> Vec<String> {
    let mut report = vec![];
    let total = progress_stats.total_objects() as f64;
    if total == 0.0 {
        return report;
    }
    let received = progress_stats.received_objects() as f64;
    let percentage = ((received / total) * 100.0)
        // always round down because 100% complete is misleading when its not complete
        .floor();

    let received_bytes = progress_stats.received_bytes() as f64;

    let (size, unit) = if received_bytes >= (1024.0 * 1024.0) {
        (received_bytes / (1024.0 * 1024.0), "MiB")
    } else {
        (received_bytes / 1024.0, "KiB")
    };

    let speed = {
        let duration = if let Some(end_time) = end_time {
            (*end_time - *start_time).as_millis() as f64
        } else {
            start_time.elapsed().as_millis() as f64
        };

        if duration > 0.0 {
            (received_bytes / (1024.0 * 1024.0)) / (duration / 1000.0) // Convert bytes to MiB and milliseconds to seconds
        } else {
            0.0
        }
    };

    // Format the output for receiving objects
    report.push(format!(
        "Receiving objects: {percentage}% ({received}/{total}) {size:.2} {unit}  | {speed:.2} MiB/s{}",
        if received == total {
            ", done."
        } else { ""},
    ));
    if received == total {
        let indexed_deltas = progress_stats.indexed_deltas() as f64;
        let total_deltas = progress_stats.total_deltas() as f64;
        let percentage = ((indexed_deltas / total_deltas) * 100.0)
            // always round down because 100% complete is misleading when its not complete
            .floor();
        if total_deltas > 0.0 {
            report.push(format!(
                "Resolving deltas: {percentage}% ({indexed_deltas}/{total_deltas}){}",
                if indexed_deltas == total_deltas {
                    ", done."
                } else {
                    ""
                },
            ));
        }
    }
    report
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn transfer_logs_coalesce_completion_and_skip_byte_updates() {
        let term = console::Term::buffered_stderr();
        let mut reporter = FetchReporter::new(&term);
        reporter.policy = ProgressPolicy::new(crate::output_mode::OutputMode::Verbose, true, true);
        reporter.transfer_progress_msgs = vec!["Receiving objects: 50% (1/2)".into()];
        reporter.write_all(0);
        assert!(reporter.logged.is_empty());
        for speed in ["1 MiB/s", "2 MiB/s"] {
            reporter.transfer_progress_msgs =
                vec![format!("Receiving objects: 100% (2/2) {speed}, done.")];
            reporter.write_all(0);
        }
        assert_eq!(reporter.logged.len(), 1);
        assert!(reporter.logged.contains("Receiving objects: 100"));
    }

    #[tokio::test]
    async fn unavailable_commit_retains_each_server_failure_and_handles_no_servers() -> Result<()> {
        use nostr::prelude::*;

        let directory = tempfile::tempdir()?;
        let git_repo = git2::Repository::init_opts(
            directory.path(),
            git2::RepositoryInitOptions::new()
                .initial_head("main")
                .external_template(false),
        )?;
        // Direct library calls run in the test process, outside the harness's
        // child environment. Attach only this fixture's config to libgit2.
        let mut config = git2::Config::open(&git_repo.path().join("config"))?;
        config.set_str("init.defaultBranch", "main")?;
        git_repo.set_config(&config)?;
        let repo = Repo { git_repo };
        let announcement = EventBuilder::new(Kind::GitRepoAnnouncement, "")
            .tags([Tag::identifier("fetch-errors")])
            .finalize(&Keys::generate())?;
        let mut reference = RepoRef::try_from((announcement, None))?;
        let missing = "1111111111111111111111111111111111111111";
        let term = console::Term::buffered_stderr();
        let error = ensure_commit_local(missing, &repo, &reference, &[], &term, None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("no Git servers were available"));
        // Rejected transports provide distinct, deterministic failures without
        // contacting external hosts or invoking a helper subprocess.
        reference.git_server = vec!["nostr://invalid-git-server".into(), "fd::12".into()];
        let error = ensure_commit_local(missing, &repo, &reference, &[], &term, None)
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("nostr://invalid-git-server"), "{message}");
        assert!(message.contains("fd::12"), "{message}");
        assert!(message.contains("recursively invoke"), "{message}");
        assert!(message.contains("file-descriptor transport"), "{message}");
        assert!(
            repo.git_repo
                .find_commit(git2::Oid::from_str(missing)?)
                .is_err()
        );
        assert!(repo.git_repo.is_empty()?);
        Ok(())
    }

    fn pass_through_fetch_reporter_proces_remote_msg(msgs: Vec<&str>) -> Vec<String> {
        let term = console::Term::stdout();
        let mut reporter = FetchReporter::new(&term);
        for msg in msgs {
            reporter.process_remote_msg(msg.as_bytes());
        }
        reporter.remote_msgs
    }

    #[test]
    fn logs_single_msg() {
        assert_eq!(
            pass_through_fetch_reporter_proces_remote_msg(vec![
                "Enumerating objects: 23716, done.",
            ]),
            vec!["Enumerating objects: 23716, done."]
        );
    }

    #[test]
    fn logs_multiple_msgs() {
        assert_eq!(
            pass_through_fetch_reporter_proces_remote_msg(vec![
                "Enumerating objects: 23716, done.",
                "Counting objects:   0% (1/2195)",
            ]),
            vec![
                "Enumerating objects: 23716, done.",
                "Counting objects:   0% (1/2195)",
            ]
        );
    }

    mod ignores {
        use super::*;

        #[test]
        fn empty_msgs() {
            assert_eq!(
                pass_through_fetch_reporter_proces_remote_msg(vec![
                    "Enumerating objects: 23716, done.",
                    "",
                    "Counting objects:   0% (1/2195)",
                    "",
                ]),
                vec![
                    "Enumerating objects: 23716, done.",
                    "Counting objects:   0% (1/2195)",
                ]
            );
        }

        #[test]
        fn whitespace_msgs() {
            assert_eq!(
                pass_through_fetch_reporter_proces_remote_msg(vec![
                    "Enumerating objects: 23716, done.",
                    "   ",
                    "Counting objects:   0% (1/2195)",
                    "  \r\n  \r",
                ]),
                vec![
                    "Enumerating objects: 23716, done.",
                    "Counting objects:   0% (1/2195)",
                ]
            );
        }
    }

    mod splits {
        use super::*;

        #[test]
        fn multiple_lines_in_single_msg() {
            assert_eq!(
                pass_through_fetch_reporter_proces_remote_msg(vec![
                    "Enumerating objects: 23716, done.\r\nCounting objects:   0% (1/2195)",
                    "",
                ]),
                vec![
                    "Enumerating objects: 23716, done.",
                    "Counting objects:   0% (1/2195)",
                ]
            );
        }
    }

    mod joins_lines_sent_over_multiple_msgs {
        use super::*;

        #[test]
        fn enumerating() {
            assert_eq!(
                pass_through_fetch_reporter_proces_remote_msg(vec![
                    "Enumerat",
                    "ing objec",
                    "ts: 23716, done.",
                    "Counting objects:   0% (1/2195)",
                ]),
                vec![
                    "Enumerating objects: 23716, done.",
                    "Counting objects:   0% (1/2195)",
                ]
            );
        }
        #[test]
        fn counting() {
            assert_eq!(
                pass_through_fetch_reporter_proces_remote_msg(vec![
                    "Enumerating objects: 23716, done.",
                    "Counting obj",
                    "ects:   0% (1/2195)",
                    "Count",
                    "ing objects:   1% (22/",
                    "2195)",
                ]),
                vec![
                    "Enumerating objects: 23716, done.",
                    "Counting objects:   1% (22/2195)",
                ]
            );
        }
        #[test]
        fn compressing() {
            assert_eq!(
                pass_through_fetch_reporter_proces_remote_msg(vec![
                    "Compress",
                    "ing obj",
                    "ect",
                    "s:   0% (1/56",
                    "0)"
                ]),
                vec!["Compressing objects:   0% (1/560)"]
            );
        }
    }

    #[test]
    fn msgs_with_pc_and_not_100pc_are_replaced() {
        assert_eq!(
            pass_through_fetch_reporter_proces_remote_msg(vec![
                "Enumerating objects: 23716, done.",
                "Counting objects:   0% (1/2195)",
                "Counting objects:   1% (22/2195)",
            ]),
            vec![
                "Enumerating objects: 23716, done.",
                "Counting objects:   1% (22/2195)",
            ]
        );
    }
    mod msgs_with_pc_100pc_are_not_replaced {
        use super::*;

        #[test]
        fn when_next_msg_is_not_identical_but_with_done() {
            assert_eq!(
                pass_through_fetch_reporter_proces_remote_msg(vec![
                    "Enumerating objects: 23716, done.",
                    "Counting objects:   0% (1/2195)",
                    "Counting objects:   1% (22/2195)",
                    "Counting objects: 100% (2195/2195)",
                    "Compressing objects:   0% (1/560)"
                ]),
                vec![
                    "Enumerating objects: 23716, done.",
                    "Counting objects: 100% (2195/2195)",
                    "Compressing objects:   0% (1/560)"
                ]
            );
        }

        #[test]
        fn but_is_when_next_msg_is_identical_but_with_done_appended() {
            assert_eq!(
                pass_through_fetch_reporter_proces_remote_msg(vec![
                    "Enumerating objects: 23716, done.",
                    "Counting objects:   0% (1/2195)",
                    "Counting objects:   1% (22/2195)",
                    "Counting objects: 100% (2195/2195)",
                    "Counting objects: 100% (2195/2195), done.",
                ]),
                vec![
                    "Enumerating objects: 23716, done.",
                    "Counting objects: 100% (2195/2195), done.",
                ]
            );
        }
    }
}
