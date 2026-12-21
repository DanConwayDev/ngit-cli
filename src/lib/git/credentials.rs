//! Per-connection credential fallback for libgit2. auth-git2 0.6 requires
//! git2 < 0.22, which links an incompatible version of libgit2.

use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use git2::{Config, Cred, CredentialType, Error};
use zeroize::Zeroizing;

pub(crate) fn callback<'a>(
    config: &'a Config,
    remote: &str,
    key: Option<&str>,
) -> impl FnMut(&str, Option<&str>, CredentialType) -> Result<Cred, Error> + 'a {
    let extra = key.filter(|_| remote.contains("git@")).map(PathBuf::from);
    let keys = default_keys().chain(extra);
    credentials(config, keys, |label, sensitive| {
        prompt(config, label, sensitive)
    })
}

fn default_keys() -> impl Iterator<Item = PathBuf> {
    let names = [
        "id_rsa",
        "id_ecdsa",
        "id_ecdsa_sk",
        "id_ed25519",
        "id_ed25519_sk",
        "id_dsa",
    ];
    directories::BaseDirs::new()
        .into_iter()
        .flat_map(move |dirs| {
            let dir = dirs.home_dir().join(".ssh");
            names
                .into_iter()
                .map(move |name| dir.join(name))
                .filter(|path| path.is_file())
        })
}

fn credentials<'a>(
    config: &'a Config,
    mut keys: impl Iterator<Item = PathBuf> + 'a,
    prompt: impl Fn(&str, bool) -> Option<String> + 'a,
) -> impl FnMut(&str, Option<&str>, CredentialType) -> Result<Cred, Error> + 'a {
    // libgit2 calls back again after a rejected credential. Advance each
    // source once and bound the number of interactive attempts.
    let mut agent = true;
    let mut helper = true;
    let mut prompts = 3;
    move |url, username, allowed| {
        if allowed.is_username() {
            if let Ok(user) = env::var("USER").or_else(|_| env::var("USERNAME")) {
                return Cred::username(&user);
            }
        }
        if let Some(user) = username.filter(|_| allowed.is_ssh_key()) {
            if std::mem::take(&mut agent) {
                if let Ok(cred) = Cred::ssh_key_from_agent(user) {
                    return Ok(cred);
                }
            }
            for path in keys.by_ref() {
                let mut public = path.as_os_str().to_owned();
                public.push(".pub");
                let public = Path::new(&public);
                let password = if encrypted_openssh_key(&path) {
                    prompt(&format!("Password for {}", path.display()), true).map(Zeroizing::new)
                } else {
                    None
                };
                if let Ok(cred) = Cred::ssh_key(
                    user,
                    public.is_file().then_some(public),
                    &path,
                    password.as_ref().map(|s| s.as_str()),
                ) {
                    return Ok(cred);
                }
            }
        }
        if allowed.is_user_pass_plaintext() {
            if std::mem::take(&mut helper) {
                if let Ok(cred) = Cred::credential_helper(config, url, username) {
                    return Ok(cred);
                }
            }
            if prompts > 0 {
                prompts -= 1;
                let user = username
                    .map(str::to_owned)
                    .or_else(|| prompt(&format!("Username for {url}"), false));
                if let Some(user) = user {
                    if let Some(password) = prompt(&format!("Password for {url}"), true) {
                        return Cred::userpass_plaintext(&user, &Zeroizing::new(password));
                    }
                }
            }
        }
        Err(Error::from_str("all authentication attempts failed"))
    }
}

// The OpenSSH v1 header starts with a magic string and a length-prefixed
// cipher name. Only inspect the header to decide whether to ask for a password.
fn encrypted_openssh_key(path: &Path) -> bool {
    let Ok(data) = std::fs::read_to_string(path).map(Zeroizing::new) else {
        return false;
    };
    let Some(body) = data
        .trim()
        .strip_prefix("-----BEGIN OPENSSH PRIVATE KEY-----")
        .and_then(|s| s.strip_suffix("-----END OPENSSH PRIVATE KEY-----"))
    else {
        return false;
    };
    let prefix: Vec<_> = body
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .take(32)
        .collect();
    let Ok(header) = STANDARD.decode(prefix) else {
        return false;
    };
    let Some(cipher) = header.strip_prefix(b"openssh-key-v1\0") else {
        return false;
    };
    cipher.len() >= 8 && !cipher.starts_with(b"\0\0\0\x04none")
}

