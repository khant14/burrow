use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use russh::client::{self, AuthResult, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::{decode_secret_key, load_secret_key, PrivateKeyWithHashAlg};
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
}

/// Input sent from the UI to a running shell.
pub enum Input {
    Data(Vec<u8>),
    Resize { cols: u32, rows: u32 },
    Close,
}

struct Client;

impl client::Handler for Client {
    type Error = russh::Error;

    // TODO(M2): verify against the vault's known_hosts instead of trusting every key.
    async fn check_server_key(
        &mut self,
        _key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        Ok(true)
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
    /// Connects, opens a PTY shell and calls `on_output` with every chunk the server sends.
    /// `on_output(None)` is called once when the shell ends.
    pub async fn connect<F>(opts: ConnectOptions, on_output: F) -> Result<Self>
    where
        F: FnMut(Option<Vec<u8>>) + Send + 'static,
    {
        // Read the key before dialing: a bad path or a missing passphrase is
        // reported at once, without waiting on the network.
        let key = match &opts.auth {
            Auth::Password { .. } => None,
            Auth::Key { path, passphrase } => Some(load_secret_key(path, passphrase.as_deref())),
            Auth::KeyData { pem, passphrase } => Some(decode_secret_key(pem, passphrase.as_deref())),
        }
        .transpose()
        .context("could not load private key")?;

        let mut handle: Handle<Client> = timeout(
            CONNECT_TIMEOUT,
            client::connect(Arc::new(config()), (opts.host.as_str(), opts.port), Client),
        )
        .await
        .map_err(|_| anyhow!("connection timed out"))?
        .context("connect failed")?;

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
        tokio::spawn(pump(handle, channel, rx, on_output));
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
async fn pump<F>(
    handle: Handle<Client>,
    channel: Channel<client::Msg>,
    mut input: mpsc::UnboundedReceiver<Input>,
    mut on_output: F,
) where
    F: FnMut(Option<Vec<u8>>) + Send + 'static,
{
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

    let mut exited_at: Option<Instant> = None;
    loop {
        tokio::select! {
            msg = reader.wait() => match msg {
                Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => {
                    on_output(Some(data.to_vec()));
                }
                // The shell is gone, but its last output can still be on the way.
                Some(ChannelMsg::ExitStatus { .. }) | Some(ChannelMsg::ExitSignal { .. }) => {
                    exited_at.get_or_insert_with(|| Instant::now() + EXIT_GRACE);
                }
                Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
                Some(_) => {}
            },
            () = until(exited_at) => break,
            msg = input.recv() => match msg {
                Some(Input::Data(data)) => {
                    let _ = keys.send(data);
                }
                Some(Input::Resize { cols, rows }) => {
                    let _ = writer.window_change(cols, rows, 0, 0).await;
                }
                Some(Input::Close) | None => break,
            },
        }
    }
    sender.abort();
    let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
    on_output(None);
}

/// Resolves at `deadline`, or never when there is none.
async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(at) => sleep_until(at).await,
        None => pending().await,
    }
}
