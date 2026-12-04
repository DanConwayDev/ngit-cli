use std::{path::Path, sync::Arc};

use anyhow::{Context, Result};
use fresh::{LoginTarget, fresh_login_or_signup};
use nostr::prelude::{PublicKey, Timestamp, ToBech32};

#[cfg(not(test))]
use crate::client::Client;
#[cfg(test)]
use crate::client::MockConnect;
use crate::{
    cli_interactor::Interactor,
    git::{Repo, RepoActions},
    output_mode::is_verbose,
};

pub mod credential_store;
pub mod existing;
mod key_encryption;
pub mod nbunksec;
use existing::{SignerInfoNotFound, load_existing_login};
pub mod user;
use user::UserRef;
pub mod fresh;

/// Shared guidance for signing-key failures across account selection and login.
pub const INVALID_SIGNING_KEY: &str = "invalid signing key.\nCheck the key supplied with `--nsec-file` or configured for this account.";
pub const SIGNING_KEY_PASSWORD_REQUIRED: &str =
    "this account's signing key is password-protected.\nProvide `--password` for this command.";
pub const SIGNING_KEY_UNLOCK_FAILED: &str = "couldn't unlock the signing key.\nCheck its password.";
pub const SIGNING_ACCOUNT_MISMATCH: &str = "the signing key belongs to a different account.\nCheck the selected account with `ngit account list`.";

pub async fn login_or_signup(
    git_repo: &Option<&Repo>,
    signer_info: &Option<SignerInfo>,
    password: &Option<String>,
    #[cfg(test)] client: Option<&MockConnect>,
    #[cfg(not(test))] client: Option<&Client>,
    fetch_profile_updates: bool,
) -> Result<(Arc<crate::NgitSigner>, UserRef, SignerInfoSource)> {
    let res = load_existing_login(
        git_repo,
        signer_info,
        password,
        &None,
        client,
        false,
        true,
        fetch_profile_updates,
    )
    .await;
    match res {
        Ok(login) => Ok(login),
        Err(error) if matches!(signer_info, Some(SignerInfo::Selection { .. })) => Err(error),
        Err(error) if Interactor::is_non_interactive() => Err(require_account(error)),
        Err(error) if error.downcast_ref::<SignerInfoNotFound>().is_some() => {
            fresh_login_or_signup(git_repo, client, None, LoginTarget::Global, &[], None, None)
                .await
        }
        Err(error)
            if matches!(
                error.downcast_ref::<credential_store::LookupError>(),
                Some(credential_store::LookupError::Missing(_))
            ) =>
        {
            crate::report_message!("info", "account_diagnostic", "{error}; please log in again");
            fresh_login_or_signup(git_repo, client, None, LoginTarget::Global, &[], None, None)
                .await
        }
        Err(error) => Err(error),
    }
}

