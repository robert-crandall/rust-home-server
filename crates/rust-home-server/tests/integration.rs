use std::path::PathBuf;
use std::time::Duration;

use reqwest::StatusCode;
use reqwest::header::{AUTHORIZATION, COOKIE, ORIGIN};
use rust_home_server::AppMeta;
use rust_home_server::db;
use rust_home_server::routes::{self, AppState, build_router};
use serde_json::{Value, json};
use sqlx::{Connection, Executor, PgConnection, PgPool};
use tokio::net::TcpListener;
use uuid::Uuid;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn migrations_use_utc_timestamp_prefixes() {
    // Older downstream apps that already applied sequential `000N_` migrations
    // before switching to timestamps list those frozen filenames here.
    const LEGACY_SEQUENTIAL_MIGRATIONS: &[&str] = &[];

    let dir = repo_root().join("migrations");
    let mut files: Vec<String> = std::fs::read_dir(&dir)
        .expect("read migrations/")
        .map(|entry| {
            entry
                .expect("read migrations entry")
                .file_name()
                .into_string()
                .expect("migration filename is valid UTF-8")
        })
        .filter(|name| name.ends_with(".sql"))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "expected at least one SQL migration");

    let mut seen_versions = std::collections::BTreeMap::<i64, String>::new();
    for name in files {
        let (prefix, rest) = name
            .split_once('_')
            .unwrap_or_else(|| panic!("migration {name} must use YYYYMMDDHHMMSS_<snake_case>.sql"));
        let version: i64 = prefix
            .parse()
            .unwrap_or_else(|_| panic!("migration {name} must have a numeric version prefix"));
        if let Some(prev) = seen_versions.insert(version, name.clone()) {
            panic!("duplicate migration version {version}: {prev} and {name}");
        }

        if LEGACY_SEQUENTIAL_MIGRATIONS.contains(&name.as_str()) {
            continue;
        }

        assert!(
            prefix.len() == 14
                && prefix.bytes().all(|b| b.is_ascii_digit())
                && chrono::NaiveDateTime::parse_from_str(prefix, "%Y%m%d%H%M%S").is_ok(),
            "migration {name} must start with a valid 14-digit UTC timestamp (YYYYMMDDHHMMSS), not sequential numbers; run `make migration NAME=<snake_case>`"
        );
        let stem = rest.strip_suffix(".sql").expect("filtered to .sql");
        assert!(
            !stem.is_empty()
                && stem.as_bytes()[0].is_ascii_lowercase()
                && stem
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "migration {name} description must be lowercase snake_case starting with [a-z]"
        );
    }
}

struct TestDb {
    admin_url: String,
    db_name: String,
    pool: PgPool,
}

impl TestDb {
    async fn setup() -> Option<Self> {
        let base_url = match std::env::var("TEST_DATABASE_URL") {
            Ok(val) if !val.trim().is_empty() => val,
            _ => {
                if std::env::var("REQUIRE_TEST_DB").as_deref() == Ok("1") {
                    panic!("REQUIRE_TEST_DB=1 is set, but TEST_DATABASE_URL is missing");
                }
                eprintln!("skipping Postgres integration test (TEST_DATABASE_URL not set)");
                return None;
            }
        };

        let mut parsed = url::Url::parse(&base_url).expect("parse TEST_DATABASE_URL");
        let db_name = format!("rust_home_server_test_{}", Uuid::new_v4().simple());

        let mut admin_conn = PgConnection::connect(parsed.as_str())
            .await
            .expect("connect to admin database");
        admin_conn
            .execute(format!("CREATE DATABASE \"{db_name}\"").as_str())
            .await
            .expect("create isolated test database");
        drop(admin_conn);

        parsed.set_path(&format!("/{db_name}"));
        let db_url = parsed.to_string();

        let pool = db::connect_and_migrate(&db_url)
            .await
            .expect("connect and run sqlx migrations");

        Some(Self {
            admin_url: base_url,
            db_name,
            pool,
        })
    }

    async fn teardown(self) {
        self.pool.close().await;
        if let Ok(mut admin_conn) = PgConnection::connect(&self.admin_url).await {
            let _ = admin_conn
                .execute(
                    format!("DROP DATABASE IF EXISTS \"{}\" WITH (FORCE)", self.db_name).as_str(),
                )
                .await;
        }
    }
}

async fn spawn_in_process_server(pool: PgPool) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");

    let state = AppState::new(pool);
    let app = build_router(state);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    format!("http://{addr}")
}

