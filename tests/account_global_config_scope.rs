//! ngit's *global* login scope must land in the redirected global Git
//! config, never in the invoking user's real one.
//!
//! Two separate mechanisms have to hold for that to be true, and this file
//! exercises both against a real `ngit account login`:
//!
//! 1. ngit resolves `GIT_CONFIG_GLOBAL` itself. libgit2 does not:
//!    `git_config_open_default()` ignores the variable outright, and
//!    `config_path_global()` honours it only for repositories opened with
//!    `GIT_REPOSITORY_OPEN_FROM_ENV`, which `git2::Repository::discover` —
//!    behind `Repo::discover` — does not use.
//! 2. The harness sandboxes `HOME` and the XDG base dirs, so even the fallback
//!    resolution stays inside the test.
//!
//! Without both, a test that drops `NGITTEST` (which is what re-enables
//! ngit's global scope) rewrites the developer's `~/.gitconfig`: this is
//! exactly how `tests/account_whoami.rs` used to delete a real login and
//! leave its throwaway account behind.

use anyhow::{Context, Result};
use nostr::prelude::{Keys, ToBech32};
use serde_json::Value;
use test_harness::Harness;

#[tokio::test]
async fn global_login_writes_to_the_redirected_global_config_only() -> Result<()> {
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .build()
    .await?;
    let repo = harness.fresh_repo()?;
    let redirected = tempfile::tempdir()?;
    let global_config = redirected.path().join("gitconfig");
    std::fs::write(&global_config, "")?;

    let keys = Keys::generate();
    let nsec = keys.secret_key().to_bech32()?;

    // No `--local`: this is the global login path, and removing NGITTEST is
    // what lets ngit act on the global scope at all.
    let output = repo
        .ngit(["account", "login", "--offline", "--nsec", &nsec])
        .env_remove("NGITTEST")
        .env("GIT_CONFIG_GLOBAL", &global_config)
        .output()
        .await
        .context("failed to spawn ngit account login")?;
    assert!(
        output.status.success(),
        "global login failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(
        read_config(&global_config, "nostr.nsec")?.as_deref(),
        Some(nsec.as_str()),
        "the global login must land in GIT_CONFIG_GLOBAL"
    );

    // The sandbox `HOME` stands in for the developer's machine: nothing may
    // reach it, through either the `$HOME/.gitconfig` or the XDG search.
    for escaped in [
        harness.home().join(".gitconfig"),
        harness.home().join(".config/git/config"),
    ] {
        assert_eq!(
            read_config(&escaped, "nostr.nsec")?,
            None,
            "a global login escaped to {}",
            escaped.display()
        );
    }
    Ok(())
}

