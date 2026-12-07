use std::fmt;
use std::future::pending;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use russh::client::{self, AuthResult, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::ssh_key::public::KeyData;
use russh::keys::ssh_key::Algorithm;
use russh::keys::{decode_secret_key, load_secret_key, HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate};
use russh::{Channel, ChannelMsg, Disconnect, MethodKind};
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio::time::{sleep_until, timeout, Instant};

/// Gives up on a host that never answers (a dropped address, or no SSH banner)
/// instead of waiting out the OS's TCP timeout of a minute or more.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Probes a quiet connection, so a dead one (laptop sleep, Wi-Fi change, NAT
/// timeout) closes after about a minute and a half instead of hanging forever.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
const KEEPALIVE_MAX: usize = 3;
/// After the shell exits, how long its last output may still take to arrive.
const EXIT_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Auth {
    Password { password: String },
    Key { path: String, passphrase: Option<String> },
    /// Key contents (OpenSSH or PEM), for platforms where apps can't read ~/.ssh.
    KeyData { pem: String, passphrase: Option<String> },
}

#[derive(Debug, Clone, Deserialize)]
pub struct ConnectOptions {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: Auth,
    pub cols: u32,
    pub rows: u32,
    /// The server's key as trusted on an earlier visit, in OpenSSH format
    /// (`ssh-ed25519 AAAA…`). Without one, nothing is trusted: connecting
    /// stops with a [`HostKeyError`] so the user can check the key first.
    #[serde(default)]
    pub host_key: Option<String>,
}

/// Input sent from the UI to a running shell.
pub enum Input {
    Data(Vec<u8>),
    Resize { cols: u32, rows: u32 },
    Close,
}

/// The server answered with a key this device doesn't trust: a first visit,
/// or a key that changed. Connecting stopped before signing in, so no
/// password or key was offered to it.
#[derive(Debug, Clone)]
pub struct HostKeyError {
    /// The key the server presented, in OpenSSH format, to save once trusted.
    pub key: String,
    /// As `ssh-keygen -l` prints it: `SHA256:…`.
    pub fingerprint: String,
    /// Key type as `ssh-keygen -l` names it: ED25519, ECDSA, RSA.
    pub kind: String,
    /// A different key was trusted for this server before.
    pub changed: bool,
}

impl HostKeyError {
    fn new(key: &KeyData, changed: bool) -> Self {
        Self {
            key: PublicKey::from(key.clone()).to_openssh().unwrap_or_default(),
            fingerprint: key.fingerprint(HashAlg::Sha256).to_string(),
            kind: match key.algorithm() {
                Algorithm::Ed25519 => "ED25519".into(),
                Algorithm::Ecdsa { .. } => "ECDSA".into(),
                Algorithm::Rsa { .. } => "RSA".into(),
                Algorithm::Dsa => "DSA".into(),
                Algorithm::SkEd25519 => "ED25519-SK".into(),
                Algorithm::SkEcdsaSha2NistP256 => "ECDSA-SK".into(),
                other => other.as_str().to_owned(),
            },
            changed,
        }
    }
}

impl fmt::Display for HostKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.changed {
            write!(f, "the server's host key changed ({} {})", self.kind, self.fingerprint)
        } else {
            write!(f, "the server's host key isn't trusted yet ({} {})", self.kind, self.fingerprint)
        }
    }
}

impl std::error::Error for HostKeyError {}

struct Client {
    /// The only key accepted; none on a first visit.
    trusted: Option<KeyData>,
    /// The key the server presented, for the error when it isn't trusted.
    presented: Arc<Mutex<Option<KeyData>>>,
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        // A host certificate is pinned by the key inside it, as a plain key would be.
        let key = match key {
            PublicKeyOrCertificate::PublicKey { key, .. } => key.key_data().clone(),
            PublicKeyOrCertificate::Certificate(cert) => cert.public_key().clone(),
        };
        let ok = self.trusted.as_ref() == Some(&key);
        *self.presented.lock().unwrap() = Some(key);
        Ok(ok)
    }
}

fn config() -> client::Config {
    client::Config {
        // Interactive typing: send each keystroke at once rather than letting
        // Nagle's algorithm hold it back waiting for the previous ACK.
        nodelay: true,
        keepalive_interval: Some(KEEPALIVE_INTERVAL),
        keepalive_max: KEEPALIVE_MAX,
        ..Default::default()
    }
}

/// A live interactive shell. Dropping it closes the session.
pub struct Session {
    input: mpsc::UnboundedSender<Input>,
}