#[tokio::test]
async fn multi_user_auth_csrf_and_tokens_flow() {
    let Some(tdb) = TestDb::setup().await else {
        return;
    };
    let base_url = spawn_in_process_server(tdb.pool.clone()).await;

    let client_a = reqwest::Client::builder()
        .cookie_store(true)
        .build()
        .expect("client a");
    let client_b = reqwest::Client::builder()
        .cookie_store(true)
        .build()
        .expect("client b");
    let bare_client = reqwest::Client::new();

    // 1. Healthz and open-registration app info
    let health: Value = bare_client
        .get(format!("{base_url}/healthz"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health, json!({ "status": "ok" }));

    let app_info: Value = bare_client
        .get(format!("{base_url}/api/app"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        app_info,
        json!({ "registrationOpen": true, "cloudflareAccessEnabled": false, "forwardAuthEnabled": false, "uploadsEnabled": false })
    );

    // 2. Register two users; duplicate email (case-insensitive) fails with 409
    let reg_a = client_a
        .post(format!("{base_url}/api/auth/register"))
        .json(&json!({
            "email": "Alice@Example.com",
            "password": "very-strong-passphrase",
            "name": "Alice"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(reg_a.status(), StatusCode::CREATED);
    let user_a: Value = reg_a.json().await.unwrap();
    assert_eq!(user_a["email"], "alice@example.com");
    assert_eq!(user_a["name"], "Alice");

    let dup = bare_client
        .post(format!("{base_url}/api/auth/register"))
        .json(&json!({
            "email": "alice@example.com",
            "password": "another-strong-passphrase"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(dup.status(), StatusCode::CONFLICT);

    let reg_b = client_b
        .post(format!("{base_url}/api/auth/register"))
        .json(&json!({
            "email": "bob@example.com",
            "password": "bob-strong-passphrase",
            "name": "Bob"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(reg_b.status(), StatusCode::CREATED);

    // 3. Invalid login attempts return 401
    let bad_pw = bare_client
        .post(format!("{base_url}/api/auth/login"))
        .json(&json!({
            "email": "alice@example.com",
            "password": "wrong-password"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_pw.status(), StatusCode::UNAUTHORIZED);

    let bad_user = bare_client
        .post(format!("{base_url}/api/auth/login"))
        .json(&json!({
            "email": "nobody@example.com",
            "password": "wrong-password"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_user.status(), StatusCode::UNAUTHORIZED);

    // 4. CSRF defense blocks cross-site Sec-Fetch-Site and mismatched Origin
    let csrf_fetch_site = client_a
        .post(format!("{base_url}/api/tokens"))
        .header("Sec-Fetch-Site", "cross-site")
        .json(&json!({ "name": "evil" }))
        .send()
        .await
        .unwrap();
    assert_eq!(csrf_fetch_site.status(), StatusCode::FORBIDDEN);

    let csrf_origin = client_a
        .post(format!("{base_url}/api/tokens"))
        .header(ORIGIN, "https://attacker.example")
        .json(&json!({ "name": "evil" }))
        .send()
        .await
        .unwrap();
    assert_eq!(csrf_origin.status(), StatusCode::FORBIDDEN);

    // 5. Same-origin token minting, listing, bearer auth, and cookie-fallback isolation
    let create_tok = client_a
        .post(format!("{base_url}/api/tokens"))
        .header(ORIGIN, &base_url)
        .json(&json!({ "name": "laptop-mcp" }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_tok.status(), StatusCode::CREATED);
    let minted: Value = create_tok.json().await.unwrap();
    let token_id = minted["id"].as_str().unwrap().to_string();
    let raw_token = minted["token"].as_str().unwrap().to_string();
    assert!(raw_token.starts_with("pat_"));

    // Bearer token authenticates /api/auth/me without cookies (including case-insensitive scheme)
    let bearer_me = bare_client
        .get(format!("{base_url}/api/auth/me"))
        .header(AUTHORIZATION, format!("BEARER {raw_token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(bearer_me.status(), StatusCode::OK);
    let bearer_user: Value = bearer_me.json().await.unwrap();
    assert_eq!(bearer_user["email"], "alice@example.com");

    // Unauthenticated /api/auth/me returns 401
    let unauth_me = bare_client
        .get(format!("{base_url}/api/auth/me"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth_me.status(), StatusCode::UNAUTHORIZED);

    // Logout rejects Authorization headers (403) and preserves any active browser session
    let bearer_logout = client_a
        .post(format!("{base_url}/api/auth/logout"))
        .header(ORIGIN, &base_url)
        .header(AUTHORIZATION, format!("Bearer {raw_token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(bearer_logout.status(), StatusCode::FORBIDDEN);

    let still_logged_in = client_a
        .get(format!("{base_url}/api/auth/me"))
        .send()
        .await
        .unwrap();
    assert_eq!(still_logged_in.status(), StatusCode::OK);

    // Token listing returns metadata + updated lastUsedAt, never the raw token
    let list_tok: Vec<Value> = client_a
        .get(format!("{base_url}/api/tokens"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list_tok.len(), 1);
    assert!(list_tok[0].get("token").is_none());
    assert!(list_tok[0]["lastUsedAt"].is_string());

    // Bearer token cannot mint another token (SessionUser required -> 403 Forbidden)
    let bearer_mint = bare_client
        .post(format!("{base_url}/api/tokens"))
        .header(AUTHORIZATION, format!("Bearer {raw_token}"))
        .json(&json!({ "name": "escalate" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bearer_mint.status(), StatusCode::FORBIDDEN);

    // Invalid Authorization header must NOT fall back to a valid session cookie
    let bad_bearer_with_cookie = client_a
        .get(format!("{base_url}/api/auth/me"))
        .header(AUTHORIZATION, "Bearer pat_invalid_token")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_bearer_with_cookie.status(), StatusCode::UNAUTHORIZED);

    // User B cannot delete User A's personal access token
    let wrong_owner_del = client_b
        .delete(format!("{base_url}/api/tokens/{token_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_owner_del.status(), StatusCode::NOT_FOUND);

    // User A revokes token; subsequent bearer call fails
    let owner_del = client_a
        .delete(format!("{base_url}/api/tokens/{token_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(owner_del.status(), StatusCode::NO_CONTENT);

    let revoked_me = bare_client
        .get(format!("{base_url}/api/auth/me"))
        .header(AUTHORIZATION, format!("Bearer {raw_token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(revoked_me.status(), StatusCode::UNAUTHORIZED);

    // 6. Sliding session renewal extends DB expiry and re-emits Set-Cookie
    sqlx::query("UPDATE sessions SET expires_at = now() + interval '5 days'")
        .execute(&tdb.pool)
        .await
        .unwrap();

    let login_fresh = bare_client
        .post(format!("{base_url}/api/auth/login"))
        .json(&json!({
            "email": "alice@example.com",
            "password": "very-strong-passphrase"
        }))
        .send()
        .await
        .unwrap();
    let set_cookie = login_fresh
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    assert!(set_cookie.starts_with("rust_home_server_session="));

    sqlx::query("UPDATE sessions SET expires_at = now() + interval '5 days'")
        .execute(&tdb.pool)
        .await
        .unwrap();

    let renewed_resp = bare_client
        .get(format!("{base_url}/api/auth/me"))
        .header(COOKIE, &set_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(renewed_resp.status(), StatusCode::OK);
    assert!(
        renewed_resp.headers().get("set-cookie").is_some(),
        "sliding renewal must refresh Set-Cookie when <15 days remain"
    );

    tdb.teardown().await;
}

#[tokio::test]
async fn cloudflare_access_auth_provisioning_and_logout_flow() {
    use base64::Engine as _;
    use rsa::RsaPrivateKey;
    use rsa::pkcs8::EncodePrivateKey;
    use rsa::traits::PublicKeyParts;

    let Some(tdb) = TestDb::setup().await else {
        return;
    };

    let team_domain = "https://household.cloudflareaccess.com";
    let aud = "test-cf-aud";
    let kid = "cf-test-key";

    let mut rng = rsa::rand_core::OsRng;
    let priv_key = RsaPrivateKey::new(&mut rng, 2048).expect("generate RSA key");
    let pem = priv_key
        .to_pkcs8_pem(rsa::pkcs8::LineEnding::LF)
        .expect("encode PEM");
    let encoding_key =
        jsonwebtoken::EncodingKey::from_rsa_pem(pem.as_bytes()).expect("encoding key");
    let n = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(priv_key.n().to_bytes_be());
    let e = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(priv_key.e().to_bytes_be());
    let jwks: jsonwebtoken::jwk::JwkSet = serde_json::from_value(json!({
        "keys": [{
            "kty": "RSA",
            "alg": "RS256",
            "use": "sig",
            "kid": kid,
            "n": n,
            "e": e,
        }]
    }))
    .expect("parse JwkSet");

    let sign_jwt = |email: &str| {
        let now = chrono::Utc::now().timestamp();
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
        header.kid = Some(kid.to_string());
        jsonwebtoken::encode(
            &header,
            &json!({
                "email": email,
                "iss": team_domain,
                "aud": [aud],
                "exp": now + 300,
                "nbf": now - 10,
            }),
            &encoding_key,
        )
        .expect("sign CF Access JWT")
    };

    let household_dir = tempfile::tempdir().expect("household tempdir");
    let png_b64 = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\ncf-avatar");
    let yaml_path = household_dir.path().join("users.yaml");
    std::fs::write(
        &yaml_path,
        format!(
            "users:\n  alice@example.com:\n    name: Alice Household\n    avatar: \"data:image/png;base64,{png_b64}\"\n"
        ),
    )
    .unwrap();

    let cf_auth = rust_home_server::auth::CfAccessAuth::with_jwks(
        rust_home_server::config::CfAccessConfig {
            team_domain: team_domain.to_string(),
            aud: aud.to_string(),
        },
        jwks,
    );
    let state = AppState {
        cf_access: Some(cf_auth),
        household: Some(rust_home_server::household::HouseholdProfiles::new(
            yaml_path.clone(),
        )),
        ..AppState::new(tdb.pool.clone())
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, build_router(state)).await.unwrap();
    });
    let base_url = format!("http://{addr}");
    let client = reqwest::Client::new();

    let app_info: Value = client
        .get(format!("{base_url}/api/app"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        app_info,
        json!({ "registrationOpen": true, "cloudflareAccessEnabled": true, "forwardAuthEnabled": false, "uploadsEnabled": false })
    );

    // Pre-existing password-backed user links by email (case-insensitively) without losing
    // their display name or password login.
    let existing_reg = client
        .post(format!("{base_url}/api/auth/register"))
        .json(&json!({
            "email": "carol@example.com",
            "password": "carol-strong-passphrase",
            "name": "Carol Custom"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(existing_reg.status(), StatusCode::CREATED);
    let carol_local: Value = existing_reg.json().await.unwrap();

    let carol_jwt = sign_jwt("Carol@Example.com");
    let carol_cf: Value = client
        .get(format!("{base_url}/api/auth/me"))
        .header("Cf-Access-Jwt-Assertion", &carol_jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(carol_cf["id"], carol_local["id"]);
    assert_eq!(carol_cf["name"], "Carol Custom");

    let carol_relogin = client
        .post(format!("{base_url}/api/auth/login"))
        .json(&json!({
            "email": "carol@example.com",
            "password": "carol-strong-passphrase"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(carol_relogin.status(), StatusCode::OK);

    // Race two concurrent first requests to verify ON CONFLICT auto-provisioning
    let jwt = sign_jwt("Alice@Example.com");
    let req1 = client
        .get(format!("{base_url}/api/auth/me"))
        .header("Cf-Access-Jwt-Assertion", &jwt)
        .send();
    let req2 = client
        .get(format!("{base_url}/api/auth/me"))
        .header("Cf-Access-Jwt-Assertion", &jwt)
        .send();
    let (r1, r2) = tokio::join!(req1, req2);
    let r1 = r1.unwrap();
    let r2 = r2.unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    assert_eq!(r2.status(), StatusCode::OK);
    let u1: Value = r1.json().await.unwrap();
    let u2: Value = r2.json().await.unwrap();
    assert_eq!(u1["id"], u2["id"]);
    assert_eq!(u1["email"], "alice@example.com");
    assert_eq!(u1["name"], "Alice Household");
    let alice_id = u1["id"].as_str().expect("alice id");
    assert!(
        u1["avatarUrl"]
            .as_str()
            .is_some_and(|url| url.starts_with(&format!("/api/users/{alice_id}/avatar")))
    );
    let stored_alice_name = sqlx::query_scalar::<_, String>("SELECT name FROM users WHERE id = $1")
        .bind(Uuid::parse_str(alice_id).unwrap())
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
    assert_eq!(stored_alice_name, "Alice Household");

    // CF Access user can mint a PAT via SessionUser and Bearer PAT takes precedence over CF JWT
    let minted: Value = client
        .post(format!("{base_url}/api/tokens"))
        .header("Cf-Access-Jwt-Assertion", &jwt)
        .json(&json!({ "name": "cf-mcp" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pat = minted["token"].as_str().expect("minted PAT");
    let other_jwt = sign_jwt("bob@example.com");
    let bearer_me: Value = client
        .get(format!("{base_url}/api/auth/me"))
        .header("Authorization", format!("Bearer {pat}"))
        .header("Cf-Access-Jwt-Assertion", &other_jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bearer_me["email"], "alice@example.com");

    // Logout with CF Access JWT returns 200 with Cloudflare logoutUrl
    let cf_logout = client
        .post(format!("{base_url}/api/auth/logout"))
        .header("Cf-Access-Jwt-Assertion", &jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(cf_logout.status(), StatusCode::OK);
    let cf_logout_body: Value = cf_logout.json().await.unwrap();
    assert_eq!(
        cf_logout_body,
        json!({ "logoutUrl": "/cdn-cgi/access/logout" })
    );

    // Logout without CF Access JWT returns 200 with logoutUrl: null
    let plain_logout = client
        .post(format!("{base_url}/api/auth/logout"))
        .send()
        .await
        .unwrap();
    assert_eq!(plain_logout.status(), StatusCode::OK);
    let plain_logout_body: Value = plain_logout.json().await.unwrap();
    assert_eq!(plain_logout_body, json!({ "logoutUrl": null }));

    // Local login and registration are rejected while Cloudflare Access credentials are present
    let conflict_login = client
        .post(format!("{base_url}/api/auth/login"))
        .header("Cf-Access-Jwt-Assertion", &jwt)
        .json(&json!({
            "email": "bob@example.com",
            "password": "bob-strong-passphrase"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict_login.status(), StatusCode::CONFLICT);
    assert!(conflict_login.headers().get("set-cookie").is_none());

    let conflict_login_cookie = client
        .post(format!("{base_url}/api/auth/login"))
        .header(COOKIE, format!("CF_Authorization={jwt}"))
        .json(&json!({
            "email": "bob@example.com",
            "password": "bob-strong-passphrase"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict_login_cookie.status(), StatusCode::CONFLICT);

    let conflict_register = client
        .post(format!("{base_url}/api/auth/register"))
        .header("Cf-Access-Jwt-Assertion", &jwt)
        .json(&json!({
            "email": "bob@example.com",
            "password": "bob-strong-passphrase"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict_register.status(), StatusCode::CONFLICT);
    assert!(conflict_register.headers().get("set-cookie").is_none());

    // Passwordless CF-provisioned user cannot sign in locally without a password
    let passwordless_login = client
        .post(format!("{base_url}/api/auth/login"))
        .json(&json!({
            "email": "alice@example.com",
            "password": "any-attempted-password"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(passwordless_login.status(), StatusCode::UNAUTHORIZED);
    assert!(passwordless_login.headers().get("set-cookie").is_none());

    // Cookie-only CF_Authorization authenticates browser requests
    let cookie_me = client
        .get(format!("{base_url}/api/auth/me"))
        .header(COOKIE, format!("CF_Authorization={jwt}"))
        .send()
        .await
        .unwrap();
    assert_eq!(cookie_me.status(), StatusCode::OK);
    let cookie_user: Value = cookie_me.json().await.unwrap();
    assert_eq!(cookie_user["email"], "alice@example.com");

    // Subsequent CF authentication reflects manifest updates without rewriting the stored DB name
    std::fs::write(
        &yaml_path,
        "users:\n  alice@example.com:\n    name: Alice Updated\n",
    )
    .unwrap();
    let updated_cf_me: Value = client
        .get(format!("{base_url}/api/auth/me"))
        .header("Cf-Access-Jwt-Assertion", &jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(updated_cf_me["name"], "Alice Updated");
    assert!(updated_cf_me["avatarUrl"].is_null());
    let stored_alice_name_after =
        sqlx::query_scalar::<_, String>("SELECT name FROM users WHERE id = $1")
            .bind(Uuid::parse_str(alice_id).unwrap())
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(stored_alice_name_after, "Alice Household");

    // Invalid CF JWT must not fall back to a valid local session cookie
    let local_session = rust_home_server::auth::create_session(
        &tdb.pool,
        Uuid::parse_str(u1["id"].as_str().unwrap()).unwrap(),
    )
    .await
    .unwrap();
    let bad_cf_with_session = client
        .get(format!("{base_url}/api/auth/me"))
        .header(
            COOKIE,
            format!(
                "{}={local_session}",
                rust_home_server::AppMeta::DEFAULT.session_cookie
            ),
        )
        .header("Cf-Access-Jwt-Assertion", "not-a-valid-jwt")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_cf_with_session.status(), StatusCode::UNAUTHORIZED);

    tdb.teardown().await;
}

#[tokio::test]
async fn household_profiles_override_name_and_serve_authenticated_avatars() {
    use base64::Engine as _;

    let Some(tdb) = TestDb::setup().await else {
        return;
    };

    let household_dir = tempfile::tempdir().expect("household tempdir");
    let png_bytes = b"\x89PNG\r\n\x1a\nhousehold-avatar";
    let png_b64 = base64::engine::general_purpose::STANDARD.encode(png_bytes);
    let yaml_path = household_dir.path().join("users.yaml");
    std::fs::write(
        &yaml_path,
        format!(
            "users:\n  alice@example.com:\n    name: Alice Smith\n    avatar: \"data:image/png;base64,{png_b64}\"\n"
        ),
    )
    .unwrap();

    let state = AppState {
        household: Some(rust_home_server::household::HouseholdProfiles::new(
            yaml_path.clone(),
        )),
        ..AppState::new(tdb.pool.clone())
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, build_router(state)).await.unwrap();
    });
    let base_url = format!("http://{addr}");

    let authed = reqwest::Client::builder()
        .cookie_store(true)
        .build()
        .unwrap();
    let anon = reqwest::Client::new();

    let reg = authed
        .post(format!("{base_url}/api/auth/register"))
        .json(&json!({
            "email": "alice@example.com",
            "password": "very-strong-passphrase"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(reg.status(), StatusCode::CREATED);
    let user: Value = reg.json().await.unwrap();
    let user_id = user["id"].as_str().expect("user id");
    assert_eq!(user["name"], "Alice Smith");
    let avatar_url = user["avatarUrl"].as_str().expect("avatarUrl");
    assert!(avatar_url.starts_with(&format!("/api/users/{user_id}/avatar")));

    // Password login also returns hydrated household name and avatarUrl
    let login_resp = anon
        .post(format!("{base_url}/api/auth/login"))
        .json(&json!({
            "email": "alice@example.com",
            "password": "very-strong-passphrase"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(login_resp.status(), StatusCode::OK);
    let login_user: Value = login_resp.json().await.unwrap();
    assert_eq!(login_user["name"], "Alice Smith");
    assert_eq!(login_user["avatarUrl"], avatar_url);

    // Unauthenticated callers cannot fetch avatars
    let unauth_resp = anon
        .get(format!("{base_url}{avatar_url}"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth_resp.status(), StatusCode::UNAUTHORIZED);

    // Authenticated callers receive the avatar image with nosniff header
    let avatar_resp = authed
        .get(format!("{base_url}{avatar_url}"))
        .send()
        .await
        .unwrap();
    assert_eq!(avatar_resp.status(), StatusCode::OK);
    assert_eq!(
        avatar_resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    assert_eq!(
        avatar_resp
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private, max-age=3600")
    );
    assert_eq!(
        avatar_resp
            .headers()
            .get(reqwest::header::X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(avatar_resp.bytes().await.unwrap().as_ref(), png_bytes);

    // Bearer tokens also receive hydrated household profiles and can fetch avatars
    let tok_resp = authed
        .post(format!("{base_url}/api/tokens"))
        .json(&json!({ "name": "household-pat" }))
        .send()
        .await
        .unwrap();
    assert_eq!(tok_resp.status(), StatusCode::CREATED);
    let tok_body: Value = tok_resp.json().await.unwrap();
    let bearer = format!("Bearer {}", tok_body["token"].as_str().unwrap());

    let pat_me = anon
        .get(format!("{base_url}/api/auth/me"))
        .header(reqwest::header::AUTHORIZATION, &bearer)
        .send()
        .await
        .unwrap();
    assert_eq!(pat_me.status(), StatusCode::OK);
    let pat_user: Value = pat_me.json().await.unwrap();
    assert_eq!(pat_user["name"], "Alice Smith");
    assert_eq!(pat_user["avatarUrl"], avatar_url);

    let pat_avatar = anon
        .get(format!("{base_url}{avatar_url}"))
        .header(reqwest::header::AUTHORIZATION, &bearer)
        .send()
        .await
        .unwrap();
    assert_eq!(pat_avatar.status(), StatusCode::OK);
    assert_eq!(pat_avatar.bytes().await.unwrap().as_ref(), png_bytes);

    // Updating users.yaml hot-reloads on /api/auth/me without changing the DB row
    std::fs::write(
        &yaml_path,
        "users:\n  alice@example.com:\n    name: Allie\n",
    )
    .unwrap();
    let me_resp = authed
        .get(format!("{base_url}/api/auth/me"))
        .send()
        .await
        .unwrap();
    assert_eq!(me_resp.status(), StatusCode::OK);
    let me_user: Value = me_resp.json().await.unwrap();
    assert_eq!(me_user["name"], "Allie");
    assert!(me_user["avatarUrl"].is_null());

    // Previously issued avatar URL now returns 404 after removal
    let removed_avatar_resp = authed
        .get(format!("{base_url}{avatar_url}"))
        .send()
        .await
        .unwrap();
    assert_eq!(removed_avatar_resp.status(), StatusCode::NOT_FOUND);

    let stored_name = sqlx::query_scalar::<_, String>("SELECT name FROM users WHERE id = $1")
        .bind(uuid::Uuid::parse_str(user_id).unwrap())
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
    assert_eq!(stored_name, "Alice Smith");

    tdb.teardown().await;
}

#[tokio::test]
async fn idempotency_middleware_dedupes_replays_scopes_users_and_skips_retryable_errors() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Json;
    use axum::routing::post;

    let Some(tdb) = TestDb::setup().await else {
        return;
    };

    let state = AppState::new(tdb.pool.clone());

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_route = Arc::clone(&calls);

    let composed = routes::core_openapi_router(&state.meta, state.upload_body_limit()).route(
        "/api/test-items",
        post(
            move |rust_home_server::auth::AuthenticatedUser(user): rust_home_server::auth::AuthenticatedUser,
                  Json(body): Json<Value>| {
                let calls = Arc::clone(&calls_for_route);
                async move {
                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    let mode = body["mode"].as_str().unwrap_or("ok");
                    if mode == "panic" {
                        panic!("simulated handler panic after partial work");
                    }
                    if mode == "slow_ok" {
                        tokio::time::sleep(Duration::from_millis(120)).await;
                    }
                    let status = match mode {
                        "conflict" => axum::http::StatusCode::CONFLICT,
                        "rate_limit" => axum::http::StatusCode::TOO_MANY_REQUESTS,
                        "server_error" => axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        _ => axum::http::StatusCode::CREATED,
                    };
                    (
                        status,
                        Json(json!({
                            "call": n,
                            "userId": user.id,
                            "title": body["title"],
                        })),
                    )
                }
            },
        ),
    );
    let app = routes::finalize_router(composed, state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let base_url = format!("http://{addr}");

    let user_a = reqwest::Client::builder()
        .cookie_store(true)
        .build()
        .unwrap();
    let user_b = reqwest::Client::builder()
        .cookie_store(true)
        .build()
        .unwrap();

    for (client, email) in [(&user_a, "alice@example.com"), (&user_b, "bob@example.com")] {
        let reg = client
            .post(format!("{base_url}/api/auth/register"))
            .json(&json!({ "email": email, "password": "very-strong-passphrase" }))
            .send()
            .await
            .unwrap();
        assert_eq!(reg.status(), StatusCode::CREATED);
    }

    // 1. First request executes handler; replay with same key returns cached response without re-running.
    let key1 = "mut-key-1";
    let first = user_a
        .post(format!("{base_url}/api/test-items"))
        .header("Idempotency-Key", key1)
        .json(&json!({ "title": "Buy milk" }))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::CREATED);
    assert!(first.headers().get("idempotency-replayed").is_none());
    let first_json: Value = first.json().await.unwrap();
    assert_eq!(first_json["call"], 1);

    let replay = user_a
        .post(format!("{base_url}/api/test-items"))
        .header("Idempotency-Key", key1)
        .json(&json!({ "title": "Buy milk" }))
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::CREATED);
    assert_eq!(
        replay
            .headers()
            .get("idempotency-replayed")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    let replay_json: Value = replay.json().await.unwrap();
    assert_eq!(replay_json, first_json);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 2. Reusing the same key with a different payload returns 422 without invoking the handler.
    let mismatch = user_a
        .post(format!("{base_url}/api/test-items"))
        .header("Idempotency-Key", key1)
        .json(&json!({ "title": "Buy eggs" }))
        .send()
        .await
        .unwrap();
    assert_eq!(mismatch.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 3. Another user using the same key runs independently (user-scoped).
    let bob_resp = user_b
        .post(format!("{base_url}/api/test-items"))
        .header("Idempotency-Key", key1)
        .json(&json!({ "title": "Buy milk" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bob_resp.status(), StatusCode::CREATED);
    let bob_json: Value = bob_resp.json().await.unwrap();
    assert_eq!(bob_json["call"], 2);
    assert_ne!(bob_json["userId"], first_json["userId"]);

    // 4. 500 and 429 are NOT cached; retrying with the same key executes again.
    let key_500 = "mut-key-500";
    let err_500 = user_a
        .post(format!("{base_url}/api/test-items"))
        .header("Idempotency-Key", key_500)
        .json(&json!({ "mode": "server_error", "title": "Flaky" }))
        .send()
        .await
        .unwrap();
    assert_eq!(err_500.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let retry_500 = user_a
        .post(format!("{base_url}/api/test-items"))
        .header("Idempotency-Key", key_500)
        .json(&json!({ "mode": "ok", "title": "Flaky" }))
        .send()
        .await
        .unwrap();
    assert_eq!(retry_500.status(), StatusCode::CREATED);

    let key_429 = "mut-key-429";
    let err_429 = user_a
        .post(format!("{base_url}/api/test-items"))
        .header("Idempotency-Key", key_429)
        .json(&json!({ "mode": "rate_limit", "title": "Burst" }))
        .send()
        .await
        .unwrap();
    assert_eq!(err_429.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry_429 = user_a
        .post(format!("{base_url}/api/test-items"))
        .header("Idempotency-Key", key_429)
        .json(&json!({ "mode": "ok", "title": "Burst" }))
        .send()
        .await
        .unwrap();
    assert_eq!(retry_429.status(), StatusCode::CREATED);

    // 5. 409 Conflict IS cached for the same key, while retrying with a new key runs the handler again.
    let key_409 = "mut-key-409";
    let calls_before_409 = calls.load(Ordering::SeqCst);
    let first_409 = user_a
        .post(format!("{base_url}/api/test-items"))
        .header("Idempotency-Key", key_409)
        .json(&json!({ "mode": "conflict", "title": "Stale" }))
        .send()
        .await
        .unwrap();
    assert_eq!(first_409.status(), StatusCode::CONFLICT);
    let replay_409 = user_a
        .post(format!("{base_url}/api/test-items"))
        .header("Idempotency-Key", key_409)
        .json(&json!({ "mode": "conflict", "title": "Stale" }))
        .send()
        .await
        .unwrap();
    assert_eq!(replay_409.status(), StatusCode::CONFLICT);
    assert_eq!(calls.load(Ordering::SeqCst), calls_before_409 + 1);

    let retry_new_key = user_a
        .post(format!("{base_url}/api/test-items"))
        .header("Idempotency-Key", "mut-key-409-retry")
        .json(&json!({ "mode": "ok", "title": "Stale" }))
        .send()
        .await
        .unwrap();
    assert_eq!(retry_new_key.status(), StatusCode::CREATED);
    assert_eq!(calls.load(Ordering::SeqCst), calls_before_409 + 2);

    // 6. Cross-site CSRF check runs BEFORE idempotency middleware and does not insert a key row.
    let csrf_resp = user_a
        .post(format!("{base_url}/api/test-items"))
        .header("Sec-Fetch-Site", "cross-site")
        .header("Idempotency-Key", "mut-key-csrf")
        .json(&json!({ "title": "Evil" }))
        .send()
        .await
        .unwrap();
    assert_eq!(csrf_resp.status(), StatusCode::FORBIDDEN);
    let csrf_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM idempotency_keys WHERE key = 'mut-key-csrf'")
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(csrf_rows, 0);

    // 7. Mismatched X-Expected-User-Id rejects with 409 + x-user-mismatch before running handler.
    let wrong_user_calls_before = calls.load(Ordering::SeqCst);
    let wrong_user_resp = user_b
        .post(format!("{base_url}/api/test-items"))
        .header("Idempotency-Key", "mut-key-wrong-user")
        .header("X-Expected-User-Id", first_json["userId"].as_str().unwrap())
        .json(&json!({ "title": "Cross-user leak" }))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_user_resp.status(), StatusCode::CONFLICT);
    assert_eq!(
        wrong_user_resp
            .headers()
            .get("x-user-mismatch")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    assert_eq!(calls.load(Ordering::SeqCst), wrong_user_calls_before);

    // 8. Client disconnect mid-flight still finishes the spawned handler and caches the receipt.
    let calls_before_drop = calls.load(Ordering::SeqCst);
    let key_drop = "mut-key-disconnect";
    let drop_res = user_a
        .post(format!("{base_url}/api/test-items"))
        .header("Idempotency-Key", key_drop)
        .timeout(Duration::from_millis(25))
        .json(&json!({ "mode": "slow_ok", "title": "Dropped socket" }))
        .send()
        .await;
    assert!(
        drop_res.is_err(),
        "client should time out before slow handler completes"
    );

    tokio::time::sleep(Duration::from_millis(200)).await;
    let retry_after_drop = user_a
        .post(format!("{base_url}/api/test-items"))
        .header("Idempotency-Key", key_drop)
        .json(&json!({ "mode": "slow_ok", "title": "Dropped socket" }))
        .send()
        .await
        .unwrap();
    assert_eq!(retry_after_drop.status(), StatusCode::CREATED);
    assert_eq!(
        retry_after_drop
            .headers()
            .get("idempotency-replayed")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );
    assert_eq!(calls.load(Ordering::SeqCst), calls_before_drop + 1);

    // 9. Stale in-flight and panicked claims are never reclaimed as fresh work (return 409 Conflict).
    let alice_id = Uuid::parse_str(first_json["userId"].as_str().unwrap()).unwrap();
    let stale_payload = serde_json::to_vec(&json!({ "title": "Lost receipt" })).unwrap();
    let mut stale_hasher = <sha2::Sha256 as sha2::Digest>::new();
    sha2::Digest::update(&mut stale_hasher, b"POST\n/api/test-items\n");
    sha2::Digest::update(&mut stale_hasher, &stale_payload);
    let stale_hash = sha2::Digest::finalize(stale_hasher).to_vec();

    sqlx::query(
        r#"
        INSERT INTO idempotency_keys (user_id, key, claim_token, method, path, request_hash, created_at)
        VALUES ($1, 'mut-key-stale-indeterminate', $2, 'POST', '/api/test-items', $3, now() - interval '10 minutes')
        "#,
    )
    .bind(alice_id)
    .bind(Uuid::new_v4())
    .bind(&stale_hash)
    .execute(&tdb.pool)
    .await
    .unwrap();

    let calls_before_stale = calls.load(Ordering::SeqCst);
    let stale_replay = user_a
        .post(format!("{base_url}/api/test-items"))
        .header("Idempotency-Key", "mut-key-stale-indeterminate")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(stale_payload)
        .send()
        .await
        .unwrap();
    assert_eq!(stale_replay.status(), StatusCode::CONFLICT);
    assert_eq!(
        stale_replay
            .headers()
            .get("idempotency-outcome")
            .and_then(|v| v.to_str().ok()),
        Some("indeterminate")
    );
    assert_eq!(calls.load(Ordering::SeqCst), calls_before_stale);

    let key_panic = "mut-key-panic";
    let calls_before_panic = calls.load(Ordering::SeqCst);
    let panic_resp = user_a
        .post(format!("{base_url}/api/test-items"))
        .header("Idempotency-Key", key_panic)
        .json(&json!({ "mode": "panic", "title": "Crash" }))
        .send()
        .await
        .unwrap();
    assert_eq!(panic_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(calls.load(Ordering::SeqCst), calls_before_panic + 1);

    let panic_replay = user_a
        .post(format!("{base_url}/api/test-items"))
        .header("Idempotency-Key", key_panic)
        .json(&json!({ "mode": "panic", "title": "Crash" }))
        .send()
        .await
        .unwrap();
    assert_eq!(panic_replay.status(), StatusCode::CONFLICT);
    assert_eq!(
        panic_replay
            .headers()
            .get("idempotency-outcome")
            .and_then(|v| v.to_str().ok()),
        Some("indeterminate")
    );
    assert_eq!(calls.load(Ordering::SeqCst), calls_before_panic + 1);

    // 10. GET /api/auth/reauth redirects back to / without following redirects.
    let no_redirect = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let reauth_resp = no_redirect
        .get(format!("{base_url}/api/auth/reauth"))
        .send()
        .await
        .unwrap();
    assert_eq!(reauth_resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        reauth_resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("/")
    );

    tdb.teardown().await;
}

#[tokio::test]
async fn forward_auth_provisioning_isolation_and_cf_access_portability() {
    use base64::Engine as _;
    use rsa::RsaPrivateKey;
    use rsa::pkcs8::EncodePrivateKey;
    use rsa::traits::PublicKeyParts;

    let Some(tdb) = TestDb::setup().await else {
        return;
    };

    let household_dir = tempfile::tempdir().expect("household tempdir");
    let png_b64 = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nfa-avatar");
    let yaml_path = household_dir.path().join("users.yaml");
    std::fs::write(
        &yaml_path,
        format!(
            "users:\n  alice@example.com:\n    name: Alice Household\n    avatar: \"data:image/png;base64,{png_b64}\"\n"
        ),
    )
    .unwrap();

    let secret = "forward-auth-shared-secret-0123456789abcdef";
    let fa_state = AppState {
        forward_auth: Some(rust_home_server::auth::ForwardAuth::new(
            rust_home_server::config::ForwardAuthConfig {
                secret: secret.to_string(),
            },
        )),
        household: Some(rust_home_server::household::HouseholdProfiles::new(
            yaml_path.clone(),
        )),
        ..AppState::new(tdb.pool.clone())
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, build_router(fa_state)).await.unwrap();
    });
    let base_url = format!("http://{addr}");
    let client = reqwest::Client::new();

    // 1. /api/app advertises forwardAuthEnabled=true and registrationOpen=false.
    let app_info: Value = client
        .get(format!("{base_url}/api/app"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        app_info,
        json!({ "registrationOpen": false, "cloudflareAccessEnabled": false, "forwardAuthEnabled": true, "uploadsEnabled": false })
    );

    // 2. Local password login and register are rejected with 409 Conflict.
    let reg_resp = client
        .post(format!("{base_url}/api/auth/register"))
        .json(&json!({ "email": "bob@example.com", "password": "strong-password-123" }))
        .send()
        .await
        .unwrap();
    assert_eq!(reg_resp.status(), StatusCode::CONFLICT);

    let login_resp = client
        .post(format!("{base_url}/api/auth/login"))
        .json(&json!({ "email": "bob@example.com", "password": "strong-password-123" }))
        .send()
        .await
        .unwrap();
    assert_eq!(login_resp.status(), StatusCode::CONFLICT);

    // 3. Spoofed email header without secret or with wrong secret fails closed (401).
    let no_secret = client
        .get(format!("{base_url}/api/auth/me"))
        .header("X-Auth-Request-Email", "alice@example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(no_secret.status(), StatusCode::UNAUTHORIZED);

    let bad_secret = client
        .get(format!("{base_url}/api/auth/me"))
        .header("X-Auth-Request-Email", "alice@example.com")
        .header(
            "X-Forward-Auth-Secret",
            "wrong-secret-value-000000000000000",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(bad_secret.status(), StatusCode::UNAUTHORIZED);

    // 4. Concurrent first requests auto-provision a single user with household profile.
    let req1 = client
        .get(format!("{base_url}/api/auth/me"))
        .header("X-Auth-Request-Email", "Alice@Example.com")
        .header("X-Forward-Auth-Secret", secret)
        .send();
    let req2 = client
        .get(format!("{base_url}/api/auth/me"))
        .header("X-Auth-Request-Email", "Alice@Example.com")
        .header("X-Forward-Auth-Secret", secret)
        .send();
    let (r1, r2) = tokio::join!(req1, req2);
    let r1 = r1.unwrap();
    let r2 = r2.unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    assert_eq!(r2.status(), StatusCode::OK);
    let u1: Value = r1.json().await.unwrap();
    let u2: Value = r2.json().await.unwrap();
    assert_eq!(u1["id"], u2["id"]);
    assert_eq!(u1["email"], "alice@example.com");
    assert_eq!(u1["name"], "Alice Household");
    let alice_id = Uuid::parse_str(u1["id"].as_str().unwrap()).unwrap();

    // 5. Fail-closed: a valid local session cookie does NOT bypass missing proxy headers.
    let raw_session = rust_home_server::auth::create_session(&tdb.pool, alice_id)
        .await
        .unwrap();
    let cookie_only = client
        .get(format!("{base_url}/api/auth/me"))
        .header(
            reqwest::header::COOKIE,
            format!(
                "{}={raw_session}",
                rust_home_server::AppMeta::DEFAULT.session_cookie
            ),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(cookie_only.status(), StatusCode::UNAUTHORIZED);

    // 6. SessionUser allows PAT minting; Bearer PAT authenticates AuthenticatedUser without
    // proxy headers and is rejected with 403 on SessionUser endpoints.
    let minted: Value = client
        .post(format!("{base_url}/api/tokens"))
        .header("X-Auth-Request-Email", "alice@example.com")
        .header("X-Forward-Auth-Secret", secret)
        .json(&json!({ "name": "lan-mcp" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pat = minted["token"].as_str().unwrap();

    let pat_me: Value = client
        .get(format!("{base_url}/api/auth/me"))
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {pat}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pat_me["id"], u1["id"]);

    let pat_tokens = client
        .get(format!("{base_url}/api/tokens"))
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {pat}"))
        .send()
        .await
        .unwrap();
    assert_eq!(pat_tokens.status(), StatusCode::FORBIDDEN);

    // 7. POST /api/auth/logout returns /oauth2/sign_out.
    let logout_resp: Value = client
        .post(format!("{base_url}/api/auth/logout"))
        .header("X-Auth-Request-Email", "alice@example.com")
        .header("X-Forward-Auth-Secret", secret)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(logout_resp, json!({ "logoutUrl": "/oauth2/sign_out" }));

    // 8. Switching the same DB to Cloudflare Access resolves to the exact same users.id row.
    let team_domain = "https://household.cloudflareaccess.com";
    let aud = "test-portability-aud";
    let kid = "cf-port-key";
    let mut rng = rsa::rand_core::OsRng;
    let priv_key = RsaPrivateKey::new(&mut rng, 2048).expect("generate RSA key");
    let pem = priv_key
        .to_pkcs8_pem(rsa::pkcs8::LineEnding::LF)
        .expect("encode PEM");
    let encoding_key =
        jsonwebtoken::EncodingKey::from_rsa_pem(pem.as_bytes()).expect("encoding key");
    let n = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(priv_key.n().to_bytes_be());
    let e = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(priv_key.e().to_bytes_be());
    let jwks: jsonwebtoken::jwk::JwkSet = serde_json::from_value(json!({
        "keys": [{ "kty": "RSA", "alg": "RS256", "use": "sig", "kid": kid, "n": n, "e": e }]
    }))
    .unwrap();
    let cf_state = AppState {
        cf_access: Some(rust_home_server::auth::CfAccessAuth::with_jwks(
            rust_home_server::config::CfAccessConfig {
                team_domain: team_domain.to_string(),
                aud: aud.to_string(),
            },
            jwks,
        )),
        household: Some(rust_home_server::household::HouseholdProfiles::new(
            yaml_path,
        )),
        ..AppState::new(tdb.pool.clone())
    };
    let cf_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cf_addr = cf_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(cf_listener, build_router(cf_state))
            .await
            .unwrap();
    });
    let now = chrono::Utc::now().timestamp();
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some(kid.to_string());
    let jwt = jsonwebtoken::encode(
        &header,
        &json!({
            "email": "ALICE@EXAMPLE.COM",
            "iss": team_domain,
            "aud": [aud],
            "exp": now + 300,
            "nbf": now - 10,
        }),
        &encoding_key,
    )
    .unwrap();
    let cf_me: Value = client
        .get(format!("http://{cf_addr}/api/auth/me"))
        .header("Cf-Access-Jwt-Assertion", &jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cf_me["id"], u1["id"]);

    tdb.teardown().await;
}

#[tokio::test]
async fn user_timezone_provisioning_and_patch_me() {
    let Some(tdb) = TestDb::setup().await else {
        return;
    };

    // 1. Pre-existing users (omitting timezone on INSERT) default to UTC via the user_timezone migration.
    let legacy_tz: String = sqlx::query_scalar(
        "INSERT INTO users (email, password_hash, name)
         VALUES ('legacy@example.com', NULL, 'Legacy')
         RETURNING timezone",
    )
    .fetch_one(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(legacy_tz, "UTC");

    // DB CHECK constraint rejects empty and 'Local' directly.
    assert!(
        sqlx::query("UPDATE users SET timezone = 'Local' WHERE email = 'legacy@example.com'")
            .execute(&tdb.pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("UPDATE users SET timezone = '   ' WHERE email = 'legacy@example.com'")
            .execute(&tdb.pool)
            .await
            .is_err()
    );

    let dir = tempfile::tempdir().unwrap();
    let yaml_path = dir.path().join("users.yaml");
    std::fs::write(
        &yaml_path,
        "users:\n  household@example.com:\n    name: Household Alice\n    timezone: America/Los_Angeles\n",
    )
    .unwrap();

    // Server with DEFAULT_TIMEZONE=Europe/London and household profile for household@example.com.
    let local_state = AppState {
        household: Some(rust_home_server::household::HouseholdProfiles::new(
            yaml_path.clone(),
        )),
        default_timezone: chrono_tz::Europe::London,
        ..AppState::new(tdb.pool.clone())
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, build_router(local_state))
            .await
            .unwrap();
    });
    let base_url = format!("http://{addr}");
    let client = reqwest::Client::new();

    // 2. Local registration with explicit name still seeds timezone from household profile.
    let reg_hh = client
        .post(format!("{base_url}/api/auth/register"))
        .json(&json!({
            "email": "household@example.com",
            "password": "correct-horse-battery",
            "name": "Self Chosen Name",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(reg_hh.status(), StatusCode::CREATED);
    let hh_cookie = reg_hh
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let hh_user: Value = reg_hh.json().await.unwrap();
    assert_eq!(hh_user["name"], "Household Alice");
    assert_eq!(hh_user["timezone"], "America/Los_Angeles");

    // 3. Local registration without household entry seeds from AppState::default_timezone.
    let reg_plain = client
        .post(format!("{base_url}/api/auth/register"))
        .json(&json!({
            "email": "plain@example.com",
            "password": "correct-horse-battery",
            "name": "Plain User",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(reg_plain.status(), StatusCode::CREATED);
    let plain_cookie = reg_plain
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let plain_user: Value = reg_plain.json().await.unwrap();
    assert_eq!(plain_user["name"], "Plain User");
    assert_eq!(plain_user["timezone"], "Europe/London");

    // Login path also returns stored timezone.
    let login_resp = client
        .post(format!("{base_url}/api/auth/login"))
        .json(&json!({
            "email": "plain@example.com",
            "password": "correct-horse-battery",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(login_resp.status(), StatusCode::OK);
    let login_user: Value = login_resp.json().await.unwrap();
    assert_eq!(login_user["timezone"], "Europe/London");

    // 4. PATCH /api/auth/me updates timezone and name for non-household user, and enforces CSRF.
    let csrf_resp = client
        .patch(format!("{base_url}/api/auth/me"))
        .header(COOKIE, &plain_cookie)
        .header(ORIGIN, "http://evil.example")
        .json(&json!({ "timezone": "Asia/Tokyo" }))
        .send()
        .await
        .unwrap();
    assert_eq!(csrf_resp.status(), StatusCode::FORBIDDEN);

    let patch_plain = client
        .patch(format!("{base_url}/api/auth/me"))
        .header(COOKIE, &plain_cookie)
        .json(&json!({
            "timezone": "Asia/Tokyo",
            "name": "Updated Plain",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(patch_plain.status(), StatusCode::OK);
    let updated_plain: Value = patch_plain.json().await.unwrap();
    assert_eq!(updated_plain["timezone"], "Asia/Tokyo");
    assert_eq!(updated_plain["name"], "Updated Plain");

    // Validation failures return 400 without modifying stored data.
    for bad_body in [
        json!({}),
        json!({ "timezone": "" }),
        json!({ "timezone": "Local" }),
        json!({ "timezone": "Mars/Phobos" }),
        json!({ "name": "   " }),
        json!({ "name": "Bad\nName" }),
    ] {
        let resp = client
            .patch(format!("{base_url}/api/auth/me"))
            .header(COOKIE, &plain_cookie)
            .json(&bad_body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for body {bad_body}"
        );
    }

    // X-Expected-User-Id mismatch returns 409 with X-User-Mismatch: 1 without modifying DB.
    let mismatch_resp = client
        .patch(format!("{base_url}/api/auth/me"))
        .header(COOKIE, &plain_cookie)
        .header("X-Expected-User-Id", Uuid::new_v4().to_string())
        .json(&json!({ "timezone": "UTC" }))
        .send()
        .await
        .unwrap();
    assert_eq!(mismatch_resp.status(), StatusCode::CONFLICT);
    assert_eq!(
        mismatch_resp
            .headers()
            .get("x-user-mismatch")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );

    // 5. Optimistic concurrency via expectedUpdatedAt (including ABA detection).
    let tokyo_updated_at = updated_plain["updatedAt"].as_str().unwrap().to_string();

    // Another client changes Asia/Tokyo -> Europe/London -> Asia/Tokyo (ABA).
    let mid_resp = client
        .patch(format!("{base_url}/api/auth/me"))
        .header(COOKIE, &plain_cookie)
        .json(&json!({ "timezone": "Europe/London" }))
        .send()
        .await
        .unwrap();
    assert_eq!(mid_resp.status(), StatusCode::OK);
    let back_resp = client
        .patch(format!("{base_url}/api/auth/me"))
        .header(COOKIE, &plain_cookie)
        .json(&json!({ "timezone": "Asia/Tokyo" }))
        .send()
        .await
        .unwrap();
    assert_eq!(back_resp.status(), StatusCode::OK);
    let back_user: Value = back_resp.json().await.unwrap();
    let latest_updated_at = back_user["updatedAt"].as_str().unwrap().to_string();
    assert_ne!(latest_updated_at, tokyo_updated_at);

    // Stale expectedUpdatedAt from before the ABA sequence returns 409 Conflict.
    let stale_undo = client
        .patch(format!("{base_url}/api/auth/me"))
        .header(COOKIE, &plain_cookie)
        .json(&json!({
            "timezone": "UTC",
            "expectedUpdatedAt": tokyo_updated_at,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(stale_undo.status(), StatusCode::CONFLICT);

    // Verbatim latest updatedAt succeeds.
    let ok_undo = client
        .patch(format!("{base_url}/api/auth/me"))
        .header(COOKIE, &plain_cookie)
        .json(&json!({
            "timezone": "Europe/London",
            "expectedUpdatedAt": latest_updated_at,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_undo.status(), StatusCode::OK);
    let undone_plain: Value = ok_undo.json().await.unwrap();
    assert_eq!(undone_plain["timezone"], "Europe/London");

    // 6. PAT bearer auth can read and PATCH /api/auth/me.
    let token_resp = client
        .post(format!("{base_url}/api/tokens"))
        .header(COOKIE, &plain_cookie)
        .json(&json!({ "name": "tz-cli" }))
        .send()
        .await
        .unwrap();
    assert_eq!(token_resp.status(), StatusCode::CREATED);
    let token_body: Value = token_resp.json().await.unwrap();
    let pat = token_body["token"].as_str().unwrap();

    let pat_patch = client
        .patch(format!("{base_url}/api/auth/me"))
        .header(AUTHORIZATION, format!("Bearer {pat}"))
        .json(&json!({ "timezone": "America/New_York" }))
        .send()
        .await
        .unwrap();
    assert_eq!(pat_patch.status(), StatusCode::OK);
    let pat_user: Value = pat_patch.json().await.unwrap();
    assert_eq!(pat_user["timezone"], "America/New_York");

    let pat_me: Value = client
        .get(format!("{base_url}/api/auth/me"))
        .header(AUTHORIZATION, format!("Bearer {pat}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pat_me["timezone"], "America/New_York");

    // 7. Household-managed display name rejects explicit name updates (even combined with timezone)
    // with 409 without partially updating timezone; timezone-only PATCH still succeeds.
    let combined_conflict = client
        .patch(format!("{base_url}/api/auth/me"))
        .header(COOKIE, &hh_cookie)
        .json(&json!({
            "name": "Override Attempt",
            "timezone": "Europe/Paris",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(combined_conflict.status(), StatusCode::CONFLICT);

    let after_conflict: Value = client
        .get(format!("{base_url}/api/auth/me"))
        .header(COOKIE, &hh_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after_conflict["timezone"], "America/Los_Angeles");
    assert_eq!(after_conflict["name"], "Household Alice");

    let hh_tz_patch = client
        .patch(format!("{base_url}/api/auth/me"))
        .header(COOKIE, &hh_cookie)
        .json(&json!({ "timezone": "Europe/Paris" }))
        .send()
        .await
        .unwrap();
    assert_eq!(hh_tz_patch.status(), StatusCode::OK);
    let hh_patched: Value = hh_tz_patch.json().await.unwrap();
    assert_eq!(hh_patched["timezone"], "Europe/Paris");
    assert_eq!(hh_patched["name"], "Household Alice");

    // Updating users.yaml timezone later does NOT overwrite the user's saved timezone.
    std::fs::write(
        &yaml_path,
        "users:\n  household@example.com:\n    name: Household Alice\n    timezone: Pacific/Auckland\n  edge@example.com:\n    name: Edge Bob\n    timezone: America/Chicago\n",
    )
    .unwrap();
    let hh_me_after_yaml: Value = client
        .get(format!("{base_url}/api/auth/me"))
        .header(COOKIE, &hh_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hh_me_after_yaml["timezone"], "Europe/Paris");

    // 8. Forward-auth edge provisioning seeds from household profile or falls back to default_timezone.
    let secret = "forward-auth-timezone-secret-0123456789abcdef";
    let fa_state = AppState {
        forward_auth: Some(rust_home_server::auth::ForwardAuth::new(
            rust_home_server::config::ForwardAuthConfig {
                secret: secret.to_string(),
            },
        )),
        household: Some(rust_home_server::household::HouseholdProfiles::new(
            yaml_path,
        )),
        default_timezone: chrono_tz::America::Denver,
        ..AppState::new(tdb.pool.clone())
    };
    let fa_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fa_addr = fa_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(fa_listener, build_router(fa_state))
            .await
            .unwrap();
    });

    let edge_hh: Value = client
        .get(format!("http://{fa_addr}/api/auth/me"))
        .header("X-Forward-Auth-Secret", secret)
        .header("X-Auth-Request-Email", "edge@example.com")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(edge_hh["timezone"], "America/Chicago");

    let edge_default: Value = client
        .get(format!("http://{fa_addr}/api/auth/me"))
        .header("X-Forward-Auth-Secret", secret)
        .header("X-Auth-Request-Email", "newcomer@example.com")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(edge_default["timezone"], "America/Denver");

    tdb.teardown().await;
}

fn build_multipart_body(boundary: &str, parts: &[(&str, Option<&str>, &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    for &(name, filename, data) in parts {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        match filename {
            Some(fname) => body.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"{name}\"; filename=\"{fname}\"\r\n\
                     Content-Type: application/octet-stream\r\n\r\n"
                )
                .as_bytes(),
            ),
            None => body.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
            ),
        }
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

#[tokio::test]
async fn files_disabled_returns_503_and_advertises_uploads_enabled_false() {
    let Some(tdb) = TestDb::setup().await else {
        return;
    };

    let state = AppState::new(tdb.pool.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, build_router(state)).await.unwrap();
    });
    let base_url = format!("http://{addr}");
    let client = reqwest::Client::builder()
        .cookie_store(true)
        .build()
        .unwrap();

    let app_info: Value = client
        .get(format!("{base_url}/api/app"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(app_info["uploadsEnabled"], json!(false));

    let reg = client
        .post(format!("{base_url}/api/auth/register"))
        .json(&json!({
            "email": "disabled-uploads@example.com",
            "password": "very-strong-passphrase"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(reg.status(), StatusCode::CREATED);

    let fake_id = Uuid::new_v4();
    let upload_resp = client
        .post(format!("{base_url}/api/files"))
        .send()
        .await
        .unwrap();
    assert_eq!(upload_resp.status(), StatusCode::SERVICE_UNAVAILABLE);

    let get_resp = client
        .get(format!("{base_url}/api/files/{fake_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(get_resp.status(), StatusCode::SERVICE_UNAVAILABLE);

    let thumb_resp = client
        .get(format!("{base_url}/api/files/{fake_id}/thumbnail"))
        .send()
        .await
        .unwrap();
    assert_eq!(thumb_resp.status(), StatusCode::SERVICE_UNAVAILABLE);

    let del_resp = client
        .delete(format!("{base_url}/api/files/{fake_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::SERVICE_UNAVAILABLE);

    tdb.teardown().await;
}

#[tokio::test]
async fn files_upload_download_thumbnail_delete_isolation_and_limits() {
    let Some(tdb) = TestDb::setup().await else {
        return;
    };

    let upload_dir = tempfile::tempdir().unwrap();
    let max_bytes: usize = 3 * 1024 * 1024; // 3 MiB (> 2 MiB idempotency & Axum default limit)
    let store =
        rust_home_server::files::UploadStore::open_optional(Some(upload_dir.path()), max_bytes)
            .expect("writable temp dir should enable uploads");

    let state = AppState {
        uploads: Some(store),
        ..AppState::new(tdb.pool.clone())
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, build_router(state)).await.unwrap();
    });
    let base_url = format!("http://{addr}");

    let client_a = reqwest::Client::builder()
        .cookie_store(true)
        .build()
        .unwrap();
    let client_b = reqwest::Client::builder()
        .cookie_store(true)
        .build()
        .unwrap();
    let anon = reqwest::Client::new();

    // 1. /api/app advertises uploadsEnabled=true.
    let app_info: Value = anon
        .get(format!("{base_url}/api/app"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(app_info["uploadsEnabled"], json!(true));

    // Unauthenticated requests get 401.
    assert_eq!(
        anon.post(format!("{base_url}/api/files"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Register users A and B.
    for (client, email) in [
        (&client_a, "alice-files@example.com"),
        (&client_b, "bob-files@example.com"),
    ] {
        let reg = client
            .post(format!("{base_url}/api/auth/register"))
            .json(&json!({ "email": email, "password": "very-strong-passphrase" }))
            .send()
            .await
            .unwrap();
        assert_eq!(reg.status(), StatusCode::CREATED);
    }

    // 2. Upload a real PNG image -> hasThumbnail=true, inline download & JPEG thumbnail work.
    let mut png_bytes = Vec::new();
    let png_img = image::RgbImage::from_pixel(640, 320, image::Rgb([10, 120, 220]));
    png_img
        .write_to(
            &mut std::io::Cursor::new(&mut png_bytes),
            image::ImageFormat::Png,
        )
        .unwrap();

    let boundary = "----test-boundary-png";
    let body = build_multipart_body(
        boundary,
        &[("file", Some(r"C:\fakepath\photo.png"), &png_bytes)],
    );
    let upload_resp = client_a
        .post(format!("{base_url}/api/files"))
        .header(
            reqwest::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(upload_resp.status(), StatusCode::CREATED);
    let uploaded: Value = upload_resp.json().await.unwrap();
    let png_id = uploaded["id"].as_str().unwrap().to_string();
    assert_eq!(uploaded["filename"], "photo.png");
    assert_eq!(uploaded["contentType"], "image/png");
    assert_eq!(uploaded["size"], json!(png_bytes.len()));
    assert_eq!(uploaded["hasThumbnail"], json!(true));

    // Download original: exact bytes + private, no-cache + nosniff + inline disposition.
    let dl = client_a
        .get(format!("{base_url}/api/files/{png_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(dl.status(), StatusCode::OK);
    assert_eq!(dl.headers()["content-type"], "image/png");
    assert_eq!(dl.headers()["cache-control"], "private, no-cache");
    assert_eq!(dl.headers()["x-content-type-options"], "nosniff");
    assert!(
        dl.headers()["content-disposition"]
            .to_str()
            .unwrap()
            .starts_with("inline; ")
    );
    assert_eq!(dl.bytes().await.unwrap().as_ref(), png_bytes.as_slice());

    // Download thumbnail: valid JPEG resized to 512x256 with private, no-cache.
    let thumb = client_a
        .get(format!("{base_url}/api/files/{png_id}/thumbnail"))
        .send()
        .await
        .unwrap();
    assert_eq!(thumb.status(), StatusCode::OK);
    assert_eq!(thumb.headers()["content-type"], "image/jpeg");
    assert_eq!(thumb.headers()["cache-control"], "private, no-cache");
    assert_eq!(thumb.headers()["x-content-type-options"], "nosniff");
    let thumb_bytes = thumb.bytes().await.unwrap();
    let decoded_thumb = image::load_from_memory(&thumb_bytes).unwrap();
    assert_eq!(decoded_thumb.width(), 512);
    assert_eq!(decoded_thumb.height(), 256);

    // 3. Owner isolation: User B gets 404 on download, thumbnail, and delete.
    for resp in [
        client_b
            .get(format!("{base_url}/api/files/{png_id}"))
            .send()
            .await
            .unwrap(),
        client_b
            .get(format!("{base_url}/api/files/{png_id}/thumbnail"))
            .send()
            .await
            .unwrap(),
        client_b
            .delete(format!("{base_url}/api/files/{png_id}"))
            .send()
            .await
            .unwrap(),
    ] {
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    // Cross-site browser POST/DELETE rejected with 403 by security_middleware.
    assert_eq!(
        client_a
            .delete(format!("{base_url}/api/files/{png_id}"))
            .header("Sec-Fetch-Site", "cross-site")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    // 4. SVG upload: stored with hasThumbnail=false, served as attachment (no stored XSS).
    let svg_bytes = b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>";
    let svg_body = build_multipart_body("----svg-b", &[("file", Some("xss.svg"), svg_bytes)]);
    let svg_up = client_a
        .post(format!("{base_url}/api/files"))
        .header(
            reqwest::header::CONTENT_TYPE,
            "multipart/form-data; boundary=----svg-b",
        )
        .body(svg_body)
        .send()
        .await
        .unwrap();
    assert_eq!(svg_up.status(), StatusCode::CREATED);
    let svg_json: Value = svg_up.json().await.unwrap();
    assert_eq!(svg_json["contentType"], "image/svg+xml");
    assert_eq!(svg_json["hasThumbnail"], json!(false));
    let svg_id = svg_json["id"].as_str().unwrap();

    let svg_dl = client_a
        .get(format!("{base_url}/api/files/{svg_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(svg_dl.status(), StatusCode::OK);
    assert!(
        svg_dl.headers()["content-disposition"]
            .to_str()
            .unwrap()
            .starts_with("attachment; ")
    );
    assert_eq!(svg_dl.headers()["cache-control"], "private, no-cache");
    assert_eq!(svg_dl.headers()["x-content-type-options"], "nosniff");
    assert_eq!(svg_dl.bytes().await.unwrap().as_ref(), svg_bytes);

    assert_eq!(
        client_a
            .get(format!("{base_url}/api/files/{svg_id}/thumbnail"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // 5. Corrupt JPEG upload still stores original with hasThumbnail=false.
    let corrupt_jpg = [0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0xde, 0xad, 0xbe, 0xef];
    let corrupt_body =
        build_multipart_body("----bad-jpg", &[("file", Some("bad.jpg"), &corrupt_jpg)]);
    let corrupt_up = client_a
        .post(format!("{base_url}/api/files"))
        .header(
            reqwest::header::CONTENT_TYPE,
            "multipart/form-data; boundary=----bad-jpg",
        )
        .body(corrupt_body)
        .send()
        .await
        .unwrap();
    assert_eq!(corrupt_up.status(), StatusCode::CREATED);
    let corrupt_json: Value = corrupt_up.json().await.unwrap();
    assert_eq!(corrupt_json["hasThumbnail"], json!(false));
    let corrupt_id = corrupt_json["id"].as_str().unwrap();
    let corrupt_dl = client_a
        .get(format!("{base_url}/api/files/{corrupt_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(corrupt_dl.bytes().await.unwrap().as_ref(), &corrupt_jpg);

    // 6. Exact max_bytes (3 MiB, > 2 MiB idempotency buffer) with Idempotency-Key succeeds!
    let exact_max = vec![0x42u8; max_bytes];
    let exact_body = build_multipart_body("----big-ok", &[("file", Some("exact.bin"), &exact_max)]);
    let big_up = client_a
        .post(format!("{base_url}/api/files"))
        .header("Idempotency-Key", "upload-over-2mb-key")
        .header(
            reqwest::header::CONTENT_TYPE,
            "multipart/form-data; boundary=----big-ok",
        )
        .body(exact_body)
        .send()
        .await
        .unwrap();
    assert_eq!(big_up.status(), StatusCode::CREATED);
    let big_json: Value = big_up.json().await.unwrap();
    assert_eq!(big_json["size"], json!(max_bytes));
    let big_id = big_json["id"].as_str().unwrap();

    // 7. max_bytes + 1 fails with 413 Payload Too Large and leaves no .tmp-* file behind.
    let over_max = vec![0x42u8; max_bytes + 1];
    let over_body = build_multipart_body("----big-over", &[("file", Some("over.bin"), &over_max)]);
    let over_up = client_a
        .post(format!("{base_url}/api/files"))
        .header(
            reqwest::header::CONTENT_TYPE,
            "multipart/form-data; boundary=----big-over",
        )
        .body(over_body)
        .send()
        .await
        .unwrap();
    assert_eq!(over_up.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // 7b. Total multipart body exceeding route DefaultBodyLimit (max_bytes + 64 KiB) via extra
    //     fields also fails with 413 Payload Too Large and leaves no stray temp files.
    let extra_pad = vec![b'x'; max_bytes + 65 * 1024];
    let over_route_body = build_multipart_body(
        "----route-limit",
        &[
            ("file", Some("small.txt"), b"ok"),
            ("padding", None, &extra_pad),
        ],
    );
    let over_route_up = client_a
        .post(format!("{base_url}/api/files"))
        .header(
            reqwest::header::CONTENT_TYPE,
            "multipart/form-data; boundary=----route-limit",
        )
        .body(over_route_body)
        .send()
        .await
        .unwrap();
    assert_eq!(over_route_up.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // 8. Duplicate 'file' parts and empty file are rejected with 400 and clean up temp files.
    let dup_body = build_multipart_body(
        "----dup-b",
        &[
            ("file", Some("a.txt"), b"one"),
            ("file", Some("b.txt"), b"two"),
        ],
    );
    assert_eq!(
        client_a
            .post(format!("{base_url}/api/files"))
            .header(
                reqwest::header::CONTENT_TYPE,
                "multipart/form-data; boundary=----dup-b",
            )
            .body(dup_body)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    let empty_body = build_multipart_body("----empty-b", &[("file", Some("empty.txt"), b"")]);
    assert_eq!(
        client_a
            .post(format!("{base_url}/api/files"))
            .header(
                reqwest::header::CONTENT_TYPE,
                "multipart/form-data; boundary=----empty-b",
            )
            .body(empty_body)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    // Verify no stray .tmp-* files exist in UPLOAD_DIR.
    for entry in std::fs::read_dir(upload_dir.path()).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().to_string();
        assert!(
            !name.starts_with(".tmp-"),
            "stray temp file left on disk: {name}"
        );
    }

    // 9. DELETE removes DB row and unlinks both original + thumbnail; supports idempotent replay.
    let del_key = "delete-png-idem-key";
    let del_first = client_a
        .delete(format!("{base_url}/api/files/{png_id}"))
        .header("Idempotency-Key", del_key)
        .send()
        .await
        .unwrap();
    assert_eq!(del_first.status(), StatusCode::NO_CONTENT);

    // Replaying the same DELETE with Idempotency-Key returns cached 204 (not 404).
    let del_replay = client_a
        .delete(format!("{base_url}/api/files/{png_id}"))
        .header("Idempotency-Key", del_key)
        .send()
        .await
        .unwrap();
    assert_eq!(del_replay.status(), StatusCode::NO_CONTENT);
    assert_eq!(del_replay.headers()["idempotency-replayed"], "true");

    // Subsequent download/thumbnail/delete without idempotency key returns 404.
    assert_eq!(
        client_a
            .get(format!("{base_url}/api/files/{png_id}"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client_a
            .get(format!("{base_url}/api/files/{png_id}/thumbnail"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Delete remaining files and verify UPLOAD_DIR is completely empty.
    for id in [svg_id, corrupt_id, big_id] {
        assert_eq!(
            client_a
                .delete(format!("{base_url}/api/files/{id}"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
    }
    assert_eq!(
        std::fs::read_dir(upload_dir.path()).unwrap().count(),
        0,
        "all uploaded originals and thumbnails must be unlinked after delete"
    );

    tdb.teardown().await;
}

fn generate_integration_p256_pair() -> (String, String) {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use ring::rand::SystemRandom;
    use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _};

    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
    let kp =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng).unwrap();
    let der = pkcs8.as_ref();
    let pos = der.windows(2).position(|w| w == [0x04, 0x20]).unwrap();
    (
        URL_SAFE_NO_PAD.encode(kp.public_key().as_ref()),
        URL_SAFE_NO_PAD.encode(&der[pos + 2..pos + 34]),
    )
}

#[tokio::test]
async fn web_push_subscriptions_auth_cap_reown_and_disabled_cleanup() {
    let Some(tdb) = TestDb::setup().await else {
        return;
    };

    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use std::sync::Arc;

    // 1. Server with push DISABLED.
    let disabled_url = spawn_in_process_server(tdb.pool.clone()).await;

    // 2. Server with push ENABLED sharing the same database.
    let (vapid_pub, vapid_priv) = generate_integration_p256_pair();
    let vapid_cfg = rust_home_server::notify::crypto::VapidConfig::from_raw(
        &vapid_pub,
        &vapid_priv,
        "mailto:alerts@example.com",
    )
    .unwrap();
    let push_service =
        Arc::new(rust_home_server::notify::PushService::new(tdb.pool.clone(), vapid_cfg).unwrap());
    let mut enabled_state = AppState::new(tdb.pool.clone());
    enabled_state.push = Some(push_service);
    let enabled_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let enabled_addr = enabled_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(enabled_listener, build_router(enabled_state)).await;
    });
    let enabled_url = format!("http://{enabled_addr}");

    let client_a = reqwest::Client::builder()
        .cookie_store(true)
        .build()
        .unwrap();
    let client_b = reqwest::Client::builder()
        .cookie_store(true)
        .build()
        .unwrap();
    let bare = reqwest::Client::new();

    // Register two users on the enabled server.
    let user_a: serde_json::Value = client_a
        .post(format!("{enabled_url}/api/auth/register"))
        .json(&serde_json::json!({
            "email": "push-a@example.com",
            "password": "password-1234",
            "name": "Push A"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let user_a_id = user_a["id"].as_str().unwrap().to_string();

    let user_b: serde_json::Value = client_b
        .post(format!("{enabled_url}/api/auth/register"))
        .json(&serde_json::json!({
            "email": "push-b@example.com",
            "password": "password-1234",
            "name": "Push B"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let user_b_id = user_b["id"].as_str().unwrap().to_string();

    // Mint a bearer PAT for user A and confirm all 5 push endpoints reject PATs with 403.
    let token_resp: serde_json::Value = client_a
        .post(format!("{enabled_url}/api/tokens"))
        .json(&serde_json::json!({ "name": "mcp-test" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pat = token_resp["token"].as_str().unwrap().to_string();

    let (valid_p256dh, _) = generate_integration_p256_pair();
    let valid_auth = URL_SAFE_NO_PAD.encode([9u8; 16]);

    for (method, path, body) in [
        (reqwest::Method::GET, "/api/push/vapid-public-key", None),
        (reqwest::Method::GET, "/api/push/subscriptions", None),
        (
            reqwest::Method::POST,
            "/api/push/subscribe",
            Some(serde_json::json!({
                "endpoint": "https://push.example.com/sub/pat",
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            })),
        ),
        (
            reqwest::Method::POST,
            "/api/push/unsubscribe",
            Some(serde_json::json!({ "endpoint": "https://push.example.com/sub/pat" })),
        ),
        (reqwest::Method::POST, "/api/push/test", None),
    ] {
        let mut req = bare
            .request(method, format!("{enabled_url}{path}"))
            .bearer_auth(&pat);
        if let Some(body) = body {
            req = req.json(&body);
        }
        assert_eq!(
            req.send().await.unwrap().status(),
            StatusCode::FORBIDDEN,
            "PAT must be forbidden on {path}"
        );
    }

    // Cross-origin POST is rejected by CSRF middleware.
    assert_eq!(
        client_a
            .post(format!("{enabled_url}/api/push/subscribe"))
            .header("Origin", "https://evil.example.net")
            .json(&serde_json::json!({
                "endpoint": "https://push.example.com/sub/csrf",
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    // Discovery returns enabled=true + canonical public key.
    let key_info: serde_json::Value = client_a
        .get(format!("{enabled_url}/api/push/vapid-public-key"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(key_info["enabled"], true);
    assert_eq!(key_info["publicKey"], vapid_pub);

    // Test endpoint returns 409 when the user has 0 subscriptions.
    assert_eq!(
        client_a
            .post(format!("{enabled_url}/api/push/test"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );

    // SSRF and off-curve key material are rejected with 422.
    assert_eq!(
        client_a
            .post(format!("{enabled_url}/api/push/subscribe"))
            .json(&serde_json::json!({
                "endpoint": "https://169.254.169.254/latest/meta-data",
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let mut off_curve = [0u8; 65];
    off_curve[0] = 0x04;
    assert_eq!(
        client_a
            .post(format!("{enabled_url}/api/push/subscribe"))
            .json(&serde_json::json!({
                "endpoint": "https://push.example.com/sub/bad-curve",
                "keys": {
                    "p256dh": URL_SAFE_NO_PAD.encode(off_curve),
                    "auth": valid_auth
                }
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // X-Expected-User-Id mismatch returns 409 + X-User-Mismatch: 1 without writing a row.
    let mismatch = client_a
        .post(format!("{enabled_url}/api/push/subscribe"))
        .header("X-Expected-User-Id", &user_b_id)
        .json(&serde_json::json!({
            "endpoint": "https://push.example.com/sub/mismatch",
            "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(mismatch.status(), StatusCode::CONFLICT);
    assert_eq!(mismatch.headers()["x-user-mismatch"], "1");

    // Fill user A and user B to capacity (20 subscriptions each) with monotonic created_at.
    for i in 0..20 {
        let ep_a = format!("https://push.example.com/user-a/{i:02}");
        assert_eq!(
            client_a
                .post(format!("{enabled_url}/api/push/subscribe"))
                .header("X-Expected-User-Id", &user_a_id)
                .json(&serde_json::json!({
                    "endpoint": ep_a,
                    "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
                }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
        let ep_b = format!("https://push.example.com/user-b/{i:02}");
        assert_eq!(
            client_b
                .post(format!("{enabled_url}/api/push/subscribe"))
                .json(&serde_json::json!({
                    "endpoint": ep_b,
                    "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
                }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
    }

    // Adding a 21st subscription for user A evicts user A's oldest (`user-a/00`) and caps at 20.
    assert_eq!(
        client_a
            .post(format!("{enabled_url}/api/push/subscribe"))
            .json(&serde_json::json!({
                "endpoint": "https://push.example.com/user-a/20",
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    let subs_a: Vec<serde_json::Value> = client_a
        .get(format!("{enabled_url}/api/push/subscriptions"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(subs_a.len(), 20);
    assert!(
        !subs_a
            .iter()
            .any(|s| s["endpoint"] == "https://push.example.com/user-a/00")
    );
    assert!(
        subs_a
            .iter()
            .any(|s| s["endpoint"] == "https://push.example.com/user-a/20")
    );

    // Strict ownership: opposing concurrent attempts to claim another user's
    // endpoint must return 409 Conflict with x-push-endpoint-foreign: 1 and leave
    // each user's subscriptions untouched.
    let (res_a, res_b) = tokio::join!(
        client_a
            .post(format!("{enabled_url}/api/push/subscribe"))
            .json(&serde_json::json!({
                "endpoint": "https://push.example.com/user-b/00",
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            }))
            .send(),
        client_b
            .post(format!("{enabled_url}/api/push/subscribe"))
            .json(&serde_json::json!({
                "endpoint": "https://push.example.com/user-a/01",
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            }))
            .send(),
    );
    let res_a = res_a.unwrap();
    let res_b = res_b.unwrap();
    assert_eq!(res_a.status(), StatusCode::CONFLICT);
    assert_eq!(
        res_a
            .headers()
            .get(rust_home_server::notify::PUSH_ENDPOINT_FOREIGN_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    assert_eq!(res_b.status(), StatusCode::CONFLICT);
    assert_eq!(
        res_b
            .headers()
            .get(rust_home_server::notify::PUSH_ENDPOINT_FOREIGN_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );

    let subs_a_after: Vec<serde_json::Value> = client_a
        .get(format!("{enabled_url}/api/push/subscriptions"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let subs_b_after: Vec<serde_json::Value> = client_b
        .get(format!("{enabled_url}/api/push/subscriptions"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(subs_a_after.len(), 20);
    assert_eq!(subs_b_after.len(), 20);
    assert!(
        subs_a_after
            .iter()
            .any(|s| s["endpoint"] == "https://push.example.com/user-a/01")
    );
    assert!(
        subs_b_after
            .iter()
            .any(|s| s["endpoint"] == "https://push.example.com/user-b/00")
    );

    // User isolation: user B cannot unsubscribe user A's endpoint.
    assert_eq!(
        client_b
            .post(format!("{enabled_url}/api/push/unsubscribe"))
            .json(&serde_json::json!({ "endpoint": "https://push.example.com/user-a/20" }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    let subs_a_still: Vec<serde_json::Value> = client_a
        .get(format!("{enabled_url}/api/push/subscriptions"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        subs_a_still
            .iter()
            .any(|s| s["endpoint"] == "https://push.example.com/user-a/20")
    );

    // Equivalent URLs differing only by explicit :443 canonicalize to the same row:
    // user B gets 409 foreign conflict while user A owns it; once user A unsubscribes
    // (using either form), user A gets 410 revoked on reuse while user B can claim it.
    assert_eq!(
        client_a
            .post(format!("{enabled_url}/api/push/subscribe"))
            .json(&serde_json::json!({
                "endpoint": "https://PUSH.EXAMPLE.COM:443/canon-sub",
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    let foreign_canon = client_b
        .post(format!("{enabled_url}/api/push/subscribe"))
        .json(&serde_json::json!({
            "endpoint": "https://push.example.com/canon-sub",
            "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(foreign_canon.status(), StatusCode::CONFLICT);
    assert_eq!(
        foreign_canon
            .headers()
            .get(rust_home_server::notify::PUSH_ENDPOINT_FOREIGN_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    // Same-user refresh with equivalent URL succeeds.
    assert_eq!(
        client_a
            .post(format!("{enabled_url}/api/push/subscribe"))
            .json(&serde_json::json!({
                "endpoint": "https://push.example.com/canon-sub",
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        client_a
            .post(format!("{enabled_url}/api/push/unsubscribe"))
            .json(&serde_json::json!({ "endpoint": "https://push.example.com:443/canon-sub" }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    let revoked_reuse = client_a
        .post(format!("{enabled_url}/api/push/subscribe"))
        .json(&serde_json::json!({
            "endpoint": "https://push.example.com/canon-sub",
            "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(revoked_reuse.status(), StatusCode::GONE);
    assert_eq!(
        revoked_reuse
            .headers()
            .get(rust_home_server::notify::PUSH_ENDPOINT_REVOKED_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    // Another user is not blocked by user A's per-user tombstone once the row is deleted.
    assert_eq!(
        client_b
            .post(format!("{enabled_url}/api/push/subscribe"))
            .json(&serde_json::json!({
                "endpoint": "https://push.example.com/canon-sub",
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        client_b
            .post(format!("{enabled_url}/api/push/unsubscribe"))
            .json(&serde_json::json!({ "endpoint": "https://push.example.com:443/canon-sub" }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    let subs_b_canon: Vec<serde_json::Value> = client_b
        .get(format!("{enabled_url}/api/push/subscriptions"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !subs_b_canon
            .iter()
            .any(|s| s["endpoint"].as_str().unwrap_or("").contains("canon-sub"))
    );

    // 3. When VAPID is disabled: login on disabled server, verify subscribe/test return 503
    //    while vapid-public-key, list, and unsubscribe still work so devices can clean up stale rows.
    let disabled_client = reqwest::Client::builder()
        .cookie_store(true)
        .build()
        .unwrap();
    assert_eq!(
        disabled_client
            .post(format!("{disabled_url}/api/auth/login"))
            .json(&serde_json::json!({
                "email": "push-a@example.com",
                "password": "password-1234"
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    let disabled_key: serde_json::Value = disabled_client
        .get(format!("{disabled_url}/api/push/vapid-public-key"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(disabled_key["enabled"], false);
    assert!(disabled_key["publicKey"].is_null());

    assert_eq!(
        disabled_client
            .post(format!("{disabled_url}/api/push/subscribe"))
            .json(&serde_json::json!({
                "endpoint": "https://push.example.com/user-a/disabled-new",
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        disabled_client
            .post(format!("{disabled_url}/api/push/test"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        disabled_client
            .post(format!("{disabled_url}/api/push/unsubscribe"))
            .json(&serde_json::json!({ "endpoint": "https://push.example.com/user-a/20" }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    let subs_after_disabled_unsub: Vec<serde_json::Value> = disabled_client
        .get(format!("{disabled_url}/api/push/subscriptions"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(subs_after_disabled_unsub.len(), 18);
    assert!(
        !subs_after_disabled_unsub
            .iter()
            .any(|s| s["endpoint"] == "https://push.example.com/user-a/20")
    );

    tdb.teardown().await;
}

#[tokio::test]
async fn custom_app_meta_and_from_ref_state_compose_openapi_cookies_csrf_and_idempotency() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Json;
    use axum::extract::{FromRef, State};
    use serde::{Deserialize, Serialize};
    use utoipa::ToSchema;
    use utoipa_axum::router::OpenApiRouter;
    use utoipa_axum::routes as utoipa_routes;

    #[derive(Clone)]
    struct CustomAppState {
        core: AppState,
        counter: Arc<AtomicUsize>,
    }

    impl FromRef<CustomAppState> for AppState {
        fn from_ref(state: &CustomAppState) -> Self {
            state.core.clone()
        }
    }

    #[derive(Serialize, Deserialize, ToSchema)]
    struct PingResp {
        count: usize,
        email: String,
    }

    #[utoipa::path(
        post,
        path = "/api/custom/ping",
        tag = "custom",
        responses((status = 200, description = "Custom ping", body = PingResp))
    )]
    async fn custom_ping(
        State(state): State<CustomAppState>,
        rust_home_server::auth::AuthenticatedUser(user): rust_home_server::auth::AuthenticatedUser,
    ) -> Json<PingResp> {
        let count = state.counter.fetch_add(1, Ordering::SeqCst) + 1;
        Json(PingResp {
            count,
            email: user.email,
        })
    }

    const CUSTOM_META: AppMeta = AppMeta::new(
        "Pantry Tracker",
        "pantry-tracker",
        "pantry_tracker_session",
        "2.3.4",
        "Custom downstream homelab API.",
    );

    // 1. OpenAPI generation works without a DB and reflects AppMeta + merged app routes.
    let spec_router: OpenApiRouter<CustomAppState> = routes::core_openapi_router(
        &CUSTOM_META,
        rust_home_server::files::default_upload_body_limit(),
    )
    .routes(utoipa_routes!(custom_ping));
    let (_, spec) = spec_router.split_for_parts();
    let spec_json: Value = serde_json::to_value(&spec).unwrap();
    assert_eq!(spec_json["info"]["title"], "Pantry Tracker API");
    assert_eq!(spec_json["info"]["version"], "2.3.4");
    assert_eq!(
        spec_json["components"]["securitySchemes"]["sessionCookie"]["name"],
        "pantry_tracker_session"
    );
    assert!(spec_json["paths"]["/api/custom/ping"]["post"].is_object());

    let Some(tdb) = TestDb::setup().await else {
        return;
    };

    let state = CustomAppState {
        core: AppState::new(tdb.pool.clone()).with_meta(CUSTOM_META),
        counter: Arc::new(AtomicUsize::new(0)),
    };
    let runtime_router =
        routes::core_openapi_router(&state.core.meta, state.core.upload_body_limit())
            .routes(utoipa_routes!(custom_ping));
    let app = routes::finalize_router(runtime_router, state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let base_url = format!("http://{addr}");

    let client = reqwest::Client::builder()
        .cookie_store(true)
        .build()
        .unwrap();

    // Register emits custom session cookie name, not the default.
    let reg = client
        .post(format!("{base_url}/api/auth/register"))
        .json(&json!({
            "email": "pantry@example.com",
            "password": "password-1234",
            "name": "Pantry User"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(reg.status(), StatusCode::CREATED);
    let set_cookie = reg
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        set_cookie.starts_with("pantry_tracker_session="),
        "expected custom cookie name, got: {set_cookie}"
    );
    let raw_token = set_cookie
        .split(';')
        .next()
        .unwrap()
        .strip_prefix("pantry_tracker_session=")
        .unwrap()
        .to_string();

    // Sending the same token under the default cookie name must be rejected.
    let bare = reqwest::Client::new();
    let wrong_cookie = bare
        .get(format!("{base_url}/api/auth/me"))
        .header(
            COOKIE,
            format!("{}={raw_token}", AppMeta::DEFAULT.session_cookie),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_cookie.status(), StatusCode::UNAUTHORIZED);

    // Cross-origin CSRF protection covers merged app routes.
    let csrf_blocked = client
        .post(format!("{base_url}/api/custom/ping"))
        .header(ORIGIN, "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(csrf_blocked.status(), StatusCode::FORBIDDEN);

    // Idempotency middleware covers merged app routes with custom state.
    let key = Uuid::new_v4().to_string();
    let first: Value = client
        .post(format!("{base_url}/api/custom/ping"))
        .header("Idempotency-Key", &key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let second: Value = client
        .post(format!("{base_url}/api/custom/ping"))
        .header("Idempotency-Key", &key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(first["count"], 1);
    assert_eq!(second["count"], 1);
    assert_eq!(first["email"], "pantry@example.com");

    tdb.teardown().await;
}

#[tokio::test]
async fn migrations_support_fresh_baseline_legacy_skip_checksum_and_duplicate_checks() {
    use sqlx::migrate::{Migration, MigrationType, Migrator};
    use std::borrow::Cow;

    let base_url = match std::env::var("TEST_DATABASE_URL") {
        Ok(val) if !val.trim().is_empty() => val,
        _ => {
            if std::env::var("REQUIRE_TEST_DB").as_deref() == Ok("1") {
                panic!("REQUIRE_TEST_DB=1 is set, but TEST_DATABASE_URL is missing");
            }
            eprintln!("skipping Postgres migration test (TEST_DATABASE_URL not set)");
            return;
        }
    };

    async fn create_empty_db(admin_url: &str) -> (String, String) {
        let mut parsed = url::Url::parse(admin_url).expect("parse TEST_DATABASE_URL");
        let db_name = format!("rust_home_server_mig_{}", Uuid::new_v4().simple());
        let mut admin_conn = PgConnection::connect(parsed.as_str()).await.unwrap();
        admin_conn
            .execute(format!("CREATE DATABASE \"{db_name}\"").as_str())
            .await
            .unwrap();
        drop(admin_conn);
        parsed.set_path(&format!("/{db_name}"));
        (db_name, parsed.to_string())
    }

    async fn drop_db(admin_url: &str, db_name: &str) {
        if let Ok(mut admin_conn) = PgConnection::connect(admin_url).await {
            let _ = admin_conn
                .execute(format!("DROP DATABASE IF EXISTS \"{db_name}\" WITH (FORCE)").as_str())
                .await;
        }
    }

    fn make_migrator(items: &[(i64, &'static str, &'static str)]) -> Migrator {
        Migrator {
            migrations: Cow::Owned(
                items
                    .iter()
                    .map(|&(version, desc, sql)| {
                        Migration::new(
                            version,
                            Cow::Borrowed(desc),
                            MigrationType::Simple,
                            Cow::Borrowed(sql),
                            false,
                        )
                    })
                    .collect(),
            ),
            ignore_missing: false,
            locking: true,
            no_tx: false,
        }
    }

    let app_items_migrator = make_migrator(&[(
        20261206000000,
        "app_items",
        "CREATE TABLE app_items (id UUID PRIMARY KEY, user_id UUID NOT NULL REFERENCES users(id));",
    )]);

    // 1. Fresh database: core + app migrations run cleanly in one locked pass.
    let (fresh_name, fresh_url) = create_empty_db(&base_url).await;
    let fresh_pool = db::connect_and_migrate_with(&fresh_url, &app_items_migrator, &[])
        .await
        .expect("fresh core+app migration");
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_items")
        .fetch_one(&fresh_pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    // Repeat boot is idempotent.
    db::migrate(&fresh_pool, &app_items_migrator, &[])
        .await
        .expect("idempotent repeat migrate");
    fresh_pool.close().await;
    drop_db(&base_url, &fresh_name).await;

    // 2. Existing baseline database (simulating an app like `groceries` that already ran
    //    all 6 core migrations): upgrading to the crate + new app migration preserves data.
    let (base_name, base_db_url) = create_empty_db(&base_url).await;
    let base_pool = db::connect_and_migrate(&base_db_url).await.unwrap();
    let user_id = Uuid::new_v4();
    sqlx::query("INSERT INTO users (id, email, name) VALUES ($1, $2, $3)")
        .bind(user_id)
        .bind("existing@example.com")
        .bind("Existing User")
        .execute(&base_pool)
        .await
        .unwrap();
    db::migrate(&base_pool, &app_items_migrator, &[])
        .await
        .expect("upgrade from 6 baseline core migrations");
    let preserved: String = sqlx::query_scalar("SELECT email FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_one(&base_pool)
        .await
        .unwrap();
    assert_eq!(preserved, "existing@example.com");

    // 2b. Duplicate version between core and app fails loudly before touching the DB.
    let dup_migrator = make_migrator(&[(20261122024740, "duplicate_auth", "SELECT 1;")]);
    assert!(db::migrate(&base_pool, &dup_migrator, &[]).await.is_err());

    // 2c. Tampered checksum on an already-applied migration fails loudly (VersionMismatch).
    let tampered_migrator = make_migrator(&[(
        20261206000000,
        "app_items",
        "CREATE TABLE app_items (id UUID PRIMARY KEY, extra TEXT);",
    )]);
    assert!(
        db::migrate(&base_pool, &tampered_migrator, &[])
            .await
            .is_err()
    );
    base_pool.close().await;
    drop_db(&base_url, &base_name).await;

    // 3. Existing legacy sequential database (simulating `health-log` with 0001_auth + 0002_nullable):
    //    retaining legacy files in `app` and skipping equivalent timestamped core versions upgrades cleanly.
    let (legacy_name, legacy_url) = create_empty_db(&base_url).await;
    let legacy_pool = db::connect(&legacy_url).await.unwrap();
    let core_auth_sql = db::CORE_MIGRATOR
        .iter()
        .find(|m| m.version == 20261122024740)
        .unwrap()
        .sql
        .clone();
    let core_nullable_sql = db::CORE_MIGRATOR
        .iter()
        .find(|m| m.version == 20261125002032)
        .unwrap()
        .sql
        .clone();

    let legacy_only = Migrator {
        migrations: Cow::Owned(vec![
            Migration::new(
                1,
                Cow::Borrowed("auth"),
                MigrationType::Simple,
                core_auth_sql.clone(),
                false,
            ),
            Migration::new(
                2,
                Cow::Borrowed("nullable_password_hash"),
                MigrationType::Simple,
                core_nullable_sql.clone(),
                false,
            ),
        ]),
        ignore_missing: false,
        locking: true,
        no_tx: false,
    };
    legacy_only.run(&legacy_pool).await.unwrap();
    sqlx::query("INSERT INTO users (id, email, name) VALUES ($1, $2, $3)")
        .bind(user_id)
        .bind("legacy@example.com")
        .bind("Legacy User")
        .execute(&legacy_pool)
        .await
        .unwrap();

    // Now adopt crate: retain legacy 1 & 2 + add new app migration, skip equivalent core timestamps.
    let adopted_app = Migrator {
        migrations: Cow::Owned(vec![
            Migration::new(
                1,
                Cow::Borrowed("auth"),
                MigrationType::Simple,
                core_auth_sql,
                false,
            ),
            Migration::new(
                2,
                Cow::Borrowed("nullable_password_hash"),
                MigrationType::Simple,
                core_nullable_sql,
                false,
            ),
            Migration::new(
                20261206000000,
                Cow::Borrowed("app_items"),
                MigrationType::Simple,
                Cow::Borrowed(
                    "CREATE TABLE app_items (id UUID PRIMARY KEY, user_id UUID NOT NULL REFERENCES users(id));",
                ),
                false,
            ),
        ]),
        ignore_missing: false,
        locking: true,
        no_tx: false,
    };
    db::migrate(
        &legacy_pool,
        &adopted_app,
        &[20261122024740, 20261125002032],
    )
    .await
    .expect("legacy sequential DB upgrade with skip_core_versions");

    // Existing row preserved, remaining core tables (e.g. push_subscriptions) and app table exist.
    let legacy_email: String = sqlx::query_scalar("SELECT email FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_one(&legacy_pool)
        .await
        .unwrap();
    assert_eq!(legacy_email, "legacy@example.com");
    let push_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM push_subscriptions")
        .fetch_one(&legacy_pool)
        .await
        .unwrap();
    assert_eq!(push_count, 0);
    let item_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_items")
        .fetch_one(&legacy_pool)
        .await
        .unwrap();
    assert_eq!(item_count, 0);

    legacy_pool.close().await;
    drop_db(&base_url, &legacy_name).await;
}

#[tokio::test]
async fn web_push_revocation_atomic_logout_and_concurrency_barriers() {
    let Some(tdb) = TestDb::setup().await else {
        return;
    };

    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use std::sync::Arc;
    use std::time::Duration;

    let (vapid_pub, vapid_priv) = generate_integration_p256_pair();
    let vapid_cfg = rust_home_server::notify::crypto::VapidConfig::from_raw(
        &vapid_pub,
        &vapid_priv,
        "mailto:alerts@example.com",
    )
    .unwrap();
    let push_service =
        Arc::new(rust_home_server::notify::PushService::new(tdb.pool.clone(), vapid_cfg).unwrap());

    // 1. Local-auth server with push enabled.
    let mut local_state = AppState::new(tdb.pool.clone());
    local_state.push = Some(push_service.clone());
    let local_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_addr = local_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(local_listener, build_router(local_state)).await;
    });
    let local_url = format!("http://{local_addr}");

    let (valid_p256dh, _) = generate_integration_p256_pair();
    let valid_auth = URL_SAFE_NO_PAD.encode([7u8; 16]);

    let client_a = reqwest::Client::builder()
        .cookie_store(true)
        .build()
        .unwrap();
    let client_b = reqwest::Client::builder()
        .cookie_store(true)
        .build()
        .unwrap();

    let user_a: Value = client_a
        .post(format!("{local_url}/api/auth/register"))
        .json(&json!({
            "email": "atomic-a@example.com",
            "password": "password-1234",
            "name": "Atomic A"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let user_a_id = user_a["id"].as_str().unwrap().to_string();
    let user_a_uuid = Uuid::parse_str(&user_a_id).unwrap();

    let user_b: Value = client_b
        .post(format!("{local_url}/api/auth/register"))
        .json(&json!({
            "email": "atomic-b@example.com",
            "password": "password-1234",
            "name": "Atomic B"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let user_b_id = user_b["id"].as_str().unwrap().to_string();
    let user_b_uuid = Uuid::parse_str(&user_b_id).unwrap();

    let ep_a = "https://push.example.com/atomic/a-1";
    assert_eq!(
        client_a
            .post(format!("{local_url}/api/push/subscribe"))
            .header(
                rust_home_server::idempotency::EXPECTED_USER_ID_HEADER,
                &user_a_id
            )
            .json(&json!({
                "endpoint": ep_a,
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );

    // X-Expected-User-Id mismatch on unsubscribe returns 409 + x-user-mismatch: 1 without deleting or revoking.
    let unsub_mismatch = client_a
        .post(format!("{local_url}/api/push/unsubscribe"))
        .header(
            rust_home_server::idempotency::EXPECTED_USER_ID_HEADER,
            &user_b_id,
        )
        .json(&json!({ "endpoint": ep_a }))
        .send()
        .await
        .unwrap();
    assert_eq!(unsub_mismatch.status(), StatusCode::CONFLICT);
    assert_eq!(
        unsub_mismatch
            .headers()
            .get(rust_home_server::idempotency::USER_MISMATCH_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let count_a: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM push_subscriptions WHERE user_id = $1 AND endpoint = $2",
    )
    .bind(user_a_uuid)
    .bind(ep_a)
    .fetch_one(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(count_a, 1);

    // Malformed non-empty logout body and oversized pushEndpoint return 400 without logging out.
    assert_eq!(
        client_a
            .post(format!("{local_url}/api/auth/logout"))
            .header("content-type", "application/json")
            .body("{not-json")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client_a
            .post(format!("{local_url}/api/auth/logout"))
            .json(
                &json!({ "pushEndpoint": format!("https://push.example.com/{}", "x".repeat(2100)) })
            )
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    // Logout with X-Expected-User-Id mismatch returns 409 + x-user-mismatch: 1,
    // does NOT emit Set-Cookie, and preserves both the session and push subscription.
    let logout_mismatch = client_a
        .post(format!("{local_url}/api/auth/logout"))
        .header(
            rust_home_server::idempotency::EXPECTED_USER_ID_HEADER,
            &user_b_id,
        )
        .json(&json!({ "pushEndpoint": ep_a }))
        .send()
        .await
        .unwrap();
    assert_eq!(logout_mismatch.status(), StatusCode::CONFLICT);
    assert_eq!(
        logout_mismatch
            .headers()
            .get(rust_home_server::idempotency::USER_MISMATCH_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    assert!(
        logout_mismatch
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .is_none(),
        "mismatch logout must not clear the active session cookie"
    );
    assert_eq!(
        client_a
            .get(format!("{local_url}/api/auth/me"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // Matching atomic logout deletes session, removes push subscription, and writes revocation tombstone.
    let logout_ok = client_a
        .post(format!("{local_url}/api/auth/logout"))
        .header(
            rust_home_server::idempotency::EXPECTED_USER_ID_HEADER,
            &user_a_id,
        )
        .json(&json!({ "pushEndpoint": ep_a }))
        .send()
        .await
        .unwrap();
    assert_eq!(logout_ok.status(), StatusCode::OK);
    assert!(
        logout_ok
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .is_some()
    );
    let logout_body: Value = logout_ok.json().await.unwrap();
    assert!(logout_body["logoutUrl"].is_null());
    assert_eq!(
        client_a
            .get(format!("{local_url}/api/auth/me"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let remaining_a: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM push_subscriptions WHERE user_id = $1 AND endpoint = $2",
    )
    .bind(user_a_uuid)
    .bind(ep_a)
    .fetch_one(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(remaining_a, 0);

    // Re-login as user A: attempting to re-register the revoked endpoint returns 410 Gone.
    assert_eq!(
        client_a
            .post(format!("{local_url}/api/auth/login"))
            .json(&json!({ "email": "atomic-a@example.com", "password": "password-1234" }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let reuse_after_logout = client_a
        .post(format!("{local_url}/api/push/subscribe"))
        .json(&json!({
            "endpoint": ep_a,
            "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(reuse_after_logout.status(), StatusCode::GONE);
    assert_eq!(
        reuse_after_logout
            .headers()
            .get(rust_home_server::notify::PUSH_ENDPOINT_REVOKED_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );

    // Empty-body logout remains backwards-compatible (200 OK).
    assert_eq!(
        client_a
            .post(format!("{local_url}/api/auth/logout"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // Expired session cookie on logout deletes expired row and returns 200 without revoking push.
    let ep_b_keep = "https://push.example.com/atomic/b-keep";
    assert_eq!(
        client_b
            .post(format!("{local_url}/api/push/subscribe"))
            .json(&json!({
                "endpoint": ep_b_keep,
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    let expired_token = "expired-cookie-token-for-test";
    let expired_hash = rust_home_server::auth::sha256_bytes(expired_token);
    sqlx::query(
        "INSERT INTO sessions (token_hash, user_id, expires_at)
         VALUES ($1, $2, now() - interval '1 hour')",
    )
    .bind(&expired_hash)
    .bind(user_b_uuid)
    .execute(&tdb.pool)
    .await
    .unwrap();
    let bare = reqwest::Client::new();
    let expired_logout = bare
        .post(format!("{local_url}/api/auth/logout"))
        .header(
            reqwest::header::COOKIE,
            format!(
                "{}={expired_token}",
                rust_home_server::AppMeta::DEFAULT.session_cookie
            ),
        )
        .header(
            rust_home_server::idempotency::EXPECTED_USER_ID_HEADER,
            &user_a_id,
        )
        .json(&json!({ "pushEndpoint": ep_b_keep }))
        .send()
        .await
        .unwrap();
    assert_eq!(expired_logout.status(), StatusCode::OK);
    let expired_row_left: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE token_hash = $1")
            .bind(&expired_hash)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(expired_row_left, 0);
    let b_keep_left: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM push_subscriptions WHERE user_id = $1 AND endpoint = $2",
    )
    .bind(user_b_uuid)
    .bind(ep_b_keep)
    .fetch_one(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(
        b_keep_left, 1,
        "expired session must not revoke push subscriptions"
    );

    // 2. Forward-auth atomic logout: revokes push, enforces X-Expected-User-Id, and never falls back to local cookie.
    let fa_secret = "forward-auth-push-secret";
    let mut fa_state = AppState::new(tdb.pool.clone());
    fa_state.push = Some(push_service.clone());
    fa_state.forward_auth = Some(rust_home_server::auth::ForwardAuth::new(
        rust_home_server::config::ForwardAuthConfig {
            secret: fa_secret.to_string(),
        },
    ));
    let fa_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fa_addr = fa_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(fa_listener, build_router(fa_state)).await;
    });
    let fa_url = format!("http://{fa_addr}");

    let ep_fa = "https://push.example.com/atomic/fa-1";
    assert_eq!(
        bare.post(format!("{fa_url}/api/push/subscribe"))
            .header("x-forward-auth-secret", fa_secret)
            .header("x-auth-request-email", "atomic-a@example.com")
            .json(&json!({
                "endpoint": ep_fa,
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    // Mismatch on forward_auth logout returns 409 without revoking or clearing cookie.
    let fa_mismatch = bare
        .post(format!("{fa_url}/api/auth/logout"))
        .header("x-forward-auth-secret", fa_secret)
        .header("x-auth-request-email", "atomic-a@example.com")
        .header(
            rust_home_server::idempotency::EXPECTED_USER_ID_HEADER,
            &user_b_id,
        )
        .json(&json!({ "pushEndpoint": ep_fa }))
        .send()
        .await
        .unwrap();
    assert_eq!(fa_mismatch.status(), StatusCode::CONFLICT);
    assert!(
        fa_mismatch
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .is_none()
    );

    // Missing/bad proxy headers return 200 + /oauth2/sign_out and MUST NOT fall back to user B's local cookie.
    let fa_missing_headers = client_b
        .post(format!("{fa_url}/api/auth/logout"))
        .json(&json!({ "pushEndpoint": ep_b_keep }))
        .send()
        .await
        .unwrap();
    assert_eq!(fa_missing_headers.status(), StatusCode::OK);
    let fa_missing_body: Value = fa_missing_headers.json().await.unwrap();
    assert_eq!(fa_missing_body["logoutUrl"], "/oauth2/sign_out");
    let b_still_present: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM push_subscriptions WHERE user_id = $1 AND endpoint = $2",
    )
    .bind(user_b_uuid)
    .bind(ep_b_keep)
    .fetch_one(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(b_still_present, 1);

    // Valid forward_auth logout revokes ep_fa and returns /oauth2/sign_out.
    let fa_ok = bare
        .post(format!("{fa_url}/api/auth/logout"))
        .header("x-forward-auth-secret", fa_secret)
        .header("x-auth-request-email", "atomic-a@example.com")
        .header(
            rust_home_server::idempotency::EXPECTED_USER_ID_HEADER,
            &user_a_id,
        )
        .json(&json!({ "pushEndpoint": ep_fa }))
        .send()
        .await
        .unwrap();
    assert_eq!(fa_ok.status(), StatusCode::OK);
    let fa_ok_body: Value = fa_ok.json().await.unwrap();
    assert_eq!(fa_ok_body["logoutUrl"], "/oauth2/sign_out");
    assert_eq!(
        bare.post(format!("{fa_url}/api/push/subscribe"))
            .header("x-forward-auth-secret", fa_secret)
            .header("x-auth-request-email", "atomic-a@example.com")
            .json(&json!({
                "endpoint": ep_fa,
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::GONE
    );

    // 3. Cloudflare Access atomic logout: revokes push, enforces X-Expected-User-Id, and never falls back on bad JWT.
    use rsa::pkcs8::EncodePrivateKey as _;
    use rsa::traits::PublicKeyParts as _;
    let mut rng = rsa::rand_core::OsRng;
    let private_key = rsa::RsaPrivateKey::new(&mut rng, 2048).unwrap();
    let public_key = rsa::RsaPublicKey::from(&private_key);
    let pem = private_key
        .to_pkcs8_pem(rsa::pkcs8::LineEnding::LF)
        .unwrap();
    let encoding_key = jsonwebtoken::EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap();
    let kid = "cf-push-kid";
    let team_domain = "https://team.cloudflareaccess.com";
    let aud = "cf-push-aud";
    let jwks: jsonwebtoken::jwk::JwkSet = serde_json::from_value(json!({
        "keys": [{
            "kty": "RSA",
            "alg": "RS256",
            "use": "sig",
            "kid": kid,
            "n": URL_SAFE_NO_PAD.encode(public_key.n().to_bytes_be()),
            "e": URL_SAFE_NO_PAD.encode(public_key.e().to_bytes_be()),
        }]
    }))
    .unwrap();
    let now = chrono::Utc::now().timestamp();
    let mut jwt_header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    jwt_header.kid = Some(kid.to_string());
    let cf_jwt_a = jsonwebtoken::encode(
        &jwt_header,
        &json!({
            "email": "atomic-a@example.com",
            "iss": team_domain,
            "aud": [aud],
            "exp": now + 300,
            "nbf": now - 10,
        }),
        &encoding_key,
    )
    .unwrap();

    let mut cf_state = AppState::new(tdb.pool.clone());
    cf_state.push = Some(push_service.clone());
    cf_state.cf_access = Some(rust_home_server::auth::CfAccessAuth::with_jwks(
        rust_home_server::config::CfAccessConfig {
            team_domain: team_domain.to_string(),
            aud: aud.to_string(),
        },
        jwks,
    ));
    let cf_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cf_addr = cf_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(cf_listener, build_router(cf_state)).await;
    });
    let cf_url = format!("http://{cf_addr}");

    let ep_cf = "https://push.example.com/atomic/cf-1";
    assert_eq!(
        bare.post(format!("{cf_url}/api/push/subscribe"))
            .header("Cf-Access-Jwt-Assertion", &cf_jwt_a)
            .json(&json!({
                "endpoint": ep_cf,
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    // Invalid CF JWT with mismatched X-Expected-User-Id against an active local session for user B
    // must return 409 + x-user-mismatch: 1 without clearing user B's cookie or session (so user A's
    // stale tab does not tear down user B's browser push subscription or broadcast logout).
    let cf_b_cookie = rust_home_server::auth::create_session(&tdb.pool, user_b_uuid)
        .await
        .unwrap();
    let cf_b_hash = rust_home_server::auth::sha256_bytes(&cf_b_cookie);
    let cf_bad_jwt = bare
        .post(format!("{cf_url}/api/auth/logout"))
        .header("Cf-Access-Jwt-Assertion", "not-a-valid-jwt")
        .header(
            reqwest::header::COOKIE,
            format!(
                "{}={cf_b_cookie}",
                rust_home_server::AppMeta::DEFAULT.session_cookie
            ),
        )
        .header(
            rust_home_server::idempotency::EXPECTED_USER_ID_HEADER,
            &user_a_id,
        )
        .json(&json!({ "pushEndpoint": ep_b_keep }))
        .send()
        .await
        .unwrap();
    assert_eq!(cf_bad_jwt.status(), StatusCode::CONFLICT);
    assert_eq!(
        cf_bad_jwt
            .headers()
            .get(rust_home_server::idempotency::USER_MISMATCH_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    assert!(
        cf_bad_jwt
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .is_none(),
        "must not clear user B's session cookie when X-Expected-User-Id belongs to user A"
    );
    let b_session_preserved: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE token_hash = $1")
            .bind(&cf_b_hash)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(b_session_preserved, 1);
    let b_still_present_cf: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM push_subscriptions WHERE user_id = $1 AND endpoint = $2",
    )
    .bind(user_b_uuid)
    .bind(ep_b_keep)
    .fetch_one(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(b_still_present_cf, 1);

    // Matching X-Expected-User-Id on Unresolved edge logout deletes that user's local session row,
    // clears the cookie, and returns /cdn-cgi/access/logout.
    let cf_bad_jwt_own = bare
        .post(format!("{cf_url}/api/auth/logout"))
        .header("Cf-Access-Jwt-Assertion", "not-a-valid-jwt")
        .header(
            reqwest::header::COOKIE,
            format!(
                "{}={cf_b_cookie}",
                rust_home_server::AppMeta::DEFAULT.session_cookie
            ),
        )
        .header(
            rust_home_server::idempotency::EXPECTED_USER_ID_HEADER,
            &user_b_id,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(cf_bad_jwt_own.status(), StatusCode::OK);
    assert!(
        cf_bad_jwt_own
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .is_some()
    );
    let cf_bad_own_body: Value = cf_bad_jwt_own.json().await.unwrap();
    assert_eq!(cf_bad_own_body["logoutUrl"], "/cdn-cgi/access/logout");
    let b_session_deleted: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE token_hash = $1")
            .bind(&cf_b_hash)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(b_session_deleted, 0);

    // Resolved CF JWT carrying a foreign user's active local session cookie must preserve that
    // foreign session row AND omit Set-Cookie, while a same-user local cookie is deleted and cleared.
    let cf_foreign_cookie = rust_home_server::auth::create_session(&tdb.pool, user_b_uuid)
        .await
        .unwrap();
    let cf_foreign_hash = rust_home_server::auth::sha256_bytes(&cf_foreign_cookie);
    let cf_resolved_foreign = bare
        .post(format!("{cf_url}/api/auth/logout"))
        .header("Cf-Access-Jwt-Assertion", &cf_jwt_a)
        .header(
            reqwest::header::COOKIE,
            format!(
                "{}={cf_foreign_cookie}",
                rust_home_server::AppMeta::DEFAULT.session_cookie
            ),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(cf_resolved_foreign.status(), StatusCode::OK);
    assert!(
        cf_resolved_foreign
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .is_none(),
        "must not clear foreign user's active session cookie on resolved edge logout"
    );
    let foreign_kept: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE token_hash = $1")
            .bind(&cf_foreign_hash)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(foreign_kept, 1);

    let cf_own_cookie = rust_home_server::auth::create_session(&tdb.pool, user_a_uuid)
        .await
        .unwrap();
    let cf_own_hash = rust_home_server::auth::sha256_bytes(&cf_own_cookie);
    // Also enroll a cookie-bound push subscription under cf_own_cookie so we verify
    // resolved edge-auth logout revokes uncaptured session-bound rows atomically.
    let ep_cf_cookie_bound = "https://push.example.com/atomic/cf-cookie-bound";
    assert_eq!(
        bare.post(format!("{cf_url}/api/push/subscribe"))
            .header(
                reqwest::header::COOKIE,
                format!(
                    "{}={cf_own_cookie}",
                    rust_home_server::AppMeta::DEFAULT.session_cookie
                ),
            )
            .json(&json!({
                "endpoint": ep_cf_cookie_bound,
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    let cf_ok = bare
        .post(format!("{cf_url}/api/auth/logout"))
        .header("Cf-Access-Jwt-Assertion", &cf_jwt_a)
        .header(
            reqwest::header::COOKIE,
            format!(
                "{}={cf_own_cookie}",
                rust_home_server::AppMeta::DEFAULT.session_cookie
            ),
        )
        .header(
            rust_home_server::idempotency::EXPECTED_USER_ID_HEADER,
            &user_a_id,
        )
        .json(&json!({ "pushEndpoint": ep_cf }))
        .send()
        .await
        .unwrap();
    assert_eq!(cf_ok.status(), StatusCode::OK);
    assert!(cf_ok.headers().get(reqwest::header::SET_COOKIE).is_some());
    let own_deleted: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE token_hash = $1")
            .bind(&cf_own_hash)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(own_deleted, 0);
    let cf_cookie_bound_left: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM push_subscriptions WHERE endpoint = $1")
            .bind(ep_cf_cookie_bound)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(
        cf_cookie_bound_left, 0,
        "resolved edge logout must revoke cookie-enrolled push subscriptions bound to the deleted local session"
    );
    // Unresolved edge logout (invalid CF JWT + valid local session cookie) deletes the
    // local session and revokes its own token-bound push subscription without trusting
    // arbitrary explicit pushEndpoint hints (even for another session of the same user).
    let cf_unres_cookie = rust_home_server::auth::create_session(&tdb.pool, user_a_uuid)
        .await
        .unwrap();
    let cf_unres_other_cookie = rust_home_server::auth::create_session(&tdb.pool, user_a_uuid)
        .await
        .unwrap();
    let ep_cf_unres_bound = "https://push.example.com/atomic/cf-unresolved-bound";
    let ep_cf_unres_explicit = "https://push.example.com/atomic/cf-unresolved-explicit";
    for (cookie, ep) in [
        (&cf_unres_cookie, ep_cf_unres_bound),
        (&cf_unres_other_cookie, ep_cf_unres_explicit),
    ] {
        assert_eq!(
            bare.post(format!("{cf_url}/api/push/subscribe"))
                .header(
                    reqwest::header::COOKIE,
                    format!(
                        "{}={cookie}",
                        rust_home_server::AppMeta::DEFAULT.session_cookie
                    ),
                )
                .json(&json!({
                    "endpoint": ep,
                    "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
                }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
    }
    let cf_unres_logout = bare
        .post(format!("{cf_url}/api/auth/logout"))
        .header("Cf-Access-Jwt-Assertion", "not-a-valid-jwt")
        .header(
            reqwest::header::COOKIE,
            format!(
                "{}={cf_unres_cookie}",
                rust_home_server::AppMeta::DEFAULT.session_cookie
            ),
        )
        .json(&json!({ "pushEndpoint": ep_cf_unres_explicit }))
        .send()
        .await
        .unwrap();
    assert_eq!(cf_unres_logout.status(), StatusCode::OK);
    let unres_bound_left: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM push_subscriptions WHERE endpoint = $1")
            .bind(ep_cf_unres_bound)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(
        unres_bound_left, 0,
        "unresolved edge logout must revoke token-bound push subscriptions of the deleted local session"
    );
    let unres_bound_tombstone: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM push_endpoint_revocations WHERE endpoint = $1")
            .bind(ep_cf_unres_bound)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(
        unres_bound_tombstone, 1,
        "unresolved edge logout must record a revocation tombstone for the deleted session's push endpoint"
    );
    let unres_explicit_left: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM push_subscriptions WHERE endpoint = $1")
            .bind(ep_cf_unres_explicit)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(
        unres_explicit_left, 1,
        "unresolved edge logout must ignore explicit pushEndpoint hints even for the same user"
    );
    let unres_explicit_tombstone: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM push_endpoint_revocations WHERE endpoint = $1")
            .bind(ep_cf_unres_explicit)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(
        unres_explicit_tombstone, 0,
        "unresolved edge logout must not tombstone an ignored explicit pushEndpoint hint"
    );
    let cf_ok_body: Value = cf_ok.json().await.unwrap();
    assert_eq!(cf_ok_body["logoutUrl"], "/cdn-cgi/access/logout");
    assert_eq!(
        bare.post(format!("{cf_url}/api/push/subscribe"))
            .header("Cf-Access-Jwt-Assertion", &cf_jwt_a)
            .json(&json!({
                "endpoint": ep_cf,
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::GONE
    );

    // 4. Deterministic Postgres lock-barrier concurrency tests.
    // Barrier A: logout deletes session while an already-authenticated subscribe is blocked on sessions FOR SHARE -> 401 & 0 rows.
    let barrier_token = rust_home_server::auth::create_session(&tdb.pool, user_a_uuid)
        .await
        .unwrap();
    let barrier_hash = rust_home_server::auth::sha256_bytes(&barrier_token);
    let ep_barrier_a = "https://push.example.com/atomic/barrier-session-race";

    let mut lock_tx = tdb.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM sessions WHERE token_hash = $1 FOR UPDATE")
        .bind(&barrier_hash)
        .fetch_one(&mut *lock_tx)
        .await
        .unwrap();

    let sub_req = tokio::spawn({
        let bare = bare.clone();
        let local_url = local_url.clone();
        let valid_p256dh = valid_p256dh.clone();
        let valid_auth = valid_auth.clone();
        async move {
            bare.post(format!("{local_url}/api/push/subscribe"))
                .header(
                    reqwest::header::COOKIE,
                    format!(
                        "{}={barrier_token}",
                        rust_home_server::AppMeta::DEFAULT.session_cookie
                    ),
                )
                .json(&json!({
                    "endpoint": ep_barrier_a,
                    "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
                }))
                .send()
                .await
                .unwrap()
                .status()
        }
    });

    // Wait until subscribe_push is genuinely waiting on the locked sessions row.
    let mut saw_waiter = false;
    for _ in 0..100 {
        let waiters: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_locks
             WHERE NOT granted
               AND locktype IN ('transactionid', 'tuple')
               AND pid IN (SELECT pid FROM pg_stat_activity WHERE datname = current_database())",
        )
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
        if waiters > 0 {
            saw_waiter = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        saw_waiter,
        "expected subscribe_push to block on sessions FOR SHARE"
    );

    // Delete the session and commit (simulating concurrent logout winning the lock).
    sqlx::query("DELETE FROM sessions WHERE token_hash = $1")
        .bind(&barrier_hash)
        .execute(&mut *lock_tx)
        .await
        .unwrap();
    lock_tx.commit().await.unwrap();

    assert_eq!(sub_req.await.unwrap(), StatusCode::UNAUTHORIZED);
    let barrier_a_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM push_subscriptions WHERE endpoint = $1")
            .bind(ep_barrier_a)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(barrier_a_rows, 0);

    // Barrier B: subscribe commits first while logout waits on sessions/advisory lock -> logout deletes the newly committed row and writes tombstone.
    let barrier_b_token = rust_home_server::auth::create_session(&tdb.pool, user_a_uuid)
        .await
        .unwrap();
    let ep_barrier_b = "https://push.example.com/atomic/barrier-sub-first";
    let mut adv_tx = tdb.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(ep_barrier_b)
        .execute(&mut *adv_tx)
        .await
        .unwrap();

    let sub_b_handle = tokio::spawn({
        let bare = bare.clone();
        let local_url = local_url.clone();
        let cookie_val = format!(
            "{}={barrier_b_token}",
            rust_home_server::AppMeta::DEFAULT.session_cookie
        );
        let valid_p256dh = valid_p256dh.clone();
        let valid_auth = valid_auth.clone();
        async move {
            bare.post(format!("{local_url}/api/push/subscribe"))
                .header(reqwest::header::COOKIE, cookie_val)
                .json(&json!({
                    "endpoint": ep_barrier_b,
                    "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
                }))
                .send()
                .await
                .unwrap()
                .status()
        }
    });

    // Wait until subscribe_push holds sessions FOR SHARE and blocks on the advisory lock.
    let mut saw_adv_waiter = false;
    for _ in 0..100 {
        let waiters: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_locks
             WHERE NOT granted
               AND locktype = 'advisory'
               AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
        )
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
        if waiters > 0 {
            saw_adv_waiter = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        saw_adv_waiter,
        "expected subscribe_push to block on endpoint advisory lock"
    );

    let logout_b_handle = tokio::spawn({
        let bare = bare.clone();
        let local_url = local_url.clone();
        let cookie_val = format!(
            "{}={barrier_b_token}",
            rust_home_server::AppMeta::DEFAULT.session_cookie
        );
        let user_a_id = user_a_id.clone();
        async move {
            bare.post(format!("{local_url}/api/auth/logout"))
                .header(reqwest::header::COOKIE, cookie_val)
                .header(
                    rust_home_server::idempotency::EXPECTED_USER_ID_HEADER,
                    user_a_id,
                )
                .json(&json!({ "pushEndpoint": ep_barrier_b }))
                .send()
                .await
                .unwrap()
                .status()
        }
    });

    // Wait until logout blocks on sessions FOR UPDATE (held FOR SHARE by subscribe_push).
    let mut saw_logout_waiter = false;
    for _ in 0..100 {
        let waiters: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_locks
             WHERE NOT granted
               AND locktype IN ('transactionid', 'tuple')
               AND pid IN (SELECT pid FROM pg_stat_activity WHERE datname = current_database())",
        )
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
        if waiters > 0 {
            saw_logout_waiter = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        saw_logout_waiter,
        "expected logout to block behind subscribe_push sessions FOR SHARE"
    );

    // Release advisory lock: subscribe commits first, then logout deletes the row and writes tombstone!
    adv_tx.commit().await.unwrap();
    assert_eq!(sub_b_handle.await.unwrap(), StatusCode::NO_CONTENT);
    assert_eq!(logout_b_handle.await.unwrap(), StatusCode::OK);
    let barrier_b_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM push_subscriptions WHERE endpoint = $1")
            .bind(ep_barrier_b)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(
        barrier_b_rows, 0,
        "logout must delete row committed by earlier subscribe"
    );
    let barrier_b_tombstones: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM push_endpoint_revocations WHERE user_id = $1 AND endpoint = $2",
    )
    .bind(user_a_uuid)
    .bind(ep_barrier_b)
    .fetch_one(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(barrier_b_tombstones, 1);

    // Barrier C: stateless forward_auth unsubscribe commits tombstone while subscribe blocks on advisory lock -> 410 Gone & 0 rows.
    let ep_barrier_c = "https://push.example.com/atomic/barrier-tombstone";
    let mut tomb_tx = tdb.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(ep_barrier_c)
        .execute(&mut *tomb_tx)
        .await
        .unwrap();

    let sub_c_handle = tokio::spawn({
        let bare = bare.clone();
        let fa_url = fa_url.clone();
        let valid_p256dh = valid_p256dh.clone();
        let valid_auth = valid_auth.clone();
        async move {
            bare.post(format!("{fa_url}/api/push/subscribe"))
                .header("x-forward-auth-secret", fa_secret)
                .header("x-auth-request-email", "atomic-a@example.com")
                .json(&json!({
                    "endpoint": ep_barrier_c,
                    "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
                }))
                .send()
                .await
                .unwrap()
                .status()
        }
    });

    let mut saw_c_waiter = false;
    for _ in 0..100 {
        let waiters: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_locks
             WHERE NOT granted
               AND locktype = 'advisory'
               AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
        )
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
        if waiters > 0 {
            saw_c_waiter = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        saw_c_waiter,
        "expected forward_auth subscribe to block on advisory lock"
    );

    sqlx::query(
        "INSERT INTO push_endpoint_revocations (user_id, endpoint, revoked_at) VALUES ($1, $2, now())",
    )
    .bind(user_a_uuid)
    .bind(ep_barrier_c)
    .execute(&mut *tomb_tx)
    .await
    .unwrap();
    tomb_tx.commit().await.unwrap();

    assert_eq!(sub_c_handle.await.unwrap(), StatusCode::GONE);
    let barrier_c_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM push_subscriptions WHERE endpoint = $1")
            .bind(ep_barrier_c)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(barrier_c_rows, 0);

    // 5. Opportunistic tombstone pruning removes >90-day rows while preserving fresh tombstones.
    let ep_old = "https://push.example.com/atomic/old-tombstone";
    let ep_fresh = "https://push.example.com/atomic/fresh-tombstone";
    sqlx::query(
        "INSERT INTO push_endpoint_revocations (user_id, endpoint, revoked_at)
         VALUES ($1, $2, now() - interval '91 days'),
                ($1, $3, now() - interval '1 day')",
    )
    .bind(user_a_uuid)
    .bind(ep_old)
    .bind(ep_fresh)
    .execute(&tdb.pool)
    .await
    .unwrap();

    assert_eq!(
        bare.post(format!("{fa_url}/api/push/subscribe"))
            .header("x-forward-auth-secret", fa_secret)
            .header("x-auth-request-email", "atomic-a@example.com")
            .json(&json!({
                "endpoint": "https://push.example.com/atomic/prune-trigger",
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );

    let old_left: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM push_endpoint_revocations WHERE user_id = $1 AND endpoint = $2",
    )
    .bind(user_a_uuid)
    .bind(ep_old)
    .fetch_one(&tdb.pool)
    .await
    .unwrap();
    let fresh_left: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM push_endpoint_revocations WHERE user_id = $1 AND endpoint = $2",
    )
    .bind(user_a_uuid)
    .bind(ep_fresh)
    .fetch_one(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(old_left, 0, "expired >90-day tombstone should be pruned");
    assert_eq!(fresh_left, 1, "recent tombstone must be preserved");

    // 6. OpenAPI-documented JSON `null` logout body succeeds and deletes the session.
    let null_body_token = rust_home_server::auth::create_session(&tdb.pool, user_a_uuid)
        .await
        .unwrap();
    let null_body_hash = rust_home_server::auth::sha256_bytes(&null_body_token);
    let null_logout_resp = bare
        .post(format!("{local_url}/api/auth/logout"))
        .header(
            reqwest::header::COOKIE,
            format!(
                "{}={null_body_token}",
                rust_home_server::AppMeta::DEFAULT.session_cookie
            ),
        )
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body("null")
        .send()
        .await
        .unwrap();
    assert_eq!(null_logout_resp.status(), StatusCode::OK);
    let null_session_left: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE token_hash = $1")
            .bind(&null_body_hash)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(null_session_left, 0);

    // 7. Barrier D: E1 -> E2 replacement under the same local session S1 while logout
    //    only captured E1 (or omitted pushEndpoint) revokes BOTH E1 and E2 without
    //    touching user A's other-device session S2.
    let s1_token = rust_home_server::auth::create_session(&tdb.pool, user_a_uuid)
        .await
        .unwrap();
    let s2_token = rust_home_server::auth::create_session(&tdb.pool, user_a_uuid)
        .await
        .unwrap();
    let s1_cookie = format!(
        "{}={s1_token}",
        rust_home_server::AppMeta::DEFAULT.session_cookie
    );
    let s2_cookie = format!(
        "{}={s2_token}",
        rust_home_server::AppMeta::DEFAULT.session_cookie
    );
    let ep_e1 = "https://push.example.com/atomic/replace-e1";
    let ep_e2 = "https://push.example.com/atomic/replace-e2";
    let ep_other_device = "https://push.example.com/atomic/other-device-s2";

    for (cookie, ep) in [
        (&s1_cookie, ep_e1),
        (&s1_cookie, ep_e2),
        (&s2_cookie, ep_other_device),
    ] {
        assert_eq!(
            bare.post(format!("{local_url}/api/push/subscribe"))
                .header(reqwest::header::COOKIE, cookie)
                .json(&json!({
                    "endpoint": ep,
                    "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
                }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
    }

    // Logout on S1 only passes E1 (simulating Tab 2 saving E2 after Tab 1 captured E1).
    let replace_logout = bare
        .post(format!("{local_url}/api/auth/logout"))
        .header(reqwest::header::COOKIE, &s1_cookie)
        .header(
            rust_home_server::idempotency::EXPECTED_USER_ID_HEADER,
            &user_a_id,
        )
        .json(&json!({ "pushEndpoint": ep_e1 }))
        .send()
        .await
        .unwrap();
    assert_eq!(replace_logout.status(), StatusCode::OK);

    for ep in [ep_e1, ep_e2] {
        let rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM push_subscriptions WHERE endpoint = $1")
                .bind(ep)
                .fetch_one(&tdb.pool)
                .await
                .unwrap();
        assert_eq!(
            rows, 0,
            "session-bound endpoint {ep} must be deleted on logout"
        );
        // Retrying either E1 or E2 under another session for user A hits 410 revoked.
        assert_eq!(
            bare.post(format!("{local_url}/api/push/subscribe"))
                .header(reqwest::header::COOKIE, &s2_cookie)
                .json(&json!({
                    "endpoint": ep,
                    "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
                }))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::GONE
        );
    }
    let other_device_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM push_subscriptions WHERE endpoint = $1")
            .bind(ep_other_device)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(
        other_device_rows, 1,
        "other device session S2 subscription must stay intact"
    );

    // 7b. Barrier E: if another session S2 of the same user refreshes an endpoint between
    //     S1's logout session-endpoint SELECT and endpoint advisory lock acquisition,
    //     S1's session-scoped logout must NOT delete or tombstone S2's refreshed row.
    let s1_refresh_token = rust_home_server::auth::create_session(&tdb.pool, user_a_uuid)
        .await
        .unwrap();
    let s1_refresh_cookie = format!(
        "{}={s1_refresh_token}",
        rust_home_server::AppMeta::DEFAULT.session_cookie
    );
    let s2_hash = rust_home_server::auth::sha256_bytes(&s2_token);
    let ep_refreshed = "https://push.example.com/atomic/refreshed-by-s2";
    assert_eq!(
        bare.post(format!("{local_url}/api/push/subscribe"))
            .header(reqwest::header::COOKIE, &s1_refresh_cookie)
            .json(&json!({
                "endpoint": ep_refreshed,
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    // Hold the endpoint advisory lock so S1's logout blocks right after listing session_endpoints,
    // then update session_token_hash to S2 (simulating S2 refreshing the endpoint) and release.
    let mut refresh_barrier_tx = tdb.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(ep_refreshed)
        .execute(&mut *refresh_barrier_tx)
        .await
        .unwrap();
    let logout_refreshed_fut = bare
        .post(format!("{local_url}/api/auth/logout"))
        .header(reqwest::header::COOKIE, &s1_refresh_cookie)
        .send();
    let logout_refreshed_task = tokio::spawn(logout_refreshed_fut);
    // Wait until S1's logout has deleted S1 and is waiting on the endpoint advisory lock.
    let s1_refresh_hash = rust_home_server::auth::sha256_bytes(&s1_refresh_token);
    let mut waiting_on_lock = false;
    for _ in 0..100 {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_locks
             WHERE locktype = 'advisory'
               AND NOT granted
               AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
        )
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
        if count > 0 {
            waiting_on_lock = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        waiting_on_lock,
        "S1 logout should block on endpoint advisory lock after session_endpoints SELECT"
    );
    // Simulate S2 refreshing ownership of the row before S1 enters revoke_user_push_endpoints_tx.
    sqlx::query(
        "UPDATE push_subscriptions SET session_token_hash = $1 WHERE user_id = $2 AND endpoint = $3",
    )
    .bind(&s2_hash)
    .bind(user_a_uuid)
    .bind(ep_refreshed)
    .execute(&mut *refresh_barrier_tx)
    .await
    .unwrap();
    refresh_barrier_tx.commit().await.unwrap();
    assert_eq!(
        logout_refreshed_task.await.unwrap().unwrap().status(),
        StatusCode::OK
    );
    let s1_gone: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE token_hash = $1")
        .bind(&s1_refresh_hash)
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
    assert_eq!(s1_gone, 0);
    let refreshed_kept: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM push_subscriptions WHERE user_id = $1 AND endpoint = $2 AND session_token_hash = $3",
    )
    .bind(user_a_uuid)
    .bind(ep_refreshed)
    .bind(&s2_hash)
    .fetch_one(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(
        refreshed_kept, 1,
        "S2's refreshed push subscription must not be deleted by S1's logout"
    );
    let refreshed_tombstone: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM push_endpoint_revocations WHERE user_id = $1 AND endpoint = $2",
    )
    .bind(user_a_uuid)
    .bind(ep_refreshed)
    .fetch_one(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(
        refreshed_tombstone, 0,
        "must not write revocation tombstone for endpoint refreshed by another session"
    );

    // 7c. Expired local session logout: revokes rows bound to that expired session's
    //     token_hash (preventing orphaned push rows when the expired session is deleted),
    //     while ignoring arbitrary explicit pushEndpoint hints that belong to another session.
    let exp_token = rust_home_server::auth::create_session(&tdb.pool, user_a_uuid)
        .await
        .unwrap();
    let exp_hash = rust_home_server::auth::sha256_bytes(&exp_token);
    let exp_cookie = format!(
        "{}={exp_token}",
        rust_home_server::AppMeta::DEFAULT.session_cookie
    );
    let ep_expired_bound = "https://push.example.com/atomic/expired-session-bound";
    assert_eq!(
        bare.post(format!("{local_url}/api/push/subscribe"))
            .header(reqwest::header::COOKIE, &exp_cookie)
            .json(&json!({
                "endpoint": ep_expired_bound,
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    sqlx::query("UPDATE sessions SET expires_at = now() - interval '1 hour' WHERE token_hash = $1")
        .bind(&exp_hash)
        .execute(&tdb.pool)
        .await
        .unwrap();
    let exp_logout = bare
        .post(format!("{local_url}/api/auth/logout"))
        .header(reqwest::header::COOKIE, &exp_cookie)
        .header(
            rust_home_server::idempotency::EXPECTED_USER_ID_HEADER,
            &user_a_id,
        )
        .json(&json!({ "pushEndpoint": ep_other_device }))
        .send()
        .await
        .unwrap();
    assert_eq!(exp_logout.status(), StatusCode::OK);
    let exp_bound_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM push_subscriptions WHERE endpoint = $1")
            .bind(ep_expired_bound)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(
        exp_bound_rows, 0,
        "expired local session logout must revoke its own session-bound push subscription"
    );
    let other_device_after_exp: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM push_subscriptions WHERE endpoint = $1")
            .bind(ep_other_device)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(
        other_device_after_exp, 1,
        "expired local session logout must not revoke another active session's explicit pushEndpoint"
    );

    // Same guarantee when X-Expected-User-Id differs from the expired cookie's owner:
    // the expired session is deleted, its own bound push row is revoked, and explicit hints
    // belonging to another session stay untouched.
    let exp_mismatch_token = rust_home_server::auth::create_session(&tdb.pool, user_a_uuid)
        .await
        .unwrap();
    let exp_mismatch_hash = rust_home_server::auth::sha256_bytes(&exp_mismatch_token);
    let exp_mismatch_cookie = format!(
        "{}={exp_mismatch_token}",
        rust_home_server::AppMeta::DEFAULT.session_cookie
    );
    let ep_expired_mismatch = "https://push.example.com/atomic/expired-session-mismatch";
    assert_eq!(
        bare.post(format!("{local_url}/api/push/subscribe"))
            .header(reqwest::header::COOKIE, &exp_mismatch_cookie)
            .json(&json!({
                "endpoint": ep_expired_mismatch,
                "keys": { "p256dh": valid_p256dh, "auth": valid_auth }
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    sqlx::query("UPDATE sessions SET expires_at = now() - interval '1 hour' WHERE token_hash = $1")
        .bind(&exp_mismatch_hash)
        .execute(&tdb.pool)
        .await
        .unwrap();
    let exp_mismatch_logout = bare
        .post(format!("{local_url}/api/auth/logout"))
        .header(reqwest::header::COOKIE, &exp_mismatch_cookie)
        .header(
            rust_home_server::idempotency::EXPECTED_USER_ID_HEADER,
            &user_b_id,
        )
        .json(&json!({ "pushEndpoint": ep_other_device }))
        .send()
        .await
        .unwrap();
    assert_eq!(exp_mismatch_logout.status(), StatusCode::OK);
    let exp_mismatch_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM push_subscriptions WHERE endpoint = $1")
            .bind(ep_expired_mismatch)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(
        exp_mismatch_rows, 0,
        "expired local session logout must revoke its own bound push row even when X-Expected-User-Id differs"
    );
    let other_device_after_exp_mismatch: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM push_subscriptions WHERE endpoint = $1")
            .bind(ep_other_device)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(
        other_device_after_exp_mismatch, 1,
        "expired local session logout with mismatched X-Expected-User-Id must not revoke another session's explicit pushEndpoint"
    );

    // 8. Junk non-URL unsubscribe does not create revocation tombstones, and valid
    //    tombstones are bounded per user to MAX_REVOCATIONS_PER_USER.
    assert_eq!(
        bare.post(format!("{local_url}/api/push/unsubscribe"))
            .header(reqwest::header::COOKIE, &s2_cookie)
            .json(&json!({ "endpoint": "not-a-valid-push-url" }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    let junk_tombstones: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM push_endpoint_revocations WHERE user_id = $1 AND endpoint = $2",
    )
    .bind(user_a_uuid)
    .bind("not-a-valid-push-url")
    .fetch_one(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(junk_tombstones, 0);

    // Seed 102 older tombstones and revoke one more valid endpoint -> capped at MAX_REVOCATIONS_PER_USER (100).
    for idx in 0..102 {
        sqlx::query(
            "INSERT INTO push_endpoint_revocations (user_id, endpoint, revoked_at)
             VALUES ($1, $2, now() - make_interval(secs => $3))
             ON CONFLICT (user_id, endpoint) DO NOTHING",
        )
        .bind(user_a_uuid)
        .bind(format!("https://push.example.com/atomic/cap-seed-{idx}"))
        .bind(1000 + idx)
        .execute(&tdb.pool)
        .await
        .unwrap();
    }
    assert_eq!(
        bare.post(format!("{local_url}/api/push/unsubscribe"))
            .header(reqwest::header::COOKIE, &s2_cookie)
            .json(&json!({ "endpoint": "https://push.example.com/atomic/cap-newest" }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    let total_tombstones: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM push_endpoint_revocations WHERE user_id = $1")
            .bind(user_a_uuid)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(
        total_tombstones,
        rust_home_server::notify::MAX_REVOCATIONS_PER_USER
    );

    tdb.teardown().await;
}
