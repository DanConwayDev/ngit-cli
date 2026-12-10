// Copyright (c) 2022-2023 Yuki Kishimoto
// Copyright (c) 2023-2025 Rust Nostr Developers
// Distributed under the MIT software license

//! Nostr Connect client

mod retry;
mod subscription;
use std::{collections::HashMap, fmt, future::Future, pin::Pin, sync::Arc, time::Duration};

use async_utility::time;
use futures::stream::BoxStream;
use nostr::{
    nips::{
        nip04::AsyncNip04,
        nip44::{self, AsyncNip44},
        nip46::{
            NostrConnectEventBuilder, NostrConnectMessage, NostrConnectMethod, NostrConnectRequest,
            NostrConnectResponse, NostrConnectUri, ResponseResult,
        },
    },
    types::Url,
};
use nostr_connect::error::{Error, ErrorKind};
use nostr_sdk::prelude::*;
use retry::RETRY_INTERVAL;
pub use retry::RetryStatus;
use tokio::sync::{Mutex, MutexGuard, OnceCell, broadcast};

use crate::relay_auth::DemandAuthTransport;

/// Progress without sensitive message contents.
#[derive(Debug, Clone)]
pub enum ConnectProgress {
    /// Results of dispatching the response subscription to the relays.
    Listening {
        output: nostr_sdk::client::Output<SubscriptionId>,
    },
    /// A relay processed the response subscription (matching EOSE).
    Ready { relay_url: RelayUrl },
    /// The response subscription is no longer confirmed on this relay.
    SubscriptionUnavailable {
        relay_url: RelayUrl,
        reason: Option<String>,
    },
    /// The connection handshake succeeded.
    Paired,
    /// A request is about to be sent to the signer relays.
    Request {
        event_id: EventId,
        method: NostrConnectMethod,
        /// Whether this request can be resent without reusing a pairing secret.
        can_resend: bool,
        /// Schedule for automatic deliveries of this same logical request.
        retry: Option<RetryStatus>,
    },
    /// The SDK finished sending the request, including each relay's outcome.
    Sent {
        event_id: EventId,
        output: nostr_sdk::client::SendEventOutput,
    },
    /// A matching final response was received.
    Response { event_id: EventId },
}

/// Nostr Connect Client
///
/// <https://github.com/nostr-protocol/nips/blob/master/46.md>
#[derive(Debug, Clone)]
pub struct NostrConnect {
    monitor: Arc<Mutex<()>>,
    subscription: Arc<Mutex<subscription::SubscriptionProgress>>,
    subscription_id: SubscriptionId,
    progress: broadcast::Sender<ConnectProgress>,
    resend: broadcast::Sender<EventId>,
    uri: NostrConnectUri,
    client_keys: Keys,
    remote_signer_public_key: OnceCell<PublicKey>,
    user_public_key: OnceCell<PublicKey>,
    client: Client,
    timeout: Duration,
    opts: RelayOptions,
    auth_url_handler: Option<Arc<dyn AuthUrlHandler>>,
}

impl NostrConnect {
    /// Construct Nostr Connect client
    pub fn new(
        uri: NostrConnectUri,
        client_keys: Keys,
        timeout: Duration,
        opts: Option<RelayOptions>,
    ) -> Result<Self, Error> {
        // Check app keys
        if let NostrConnectUri::Client { public_key, .. } = &uri {
            if public_key != &client_keys.public_key() {
                return Err(Error::with_static_message(
                    ErrorKind::Invalid,
                    "public key not match app keys",
                ));
            }
        }

        crate::tls::install_default_crypto_provider();
        // Signer relays may require NIP-42 before carrying kind-24133 traffic.
        // Replies are addressed to the client key, so that is the identity the
        // relay must see; the user's key cannot be used because signing its
        // AUTH event would need a reply over this same connection. As on other
        // relays, challenges are answered only after an auth-required
        // rejection.
        let client = ClientBuilder::default()
            .websocket_transport(DemandAuthTransport::new(false))
            .authenticator(SignerAuthenticator::new(client_keys.clone()))
            .build();
        let subscription = subscription::SubscriptionProgress::new(client.notifications());
        Ok(Self {
            subscription: Arc::new(Mutex::new(subscription)),
            subscription_id: SubscriptionId::generate(),
            monitor: Arc::new(Mutex::new(())),
            progress: broadcast::channel(64).0,
            resend: broadcast::channel(8).0,
            uri,
            client_keys,
            // NOT set the remote_signer_public_key, also if bunker URI!
            // If you already set remote_signer_public_key, you'll need another field to know if
            // boostrap was already done. If the URI is bunker, the
            // remote_signer_public_key is set in the bootstrap method.
            remote_signer_public_key: OnceCell::new(),
            user_public_key: OnceCell::new(),
            client,
            timeout,
            opts: opts.unwrap_or_default(),
            auth_url_handler: None,
        })
    }