fn prompt(config: &Config, label: &str, sensitive: bool) -> Option<String> {
    let askpass = env::var_os("GIT_ASKPASS")
        .map(PathBuf::from)
        .or_else(|| config.get_path("core.askPass").ok())
        .or_else(|| env::var_os("SSH_ASKPASS").map(PathBuf::from));
    if let Some(program) = askpass {
        let output = Command::new(program).arg(label).output().ok()?;
        if !output.status.success() {
            return None;
        }
        let answer = String::from_utf8(output.stdout).ok()?;
        return Some(answer.trim_end_matches(['\r', '\n']).to_owned());
    }
    let mut terminal = terminal_prompt::Terminal::open().ok()?;
    let message = format!("{label}: ");
    if sensitive {
        terminal.prompt_sensitive(&message).ok()
    } else {
        terminal.prompt(&message).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_password_only_three_times_and_keeps_url_username() -> anyhow::Result<()> {
        let config = Config::new()?;
        let mut get = credentials(&config, std::iter::empty(), |_, sensitive| {
            assert!(sensitive);
            Some("test password".into())
        });
        let mut attempt = || {
            get(
                "https://example.invalid",
                Some("test"),
                CredentialType::USER_PASS_PLAINTEXT,
            )
        };
        for _ in 0..3 {
            let cred = attempt()?;
            assert_eq!(cred.userpass(), Some((&b"test"[..], &b"test password"[..])));
        }
        assert!(attempt().is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn helper_precedes_prompts_and_is_not_reused_after_rejection() -> anyhow::Result<()> {
        let config = Config::create_from_str(
            "[credential]\nhelper = \"!f() { echo username=helper; echo password=test; }; f\"\n",
        )?;
        let mut get = credentials(&config, std::iter::empty(), |_, sensitive| {
            Some(if sensitive { "test" } else { "prompt" }.into())
        });
        for user in ["helper", "prompt"] {
            let cred = get(
                "https://example.invalid",
                None,
                CredentialType::USER_PASS_PLAINTEXT,
            )?;
            assert_eq!(cred.userpass().unwrap().0, user.as_bytes());
        }
        Ok(())
    }

    #[test]
    fn ssh_agent_precedes_key_and_passphrase_is_only_requested_once() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("fixture");
        // Synthetic format headers only. No real key or SSH connection.
        for (cipher, encrypted) in [("none", false), ("aes256-ctr", true)] {
            let mut data = b"openssh-key-v1\0".to_vec();
            data.extend((cipher.len() as u32).to_be_bytes());
            data.extend(cipher.as_bytes());
            std::fs::write(
                &path,
                format!(
                    "-----BEGIN OPENSSH PRIVATE KEY-----\n{}\n-----END OPENSSH PRIVATE KEY-----\n",
                    STANDARD.encode(data)
                ),
            )?;
            assert_eq!(encrypted_openssh_key(&path), encrypted);
        }
        let prompts = std::cell::Cell::new(0);
        let config = Config::new()?;
        let mut get = credentials(&config, std::iter::once(path), |_, sensitive| {
            assert!(sensitive);
            prompts.set(prompts.get() + 1);
            Some("test".into())
        });
        let mut attempt = || {
            get(
                "git@example.invalid:repo",
                Some("git"),
                CredentialType::SSH_KEY,
            )
        };
        attempt()?;
        assert_eq!(prompts.get(), 0);
        attempt()?;
        assert_eq!(prompts.get(), 1);
        assert!(attempt().is_err());
        Ok(())
    }
}
