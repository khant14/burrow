//! Burrow's SSH sessions against an in-process russh server.
use std::borrow::Cow;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use burrow_core::{Auth, ConnectOptions, HostKeyError, Session};
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::ssh_key::{Cipher, Kdf, LineEnding};
use russh::keys::{HashAlg, PrivateKey, PublicKey};
use russh::server::{self, Auth as Verdict, ChannelOpenHandle, Msg, Response, VerifiedPublicKey};
use russh::{Channel, ChannelId, MethodKind, MethodSet};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{channel, unbounded_channel, Receiver};
use tokio::time::{sleep, timeout};

const PASSWORD: &str = "open sesame";
const BANNER: &[u8] = b"welcome\r\n";

/// Takes plain password logins.
const PLAIN: &str = "plain";
/// Like a PAM server with `PasswordAuthentication no`: passwords only through
/// keyboard-interactive.
const PAM: &str = "pam";

/// Signs in with [`user_key`].
const KEYED: &str = "keyed";
const PASSPHRASE: &str = "burrow test passphrase";

/// What typing `flood` makes the shell print.
const FLOOD: usize = 24 << 20;

fn user_key() -> PrivateKey {
    PrivateKey::from(Ed25519Keypair::from_seed(&[9; 32]))
}

/// [`user_key`] as OpenSSH text, locked with [`PASSPHRASE`].
fn locked_key() -> String {
    let kdf = Kdf::Bcrypt { salt: vec![1; 16], rounds: 4 };
    let locked = user_key().encrypt_with(Cipher::Aes256Ctr, kdf, 7, PASSPHRASE).unwrap();
    locked.to_openssh(LineEnding::LF).unwrap().to_string()
}

/// The test server's host key.
fn server_key() -> PrivateKey {
    PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32]))
}

/// The server's key as Burrow saves it once trusted.
fn trusted() -> Option<String> {
    Some(server_key().public_key().to_openssh().unwrap())
}

/// What a server has seen, for checking from the test.
#[derive(Default)]
struct Stats {
    /// Sign-in attempts of any kind.
    sign_ins: AtomicUsize,
    /// Bytes of `flood` output the client has let through so far.
    flooded: AtomicUsize,
}

/// A shell that echoes what it is sent.
struct Echo {
    stats: Arc<Stats>,
}

impl server::Handler for Echo {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Verdict, Self::Error> {
        self.stats.sign_ins.fetch_add(1, Ordering::SeqCst);
        if user == PLAIN && password == PASSWORD {
            return Ok(Verdict::Accept);
        }
        Ok(Verdict::Reject {
            proceed_with_methods: Some(MethodSet::from(&[MethodKind::KeyboardInteractive][..])),
            partial_success: false,
        })
    }

    async fn auth_publickey(&mut self, user: &str, key: VerifiedPublicKey<'_>) -> Result<Verdict, Self::Error> {
        self.stats.sign_ins.fetch_add(1, Ordering::SeqCst);
        Ok(if user == KEYED && key.public_key == user_key().public_key() {
            Verdict::Accept
        } else {
            Verdict::reject()
        })
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        user: &str,
        _: &str,
        response: Option<Response<'a>>,
    ) -> Result<Verdict, Self::Error> {
        self.stats.sign_ins.fetch_add(1, Ordering::SeqCst);
        if user != PAM {
            return Ok(Verdict::reject());
        }
        let Some(mut answers) = response else {
            return Ok(Verdict::Partial {
                name: Cow::Borrowed(""),
                instructions: Cow::Borrowed(""),
                prompts: Cow::Owned(vec![(Cow::Borrowed("Password: "), false)]),
            });
        };
        Ok(if answers.next().as_deref() == Some(PASSWORD.as_bytes()) {
            Verdict::Accept
        } else {
            Verdict::reject()
        })
    }

    async fn channel_open_session(
        &mut self,
        _: Channel<Msg>,
        reply: ChannelOpenHandle,
        _: &mut server::Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn shell_request(&mut self, channel: ChannelId, session: &mut server::Session) -> Result<(), Self::Error> {
        session.data(channel, BANNER)
    }

    async fn data(&mut self, channel: ChannelId, data: &[u8], session: &mut server::Session) -> Result<(), Self::Error> {
        if data == b"exit\r" {
            // As real servers may: the exit status arrives before the last output.
            session.exit_status_request(channel, 0)?;
            session.data(channel, &b"logout\r\n"[..])?;
            session.eof(channel)?;
            session.close(channel)
        } else if data == b"flood\r" {
            // As fast as the client lets it: each send waits for window space.
            let (handle, stats) = (session.handle(), self.stats.clone());
            tokio::spawn(async move {
                while stats.flooded.load(Ordering::SeqCst) < FLOOD {
                    if handle.data(channel, vec![b'y'; 32 << 10]).await.is_err() {
                        break;
                    }
                    stats.flooded.fetch_add(32 << 10, Ordering::SeqCst);
                }
            });
            Ok(())
        } else {
            session.data(channel, data.to_vec())
        }
    }
}

async fn serve() -> u16 {
    serve_with(Arc::default()).await
}

async fn serve_with(stats: Arc<Stats>) -> u16 {
    let config = Arc::new(server::Config {
        keys: vec![server_key()],
        auth_rejection_time: Duration::ZERO,
        ..Default::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let config = config.clone();
            let echo = Echo { stats: stats.clone() };
            tokio::spawn(async move {
                if let Ok(running) = server::run_stream(config, socket, echo).await {
                    let _ = running.await;
                }
            });
        }
    });
    port
}