    /// Set an `auth_url` handler
    ///
    /// ```ignore
    /// use std::future::Future;
    /// use std::pin::Pin;
    /// use std::time::Duration;
    ///
    /// use nostr_connect::prelude::*;
    ///
    /// #[derive(Debug, Clone)]
    /// struct MyAuthUrlHandler;
    ///
    /// impl AuthUrlHandler for MyAuthUrlHandler {
    ///     fn on_auth_url(&self, auth_url: Url) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + '_>> {
    ///         Box::pin(async move {
    ///             webbrowser::open(auth_url.as_str()).map_err(Error::other)?;
    ///             Ok(())
    ///         })
    ///     }
    /// }
    ///
    /// #[tokio::main]
    /// async fn main() -> Result<(), Box<dyn std::error::Error>> {
    ///     let uri = NostrConnectUri::parse("bunker://79dff8f82963424e0bb02708a22e44b4980893e3a4be0fa3cb60a43b946764e3?relay=wss://relay.nsec.app")?;
    ///     let client_keys = Keys::generate();
    ///     let timeout = Duration::from_secs(60);
    ///
    ///     let mut connect = NostrConnect::new(uri, client_keys, timeout, None)?;
    ///
    ///     // Set auth_url handler
    ///     connect.auth_url_handler(MyAuthUrlHandler);
    ///
    ///     // ...
    ///
    ///     Ok(())
    /// }
    /// ```
    #[inline]
    pub fn auth_url_handler<T>(&mut self, handler: T)
    where
        T: IntoAuthUrlHandler,
    {
        self.auth_url_handler = Some(handler.into_auth_url_handler());
    }

