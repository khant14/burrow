//! Burrow sync server: stores encrypted blobs per user. It never sees plaintext.
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use argon2::password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use burrow_proto::{Changes, Credentials, Item, LoginResponse, WrappedVaultKey};
use rand::RngCore;
use rusqlite::{params, Connection, ErrorCode, OptionalExtension};
use serde::Deserialize;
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

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY, email TEXT UNIQUE NOT NULL, auth_hash TEXT NOT NULL,
  vault_key TEXT, vault_nonce TEXT, seq INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS tokens (token TEXT PRIMARY KEY, user_id INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS items (user_id INTEGER NOT NULL, id TEXT NOT NULL, kind TEXT NOT NULL,
  ciphertext TEXT NOT NULL, nonce TEXT NOT NULL, deleted INTEGER NOT NULL, seq INTEGER NOT NULL,
  PRIMARY KEY (user_id, id));
CREATE INDEX IF NOT EXISTS items_by_seq ON items (user_id, seq);
CREATE INDEX IF NOT EXISTS tokens_by_user ON tokens (user_id);
";

#[tokio::main]
async fn main() {
    let path = std::env::var("BURROW_DB").unwrap_or_else(|_| "burrow.db".into());
    let addr = std::env::var("BURROW_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".into());
    let conn = Connection::open(&path).unwrap_or_else(|e| panic!("can't open {path}: {e}"));
    conn.execute_batch(SCHEMA).expect("set up the database");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .unwrap_or_else(|e| panic!("can't listen on {addr}: {e}"));
    println!("burrow-server listening on {addr}");
    axum::serve(listener, router(Arc::new(Mutex::new(conn))))
        .with_graceful_shutdown(shutdown())
        .await
        .expect("server failed");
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

fn router(db: Db) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/v1/auth/register", post(register))
        .route("/v1/auth/login", post(login))
        .route("/v1/account", delete(delete_account))
        .route("/v1/vault/key", get(get_vault_key).put(put_vault_key))
        .route("/v1/items", get(pull).put(push))
        .with_state(db)
}

/// Every write is one statement or one transaction (rolled back if dropped), so
/// a panic elsewhere can't leave the database half-written: keep serving.
fn lock(db: &Db) -> MutexGuard<'_, Connection> {
    db.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `f` with an Argon2 instance on the blocking pool (see [`HASHING`]).
async fn hashing<T: Send + 'static>(f: impl FnOnce(&Argon2<'static>) -> T + Send + 'static) -> ApiResult<T> {
    let _slot = HASHING.acquire().await.map_err(err)?;
    tokio::task::spawn_blocking(move || f(&Argon2::default())).await.map_err(err)
}

/// Clients send an email and a hex-encoded 32-byte key. Refuse anything far
/// off that shape before spending a hash on it.
fn validate(c: &Credentials) -> ApiResult<()> {
    if c.email.is_empty() || c.email.len() > 320 || c.auth_key.is_empty() || c.auth_key.len() > 128 {
        return Err((StatusCode::BAD_REQUEST, "malformed credentials".into()));
    }
    Ok(())
}

fn new_token(conn: &Connection, user_id: i64) -> ApiResult<String> {
    let mut b = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut b);
    let token = hex::encode(b);
    // Only for an account that still exists: it may have been deleted meanwhile.
    let added = conn
        .execute(
            "INSERT INTO tokens (token, user_id) SELECT ?1, id FROM users WHERE id = ?2",
            params![token, user_id],
        )
        .map_err(err)?;
    if added == 0 {
        return Err((StatusCode::UNAUTHORIZED, "account deleted".into()));
    }
    Ok(token)
}

fn user_from(headers: &HeaderMap, conn: &Connection) -> ApiResult<i64> {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or((StatusCode::UNAUTHORIZED, "missing token".into()))?;
    conn.query_row("SELECT user_id FROM tokens WHERE token = ?1", [token], |r| r.get(0))
        .optional()
        .map_err(err)?
        .ok_or((StatusCode::UNAUTHORIZED, "invalid token".into()))
}

