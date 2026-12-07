//! Burrow sync server: stores encrypted blobs per user. It never sees plaintext.
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use argon2::password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use axum::extract::{ConnectInfo, FromRef, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use burrow_proto::{Changes, Credentials, Item, LoginResponse, WrappedVaultKey};
use rand::RngCore;
use rusqlite::{params, Connection, ErrorCode, OptionalExtension};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

type Db = Arc<Mutex<Connection>>;
type ApiResult<T> = Result<T, (StatusCode, String)>;

fn err<E: std::fmt::Display>(e: E) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

/// Most items one pull returns; clients page through the rest with `since`.
const PAGE: i64 = 500;

/// Argon2 takes ~19 MiB and real CPU time per hash. Hashes run off the async
/// workers and at most this many at once, so a burst of sign-ins can neither
/// stall other requests nor run the machine out of memory.
static HASHING: Semaphore = Semaphore::const_new(4);
/// How long a sign-in waits for a hashing slot before the server says it's busy.
const HASHING_WAIT: Duration = Duration::from_secs(10);

/// Sign-in and sign-up attempts allowed per client address: this many at
/// once, then one every [`REFILL`].
const BURST: f64 = 10.0;
const REFILL: Duration = Duration::from_secs(6);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY, email TEXT UNIQUE NOT NULL, auth_hash TEXT NOT NULL,
  vault_key TEXT, vault_nonce TEXT, seq INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS items (user_id INTEGER NOT NULL, id TEXT NOT NULL, kind TEXT NOT NULL,
  ciphertext TEXT NOT NULL, nonce TEXT NOT NULL, deleted INTEGER NOT NULL, seq INTEGER NOT NULL,
  PRIMARY KEY (user_id, id));
CREATE INDEX IF NOT EXISTS items_by_seq ON items (user_id, seq);
";

/// Tokens are stored as SHA-256 hashes, with when each was last used (Unix
/// seconds), so a copy of the database can't be used to sign in.
const TOKENS: &str = "
CREATE TABLE IF NOT EXISTS tokens (hash TEXT PRIMARY KEY, user_id INTEGER NOT NULL, used INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS tokens_by_user ON tokens (user_id);
CREATE INDEX IF NOT EXISTS tokens_by_use ON tokens (used);
";

/// Who may create an account.
#[derive(Clone, Debug, PartialEq)]
enum Signups {
    Open,
    Closed,
    /// Only with this code.
    Invite(String),
}

#[derive(Clone, Debug)]
struct Config {
    signups: Signups,
    /// A token nobody uses for this long stops working.
    token_ttl: Duration,
    /// Behind a reverse proxy: take the client's address from the last entry
    /// of X-Forwarded-For, which the proxy sets.
    trust_proxy: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self { signups: Signups::Open, token_ttl: Duration::from_secs(90 * 86_400), trust_proxy: false }
    }
}

impl Config {
    /// Reads the settings from environment variables. A value that can't be
    /// understood is an error, not a default: a typo in `BURROW_SIGNUPS` must
    /// not leave sign-ups open.
    fn from_vars(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let var = |k: &str| get(k).map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
        let invite = var("BURROW_INVITE_CODE");
        let signups = match var("BURROW_SIGNUPS").map(|v| v.to_lowercase()).as_deref() {
            None | Some("open") => invite.map_or(Signups::Open, Signups::Invite),
            Some("closed") => Signups::Closed,
            Some(other) => return Err(format!("BURROW_SIGNUPS is \"{other}\"; use open or closed")),
        };
        let days = match var("BURROW_TOKEN_DAYS") {
            None => 90,
            Some(d) => match d.parse::<u64>() {
                Ok(n @ 1..=36_500) => n,
                _ => return Err(format!("BURROW_TOKEN_DAYS is \"{d}\"; use a number of days from 1 to 36500")),
            },
        };
        let trust_proxy = match var("BURROW_TRUST_PROXY").map(|v| v.to_lowercase()).as_deref() {
            None | Some("0" | "false" | "no" | "off") => false,
            Some("1" | "true" | "yes" | "on") => true,
            Some(other) => return Err(format!("BURROW_TRUST_PROXY is \"{other}\"; use 1 or 0")),
        };
        Ok(Self { signups, token_ttl: Duration::from_secs(days * 86_400), trust_proxy })
    }
}

#[derive(Clone)]
struct Shared {
    db: Db,
    config: Arc<Config>,
    limiter: Arc<Limiter>,
}

impl FromRef<Shared> for Db {
    fn from_ref(s: &Shared) -> Db {
        s.db.clone()
    }
}

impl FromRef<Shared> for Arc<Config> {
    fn from_ref(s: &Shared) -> Arc<Config> {
        s.config.clone()
    }
}

#[tokio::main]
async fn main() {
    // Before touching the database.
    let config = Config::from_vars(|k| std::env::var(k).ok()).unwrap_or_else(|e| {
        eprintln!("burrow-server: {e}");
        std::process::exit(2);
    });
    let path = std::env::var("BURROW_DB").unwrap_or_else(|_| "burrow.db".into());
    let addr = std::env::var("BURROW_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".into());
    let mut conn = Connection::open(&path).unwrap_or_else(|e| panic!("can't open {path}: {e}"));
    migrate(&mut conn).expect("set up the database");
    let signups = match &config.signups {
        Signups::Open => "open to anyone",
        Signups::Closed => "closed",
        Signups::Invite(_) => "with the invite code",
    };
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .unwrap_or_else(|e| panic!("can't listen on {addr}: {e}"));
    println!("burrow-server listening on {addr}; sign-ups {signups}");
    let app = router(Arc::new(Mutex::new(conn)), config);
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown())
        .await
        .expect("server failed");
}