    /// Keep each operation's progress stream associated with its own caller.
    pub(crate) async fn lock_operation(&self) -> MutexGuard<'_, ()> {
        self.monitor.lock().await
    }

    /// Subscribe before starting an operation to observe its progress.
    pub fn progress(&self) -> broadcast::Receiver<ConnectProgress> {
        self.progress.subscribe()
    }

    /// Resend the pending request identified by its latest transport event.
    /// Stale requests and one-time pairing handshakes are ignored.
    pub fn resend_request(&self, event_id: EventId) {
        let _ = self.resend.send(event_id);
    }

    /// Get relays status
    pub async fn status(&self) -> HashMap<RelayUrl, RelayStatus> {
        let relays = self.client.relays().await;
        relays.into_iter().map(|(u, r)| (u, r.status())).collect()
    }

    async fn bootstrap(&self) -> Result<PublicKey, Error> {
        // Add relays
        for url in self.uri.relays().iter() {
            self.client.add_relay(url).opts(self.opts.clone()).await?;
        }

        // Connect to relays
        self.client.connect().await;

        // Subscribe
        let (notifications, subscription_id) = self.subscribe().await?;

        // Get remote signer public key
        let remote_signer_public_key: PublicKey = match &self.uri {
            NostrConnectUri::Bunker {
                remote_signer_public_key,
                ..
            } => *remote_signer_public_key,
            NostrConnectUri::Client { secret, .. } => {
                // For nostrconnect:// (client-initiated), the secret is required by NIP-46.
                get_remote_signer_public_key(
                    &self.client_keys,
                    secret,
                    notifications,
                    self.timeout,
                    &subscription_id,
                    &self.progress,
                )
                .await?
            }
        };

        // Send `connect` command if bunker URI
        if let NostrConnectUri::Bunker { secret, .. } = &self.uri {
            self.connect_bunker(remote_signer_public_key, secret)
                .await?;
        }

        let _ = self.progress.send(ConnectProgress::Paired);
        Ok(remote_signer_public_key)
    }

    async fn subscribe(
        &self,
    ) -> Result<(BoxStream<'_, ClientNotification>, SubscriptionId), Error> {
        let public_key: PublicKey = self.client_keys.public_key();

        let filter = Filter::new()
            .pubkey(public_key)
            .kind(Kind::NostrConnect)
            .limit(0);

        let notifications = self.client.notifications();

        // Subscribe
        let output = self
            .client
            .subscribe(filter)
            .with_id(self.subscription_id.clone())
            .await?;
        let subscription_id = output.value.clone();
        let _ = self.progress.send(ConnectProgress::Listening { output });

        Ok((notifications, subscription_id))
    }

    /// Get client keys, used for communicating with the remote signer
    #[inline]
    pub fn local_keys(&self) -> &Keys {
        &self.client_keys
    }

    /// Get signer relays
    #[inline]
    pub fn relays(&self) -> &[RelayUrl] {
        self.uri.relays()
    }

    /// Get `bunker` URI
    pub async fn bunker_uri(&self) -> Result<NostrConnectUri, Error> {
        Ok(NostrConnectUri::Bunker {
            remote_signer_public_key: *self.remote_signer_public_key().await?,
            relays: self.relays().to_vec(),
            // Not use the secret. The secret is used only for the first connection.
            secret: None,
        })
    }

    /// Manually set the user public key
    ///
    /// Be cautious when using this method, as providing an incorrect
    /// [`PublicKey`] can lead to potential issues.
    ///
    /// According to [`NIP46`](https://github.com/nostr-protocol/nips/blob/926a51e72206dfa71b9950a0ce58b54a7422aad2/46.md) the user public key must be requested from the signer.
    /// Once you set the user public key with this method, it can't be longer
    /// changed ans you'll have to create a new client. This method is
    /// intended to be used only if you are certain that public key stored by
    /// the signer match your (stored) one.
    #[inline]
    pub fn non_secure_set_user_public_key(&self, user_public_key: PublicKey) -> Result<(), Error> {
        Ok(self.user_public_key.set(user_public_key)?)
    }

    #[inline]
    async fn remote_signer_public_key(&self) -> Result<&PublicKey, Error> {
        self.remote_signer_public_key
            .get_or_try_init(|| async { self.bootstrap().await })
            .await
    }

    #[inline]
    async fn send_request(&self, req: NostrConnectRequest) -> Result<ResponseResult, Error> {
        // Get remote signer public key
        let remote_signer_public_key: PublicKey = *self.remote_signer_public_key().await?;

        // Send request
        self.send_request_with_pk(req, remote_signer_public_key)
            .await
    }

    async fn send_request_with_pk(
        &self,
        req: NostrConnectRequest,
        remote_signer_public_key: PublicKey,
    ) -> Result<ResponseResult, Error> {
        let secret_key: &SecretKey = self.client_keys.secret_key();

        // Preserve the logical request ID and parameters across explicit resends.
        // Re-encryption gives each delivery a fresh nonce and transport event ID.
        let msg = NostrConnectMessage::request(&req);
        let req_id = msg.id().to_string();
        let can_resend = !matches!(
            &req,
            NostrConnectRequest::Connect {
                secret: Some(_),
                ..
            }
        );
        let mut notifications = self.client.notifications();
        let mut resend = self.resend.subscribe();
        let mut retry = can_resend.then(|| RetryStatus::fresh(tokio::time::Instant::now()));
        let mut request_event_id = self
            .publish_request(&msg, remote_signer_public_key, req.method(), retry)
            .await?;
        let next_action = retry.map_or_else(
            || tokio::time::Instant::now() + self.timeout.min(RETRY_INTERVAL),
            |retry| retry.next_action_at,
        );
        let timer = tokio::time::sleep_until(next_action);
        tokio::pin!(timer);

        loop {
            let notification = tokio::select! {
                // A final response wins over a button press already in the queue.
                biased;
                notification = notifications.next() => match notification {
                    Some(notification) => notification,
                    None => break,
                },
                attempt = resend.recv() => {
                    if can_resend && attempt.is_ok_and(|id| id == request_event_id) {
                        retry = Some(RetryStatus::fresh(tokio::time::Instant::now()));
                        request_event_id = self.publish_request(
                            &msg, remote_signer_public_key, req.method(), retry,
                        ).await?;
                        timer.as_mut().reset(retry.expect("manual resend has a budget").next_action_at);
                    }
                    continue;
                }
                _ = &mut timer => {
                    let Some(budget) = retry.as_mut().filter(|budget| budget.sends_remaining > 0) else {
                        return Err(Error::simple(ErrorKind::Timeout));
                    };
                    budget.automatic(tokio::time::Instant::now());
                    request_event_id = self.publish_request(
                        &msg, remote_signer_public_key, req.method(), retry,
                    ).await?;
                    timer.as_mut().reset(retry.expect("automatic resend has a budget").next_action_at);
                    continue;
                }
            };
            if let ClientNotification::Event { event, .. } = notification {
                if event.kind == Kind::NostrConnect && event.pubkey == remote_signer_public_key {
                    // The subscription can carry traffic for other operations. Only a
                    // decoded response with our request ID can finish this request.
                    let Ok(plaintext) =
                        nip44::decrypt(secret_key, &event.pubkey, event.content.as_str())
                    else {
                        continue;
                    };
                    if let Some(response) = decode_response(&plaintext, &req_id, &req)? {
                        if response.is_auth_url() {
                            if let (Some(auth_url), Some(handler)) =
                                (response.error, &self.auth_url_handler)
                            {
                                match Url::parse(&auth_url) {
                                    Ok(url) => {
                                        if let Err(e) = handler.on_auth_url(url).await {
                                            tracing::error!("Impossible to handle `auth_url`: {e}");
                                        }
                                    }
                                    Err(e) => {
                                        tracing::error!("Can't parse `auth_url`: {e}")
                                    }
                                }
                            }
                        } else {
                            let _ = self.progress.send(ConnectProgress::Response {
                                event_id: request_event_id,
                            });
                            if let Some(error) = response.error {
                                return Err(Error::new(ErrorKind::Rejected, error));
                            }

                            if let Some(result) = response.result {
                                return Ok(result);
                            }

                            break;
                        }
                    }
                }
            }
        }
        Err(Error::simple(ErrorKind::Timeout))
    }

    async fn publish_request(
        &self,
        message: &NostrConnectMessage,
        remote_signer_public_key: PublicKey,
        method: NostrConnectMethod,
        retry: Option<RetryStatus>,
    ) -> Result<EventId, Error> {
        let event = NostrConnectEventBuilder::new(remote_signer_public_key, message.clone())
            .finalize(&self.client_keys)?;
        let _ = self.progress.send(ConnectProgress::Request {
            event_id: event.id,
            method,
            can_resend: retry.is_some(),
            retry,
        });
        let output = self.client.send_event(&event).await?;
        let _ = self.progress.send(ConnectProgress::Sent {
            event_id: event.id,
            output,
        });
        Ok(event.id)
    }

    /// Connect bunker
    async fn connect_bunker(
        &self,
        remote_signer_public_key: PublicKey,
        secret: &Option<String>,
    ) -> Result<(), Error> {
        let req = NostrConnectRequest::Connect {
            remote_signer_public_key,
            secret: secret.clone(),
        };
        let res: ResponseResult = self
            .send_request_with_pk(req, remote_signer_public_key)
            .await?;

        if is_valid_bunker_response(&res, secret.as_deref()) {
            return Ok(());
        }

        Err(Error::new(ErrorKind::Invalid, res.to_string()))
    }

    async fn _get_public_key(&self) -> Result<&PublicKey, Error> {
        self.user_public_key
            .get_or_try_init(|| async {
                let res = self.send_request(NostrConnectRequest::GetPublicKey).await?;
                Ok(res.to_get_public_key()?)
            })
            .await
    }

    /// Sign an [UnsignedEvent]
    async fn _sign_event(&self, unsigned: UnsignedEvent) -> Result<Event, Error> {
        let req = NostrConnectRequest::SignEvent(unsigned);
        let res = self.send_request(req).await?;
        Ok(res.to_sign_event()?)
    }

    async fn _nip04_encrypt(
        &self,
        public_key: PublicKey,
        content: String,
    ) -> Result<String, Error> {
        let req = NostrConnectRequest::Nip04Encrypt {
            public_key,
            text: content,
        };
        let res = self.send_request(req).await?;
        Ok(res.to_nip04_encrypt()?)
    }

    async fn _nip04_decrypt(
        &self,
        public_key: PublicKey,
        ciphertext: String,
    ) -> Result<String, Error> {
        let req = NostrConnectRequest::Nip04Decrypt {
            public_key,
            ciphertext,
        };
        let res = self.send_request(req).await?;
        Ok(res.to_nip04_decrypt()?)
    }

    async fn _nip44_encrypt(
        &self,
        public_key: PublicKey,
        content: String,
    ) -> Result<String, Error> {
        let req = NostrConnectRequest::Nip44Encrypt {
            public_key,
            text: content,
        };
        let res = self.send_request(req).await?;
        Ok(res.to_nip44_encrypt()?)
    }

    async fn _nip44_decrypt(
        &self,
        public_key: PublicKey,
        payload: String,
    ) -> Result<String, Error> {
        let req = NostrConnectRequest::Nip44Decrypt {
            public_key,
            ciphertext: payload,
        };
        let res = self.send_request(req).await?;
        Ok(res.to_nip44_decrypt()?)
    }

    /// Completely shutdown
    pub async fn shutdown(self) {
        self.client.shutdown().await
    }
}

