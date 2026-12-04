//! Non-Unix platforms retain ordinary signers but cannot open socket signers.
use std::path::PathBuf;

use anyhow::{Result, bail};
use nostr::prelude::{Event, PublicKey, UnsignedEvent};

const UNSUPPORTED: &str = "local socket signing is not supported on this platform";

#[derive(Debug)]
pub enum SocketSigner {}

impl SocketSigner {
    pub async fn connect(_path: PathBuf, _account: PublicKey) -> Result<Self> {
        bail!(UNSUPPORTED)
    }

    pub async fn login(_path: PathBuf, _expected: Option<PublicKey>) -> Result<Self> {
        bail!(UNSUPPORTED)
    }

    pub fn public_key(&self) -> PublicKey {
        match *self {}
    }

    pub async fn sign_event(&self, _unsigned: UnsignedEvent) -> Result<Event> {
        match *self {}
    }

    pub async fn nip44_encrypt(&self, _public_key: &PublicKey, _content: &str) -> Result<String> {
        match *self {}
    }

    pub async fn nip44_decrypt(&self, _public_key: &PublicKey, _payload: &str) -> Result<String> {
        match *self {}
    }
}

pub async fn ping(_path: PathBuf, _account: Option<PublicKey>) -> Result<()> {
    bail!(UNSUPPORTED)
}

pub async fn disconnect(
    _path: PathBuf,
    _account: PublicKey,
) -> Result<(), super::DisconnectFailure> {
    Err(super::DisconnectFailure {
        signer: None,
        error: anyhow::anyhow!(UNSUPPORTED),
    })
}

#[cfg(test)]
mod tests {
    use nostr::prelude::Keys;

    use super::*;

    #[tokio::test]
    async fn connection_fails_without_opening_a_transport() {
        let account = Keys::generate().public_key();
        let path = PathBuf::from("unused.sock");
        for result in [
            SocketSigner::connect(path.clone(), account)
                .await
                .map(|_| ()),
            SocketSigner::login(path.clone(), None).await.map(|_| ()),
            ping(path.clone(), Some(account)).await,
            disconnect(path, account)
                .await
                .map_err(|failure| failure.error),
        ] {
            assert!(result.unwrap_err().to_string().contains("not supported"));
        }
    }
}