#[tokio::test]
async fn replacing_and_removing_an_xdg_login_uses_its_own_file() -> Result<()> {
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .build()
    .await?;
    let repo = harness.fresh_repo()?;
    let home = harness.home().join(".gitconfig");
    let xdg = harness.home().join(".config/git/config");
    std::fs::create_dir_all(xdg.parent().unwrap())?;
    std::fs::write(&home, "[user]\n name = test\n")?;
    let previous = Keys::generate().public_key().to_bech32()?;
    write_config(&xdg, "nostr.signer", &previous)?;
    let next = Keys::generate();
    let ngit = |args: &[&str]| {
        let mut cmd = repo.ngit(args);
        cmd.env_remove("NGITTEST").env_remove("GIT_CONFIG_GLOBAL");
        cmd
    };
    let result = ngit(&[
        "account",
        "login",
        "--offline",
        "--nsec",
        &next.secret_key().to_bech32()?,
    ])
    .output()
    .await?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let active = ngit(&["account", "whoami", "--offline", "--json"])
        .output()
        .await?;
    assert!(active.status.success());
    let view: Value = serde_json::from_slice(&active.stdout)?;
    let npub = next.public_key().to_bech32()?;
    assert!(
        view["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["npub"] == npub && a["active"] == true)
    );
    assert!(read_config(&home, "nostr.nsec")?.is_none());
    assert!(read_config(&xdg, "nostr.nsec")?.is_some());
    let result = ngit(&["account", "logout", "--global", "--forget"])
        .output()
        .await?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(read_config(&xdg, "nostr.nsec")?.is_none());
    assert!(read_config(&xdg, "nostr.signer")?.is_none());
    Ok(())
}

#[tokio::test]
async fn direct_key_login_keeps_its_verified_identity_with_its_key() -> Result<()> {
    check_replacement_over_a_dormant_key(false).await
}

#[tokio::test]
async fn a_named_login_finds_its_own_key_in_the_xdg_git_config() -> Result<()> {
    check_replacement_over_a_dormant_key(true).await
}

async fn check_replacement_over_a_dormant_key(named_xdg_login: bool) -> Result<()> {
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .build()
    .await?;
    let repo = harness.fresh_repo()?;
    let home = harness.home().join(".gitconfig");
    let xdg = harness.home().join(".config/git/config");
    std::fs::create_dir_all(xdg.parent().unwrap())?;
    let (active, dormant) = if named_xdg_login {
        (&xdg, &home)
    } else {
        (&home, &xdg)
    };
    let keys = Keys::generate();
    write_config(dormant, "nostr.nsec", &keys.secret_key().to_bech32()?)?;
    write_config(dormant, "nostr.npub", &keys.public_key().to_bech32()?)?;

    let previous = Keys::generate().public_key().to_bech32()?;
    write_config(active, "nostr.signer", &previous)?;
    write_config(active, "nostr.npub", &previous)?;
    let next = Keys::generate();
    let nsec = next.secret_key().to_bech32()?;
    let mut args = vec!["account", "login", "--offline", "--nsec", &nsec];
    if named_xdg_login {
        args.extend(["--profile", "replacement"]);
    }
    let login = repo
        .ngit(args)
        .env_remove("NGITTEST")
        .env_remove("GIT_CONFIG_GLOBAL")
        .output()
        .await?;
    assert!(
        login.status.success(),
        "{}",
        String::from_utf8_lossy(&login.stderr)
    );
    let whoami = repo
        .ngit(["account", "whoami", "--offline", "--json"])
        .env_remove("NGITTEST")
        .env_remove("GIT_CONFIG_GLOBAL")
        .output()
        .await?;
    assert!(whoami.status.success());
    let view: Value = serde_json::from_slice(&whoami.stdout)?;
    let npub = next.public_key().to_bech32()?;
    assert!(
        view["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["npub"] == npub && a["active"] == true)
    );
    assert_eq!(
        read_config(active, "nostr.npub")?.as_deref(),
        Some(npub.as_str())
    );
    assert_eq!(
        read_config(dormant, "nostr.npub")?,
        Some(keys.public_key().to_bech32()?)
    );
    assert!(read_config(dormant, "nostr.nsec")? == Some(keys.secret_key().to_bech32()?));
    if named_xdg_login {
        assert_eq!(
            read_config(&home, "nostr.signer-alias.replacement")?.as_deref(),
            Some(npub.as_str())
        );
    }
    Ok(())
}

#[tokio::test]
async fn an_explicit_bunker_uses_the_matching_connection_in_user_git_config() -> Result<()> {
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .build()
    .await?;
    let repo = harness.fresh_repo()?;
    let home = harness.home().join(".gitconfig");
    let xdg = harness.home().join(".config/git/config");
    std::fs::create_dir_all(xdg.parent().unwrap())?;
    let account = Keys::generate().public_key().to_bech32()?;
    let app_key = Keys::generate().secret_key().to_secret_hex();
    let uri = format!(
        "bunker://{}?relay=wss%3A%2F%2Frelay.example.com",
        Keys::generate().public_key().to_hex()
    );
    write_config(&xdg, "nostr.npub", &account)?;
    write_config(&xdg, "nostr.bunker-uri", &uri)?;
    write_config(&home, "nostr.bunker-app-key", &app_key)?;
    write_config(&home, "nostr.signer-socket", "false")?;
    // First the fields describe one connection across the two files. Then
    // each file contains an independent connection; only XDG holds ours.
    for separate in [false, true] {
        if separate {
            write_config(&xdg, "nostr.bunker-app-key", &app_key)?;
            write_config(
                &home,
                "nostr.npub",
                &Keys::generate().public_key().to_bech32()?,
            )?;
            write_config(
                &home,
                "nostr.bunker-uri",
                &format!(
                    "bunker://{}?relay=wss%3A%2F%2Fother.example.com",
                    Keys::generate().public_key().to_hex()
                ),
            )?;
            write_config(
                &home,
                "nostr.bunker-app-key",
                &Keys::generate().secret_key().to_secret_hex(),
            )?;
        }
        let export = repo
            .ngit(["account", "export-keys", "--signer", &account, "--json"])
            .env_remove("NGITTEST")
            .env_remove("GIT_CONFIG_GLOBAL")
            .output()
            .await?;
        assert!(
            export.status.success(),
            "{}",
            String::from_utf8_lossy(&export.stderr)
        );
        let state: Value = serde_json::from_slice(&export.stdout)?;
        let saved = ngit::login::nbunksec::decode(
            state["nbunksec"]
                .as_str()
                .context("missing bunker connection")?,
        )?;
        assert!(saved.client_key == app_key);
        assert_eq!(
            nostr::nips::nip46::NostrConnectUri::parse(&saved.bunker_uri)?,
            nostr::nips::nip46::NostrConnectUri::parse(&uri)?
        );
    }
    Ok(())
}

#[tokio::test]
async fn global_direct_login_cannot_expose_a_competing_selector() -> Result<()> {
    check_shadowed_direct_login(false).await
}

#[tokio::test]
async fn direct_key_in_xdg_cannot_inherit_a_dormant_bunkers_npub() -> Result<()> {
    check_shadowed_direct_login(true).await
}

async fn check_shadowed_direct_login(home_bunker: bool) -> Result<()> {
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .build()
    .await?;
    let repo = harness.fresh_repo()?;
    let home = harness.home().join(".gitconfig");
    let xdg = harness.home().join(".config/git/config");
    std::fs::create_dir_all(xdg.parent().unwrap())?;
    let existing = Keys::generate().public_key();
    write_config(
        &xdg,
        "nostr.signer",
        &Keys::generate().public_key().to_bech32()?,
    )?;
    if home_bunker {
        let uri = format!("bunker://{}?relay=wss://relay.example", existing.to_hex());
        write_config(&home, "nostr.bunker-uri", &uri)?;
        write_config(
            &home,
            "nostr.bunker-app-key",
            &Keys::generate().secret_key().to_secret_hex(),
        )?;
        write_config(&home, "nostr.npub", &existing.to_bech32()?)?;
    } else {
        write_config(&home, "nostr.signer", &existing.to_bech32()?)?;
    }
    let previous = [std::fs::read(&home)?, std::fs::read(&xdg)?];
    let next = Keys::generate();
    let nsec = next.secret_key().to_bech32()?;
    let login = |extra: &[&str]| {
        let mut command = repo.ngit(["account", "login", "--offline", "--nsec", &nsec]);
        command
            .args(extra)
            .env_remove("NGITTEST")
            .env_remove("GIT_CONFIG_GLOBAL");
        command
    };
    let result = login(&[]).output().await?;
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("--profile"));
    assert!([std::fs::read(&home)?, std::fs::read(&xdg)?] == previous);
    let result = login(&["--profile", "replacement"]).output().await?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let whoami = repo
        .ngit(["account", "whoami", "--offline", "--json"])
        .env_remove("NGITTEST")
        .env_remove("GIT_CONFIG_GLOBAL")
        .output()
        .await?;
    let state: Value = serde_json::from_slice(&whoami.stdout)?;
    let npub = next.public_key().to_bech32()?;
    assert!(
        state["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["npub"] == npub && a["active"] == true)
    );
    if home_bunker {
        assert!(read_config(&home, "nostr.bunker-uri")?.is_some());
        assert_eq!(
            read_config(&home, "nostr.npub")?,
            Some(existing.to_bech32()?)
        );
    } else {
        assert!(std::fs::read(&xdg)? == previous[1]);
    }
    Ok(())
}

#[tokio::test]
async fn global_logout_leaves_the_invoking_users_login_alone() -> Result<()> {
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .build()
    .await?;
    let repo = harness.fresh_repo()?;
    let redirected = tempfile::tempdir()?;
    let global_config = redirected.path().join("gitconfig");

    // Two logins: one in the redirected global config the command is
    // pointed at, one standing in for the developer's own machine.
    let redirected_nsec = Keys::generate().secret_key().to_bech32()?;
    let home_nsec = Keys::generate().secret_key().to_bech32()?;
    let home_config = harness.home().join(".gitconfig");
    write_config(&global_config, "nostr.nsec", &redirected_nsec)?;
    write_config(&home_config, "nostr.nsec", &home_nsec)?;

    let output = repo
        .ngit(["account", "logout", "--forget"])
        .env_remove("NGITTEST")
        .env("GIT_CONFIG_GLOBAL", &global_config)
        .output()
        .await
        .context("failed to spawn ngit account logout")?;
    assert!(
        output.status.success(),
        "global logout failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(
        read_config(&global_config, "nostr.nsec")?,
        None,
        "logout must clear the login in GIT_CONFIG_GLOBAL"
    );
    assert_eq!(
        read_config(&home_config, "nostr.nsec")?.as_deref(),
        Some(home_nsec.as_str()),
        "logout reached the invoking user's own global config"
    );
    Ok(())
}

#[tokio::test]
async fn global_signer_from_a_gitdir_conditional_include_is_visible() -> Result<()> {
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .build()
    .await?;
    let repo = harness.fresh_repo()?;
    let global_config = harness.home().join(".gitconfig");
    let included_config = harness.home().join("conditional.gitconfig");
    let keys = Keys::generate();
    let npub = keys.public_key().to_bech32()?;
    let nsec = keys.secret_key().to_bech32()?;

    for (key, value) in [
        ("nostr.signer", "conditional"),
        ("nostr.signer-alias.conditional", npub.as_str()),
        ("nostr.npub", npub.as_str()),
        ("nostr.nsec", nsec.as_str()),
    ] {
        write_config(&included_config, key, value)?;
    }
    std::fs::write(
        &global_config,
        format!(
            "[includeIf \"gitdir/i:{}/**\"]\n\tpath = {}\n",
            repo.dir().display(),
            included_config.display()
        ),
    )?;

    for use_global_override in [false, true] {
        let mut command = repo.ngit(["account", "whoami", "--offline", "--json"]);
        command.env_remove("NGITTEST");
        if !use_global_override {
            command.env_remove("GIT_CONFIG_GLOBAL");
        }
        let output = command
            .output()
            .await
            .context("failed to spawn ngit account whoami")?;
        assert!(
            output.status.success(),
            "account whoami failed with global override {use_global_override}: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let document: Value = serde_json::from_slice(&output.stdout)?;
        let account = document["accounts"]
            .as_array()
            .context("accounts must be an array")?
            .iter()
            .find(|account| account["npub"] == npub)
            .with_context(|| {
                format!(
                    "conditionally included account is missing with global override {use_global_override}"
                )
            })?;
        assert_eq!(account["active"], true);
        assert_eq!(account["scopes"], serde_json::json!(["global"]));
        assert_eq!(account["aliases"], serde_json::json!(["conditional"]));
    }
    Ok(())
}

#[tokio::test]
async fn conditional_global_secret_storage_policy_controls_local_login() -> Result<()> {
    let harness = Harness::builder(
        env!("CARGO_BIN_EXE_ngit"),
        env!("CARGO_BIN_EXE_git-remote-nostr"),
    )
    .build()
    .await?;
    let home_global = harness.home().join(".gitconfig");
    let xdg_global = harness.home().join(".config/git/config");
    std::fs::create_dir_all(
        xdg_global
            .parent()
            .context("XDG global config must have a parent")?,
    )?;

    for policy_key in ["nostr.secret-storage", "nostr.credential-store"] {
        for config_source in ["home", "xdg", "override"] {
            std::fs::write(&home_global, "")?;
            std::fs::write(&xdg_global, "")?;

            let repo = harness.fresh_repo()?;
            let included_config = harness.home().join(format!(
                "conditional-policy-{config_source}-{policy_key}.gitconfig"
            ));
            write_config(&included_config, policy_key, "git-config")?;
            let global_config = match config_source {
                "home" => home_global.clone(),
                "xdg" => xdg_global.clone(),
                "override" => harness.home().join("redirected-policy.gitconfig"),
                _ => unreachable!("the config-source cases are exhaustive"),
            };
            std::fs::write(
                &global_config,
                format!(
                    "[includeIf \"gitdir/i:{}/**\"]\n\tpath = {}\n",
                    repo.dir().display(),
                    included_config.display()
                ),
            )?;

            let credentials = tempfile::NamedTempFile::new()?;
            let nsec = Keys::generate().secret_key().to_bech32()?;
            let mut command =
                repo.ngit(["account", "login", "--local", "--offline", "--nsec", &nsec]);
            command
                .env_remove("NGIT_SECRET_STORAGE")
                .env_remove("NGIT_CREDENTIAL_STORE")
                .env("NGIT_KEYRING_FILE", credentials.path());
            if config_source == "override" {
                command.env("GIT_CONFIG_GLOBAL", &global_config);
            } else {
                command.env_remove("GIT_CONFIG_GLOBAL");
            }
            let output = command
                .output()
                .await
                .context("failed to spawn ngit account login")?;
            assert!(
                output.status.success(),
                "local login failed with {policy_key} in {config_source} global config: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                repo.config("nostr.nsec").await?.as_deref(),
                Some(nsec.as_str()),
                "conditional {policy_key} was ignored for {config_source} global config"
            );
        }
    }
    Ok(())
}

/// Write one key straight to a config file, without inheriting any scope.
fn write_config(path: &std::path::Path, key: &str, value: &str) -> Result<()> {
    git2::Config::open(path)
        .with_context(|| format!("failed to open {}", path.display()))?
        .set_str(key, value)
        .with_context(|| format!("failed to set {key} in {}", path.display()))
}

/// Read one key straight from a config file, without inheriting any scope.
fn read_config(path: &std::path::Path, key: &str) -> Result<Option<String>> {
    if !path.exists() {
        return Ok(None);
    }
    let config =
        git2::Config::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    Ok(config.get_string(key).ok())
}