/// Ignore unrelated traffic, but a malformed reply with our ID is terminal.
fn decode_response(
    plaintext: &str,
    request_id: &str,
    request: &NostrConnectRequest,
) -> Result<Option<NostrConnectResponse>, Error> {
    match NostrConnectMessage::from_json(plaintext) {
        Ok(msg) if msg.id() == request_id && msg.is_response() => {
            parse_response(msg, request).map(Some)
        }
        Ok(_) => Ok(None),
        Err(_) => {
            #[derive(serde::Deserialize)]
            struct MessageId {
                id: String,
            }

            if serde_json::from_str::<MessageId>(plaintext).is_ok_and(|msg| msg.id == request_id) {
                return Err(Error::new(
                    ErrorKind::Invalid,
                    format!(
                        "the remote signer returned a malformed {} response. Check the signer logs.",
                        request.method()
                    ),
                ));
            }
            Ok(None)
        }
    }
}

/// Classify a matched signing reply before decoding the result as event JSON.
fn parse_response(
    msg: NostrConnectMessage,
    request: &NostrConnectRequest,
) -> Result<NostrConnectResponse, Error> {
    if let (
        NostrConnectRequest::SignEvent(unsigned),
        NostrConnectMessage::Response { result, error, .. },
    ) = (request, &msg)
    {
        if result.as_deref() == Some("") || (result.is_none() && error.is_none()) {
            let kind = unsigned.kind.as_u16();
            let tags = unsigned.tags.len();
            // Only report information from the local draft. A remote error may
            // quote the signed payload or include private signer details.
            return if error.is_some() {
                Ok(NostrConnectResponse::with_error(format!(
                    "the remote signer rejected sign_event for kind {kind} ({tags} tags) with an empty result. Check the signer logs for the reason."
                )))
            } else {
                Err(Error::new(
                    ErrorKind::Invalid,
                    format!(
                        "the remote signer returned no signed event or error for kind {kind} ({tags} tags). Check the signer's sign_event response."
                    ),
                ))
            };
        }
    }
    Ok(msg.to_response(request.method())?)
}