impl Session {
    /// Connects, opens a PTY shell and sends every chunk of output to
    /// `output`, which closes when the shell ends. While `output` is full,
    /// reading from the server waits, so a flood of output slows the server
    /// down instead of piling up in memory.
    pub async fn connect(opts: ConnectOptions, output: mpsc::Sender<Vec<u8>>) -> Result<Self> {
        // Read the key before dialing: a bad path or a missing passphrase is
        // reported at once, without waiting on the network.
        let key = match &opts.auth {
            Auth::Password { .. } => None,
            Auth::Key { path, passphrase } => Some(load_secret_key(path, passphrase.as_deref())),
            Auth::KeyData { pem, passphrase } => Some(decode_secret_key(pem, passphrase.as_deref())),
        }
        .transpose()
        .context("could not load private key")?;

        // A saved key that no longer parses trusts nothing, like a changed one.
        let saved = opts
            .host_key
            .as_deref()
            .map(|k| PublicKey::from_openssh(k).ok().map(|k| k.key_data().clone()));
        let trusted = saved.clone().flatten();
        let presented = Arc::new(Mutex::new(None));
        let client = Client { trusted: trusted.clone(), presented: presented.clone() };
        let mut handle: Handle<Client> =
            match timeout(CONNECT_TIMEOUT, client::connect(Arc::new(config()), (opts.host.as_str(), opts.port), client))
                .await
            {
                Err(_) => bail!("connection timed out"),
                Ok(Ok(handle)) => handle,
                Ok(Err(e)) => {
                    let presented = presented.lock().unwrap().take();
                    if let Some(key) = presented.filter(|k| trusted.as_ref() != Some(k)) {
                        return Err(HostKeyError::new(&key, saved.is_some()).into());
                    }
                    return Err(anyhow::Error::new(e).context("connect failed"));
                }
            };

        let ok = match (key, &opts.auth) {
            (Some(key), _) => {
                let hash = handle.best_supported_rsa_hash().await?.flatten();
                handle
                    .authenticate_publickey(&opts.username, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
                    .await?
                    .success()
            }
            (None, Auth::Password { password }) => password_auth(&mut handle, &opts.username, password).await?,
            (None, _) => unreachable!("keys are loaded above"),
        };
        if !ok {
            bail!("authentication failed");
        }

        let channel = handle.channel_open_session().await?;
        channel
            .request_pty(false, "xterm-256color", opts.cols, opts.rows, 0, 0, &[])
            .await?;
        channel.request_shell(false).await?;

        let (tx, rx) = mpsc::unbounded_channel::<Input>();
        tokio::spawn(pump(handle, channel, rx, output));
        Ok(Self { input: tx })
    }

    pub fn write(&self, data: Vec<u8>) {
        let _ = self.input.send(Input::Data(data));
    }

    pub fn resize(&self, cols: u32, rows: u32) {
        let _ = self.input.send(Input::Resize { cols, rows });
    }

    pub fn close(&self) {
        let _ = self.input.send(Input::Close);
    }
}

/// Password login, falling back to keyboard-interactive: PAM setups, and servers
/// with `PasswordAuthentication no`, only take a password that way. Hidden
/// prompts get the password once; Burrow can't answer anything beyond that
/// (a one-time code, say), so it stops there.
async fn password_auth(handle: &mut Handle<Client>, user: &str, password: &str) -> Result<bool> {
    let methods = match handle.authenticate_password(user, password).await? {
        AuthResult::Success => return Ok(true),
        AuthResult::Failure { remaining_methods, .. } => remaining_methods,
    };
    if !methods.contains(&MethodKind::KeyboardInteractive) {
        return Ok(false);
    }
    let mut reply = handle
        .authenticate_keyboard_interactive_start(user, None::<String>)
        .await?;
    let mut answered = false;
    // Bounded, so a server that keeps asking can't hold the connection here.
    for _ in 0..8 {
        let prompts = match reply {
            KeyboardInteractiveAuthResponse::Success => return Ok(true),
            KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
            KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => prompts,
        };
        if prompts.iter().any(|p| !p.echo) {
            if answered {
                return Ok(false);
            }
            answered = true;
        }
        let answers = prompts
            .iter()
            .map(|p| if p.echo { String::new() } else { password.to_owned() })
            .collect();
        reply = handle.authenticate_keyboard_interactive_respond(answers).await?;
    }
    Ok(false)
}

/// Moves bytes between the shell and the UI until either side ends the session.
async fn pump(
    handle: Handle<Client>,
    channel: Channel<client::Msg>,
    mut input: mpsc::UnboundedReceiver<Input>,
    output: mpsc::Sender<Vec<u8>>,
) {
    let (mut reader, writer) = channel.split();
    let writer = Arc::new(writer);
    // Keystrokes go out from their own task. Sending waits whenever the server's
    // receive window is full, and output has to keep flowing meanwhile, or a
    // large paste into a chatty shell stalls both directions for good.
    let (keys, mut keys_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let sender = {
        let writer = writer.clone();
        tokio::spawn(async move {
            while let Some(data) = keys_rx.recv().await {
                if writer.data_bytes(data).await.is_err() {
                    break;
                }
            }
        })
    };

    // Once the shell exits, its last output can still be on the way. Wait for
    // the channel to close, or for the server to go quiet for EXIT_GRACE.
    let mut quiet_by: Option<Instant> = None;
    loop {
        tokio::select! {
            // Keystrokes first: during a flood of output, Ctrl+C still goes out.
            biased;
            msg = input.recv() => match msg {
                Some(Input::Data(data)) => {
                    let _ = keys.send(data);
                }
                Some(Input::Resize { cols, rows }) => {
                    let _ = writer.window_change(cols, rows, 0, 0).await;
                }
                Some(Input::Close) | None => break,
            },
            msg = reader.wait() => match msg {
                Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => {
                    // Waits while the UI is behind. The server's window fills
                    // meanwhile, and it stops sending until there's room.
                    if output.send(data.to_vec()).await.is_err() {
                        break;
                    }
                    if quiet_by.is_some() {
                        quiet_by = Some(Instant::now() + EXIT_GRACE);
                    }
                }
                Some(ChannelMsg::ExitStatus { .. }) | Some(ChannelMsg::ExitSignal { .. }) => {
                    quiet_by.get_or_insert_with(|| Instant::now() + EXIT_GRACE);
                }
                Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
                Some(_) => {}
            },
            () = until(quiet_by) => break,
        }
    }
    sender.abort();
    let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
    // Dropping `output` ends the stream for whoever reads it.
}

/// Resolves at `deadline`, or never when there is none.
async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(at) => sleep_until(at).await,
        None => pending().await,
    }
}
