//! Burrow's SSH sessions against an in-process russh server.
use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use burrow_core::{Auth, ConnectOptions, Session};
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::ssh_key::{Cipher, Kdf, LineEnding};
use russh::keys::PrivateKey;
use russh::server::{self, Auth as Verdict, ChannelOpenHandle, Msg, Response, VerifiedPublicKey};
use russh::{Channel, ChannelId, MethodKind, MethodSet};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio::time::timeout;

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

fn user_key() -> PrivateKey {
    PrivateKey::from(Ed25519Keypair::from_seed(&[9; 32]))
}

/// [`user_key`] as OpenSSH text, locked with [`PASSPHRASE`].
fn locked_key() -> String {
    let kdf = Kdf::Bcrypt { salt: vec![1; 16], rounds: 4 };
    let locked = user_key().encrypt_with(Cipher::Aes256Ctr, kdf, 7, PASSPHRASE).unwrap();
    locked.to_openssh(LineEnding::LF).unwrap().to_string()
}

/// A shell that echoes what it is sent.
struct Echo;

impl server::Handler for Echo {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Verdict, Self::Error> {
        if user == PLAIN && password == PASSWORD {
            return Ok(Verdict::Accept);
        }
        Ok(Verdict::Reject {
            proceed_with_methods: Some(MethodSet::from(&[MethodKind::KeyboardInteractive][..])),
            partial_success: false,
        })
    }

    async fn auth_publickey(&mut self, user: &str, key: VerifiedPublicKey<'_>) -> Result<Verdict, Self::Error> {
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
        } else {
            session.data(channel, data.to_vec())
        }
    }
}

async fn serve() -> u16 {
    let config = Arc::new(server::Config {
        keys: vec![PrivateKey::from(Ed25519Keypair::from_seed(&[7; 32]))],
        auth_rejection_time: Duration::ZERO,
        ..Default::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let config = config.clone();
            tokio::spawn(async move {
                if let Ok(running) = server::run_stream(config, socket, Echo).await {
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

type Output = UnboundedReceiver<Option<Vec<u8>>>;

async fn connect(port: u16, user: &str, password: &str) -> anyhow::Result<(Session, Output)> {
    open("127.0.0.1", port, user, Auth::Password { password: password.into() }).await
}

async fn open(host: &str, port: u16, user: &str, auth: Auth) -> anyhow::Result<(Session, Output)> {
    let opts = ConnectOptions { host: host.into(), port, username: user.into(), auth, cols: 80, rows: 24 };
    let (tx, rx) = unbounded_channel();
    let session = Session::connect(opts, move |chunk| {
        let _ = tx.send(chunk);
    })
    .await?;
    Ok((session, rx))
}

/// Reads output until `n` bytes have arrived (or the shell ends).
async fn read(out: &mut Output, n: usize) -> Vec<u8> {
    let mut got = Vec::new();
    while got.len() < n {
        match out.recv().await.flatten() {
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