async fn get_remote_signer_public_key(
    client_keys: &Keys,
    expected_secret: &str,
    mut notifications: BoxStream<'_, ClientNotification>,
    timeout: Duration,
    subscription_id: &SubscriptionId,
    progress: &broadcast::Sender<ConnectProgress>,
) -> Result<PublicKey, Error> {
    time::timeout(Some(timeout), async {
        while let Some(notification) = notifications.next().await {
            if let ClientNotification::Message { relay_url, message } = &notification {
                if matches!(message.as_ref(), RelayMessage::EndOfStoredEvents(id) if id.as_ref() == subscription_id) {
                    let _ = progress.send(ConnectProgress::Ready { relay_url: relay_url.clone() });
                }
            }
            if let ClientNotification::Event { event, .. } = notification {
                if event.kind == Kind::NostrConnect {
                    // Decrypt content
                    let msg: String = match nip44::decrypt(
                        client_keys.secret_key(),
                        &event.pubkey,
                        event.content.as_str(),
                    ) {
                        Ok(m) => m,
                        Err(_) => continue,
                    };

                    // Parse message
                    let msg: NostrConnectMessage = match NostrConnectMessage::from_json(msg) {
                        Ok(m) => m,
                        Err(_) => continue,
                    };

                    // The Debug and Display implementations of NostrConnectMessage redact the sensitive data.
                    tracing::debug!("Received Nostr Connect message: '{msg}'");

                    // Check if it's a `connect` response.
                    //
                    // Per NIP-46, for nostrconnect:// (client-initiated) connections the signer
                    // sends a `connect` response whose `result` is the secret value from the URI
                    // (not "ack"). The client MUST validate the returned secret to prevent
                    // connection spoofing.
                    if let Ok(NostrConnectResponse {
                        result: Some(result),
                        error: None,
                    }) = msg.to_response(NostrConnectMethod::Connect)
                    {
                        if is_valid_nostrconnect_response(&result, expected_secret) {
                            return Ok(event.pubkey);
                        } else {
                            tracing::warn!(
                                "Received connect response with unexpected result; ignoring"
                            );
                        }
                    }
                }
            }
        }

        Err(Error::with_static_message(ErrorKind::NotFound, "signer public key not found"))
    })
    .await
    .ok_or_else(|| Error::simple(ErrorKind::Timeout))?
}