async fn register(State(db): State<Db>, Json(c): Json<Credentials>) -> ApiResult<Json<LoginResponse>> {
    validate(&c)?;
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
    let token = new_token(&conn, conn.last_insert_rowid())?;
    Ok(Json(LoginResponse { token }))
}

async fn login(State(db): State<Db>, Json(c): Json<Credentials>) -> ApiResult<Json<LoginResponse>> {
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
    let token = new_token(&lock(&db), id)?;
    Ok(Json(LoginResponse { token }))
}

async fn get_vault_key(State(db): State<Db>, headers: HeaderMap) -> ApiResult<Json<Option<WrappedVaultKey>>> {
    let conn = lock(&db);
    let uid = user_from(&headers, &conn)?;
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
async fn put_vault_key(State(db): State<Db>, headers: HeaderMap, Json(k): Json<WrappedVaultKey>) -> ApiResult<StatusCode> {
    let conn = lock(&db);
    let uid = user_from(&headers, &conn)?;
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
async fn delete_account(State(db): State<Db>, headers: HeaderMap) -> ApiResult<StatusCode> {
    let mut conn = lock(&db);
    let uid = user_from(&headers, &conn)?;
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

async fn pull(State(db): State<Db>, headers: HeaderMap, Query(q): Query<Since>) -> ApiResult<Json<Changes>> {
    let conn = lock(&db);
    let uid = user_from(&headers, &conn)?;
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
async fn push(State(db): State<Db>, headers: HeaderMap, Json(items): Json<Vec<Item>>) -> ApiResult<Json<Changes>> {
    let mut conn = lock(&db);
    let uid = user_from(&headers, &conn)?;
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
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        Arc::new(Mutex::new(conn))
    }

    async fn call(app: &Router, method: &str, path: &str, token: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(path);
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let req = match body {
            Some(b) => req.header("content-type", "application/json").body(Body::from(b.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    async fn signup(app: &Router, email: &str) -> String {
        let (status, body) = call(app, "POST", "/v1/auth/register", None, Some(json!({"email": email, "auth_key": "k1"}))).await;
        assert_eq!(status, StatusCode::OK);
        body["token"].as_str().unwrap().to_owned()
    }

    fn item(id: &str) -> Value {
        json!({"id": id, "kind": "host", "ciphertext": "c", "nonce": "n", "deleted": false})
    }

    #[tokio::test]
    async fn accounts() {
        let app = router(db());
        signup(&app, "a@x").await;
        let creds = |key: &str| Some(json!({"email": "a@x", "auth_key": key}));
        assert_eq!(call(&app, "POST", "/v1/auth/register", None, creds("k1")).await.0, StatusCode::CONFLICT);
        assert_eq!(call(&app, "POST", "/v1/auth/login", None, creds("nope")).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(call(&app, "POST", "/v1/auth/login", None, creds("k1")).await.0, StatusCode::OK);
        assert_eq!(call(&app, "POST", "/v1/auth/login", None, creds(&"k".repeat(1000))).await.0, StatusCode::BAD_REQUEST);
        let unknown = Some(json!({"email": "b@x", "auth_key": "k1"}));
        assert_eq!(call(&app, "POST", "/v1/auth/login", None, unknown).await.0, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn the_vault_key_is_set_once() {
        let app = router(db());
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
        let app = router(db());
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
        let app = router(db());
        let t = signup(&app, "a@x").await;
        assert_eq!(call(&app, "PUT", "/v1/items", Some(&t), Some(json!([item("h")]))).await.0, StatusCode::OK);
        assert_eq!(call(&app, "DELETE", "/v1/account", Some(&t), None).await.0, StatusCode::NO_CONTENT);
        assert_eq!(call(&app, "GET", "/v1/items", Some(&t), None).await.0, StatusCode::UNAUTHORIZED);
        let creds = Some(json!({"email": "a@x", "auth_key": "k1"}));
        assert_eq!(call(&app, "POST", "/v1/auth/login", None, creds).await.0, StatusCode::UNAUTHORIZED);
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
        let app = router(db.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let a = sync::register(&url, "Me@Example.com", "correct horse").await.unwrap();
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
    }
}