/// Stands in front of the server on port `to` and keeps reading both ends
/// while its writes wait, as sshd does. russh's own server stops reading
/// until its writes finish, so with a big transfer in both directions it and
/// a russh client can each wait on the other's write. Real servers don't.
async fn relay(to: u16) -> u16 {
    async fn pipe(mut from: OwnedReadHalf, mut to: OwnedWriteHalf) {
        let (tx, mut rx) = unbounded_channel::<Vec<u8>>();
        tokio::spawn(async move {
            let mut buf = vec![0; 64 << 10];
            while let Ok(n @ 1..) = from.read(&mut buf).await {
                if tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        while let Some(chunk) = rx.recv().await {
            if to.write_all(&chunk).await.is_err() {
                break;
            }
        }
        let _ = to.shutdown().await;
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let server = TcpStream::connect(("127.0.0.1", to)).await.unwrap();
            let ((cr, cw), (sr, sw)) = (client.into_split(), server.into_split());
            tokio::spawn(pipe(cr, sw));
            tokio::spawn(pipe(sr, cw));
        }
    });
    port
}

type Output = Receiver<Vec<u8>>;

fn password(p: &str) -> Auth {
    Auth::Password { password: p.into() }
}

async fn connect(port: u16, user: &str, pass: &str) -> anyhow::Result<(Session, Output)> {
    open("127.0.0.1", port, user, password(pass)).await
}

async fn open(host: &str, port: u16, user: &str, auth: Auth) -> anyhow::Result<(Session, Output)> {
    open_with(host, port, user, auth, trusted()).await
}

async fn open_with(
    host: &str,
    port: u16,
    user: &str,
    auth: Auth,
    host_key: Option<String>,
) -> anyhow::Result<(Session, Output)> {
    let opts = ConnectOptions { host: host.into(), port, username: user.into(), auth, cols: 80, rows: 24, host_key };
    // Small, as in the app, so a reader that falls behind holds the server back.
    let (tx, rx) = channel(16);
    let session = Session::connect(opts, tx).await?;
    Ok((session, rx))
}

/// Reads output until `n` bytes have arrived (or the shell ends).
async fn read(out: &mut Output, n: usize) -> Vec<u8> {
    let mut got = Vec::new();
    while got.len() < n {
        match out.recv().await {
            Some(chunk) => got.extend(chunk),
            None => break,
        }
    }
    got
}

/// Reads output until the shell ends.
async fn read_to_end(out: &mut Output) -> Vec<u8> {
    read(out, usize::MAX).await
}

fn host_key_error(err: &anyhow::Error) -> &HostKeyError {
    err.downcast_ref::<HostKeyError>().unwrap_or_else(|| panic!("not a host key error: {err:#}"))
}

const LIMIT: Duration = Duration::from_secs(20);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn password_login_falls_back_to_keyboard_interactive() {
    let port = serve().await;
    let (_session, mut out) = connect(port, PAM, PASSWORD).await.unwrap();
    assert_eq!(timeout(LIMIT, read(&mut out, BANNER.len())).await.unwrap(), BANNER);

    let err = connect(port, PAM, "not it").await.err().expect("wrong password must fail");
    assert!(format!("{err:#}").contains("authentication failed"), "{err:#}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_visit_stops_before_signing_in() {
    let stats = Arc::new(Stats::default());
    let port = serve_with(stats.clone()).await;
    let err = open_with("127.0.0.1", port, PLAIN, password(PASSWORD), None)
        .await
        .err()
        .expect("a key nobody trusted yet must not be accepted");
    let shown = host_key_error(&err);
    assert!(!shown.changed);
    assert_eq!(shown.kind, "ED25519");
    let server = server_key().public_key().clone();
    assert_eq!(shown.fingerprint, server.fingerprint(HashAlg::Sha256).to_string());
    assert_eq!(PublicKey::from_openssh(&shown.key).unwrap().key_data(), server.key_data());
    assert_eq!(stats.sign_ins.load(Ordering::SeqCst), 0, "the password went out");

    // Once trusted, the key it showed lets the next visit in.
    let (_session, mut out) =
        open_with("127.0.0.1", port, PLAIN, password(PASSWORD), Some(shown.key.clone())).await.unwrap();
    assert_eq!(timeout(LIMIT, read(&mut out, BANNER.len())).await.unwrap(), BANNER);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_host_key_is_refused() {
    let stats = Arc::new(Stats::default());
    let port = serve_with(stats.clone()).await;
    let other = PrivateKey::from(Ed25519Keypair::from_seed(&[8; 32])).public_key().to_openssh().unwrap();
    // A damaged saved key trusts nothing either.
    for saved in [other, "not a key".to_owned()] {
        let err = open_with("127.0.0.1", port, PLAIN, password(PASSWORD), Some(saved))
            .await
            .err()
            .expect("a different key must not be accepted");
        let shown = host_key_error(&err);
        assert!(shown.changed);
        assert_eq!(shown.key, server_key().public_key().to_openssh().unwrap());
    }
    assert_eq!(stats.sign_ins.load(Ordering::SeqCst), 0, "the password went out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_paste_into_an_echoing_shell_completes() {
    let port = relay(serve().await).await;
    let (session, mut out) = connect(port, PLAIN, PASSWORD).await.unwrap();
    // Far more than both directions' flow-control windows and channel buffers:
    // sending has to wait for the server while its echo keeps arriving.
    let paste = vec![b'x'; 12 << 20];
    session.write(paste.clone());
    let got = timeout(LIMIT, read(&mut out, BANNER.len() + paste.len()))
        .await
        .expect("paste stalled");
    assert_eq!(got.len(), BANNER.len() + paste.len());
    assert!(got[BANNER.len()..] == paste[..]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_reader_holds_the_server_back() {
    let stats = Arc::new(Stats::default());
    let port = serve_with(stats.clone()).await;
    let (session, mut out) = connect(port, PLAIN, PASSWORD).await.unwrap();
    assert_eq!(timeout(LIMIT, read(&mut out, BANNER.len())).await.unwrap(), BANNER);
    session.write(b"flood\r".to_vec());

    // Nothing reads the output for now. Wait for the server to stop getting
    // anywhere: if nothing held it back, it would send the whole flood.
    let mut sent = 0;
    for _ in 0..60 {
        sleep(Duration::from_millis(250)).await;
        let now = stats.flooded.load(Ordering::SeqCst);
        if now == sent && now > 0 {
            break;
        }
        sent = now;
    }
    assert!(sent < FLOOD / 2, "the server got {sent} bytes ahead of a reader that wasn't reading");

    // Reading lets the rest through.
    let got = timeout(LIMIT, read(&mut out, FLOOD)).await.expect("the flood stalled");
    assert_eq!(got.len(), FLOOD);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_sent_after_the_exit_status_is_kept() {
    let port = serve().await;
    let (session, mut out) = connect(port, PLAIN, PASSWORD).await.unwrap();
    session.write(b"exit\r".to_vec());
    let got = timeout(LIMIT, read_to_end(&mut out)).await.expect("session never ended");
    assert_eq!(got, b"welcome\r\nlogout\r\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_ends_the_output_stream() {
    let port = serve().await;
    let (session, mut out) = connect(port, PLAIN, PASSWORD).await.unwrap();
    assert_eq!(timeout(LIMIT, read(&mut out, BANNER.len())).await.unwrap(), BANNER);
    session.close();
    timeout(LIMIT, read_to_end(&mut out)).await.expect("close did not end the session");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn key_login_with_a_passphrase() {
    let port = serve().await;
    let auth = |passphrase: Option<&str>| Auth::KeyData { pem: locked_key(), passphrase: passphrase.map(Into::into) };
    let (_session, mut out) = open("127.0.0.1", port, KEYED, auth(Some(PASSPHRASE))).await.unwrap();
    assert_eq!(timeout(LIMIT, read(&mut out, BANNER.len())).await.unwrap(), BANNER);

    let err = open("127.0.0.1", port, KEYED, auth(Some("not it"))).await.err().expect("wrong passphrase must fail");
    assert!(format!("{err:#}").contains("could not load private key"), "{err:#}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_locked_key_is_reported_before_dialing() {
    // An address nothing answers on (TEST-NET-1): dialing it first would take
    // the whole connect timeout.
    let auth = Auth::KeyData { pem: locked_key(), passphrase: None };
    let err = timeout(Duration::from_secs(5), open("192.0.2.1", 22, KEYED, auth))
        .await
        .expect("dialed before reading the key")
        .err()
        .expect("a locked key needs its passphrase");
    assert!(format!("{err:#}").contains("The key is encrypted"), "{err:#}");
}