// The signer identity is discovered from this reply, so require proof of the
// URI secret.
fn is_valid_nostrconnect_response(response: &ResponseResult, expected_secret: &str) -> bool {
    matches!(response, ResponseResult::ConnectSecret(secret) if secret == expected_secret)
}

fn is_valid_bunker_response(response: &ResponseResult, expected_secret: Option<&str>) -> bool {
    match &response {
        // Some signers (e.g. those following older interpretations) return "ack"
        ResponseResult::Ack => true,
        // Per current NIP-46 spec the signer returns the secret value
        ResponseResult::ConnectSecret(s) => match expected_secret {
            Some(expected_secret) => s == expected_secret,
            None => false,
        },
        _ => false,
    }
}

/// Nostr Connect auth_url handler
pub trait AuthUrlHandler: fmt::Debug + Send + Sync {
    /// Handle `auth_url` message
    fn on_auth_url(
        &self,
        auth_url: Url,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + '_>>;
}

#[doc(hidden)]
pub trait IntoAuthUrlHandler {
    fn into_auth_url_handler(self) -> Arc<dyn AuthUrlHandler>;
}

impl<T> IntoAuthUrlHandler for T
where
    T: AuthUrlHandler + 'static,
{
    fn into_auth_url_handler(self) -> Arc<dyn AuthUrlHandler> {
        Arc::new(self)
    }
}

impl AsyncGetPublicKey for NostrConnect {
    type Error = Error;

    #[inline]
    fn get_public_key_async(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<PublicKey, Self::Error>> + Send + '_>> {
        Box::pin(async move { self._get_public_key().await.copied() })
    }
}

impl AsyncSignEvent for NostrConnect {
    type Error = Error;

    #[inline]
    fn sign_event_async(
        &self,
        unsigned: UnsignedEvent,
    ) -> Pin<Box<dyn Future<Output = Result<Event, Self::Error>> + Send + '_>> {
        Box::pin(async move { self._sign_event(unsigned).await })
    }
}

impl AsyncNip04 for NostrConnect {
    type Error = Error;

    fn nip04_encrypt_async<'a>(
        &'a self,
        public_key: &'a PublicKey,
        content: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, Self::Error>> + Send + 'a>> {
        Box::pin(async move { self._nip04_encrypt(*public_key, content.to_string()).await })
    }

    fn nip04_decrypt_async<'a>(
        &'a self,
        public_key: &'a PublicKey,
        encrypted_content: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, Self::Error>> + Send + 'a>> {
        Box::pin(async move {
            self._nip04_decrypt(*public_key, encrypted_content.to_string())
                .await
        })
    }
}

impl AsyncNip44 for NostrConnect {
    type Error = Error;