/// Brings a database from an older server up to date. `user_version` counts
/// the steps already taken.
fn migrate(conn: &mut Connection) -> rusqlite::Result<()> {
    conn.execute_batch(SCHEMA)?;
    let tx = conn.transaction()?;
    let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version < 1 {
        // Tokens used to be stored as issued. Keep only their hashes.
        let old: Vec<(String, i64)> = {
            let mut q = tx.prepare(
                "SELECT token, user_id FROM tokens WHERE EXISTS
                   (SELECT 1 FROM pragma_table_info('tokens') WHERE name = 'token')",
            );
            match &mut q {
                Ok(q) => q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?,
                Err(_) => Vec::new(), // no tokens table yet
            }
        };
        tx.execute_batch("DROP TABLE IF EXISTS tokens")?;
        tx.execute_batch(TOKENS)?;
        let now = now();
        for (token, user) in old {
            tx.execute(
                "INSERT OR IGNORE INTO tokens (hash, user_id, used) VALUES (?1, ?2, ?3)",
                params![hash_token(&token), user, now],
            )?;
        }
        tx.execute_batch("PRAGMA user_version = 1")?;
    }
    tx.commit()
}

/// Resolves on Ctrl+C or SIGTERM (`docker stop`), letting requests in flight finish.
async fn shutdown() {
    let interrupt = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
}

fn router(db: Db, config: Config) -> Router {
    let shared = Shared { db, config: Arc::new(config), limiter: Arc::default() };
    // Only the routes that take a password are limited: they're the ones worth
    // guessing at, and each costs a slow hash.
    let auth = Router::new()
        .route("/v1/auth/register", post(register))
        .route("/v1/auth/login", post(login))
        .route_layer(middleware::from_fn_with_state(shared.clone(), limit));
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/v1/auth/logout", post(logout))
        .route("/v1/account", delete(delete_account))
        .route("/v1/vault/key", get(get_vault_key).put(put_vault_key))
        .route("/v1/items", get(pull).put(push))
        .merge(auth)
        .with_state(shared)
}

/// Every write is one statement or one transaction (rolled back if dropped), so
/// a panic elsewhere can't leave the database half-written: keep serving.
fn lock(db: &Db) -> MutexGuard<'_, Connection> {
    db.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `f` with an Argon2 instance on the blocking pool (see [`HASHING`]).
async fn hashing<T: Send + 'static>(f: impl FnOnce(&Argon2<'static>) -> T + Send + 'static) -> ApiResult<T> {
    // Under a flood of sign-ins, answer "busy" rather than queue without end.
    let _slot = tokio::time::timeout(HASHING_WAIT, HASHING.acquire())
        .await
        .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "busy, try again".to_string()))?
        .map_err(err)?;
    tokio::task::spawn_blocking(move || f(&Argon2::default())).await.map_err(err)
}

/// Most client addresses the limiter remembers at once.
const ADDRESSES: usize = 10_000;

/// Sign-in attempts per client address, as token buckets.
#[derive(Default)]
struct Limiter {
    buckets: Mutex<HashMap<IpAddr, (f64, Instant)>>,
}

impl Limiter {
    fn allow(&self, ip: IpAddr) -> bool {
        self.allow_at(ip, Instant::now())
    }