/// Replace a missing-signer error with actionable CLI guidance while preserving
/// errors from configured but invalid or unavailable signers.
pub fn require_account(error: anyhow::Error) -> anyhow::Error {
    if let Some(credential_store::LookupError::Missing(name)) =
        error.downcast_ref::<credential_store::LookupError>()
    {
        return crate::cli_interactor::cli_error(
            "nostr credential was not found in the credential store",
            &[("entry", name)],
            &[
                "ngit account login",
                "ngit --nsec <your-nsec> <command>",
                "ngit --nbunksec-file <path> <command>",
                "ngit --bunker-uri <uri> --bunker-app-key <key> <command>",
            ],
        );
    }
    if error.downcast_ref::<SignerInfoNotFound>().is_some() {
        crate::cli_interactor::cli_error(
            "nostr account required; sign in or create an account first",
            &[],
            &["ngit account login", "ngit account create"],
        )
    } else {
        error
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignerInfo {
    /// A resolved external socket account, pinned for this command.
    Socket {
        path: std::path::PathBuf,
        npub: String,
    },
    Nsec {
        nsec: String,
        password: Option<String>,
        npub: Option<String>,
        /// Compare the derived public key with `npub`. Explicit selection
        /// requires this; legacy profiles retain their existing behavior.
        verify_npub: bool,
    },
    Bunker {
        bunker_uri: String,
        bunker_app_key: String,
        npub: Option<String>,
    },
    /// Select a previously stored/configured signer by npub or alias. This is
    /// resolved before a signer is constructed and never reaches signing code.
    Selection { selector: String },
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum SignerInfoSource {
    GitLocal,
    GitGlobal,
    GitSystem,
    CommandLineArguments,
    /// A local NIP-5F signer (nostrd) holds the account and signs for it.
    SignerSocket,
}

fn print_logged_in_as(
    user_ref: &UserRef,
    offline_mode: bool,
    source: &SignerInfoSource,
    alias: Option<&str>,
) -> Result<()> {
    if is_verbose() {
        if !offline_mode && user_ref.metadata.created_at.eq(&Timestamp::from(0)) {
            crate::report_message!("info", "account_diagnostic", "failed to find profile...");
        } else if !offline_mode && user_ref.metadata.name.eq(&user_ref.public_key.to_bech32()?) {
            crate::report_message!(
                "info",
                "account_diagnostic",
                "failed to extract account name from account metadata..."
            );
        } else if !offline_mode && user_ref.relays.created_at.eq(&Timestamp::from(0)) {
            crate::report_message!(
                "info",
                "account_diagnostic",
                "failed to find your relay list. consider using another nostr client to create one to enhance your nostr experience."
            );
        }
    }
    crate::report_message!(
        "info",
        "account_diagnostic",
        "{}",
        logged_in_message(&user_ref.metadata.name, source, alias)
    );
    Ok(())
}

pub fn logged_in_message(
    profile_name: &str,
    source: &SignerInfoSource,
    alias: Option<&str>,
) -> String {
    let identity = login_identity(profile_name, alias);
    match source {
        SignerInfoSource::CommandLineArguments => {
            format!("logged in for this command as {identity}")
        }
        SignerInfoSource::GitLocal => {
            format!("logged in to this local repository as {identity}")
        }
        SignerInfoSource::GitGlobal => format!("logged in globally as {identity}"),
        SignerInfoSource::GitSystem => {
            format!("logged in via system Git config as {identity}")
        }
        SignerInfoSource::SignerSocket => format!("signing as {identity} with the local signer"),
    }
}

pub fn logged_out_message(
    profile_name: &str,
    source: &SignerInfoSource,
    alias: Option<&str>,
) -> String {
    let identity = login_identity(profile_name, alias);
    match source {
        SignerInfoSource::CommandLineArguments => {
            format!("stopped using {identity} for this command")
        }
        SignerInfoSource::GitLocal => {
            format!("logged out of this local repository as {identity}")
        }
        SignerInfoSource::GitGlobal => format!("logged out globally as {identity}"),
        SignerInfoSource::GitSystem => {
            format!("logged out of system Git config as {identity}")
        }
        SignerInfoSource::SignerSocket => {
            format!("stopped signing as {identity} with the local signer")
        }
    }
}

pub fn login_identity(profile_name: &str, alias: Option<&str>) -> String {
    alias.map_or_else(
        || profile_name.to_string(),
        |alias| format!("signer profile '{alias}'"),
    )
}

// None: in the edge case where the user is logged in via cli arguments rather
// than from git config this may be wrong. TODO: fix this
pub async fn get_likely_logged_in_user(git_repo_path: &Path) -> Result<Option<PublicKey>> {
    let git_repo = Repo::from_path(&git_repo_path.to_path_buf())?;
    Ok(
        if let Some(npub) = git_repo.get_git_config_item("nostr.npub", None)? {
            PublicKey::parse(&npub).ok()
        } else {
            None
        },
    )
}

pub fn get_curent_user(git_repo: &Repo) -> Result<Option<PublicKey>> {
    Ok(
        if let Some(npub) = git_repo.get_git_config_item("nostr.npub", None)? {
            PublicKey::parse(&npub).ok()
        } else {
            None
        },
    )
}

/// User Git files can hold separate logins. Keep the active file open for the
/// whole edit so clearing one selection cannot also erase the one it reveals.
pub struct LoginConfig<'a> {
    pub repo: Option<&'a Repo>,
    config: git2::Config,
}

impl<'a> LoginConfig<'a> {
    pub fn find(repo: Option<&'a Repo>) -> Result<Option<Self>> {
        if let Some(repo) = repo {
            let config = repo
                .git_repo
                .config()?
                .open_level(git2::ConfigLevel::Local)?;
            Self::select(Some(repo), vec![config])
        } else {
            Self::global_in(&None)
        }
    }

    fn global_in(context: &Option<&Repo>) -> Result<Option<Self>> {
        Self::select(None, crate::git::open_global_configs_for_repo(context)?)
    }

    // The selected backend is the first key present, then the first user file
    // defining that key. Keep that order when predicting a replacement.
    const KEYS: [&'static str; 5] = [
        "nostr.signer",
        "nostr.nsec",
        "nostr.bunker-uri",
        "nostr.bunker-app-key",
        "nostr.npub",
    ];

    fn rank(config: &git2::Config) -> Result<Option<usize>> {
        for (rank, key) in Self::KEYS.iter().enumerate() {
            match config.get_entry(key) {
                Ok(_) => return Ok(Some(rank)),
                Err(error) if error.code() == git2::ErrorCode::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(None)
    }

    fn select(repo: Option<&'a Repo>, configs: Vec<git2::Config>) -> Result<Option<Self>> {
        let mut best = None;
        for config in configs {
            if let Some(rank) = Self::rank(&config)? {
                if best.as_ref().is_none_or(|(current, _)| rank < *current) {
                    best = Some((rank, config));
                }
            }
        }
        Ok(best.map(|(_, config)| Self { repo, config }))
    }

    fn check_direct_replacement(signer: &SignerInfo) -> Result<()> {
        let (new_rank, npub, app_key) = match signer {
            SignerInfo::Nsec { npub, .. } => (1, npub.as_deref(), None),
            SignerInfo::Bunker {
                npub,
                bunker_app_key,
                ..
            } => (2, npub.as_deref(), Some(bunker_app_key.as_str())),
            _ => return Ok(()),
        };
        let configs = crate::git::open_global_configs_for_repo(&None)?;
        if let [home, xdg] = configs.as_slice() {
            if let (Some(home_rank), Some(xdg_rank)) = (Self::rank(home)?, Self::rank(xdg)?) {
                // HOME wins ties. Only its current winner will be edited.
                let shadowed = if home_rank <= xdg_rank {
                    xdg_rank < new_rank
                } else {
                    // Even when XDG supplies the key or URI, Git reads each
                    // companion field independently and prefers HOME.
                    let home_npub = Self::file_value(home, "nostr.npub")?;
                    let home_app_key = Self::file_value(home, "nostr.bunker-app-key")?;
                    home_rank <= new_rank
                        || home_npub
                            .as_deref()
                            .is_some_and(|value| Some(value) != npub)
                        || app_key
                            .zip(home_app_key.as_deref())
                            .is_some_and(|(new, old)| new != old)
                };
                anyhow::ensure!(
                    !shadowed,
                    "another login in your user Git config would take precedence over this account. Use --profile NAME to select it explicitly or consolidate the login settings in ~/.gitconfig and the XDG Git config"
                );
            }
        }
        Ok(())
    }

    fn for_write(repo: Option<&'a Repo>) -> Result<Self> {
        if let Some(repo) = repo {
            let config = repo
                .git_repo
                .config()?
                .open_level(git2::ConfigLevel::Local)?;
            return Ok(Self {
                repo: Some(repo),
                config,
            });
        }
        match Self::global_in(&None)? {
            Some(existing) => Ok(existing),
            None => Ok(Self {
                repo: None,
                config: crate::git::global_account_write_config()?,
            }),
        }
    }

    fn set(&mut self, key: &str, value: &str) -> Result<()> {
        self.config
            .set_str(key, value)
            .with_context(|| format!("failed to save {key}"))
    }

    pub fn remove(&mut self, key: &str) -> Result<()> {
        if self.value(key)?.is_some() {
            self.config
                .remove(key)
                .with_context(|| format!("failed to clear {key}"))?;
        }
        Ok(())
    }

    pub fn value(&self, key: &str) -> Result<Option<String>> {
        Self::file_value(&self.config, key)
    }

    fn file_value(config: &git2::Config, key: &str) -> Result<Option<String>> {
        match config.get_string(key) {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.code() == git2::ErrorCode::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("failed to read {key}")),
        }
    }
}

#[cfg(test)]
mod display_tests {
    use super::{SignerInfoSource, logged_in_message, logged_out_message};

    #[test]
    fn login_status_describes_identity_and_scope() {
        for (source, expected) in [
            (
                SignerInfoSource::CommandLineArguments,
                "logged in for this command as Dan Conway",
            ),
            (
                SignerInfoSource::GitLocal,
                "logged in to this local repository as Dan Conway",
            ),
            (
                SignerInfoSource::GitGlobal,
                "logged in globally as Dan Conway",
            ),
            (
                SignerInfoSource::GitSystem,
                "logged in via system Git config as Dan Conway",
            ),
        ] {
            assert_eq!(logged_in_message("Dan Conway", &source, None), expected);
        }
        assert_eq!(
            logged_in_message("Dan Conway", &SignerInfoSource::GitLocal, Some("dcagent")),
            "logged in to this local repository as signer profile 'dcagent'"
        );
        assert_eq!(
            logged_out_message("Dan Conway", &SignerInfoSource::GitLocal, Some("dcagent")),
            "logged out of this local repository as signer profile 'dcagent'"
        );
    }
}