    fn nip44_encrypt_async<'a>(
        &'a self,
        public_key: &'a PublicKey,
        content: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, Self::Error>> + Send + 'a>> {
        Box::pin(async move { self._nip44_encrypt(*public_key, content.to_string()).await })
    }

    fn nip44_decrypt_async<'a>(
        &'a self,
        public_key: &'a PublicKey,
        payload: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String, Self::Error>> + Send + 'a>> {
        Box::pin(async move { self._nip44_decrypt(*public_key, payload.to_string()).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AuthRelayLog {
        auth_pubkeys: Vec<PublicKey>,
        rejected_before_auth: bool,
    }

    /// A signer relay that rejects every read and write until NIP-42 succeeds,
    /// and which answers NIP-46 requests as the remote signer itself.
    async fn auth_required_signer_relay(
        listener: tokio::net::TcpListener,
        relay_url: RelayUrl,
        signer_keys: Keys,
        user_public_key: PublicKey,
    ) -> AuthRelayLog {
        use futures::SinkExt;
        use serde_json::{Value, json};
        use tokio_tungstenite::{accept_async, tungstenite::Message};

        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(socket).await.unwrap();
        // Challenge on connect, as `nak serve --auth --eager-auth` does.
        socket
            .send(Message::Text(
                json!(["AUTH", "challenge"]).to_string().into(),
            ))
            .await
            .unwrap();
        let mut log = AuthRelayLog {
            auth_pubkeys: Vec::new(),
            rejected_before_auth: false,
        };
        let mut subscription: Option<String> = None;
        let mut undelivered: Vec<Event> = Vec::new();
        while let Some(Ok(message)) = socket.next().await {
            if message.is_close() {
                break;
            }
            let Ok(raw) = message.to_text() else { continue };
            let Ok(message) = serde_json::from_str::<Value>(raw) else {
                continue;
            };
            let authenticated = !log.auth_pubkeys.is_empty();
            let mut replies = Vec::new();
            match message[0].as_str() {
                Some("AUTH") => {
                    let event: Event = serde_json::from_value(message[1].clone()).unwrap();
                    assert!(event.verify().is_ok());
                    assert!(nostr::nips::nip42::is_valid_auth_event(
                        &event,
                        &relay_url,
                        "challenge"
                    ));
                    log.auth_pubkeys.push(event.pubkey);
                    replies.push(json!(["OK", event.id, true, ""]));
                }
                Some("REQ") => {
                    let id = message[1].as_str().unwrap().to_owned();
                    if authenticated {
                        replies.push(json!(["EOSE", id]));
                        for event in undelivered.drain(..) {
                            replies.push(json!(["EVENT", id, event]));
                        }
                        subscription = Some(id);
                    } else {
                        log.rejected_before_auth = true;
                        replies.push(json!(["CLOSED", id, "auth-required: signer relay"]));
                    }
                }
                Some("EVENT") => {
                    let event: Event = serde_json::from_value(message[1].clone()).unwrap();
                    if !authenticated {
                        log.rejected_before_auth = true;
                        replies.push(json!([
                            "OK",
                            event.id,
                            false,
                            "auth-required: signer relay"
                        ]));
                    } else {
                        replies.push(json!(["OK", event.id, true, ""]));
                        let plaintext =
                            nip44::decrypt(signer_keys.secret_key(), &event.pubkey, &event.content)
                                .unwrap();
                        let request = NostrConnectMessage::from_json(plaintext).unwrap();
                        let id = request.id().to_string();
                        let result = match request.to_request().unwrap() {
                            NostrConnectRequest::Connect { .. } => ResponseResult::Ack,
                            NostrConnectRequest::GetPublicKey => {
                                ResponseResult::GetPublicKey(user_public_key)
                            }
                            other => panic!("unexpected request {:?}", other.method()),
                        };
                        let response = NostrConnectEventBuilder::new(
                            event.pubkey,
                            NostrConnectMessage::response(
                                id,
                                NostrConnectResponse::with_result(result),
                            ),
                        )
                        .finalize(&signer_keys)
                        .unwrap();
                        match &subscription {
                            Some(id) => replies.push(json!(["EVENT", id, response])),
                            None => undelivered.push(response),
                        }
                    }
                }
                _ => {}
            }
            for reply in replies {
                socket
                    .send(Message::Text(reply.to_string().into()))
                    .await
                    .unwrap();
            }
        }
        log
    }

    #[tokio::test]
    async fn signer_relay_requiring_auth_is_authenticated_with_client_key_on_demand() {
        crate::tls::install_default_crypto_provider();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_url =
            RelayUrl::parse(&format!("ws://{}", listener.local_addr().unwrap())).unwrap();
        let signer_keys = Keys::generate();
        let user_public_key = Keys::generate().public_key();
        let client_keys = Keys::generate();
        let relay = tokio::spawn(auth_required_signer_relay(
            listener,
            relay_url.clone(),
            signer_keys.clone(),
            user_public_key,
        ));
        let connect = NostrConnect::new(
            NostrConnectUri::Bunker {
                remote_signer_public_key: signer_keys.public_key(),
                relays: vec![relay_url],
                secret: None,
            },
            client_keys.clone(),
            Duration::from_secs(10),
            None,
        )
        .unwrap();

        let public_key =
            tokio::time::timeout(Duration::from_secs(10), connect.get_public_key_async())
                .await
                .expect("signer reply over the auth-required relay")
                .unwrap();
        assert_eq!(public_key, user_public_key);

        connect.client.disconnect().await;
        let log = tokio::time::timeout(Duration::from_secs(10), relay)
            .await
            .expect("relay connection closes")
            .unwrap();
        assert!(
            log.rejected_before_auth,
            "the eager challenge must wait for an auth-required rejection"
        );
        assert!(!log.auth_pubkeys.is_empty());
        assert!(
            log.auth_pubkeys
                .iter()
                .all(|public_key| *public_key == client_keys.public_key()),
            "the signer relay must only see the client key"
        );
    }

    #[test]
    fn malformed_replies_only_fail_the_request_they_identify() {
        let req = NostrConnectRequest::Ping;
        let malformed = r#"{"id":"current","result":false,"error":"sensitive reason"}"#;
        let error = decode_response(malformed, "current", &req).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Invalid);
        assert!(!error.to_string().contains("sensitive reason"));
        assert!(decode_response(malformed, "other", &req).unwrap().is_none());
        assert!(decode_response("{", "current", &req).unwrap().is_none());
    }

    #[test]
    fn sign_event_distinguishes_empty_results_rejections_and_auth_challenges() {
        let reply = |result: Option<&str>, error: Option<&str>| NostrConnectMessage::Response {
            id: "request".into(),
            result: result.map(str::to_owned),
            error: error.map(str::to_owned),
        };
        let keys = Keys::generate();
        let draft = EventBuilder::new(crate::nsite::NSITE_ROOT_KIND, "")
            .finalize_unsigned(keys.public_key());
        let request = NostrConnectRequest::SignEvent(draft);
        for result in [None, Some("")] {
            let error = parse_response(reply(result, None), &request).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Invalid);
            assert!(error.to_string().contains("kind 15128"));
        }
        let rejected =
            parse_response(reply(Some(""), Some("sensitive signer details")), &request).unwrap();
        assert!(rejected.result.is_none());
        let error = rejected.error.unwrap();
        assert!(error.contains("rejected sign_event"));
        assert!(!error.contains("sensitive signer details"));
        let ordinary = parse_response(reply(None, Some("signing denied")), &request).unwrap();
        assert_eq!(ordinary.error.as_deref(), Some("signing denied"));
        let challenge = parse_response(
            reply(Some("auth_url"), Some("https://example.com/auth")),
            &request,
        )
        .unwrap();
        assert!(challenge.is_auth_url());
        assert!(parse_response(reply(Some("{"), None), &request).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn monitor_preserves_the_full_automatic_delivery_window() {
        assert_monitored_retry_window(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn monitor_extends_only_when_a_manual_send_reports_a_fresh_window() {
        assert_monitored_retry_window(true).await;
    }

    async fn assert_monitored_retry_window(manual: bool) {
        let keys = Keys::generate();
        let connect = NostrConnect::new(
            NostrConnectUri::client(keys.public_key(), vec![], "test"),
            keys,
            Duration::from_secs(600),
            None,
        )
        .unwrap();
        let start = tokio::time::Instant::now();
        let operation = async {
            connect
                .progress
                .send(ConnectProgress::Request {
                    event_id: EventId::from_byte_array([1; 32]),
                    method: NostrConnectMethod::SignEvent,
                    can_resend: true,
                    retry: Some(RetryStatus::fresh(start)),
                })
                .unwrap();
            if manual {
                // Passage of time is the behavior under test: a manual send
                // near the old deadline must give the signer a fresh budget.
                tokio::time::sleep(Duration::from_secs(300)).await;
                connect
                    .progress
                    .send(ConnectProgress::Request {
                        event_id: EventId::from_byte_array([2; 32]),
                        method: NostrConnectMethod::SignEvent,
                        can_resend: true,
                        retry: Some(RetryStatus::fresh(tokio::time::Instant::now())),
                    })
                    .unwrap();
            }
            std::future::pending::<anyhow::Result<()>>().await
        };
        let error =
            crate::signer_progress::run_remote_operation(&connect, "test request", operation)
                .await
                .unwrap_err();
        assert!(
            error
                .downcast_ref::<tokio::time::error::Elapsed>()
                .is_some()
        );
        assert_eq!(
            start.elapsed(),
            Duration::from_secs(if manual { 660 } else { 360 })
        );
    }

    #[test]
    fn client_pairing_requires_the_uri_secret() {
        let matching = ResponseResult::ConnectSecret("pairing-secret".into());
        assert!(is_valid_nostrconnect_response(&matching, "pairing-secret"));
        assert!(!is_valid_nostrconnect_response(&matching, "different"));
        assert!(!is_valid_nostrconnect_response(
            &ResponseResult::Ack,
            "pairing-secret"
        ));
    }

    #[test]
    fn test_is_valid_bunker_response() {
        assert!(is_valid_bunker_response(&ResponseResult::Ack, None));
        assert!(is_valid_bunker_response(
            &ResponseResult::ConnectSecret("secret".to_string()),
            Some("secret")
        ));
        assert!(!is_valid_bunker_response(
            &ResponseResult::ConnectSecret("secret".to_string()),
            Some("other_secret")
        ));
        assert!(!is_valid_bunker_response(
            &ResponseResult::ConnectSecret("secret".to_string()),
            None
        ));
    }
}