    fn allow_at(&self, ip: IpAddr, now: Instant) -> bool {
        let mut buckets = self.buckets.lock().unwrap_or_else(PoisonError::into_inner);
        if buckets.len() >= ADDRESSES && !buckets.contains_key(&ip) {
            // Forget addresses quiet long enough for their bucket to be full again.
            let refilled = REFILL.mul_f64(BURST);
            buckets.retain(|_, (_, at)| now.saturating_duration_since(*at) < refilled);
            // Still full: attempts are coming from more addresses than this
            // remembers. New ones wait rather than grow the map without end.
            if buckets.len() >= ADDRESSES {
                return false;
            }
        }
        let (left, at) = buckets.entry(ip).or_insert((BURST, now));
        *left = (*left + now.saturating_duration_since(*at).as_secs_f64() / REFILL.as_secs_f64()).min(BURST);
        *at = now;
        if *left < 1.0 {
            return false;
        }
        *left -= 1.0;
        true
    }
}

async fn limit(State(s): State<Shared>, req: Request, next: Next) -> Response {
    if !s.limiter.allow(client(&req, s.config.trust_proxy)) {
        return (StatusCode::TOO_MANY_REQUESTS, "too many attempts").into_response();
    }
    next.run(req).await
}

/// The address a request came from. An IPv6 client usually has a whole /64
/// to pick from, so the /64 counts as one address.
fn client(req: &Request, trust_proxy: bool) -> IpAddr {
    let forwarded = || -> Option<IpAddr> {
        req.headers().get("x-forwarded-for")?.to_str().ok()?.rsplit(',').next()?.trim().parse().ok()
    };
    let ip = trust_proxy
        .then(forwarded)
        .flatten()
        .or_else(|| req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip()))
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let s = v6.segments();
                IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        },
        v4 => v4,
    }
}

/// Clients send an email and a hex-encoded 32-byte key. Refuse anything far
/// off that shape before spending a hash on it.
fn validate(c: &Credentials) -> ApiResult<()> {
    if c.email.is_empty()
        || c.email.len() > 320
        || c.auth_key.is_empty()
        || c.auth_key.len() > 128
        || c.invite.as_ref().is_some_and(|i| i.len() > 256)
    {
        return Err((StatusCode::BAD_REQUEST, "malformed credentials".into()));
    }
    Ok(())
}

/// Compares secrets in constant time. As hashes, so lengths don't show either.
fn same(a: &str, b: &str) -> bool {
    let (a, b) = (Sha256::digest(a.as_bytes()), Sha256::digest(b.as_bytes()));
    a.iter().zip(b.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// The oldest last use a token can have and still work.
fn oldest_use(config: &Config) -> i64 {
    now() - config.token_ttl.as_secs() as i64
}

fn new_token(conn: &Connection, user_id: i64, config: &Config) -> ApiResult<String> {
    let mut b = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut b);
    let token = hex::encode(b);
    // Tokens that went unused too long are cleared out as new ones are issued.
    conn.execute("DELETE FROM tokens WHERE used < ?1", [oldest_use(config)]).map_err(err)?;
    // Only for an account that still exists: it may have been deleted meanwhile.
    let added = conn
        .execute(
            "INSERT INTO tokens (hash, user_id, used) SELECT ?1, id, ?3 FROM users WHERE id = ?2",
            params![hash_token(&token), user_id, now()],
        )
        .map_err(err)?;
    if added == 0 {
        return Err((StatusCode::UNAUTHORIZED, "account deleted".into()));
    }
    Ok(token)
}

fn bearer(headers: &HeaderMap) -> ApiResult<&str> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or((StatusCode::UNAUTHORIZED, "missing token".into()))
}

