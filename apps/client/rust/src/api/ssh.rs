//! Dart-facing API. Thin wrapper over burrow-core; keep logic in the core crate.
use std::sync::Mutex;

use burrow_core::{Auth, ConnectOptions, HostKeyError, Session};
use flutter_rust_bridge::frb;
use tokio::sync::mpsc::{channel, Receiver};
use tokio::sync::Semaphore;

use crate::frb_generated::StreamSink;

/// Largest output message handed to Dart at once.
const MAX_BATCH: usize = 256 * 1024;
/// Output Dart may hold before the terminal has written it. Past this, reading
/// from the server waits, so a flood of output slows the server down instead
/// of piling up in memory.
const MAX_UNWRITTEN: usize = 1 << 20;
/// Chunks of output the shell may queue before the stream takes them.
const QUEUE: usize = 64;

pub struct SshTarget {
    pub host: String,
    pub port: u16,
    pub username: String,
    /// Used when `key_path` is empty.
    pub password: Option<String>,
    pub key_path: Option<String>,
    /// Private key contents. Takes precedence over `key_path`.
    pub key_pem: Option<String>,
    pub key_passphrase: Option<String>,
    /// The server's key as trusted on an earlier visit, in OpenSSH format.
    /// None on a first visit.
    pub host_key: Option<String>,
}

/// Why connecting failed.
pub struct ConnectError {
    pub message: String,
    /// Set when the server's key isn't trusted on this device: a first visit,
    /// or a key that changed. Nothing was sent to the server.
    pub host_key: Option<HostKey>,
}

/// A server's key, for the user to check before trusting it.
pub struct HostKey {
    /// OpenSSH format, to save once trusted.
    pub key: String,
    /// As `ssh-keygen -l` prints it: `SHA256:…`.
    pub fingerprint: String,
    /// ED25519, ECDSA, RSA.
    pub kind: String,
    /// A different key was trusted for this server before.
    pub changed: bool,
}

/// A live shell. Opaque on the Dart side.
#[frb(opaque)]
pub struct SshSession {
    inner: Session,
    output: Mutex<Option<Receiver<Vec<u8>>>>,
    /// Bytes of output Dart may still take before writing what it has.
    room: Semaphore,
}

impl SshSession {
    /// Connects and opens a shell. Call `output()` once to receive terminal bytes.
    pub async fn connect(target: SshTarget, cols: u32, rows: u32) -> Result<SshSession, ConnectError> {
        let passphrase = target.key_passphrase.filter(|p| !p.is_empty());
        let auth = if let Some(pem) = target.key_pem.filter(|p| !p.trim().is_empty()) {
            Auth::KeyData { pem, passphrase }
        } else if let Some(path) = target.key_path.filter(|p| !p.is_empty()) {
            Auth::Key { path, passphrase }
        } else {
            Auth::Password { password: target.password.unwrap_or_default() }
        };
        let opts = ConnectOptions {
            host: target.host,
            port: target.port,
            username: target.username,
            auth,
            cols,
            rows,
            host_key: target.host_key,
        };
        // Output waits here until Dart subscribes, so the login banner isn't lost.
        let (tx, rx) = channel(QUEUE);
        let inner = Session::connect(opts, tx).await.map_err(|e| ConnectError {
            message: format!("{e:#}"),
            host_key: e.downcast_ref::<HostKeyError>().map(|k| HostKey {
                key: k.key.clone(),
                fingerprint: k.fingerprint.clone(),
                kind: k.kind.clone(),
                changed: k.changed,
            }),
        })?;
        Ok(SshSession { inner, output: Mutex::new(Some(rx)), room: Semaphore::new(MAX_UNWRITTEN) })
    }

    /// Terminal output. The stream ends when the shell exits. Pass each
    /// message's length to `ack` once the terminal has written it.
    pub async fn output(&self, sink: StreamSink<Vec<u8>>) {
        let Some(mut rx) = self.output.lock().unwrap().take() else { return };
        while let Some(mut data) = rx.recv().await {
            // Send what has already piled up as one message: a command that
            // prints a lot then costs the UI a few large writes, not thousands.
            while data.len() < MAX_BATCH {
                match rx.try_recv() {
                    Ok(more) => data.extend_from_slice(&more),
                    Err(_) => break,
                }
            }
            // Wait while the terminal is behind. Closed once the session is.
            match self.room.acquire_many(cost(data.len())).await {
                Ok(permit) => permit.forget(),
                Err(_) => break,
            }
            if sink.add(data).is_err() {
                break;
            }
        }
    }

    /// The terminal has written `bytes` of output, so more can come.
    #[frb(sync)]
    pub fn ack(&self, bytes: u32) {
        self.room.add_permits(cost(bytes as usize) as usize);
    }

    #[frb(sync)]
    pub fn write(&self, data: Vec<u8>) {
        self.inner.write(data);
    }

    #[frb(sync)]
    pub fn resize(&self, cols: u32, rows: u32) {
        self.inner.resize(cols, rows);
    }

    #[frb(sync)]
    pub fn close(&self) {
        self.inner.close();
        // Output still waiting for the terminal isn't wanted any more.
        self.room.close();
    }
}

/// How much of the room a message of `len` bytes takes: never more than there is.
fn cost(len: usize) -> u32 {
    len.min(MAX_UNWRITTEN) as u32
}

#[frb(init)]
pub fn init_app() {
    // Never capture backtraces in-process: walking the stack through the Flutter
    // engine's frames segfaults (seen on Linux), which turned every connection
    // error into a crash. Errors cross the bridge as plain strings instead.
    std::env::set_var("RUST_BACKTRACE", "0");
    std::env::set_var("RUST_LIB_BACKTRACE", "0");
}