fn user_from(headers: &HeaderMap, conn: &Connection, config: &Config) -> ApiResult<i64> {
    let hash = hash_token(bearer(headers)?);
    let invalid = || (StatusCode::UNAUTHORIZED, "invalid token".to_string());
    let (user, used): (i64, i64) = conn
        .query_row("SELECT user_id, used FROM tokens WHERE hash = ?1", [&hash], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(err)?
        .ok_or_else(invalid)?;
    if used < oldest_use(config) {
        conn.execute("DELETE FROM tokens WHERE hash = ?1", [&hash]).map_err(err)?;
        return Err(invalid());
    }
    // Note the use, at most hourly, so most requests only read.
    let now = now();
    if used < now - 3600 {
        conn.execute("UPDATE tokens SET used = ?1 WHERE hash = ?2", params![now, hash]).map_err(err)?;
    }
    Ok(user)
}

async fn register(
    State(db): State<Db>,
    State(config): State<Arc<Config>>,
    Json(c): Json<Credentials>,
) -> ApiResult<Json<LoginResponse>> {
    validate(&c)?;
    // Before spending a hash on it.
    let refused = |why: &str| Err((StatusCode::FORBIDDEN, why.to_string()));
    match (&config.signups, c.invite.as_deref().filter(|i| !i.is_empty())) {
        (Signups::Open, _) => {}
        (Signups::Closed, _) => return refused("sign-ups are closed"),
        (Signups::Invite(_), None) => return refused("invite code needed"),
        (Signups::Invite(code), Some(given)) if !same(given, code) => return refused("wrong invite code"),
        (Signups::Invite(_), Some(_)) => {}
    }
    let key = c.auth_key;
    let hash = hashing(move |a| {
        a.hash_password(key.as_bytes(), &SaltString::generate(&mut OsRng)).map(|h| h.to_string())
    })
    .await?
    .map_err(err)?;
    let conn = lock(&db);
    match conn.execute("INSERT INTO users (email, auth_hash) VALUES (?1, ?2)", params![c.email, hash]) {
        Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == ErrorCode::ConstraintViolation => {
            return Err((StatusCode::CONFLICT, "email taken".into()));
        }
        other => other.map_err(err)?,
    };
    let token = new_token(&conn, conn.last_insert_rowid(), &config)?;
    Ok(Json(LoginResponse { token }))
}

async fn login(
    State(db): State<Db>,
    State(config): State<Arc<Config>>,
    Json(c): Json<Credentials>,
) -> ApiResult<Json<LoginResponse>> {
    validate(&c)?;
    let denied = || (StatusCode::UNAUTHORIZED, "bad credentials".to_string());
    // Look up, then let go of the database while the slow hash runs.
    let row: Option<(i64, String)> = lock(&db)
        .query_row("SELECT id, auth_hash FROM users WHERE email = ?1", [&c.email], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .map_err(err)?;
    let (id, hash) = row.ok_or_else(denied)?;
    let key = c.auth_key;
    let verified = hashing(move |a| {
        PasswordHash::new(&hash).map(|parsed| a.verify_password(key.as_bytes(), &parsed).is_ok())
    })
    .await?
    .map_err(err)?;
    if !verified {
        return Err(denied());
    }
    let token = new_token(&lock(&db), id, &config)?;
    Ok(Json(LoginResponse { token }))
}

/// Signs a device out: its token stops working at once.
async fn logout(State(db): State<Db>, headers: HeaderMap) -> ApiResult<StatusCode> {
    let hash = hash_token(bearer(&headers)?);
    lock(&db).execute("DELETE FROM tokens WHERE hash = ?1", [hash]).map_err(err)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn get_vault_key(
    State(db): State<Db>,
    State(config): State<Arc<Config>>,
    headers: HeaderMap,
) -> ApiResult<Json<Option<WrappedVaultKey>>> {
    let conn = lock(&db);
    let uid = user_from(&headers, &conn, &config)?;
    let key = conn
        .query_row("SELECT vault_key, vault_nonce FROM users WHERE id = ?1", [uid], |r| {
            Ok(match (r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?) {
                (Some(ciphertext), Some(nonce)) => Some(WrappedVaultKey { ciphertext, nonce }),
                _ => None,
            })
        })
        .map_err(err)?;
    Ok(Json(key))
}

/// Set once. Every device has to share one vault key, so a second upload (two
/// devices finishing an interrupted sign-up at the same time) is refused, and
/// that client fetches the first one instead.
async fn put_vault_key(
    State(db): State<Db>,
    State(config): State<Arc<Config>>,
    headers: HeaderMap,
    Json(k): Json<WrappedVaultKey>,
) -> ApiResult<StatusCode> {
    let conn = lock(&db);
    let uid = user_from(&headers, &conn, &config)?;
    let set = conn
        .execute(
            "UPDATE users SET vault_key = ?1, vault_nonce = ?2 WHERE id = ?3 AND vault_key IS NULL",
            params![k.ciphertext, k.nonce, uid],
        )
        .map_err(err)?;
    if set == 0 {
        return Err((StatusCode::CONFLICT, "vault key already set".into()));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Deletes the account and everything stored for it (App Store guideline 5.1.1(v)).
async fn delete_account(
    State(db): State<Db>,
    State(config): State<Arc<Config>>,
    headers: HeaderMap,
) -> ApiResult<StatusCode> {
    let mut conn = lock(&db);
    let uid = user_from(&headers, &conn, &config)?;
    let tx = conn.transaction().map_err(err)?;
    tx.execute("DELETE FROM items WHERE user_id = ?1", [uid]).map_err(err)?;
    tx.execute("DELETE FROM tokens WHERE user_id = ?1", [uid]).map_err(err)?;
    tx.execute("DELETE FROM users WHERE id = ?1", [uid]).map_err(err)?;
    tx.commit().map_err(err)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct Since {
    #[serde(default)]
    since: i64,
}

async fn pull(
    State(db): State<Db>,
    State(config): State<Arc<Config>>,
    headers: HeaderMap,
    Query(q): Query<Since>,
) -> ApiResult<Json<Changes>> {
    let conn = lock(&db);
    let uid = user_from(&headers, &conn, &config)?;
    let mut stmt = conn
        .prepare(
            "SELECT id, kind, ciphertext, nonce, deleted, seq FROM items
             WHERE user_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
        )
        .map_err(err)?;
    let items = stmt
        .query_map(params![uid, q.since, PAGE], |r| {
            Ok(Item { id: r.get(0)?, kind: r.get(1)?, ciphertext: r.get(2)?, nonce: r.get(3)?, deleted: r.get(4)?, seq: r.get(5)? })
        })
        .map_err(err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(err)?;
    let cursor = items.last().map_or(q.since, |i| i.seq);
    Ok(Json(Changes { items, cursor }))
}

/// Last writer wins per item; each write gets the user's next sequence number.
async fn push(
    State(db): State<Db>,
    State(config): State<Arc<Config>>,
    headers: HeaderMap,
    Json(items): Json<Vec<Item>>,
) -> ApiResult<Json<Changes>> {
    let mut conn = lock(&db);
    let uid = user_from(&headers, &conn, &config)?;
    let tx = conn.transaction().map_err(err)?;
    let mut out = Vec::with_capacity(items.len());
    for mut it in items {
        let seq: i64 = tx
            .query_row("UPDATE users SET seq = seq + 1 WHERE id = ?1 RETURNING seq", [uid], |r| r.get(0))
            .map_err(err)?;
        tx.execute(
            "INSERT INTO items VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (user_id, id) DO UPDATE SET kind = excluded.kind, ciphertext = excluded.ciphertext,
               nonce = excluded.nonce, deleted = excluded.deleted, seq = excluded.seq",
            params![uid, it.id, it.kind, it.ciphertext, it.nonce, it.deleted, seq],
        )
        .map_err(err)?;
        it.seq = seq;
        out.push(it);
    }
    tx.commit().map_err(err)?;
    let cursor = out.last().map_or(0, |i| i.seq);
    Ok(Json(Changes { items: out, cursor }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use burrow_core::sync::{self, LocalItem};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    fn db() -> Db {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn).unwrap();
        Arc::new(Mutex::new(conn))
    }

    fn app() -> Router {
        router(db(), Config::default())
    }

    async fn call(app: &Router, method: &str, path: &str, token: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
        call_from(app, [127, 0, 0, 1], method, path, token, body).await
    }

    async fn call_from(
        app: &Router,
        ip: [u8; 4],
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(path);
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let mut req = match body {
            Some(b) => req.header("content-type", "application/json").body(Body::from(b.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        req.extensions_mut().insert(ConnectInfo(SocketAddr::from((ip, 40000))));
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()));
        (status, body)
    }

    fn creds(email: &str, key: &str) -> Option<Value> {
        Some(json!({"email": email, "auth_key": key}))
    }

    async fn signup(app: &Router, email: &str) -> String {
        let (status, body) = call(app, "POST", "/v1/auth/register", None, creds(email, "k1")).await;
        assert_eq!(status, StatusCode::OK);
        body["token"].as_str().unwrap().to_owned()
    }

    fn item(id: &str) -> Value {
        json!({"id": id, "kind": "host", "ciphertext": "c", "nonce": "n", "deleted": false})
    }

    #[tokio::test]
    async fn accounts() {
        let app = app();
        signup(&app, "a@x").await;
        assert_eq!(call(&app, "POST", "/v1/auth/register", None, creds("a@x", "k1")).await.0, StatusCode::CONFLICT);
        assert_eq!(call(&app, "POST", "/v1/auth/login", None, creds("a@x", "nope")).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(call(&app, "POST", "/v1/auth/login", None, creds("a@x", "k1")).await.0, StatusCode::OK);
        let long = creds("a@x", &"k".repeat(1000));
        assert_eq!(call(&app, "POST", "/v1/auth/login", None, long).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(&app, "POST", "/v1/auth/login", None, creds("b@x", "k1")).await.0, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn sign_ups_can_be_closed_or_need_an_invite() {
        let closed = router(db(), Config { signups: Signups::Closed, ..Config::default() });
        let (status, body) = call(&closed, "POST", "/v1/auth/register", None, creds("a@x", "k1")).await;
        assert_eq!((status, body.as_str().unwrap()), (StatusCode::FORBIDDEN, "sign-ups are closed"));

        let invite = router(db(), Config { signups: Signups::Invite("burrow-in".into()), ..Config::default() });
        let with = |code: &str| Some(json!({"email": "a@x", "auth_key": "k1", "invite": code}));
        let (status, body) = call(&invite, "POST", "/v1/auth/register", None, creds("a@x", "k1")).await;
        assert_eq!((status, body.as_str().unwrap()), (StatusCode::FORBIDDEN, "invite code needed"));
        let (status, body) = call(&invite, "POST", "/v1/auth/register", None, with("burrow-out")).await;
        assert_eq!((status, body.as_str().unwrap()), (StatusCode::FORBIDDEN, "wrong invite code"));
        assert_eq!(call(&invite, "POST", "/v1/auth/register", None, with("burrow-in")).await.0, StatusCode::OK);
        // Signing in never needs it.
        assert_eq!(call(&invite, "POST", "/v1/auth/login", None, creds("a@x", "k1")).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn guessing_is_slowed_down_per_address() {
        let app = app();
        signup(&app, "a@x").await;
        let mut statuses = Vec::new();
        for _ in 0..12 {
            statuses.push(call(&app, "POST", "/v1/auth/login", None, creds("a@x", "guess")).await.0);
        }
        // The sign-up spent one of the ten.
        assert_eq!(statuses.iter().filter(|s| **s == StatusCode::UNAUTHORIZED).count(), 9);
        assert_eq!(statuses.last(), Some(&StatusCode::TOO_MANY_REQUESTS));
        // Someone else isn't held up, and syncing isn't limited.
        let other = call_from(&app, [10, 0, 0, 2], "POST", "/v1/auth/login", None, creds("a@x", "k1")).await;
        assert_eq!(other.0, StatusCode::OK);
        let t = other.1["token"].as_str().unwrap().to_owned();
        assert_eq!(call(&app, "GET", "/v1/items", Some(&t), None).await.0, StatusCode::OK);
    }

    #[test]
    fn settings_that_cannot_be_read_stop_the_server() {
        let config = |vars: &[(&str, &str)]| {
            let vars: HashMap<String, String> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            Config::from_vars(|k| vars.get(k).cloned())
        };
        let ok = config(&[]).unwrap();
        assert_eq!((ok.signups, ok.token_ttl.as_secs(), ok.trust_proxy), (Signups::Open, 90 * 86_400, false));
        assert_eq!(config(&[("BURROW_SIGNUPS", " Closed ")]).unwrap().signups, Signups::Closed);
        let invite = config(&[("BURROW_INVITE_CODE", "in"), ("BURROW_SIGNUPS", "open")]).unwrap();
        assert_eq!(invite.signups, Signups::Invite("in".into()));
        // Closed wins over a code.
        let both = config(&[("BURROW_INVITE_CODE", "in"), ("BURROW_SIGNUPS", "closed")]).unwrap();
        assert_eq!(both.signups, Signups::Closed);
        let set = config(&[("BURROW_TOKEN_DAYS", "7"), ("BURROW_TRUST_PROXY", "yes")]).unwrap();
        assert_eq!((set.token_ttl.as_secs(), set.trust_proxy), (7 * 86_400, true));

        for bad in [
            ("BURROW_SIGNUPS", "close"),
            ("BURROW_TOKEN_DAYS", "0"),
            ("BURROW_TOKEN_DAYS", "ninety"),
            ("BURROW_TOKEN_DAYS", "99999999999999"),
            ("BURROW_TRUST_PROXY", "maybe"),
        ] {
            let e = config(&[bad]).unwrap_err();
            assert!(e.starts_with(bad.0), "{e}");
        }
    }

    #[test]
    fn the_limiter_remembers_a_bounded_number_of_addresses() {
        let limiter = Limiter::default();
        let start = Instant::now();
        let ip = |i: usize| IpAddr::from([10, (i >> 16) as u8, (i >> 8) as u8, i as u8]);
        for i in 0..ADDRESSES {
            assert!(limiter.allow_at(ip(i), start));
        }
        // Full of recent addresses: a new one waits, a known one doesn't.
        assert!(!limiter.allow_at(ip(ADDRESSES), start));
        assert!(limiter.allow_at(ip(0), start));
        // Once the others have gone quiet long enough, there's room again.
        let later = start + REFILL.mul_f64(BURST) + Duration::from_secs(1);
        assert!(limiter.allow_at(ip(ADDRESSES), later));
        assert!(limiter.buckets.lock().unwrap().len() <= 2);
    }

    #[test]
    fn behind_a_proxy_the_forwarded_address_counts() {
        let req = |forwarded: &str| {
            let mut r = Request::builder().header("x-forwarded-for", forwarded).body(Body::empty()).unwrap();
            r.extensions_mut().insert(ConnectInfo(SocketAddr::from(([10, 0, 0, 1], 1))));
            r
        };
        let r = req("203.0.113.9, 198.51.100.7");
        assert_eq!(client(&r, true), IpAddr::from([198, 51, 100, 7]));
        assert_eq!(client(&r, false), IpAddr::from([10, 0, 0, 1]));
        // One /64 is one address.
        let a = client(&req("2001:db8:1:2:aaaa::1"), true);
        assert_eq!(a, client(&req("2001:db8:1:2:bbbb::2"), true));
        assert_ne!(a, client(&req("2001:db8:1:3::1"), true));
    }

    #[tokio::test]
    async fn tokens_are_stored_hashed_and_end_on_sign_out() {
        let db = db();
        let app = router(db.clone(), Config::default());
        let t = signup(&app, "a@x").await;
        let stored: Vec<String> = {
            let conn = lock(&db);
            let mut q = conn.prepare("SELECT hash FROM tokens").unwrap();
            q.query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
        };
        assert_eq!(stored, vec![hash_token(&t)]);

        assert_eq!(call(&app, "GET", "/v1/items", Some(&t), None).await.0, StatusCode::OK);
        assert_eq!(call(&app, "POST", "/v1/auth/logout", Some(&t), None).await.0, StatusCode::NO_CONTENT);
        assert_eq!(call(&app, "GET", "/v1/items", Some(&t), None).await.0, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_token_unused_for_too_long_stops_working() {
        let db = db();
        let app = router(db.clone(), Config::default());
        let (stale, fresh) = (signup(&app, "a@x").await, signup(&app, "b@x").await);
        let long_ago = now() - Config::default().token_ttl.as_secs() as i64 - 60;
        lock(&db).execute("UPDATE tokens SET used = ?1 WHERE hash = ?2", params![long_ago, hash_token(&stale)]).unwrap();
        assert_eq!(call(&app, "GET", "/v1/items", Some(&stale), None).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(call(&app, "GET", "/v1/items", Some(&fresh), None).await.0, StatusCode::OK);
        let left: i64 = lock(&db).query_row("SELECT count(*) FROM tokens", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 1);
    }

    #[tokio::test]
    async fn tokens_from_an_older_server_keep_working_hashed() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT UNIQUE NOT NULL, auth_hash TEXT NOT NULL,
               vault_key TEXT, vault_nonce TEXT, seq INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE tokens (token TEXT PRIMARY KEY, user_id INTEGER NOT NULL);
             CREATE INDEX tokens_by_user ON tokens (user_id);
             INSERT INTO users (id, email, auth_hash) VALUES (1, 'a@x', 'h');
             INSERT INTO tokens VALUES ('old-token', 1);",
        )
        .unwrap();
        migrate(&mut conn).unwrap();
        migrate(&mut conn).unwrap(); // and again, as on every start
        let stored: String = conn.query_row("SELECT hash FROM tokens", [], |r| r.get(0)).unwrap();
        assert_eq!(stored, hash_token("old-token"));
        let app = router(Arc::new(Mutex::new(conn)), Config::default());
        assert_eq!(call(&app, "GET", "/v1/items", Some("old-token"), None).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_vault_key_is_set_once() {
        let app = app();
        let t = signup(&app, "a@x").await;
        assert_eq!(call(&app, "GET", "/v1/vault/key", Some(&t), None).await, (StatusCode::OK, Value::Null));
        let first = json!({"ciphertext": "first", "nonce": "n1"});
        assert_eq!(call(&app, "PUT", "/v1/vault/key", Some(&t), Some(first.clone())).await.0, StatusCode::NO_CONTENT);
        let second = json!({"ciphertext": "second", "nonce": "n2"});
        assert_eq!(call(&app, "PUT", "/v1/vault/key", Some(&t), Some(second)).await.0, StatusCode::CONFLICT);
        assert_eq!(call(&app, "GET", "/v1/vault/key", Some(&t), None).await, (StatusCode::OK, first));
    }

    #[tokio::test]
    async fn items_come_back_in_pages_and_stay_with_their_owner() {
        let app = app();
        let a = signup(&app, "a@x").await;
        let b = signup(&app, "b@x").await;
        let n = PAGE as usize + 3;
        let items: Vec<Value> = (0..n).map(|i| item(&format!("h{i}"))).collect();
        assert_eq!(call(&app, "PUT", "/v1/items", Some(&a), Some(json!(items))).await.0, StatusCode::OK);

        let (_, page) = call(&app, "GET", "/v1/items?since=0", Some(&a), None).await;
        assert_eq!(page["items"].as_array().unwrap().len(), PAGE as usize);
        let cursor = page["cursor"].as_i64().unwrap();
        let (_, rest) = call(&app, "GET", &format!("/v1/items?since={cursor}"), Some(&a), None).await;
        assert_eq!(rest["items"].as_array().unwrap().len(), 3);
        let end = rest["cursor"].as_i64().unwrap();
        let (_, none) = call(&app, "GET", &format!("/v1/items?since={end}"), Some(&a), None).await;
        assert_eq!((none["items"].as_array().unwrap().len(), none["cursor"].as_i64().unwrap()), (0, end));

        let (_, others) = call(&app, "GET", "/v1/items?since=0", Some(&b), None).await;
        assert!(others["items"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn deleting_the_account_removes_it_and_its_tokens() {
        let app = app();
        let t = signup(&app, "a@x").await;
        assert_eq!(call(&app, "PUT", "/v1/items", Some(&t), Some(json!([item("h")]))).await.0, StatusCode::OK);
        assert_eq!(call(&app, "DELETE", "/v1/account", Some(&t), None).await.0, StatusCode::NO_CONTENT);
        assert_eq!(call(&app, "GET", "/v1/items", Some(&t), None).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(call(&app, "POST", "/v1/auth/login", None, creds("a@x", "k1")).await.0, StatusCode::UNAUTHORIZED);
        let t2 = signup(&app, "a@x").await;
        let (_, fresh) = call(&app, "GET", "/v1/items", Some(&t2), None).await;
        assert!(fresh["items"].as_array().unwrap().is_empty());
    }

    /// The real sync client against this server over HTTP.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sync_client_round_trip() {
        let db = db();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = router(db.clone(), Config { signups: Signups::Invite("come in".into()), ..Config::default() });
        tokio::spawn(async move {
            axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap()
        });

        let err = sync::register(&url, "me@example.com", "correct horse", None).await.unwrap_err();
        assert!(format!("{err:#}").contains("invite code"), "{err:#}");
        let a = sync::register(&url, "Me@Example.com", "correct horse", Some("come in")).await.unwrap();
        let b = sync::login(&url, " me@example.com", "correct horse").await.unwrap();
        assert_eq!(a.vault_key, b.vault_key);
        assert!(sync::login(&url, "me@example.com", "wrong horse").await.is_err());

        let host = |id: &str| LocalItem {
            id: id.into(),
            kind: "host".into(),
            data: format!("{{\"label\":\"{id}\"}}"),
            updated_at: 1,
            deleted: false,
            dirty: true,
        };
        // More than a page, pushed in several batches.
        let many: Vec<LocalItem> = (0..PAGE + 5).map(|i| host(&format!("h{i:03}"))).collect();
        let r = sync::sync_round(&a, 0, many.clone()).await.unwrap();
        assert_eq!(r.pushed.len(), many.len());

        // A record B can't read must not stop the rest; it stays ahead of B's cursor.
        let bad_seq: i64 = {
            let conn = lock(&db);
            let seq: i64 = conn.query_row("UPDATE users SET seq = seq + 1 RETURNING seq", [], |r| r.get(0)).unwrap();
            conn.execute(
                "INSERT INTO items SELECT id, 'bad', 'host', 'garbage', 'garbage', 0, ?1 FROM users",
                [seq],
            )
            .unwrap();
            seq
        };
        sync::sync_round(&a, r.cursor, vec![host("late")]).await.unwrap();

        let r = sync::sync_round(&b, 0, vec![]).await.unwrap();
        assert_eq!(r.apply.len(), many.len() + 1);
        assert!(r.apply.iter().all(|i| i.id != "bad"));
        assert_eq!(r.cursor, bad_seq - 1);

        // Signing out ends B's token, and only B's.
        sync::logout(&b.server, &b.token).await.unwrap();
        assert!(sync::sync_round(&b, 0, vec![]).await.is_err());
        sync::sync_round(&a, 0, vec![]).await.unwrap();
    }
}
