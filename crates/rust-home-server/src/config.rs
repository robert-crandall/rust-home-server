use std::collections::BTreeMap;
use std::env;
use std::net::SocketAddr;
use std::path::PathBuf;

use crate::files::DEFAULT_UPLOAD_MAX_BYTES;
use crate::notify::crypto::VapidConfig;
use crate::timezone::{DEFAULT_TIMEZONE, Tz, parse_timezone};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CfAccessConfig {
    pub team_domain: String,
    pub aud: String,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ForwardAuthConfig {
    pub secret: String,
}

impl std::fmt::Debug for ForwardAuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForwardAuthConfig")
            .field("secret", &"[REDACTED]")
            .finish()
    }
}

const MIN_FORWARD_AUTH_SECRET_LEN: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub database_url: String,
    pub listen_addr: SocketAddr,
    pub secure_cookies: bool,
    pub allow_local_auth: bool,
    pub cf_access: Option<CfAccessConfig>,
    pub forward_auth: Option<ForwardAuthConfig>,
    pub household_users_file: Option<PathBuf>,
    pub default_timezone: Tz,
    pub upload_dir: Option<PathBuf>,
    pub upload_max_bytes: usize,
    pub vapid: Option<VapidConfig>,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let _ = dotenvy::dotenv();
        let vars: BTreeMap<String, String> = env::vars().collect();
        Self::from_map(&vars)
    }

    pub fn from_map(vars: &BTreeMap<String, String>) -> Result<Self, String> {
        let database_url = vars
            .get("DATABASE_URL")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| "DATABASE_URL is required".to_string())?
            .to_string();

        let raw_addr = vars
            .get("ADDR")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .unwrap_or(":8080");
        let listen_addr = parse_listen_addr(raw_addr)?;

        let secure_cookies = match vars
            .get("APP_ENV")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
        {
            None | Some("development") => false,
            Some("production") => true,
            Some(other) => {
                return Err(format!(
                    "APP_ENV must be 'development' or 'production' (got '{other}')"
                ));
            }
        };

        let allow_local_auth = match vars
            .get("ALLOW_LOCAL_AUTH")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
        {
            None => false,
            Some("true" | "1") => true,
            Some("false" | "0") => false,
            Some(other) => {
                return Err(format!(
                    "ALLOW_LOCAL_AUTH must be 'true' or 'false' (got '{other}')"
                ));
            }
        };

        let cf_team_domain = vars
            .get("CF_ACCESS_TEAM_DOMAIN")
            .map(|v| v.trim().trim_end_matches('/'))
            .filter(|v| !v.is_empty())
            .map(ToString::to_string);
        let cf_aud = vars
            .get("CF_ACCESS_AUD")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .map(ToString::to_string);

        let cf_access = match (cf_team_domain, cf_aud) {
            (Some(team_domain), Some(aud)) => {
                let parsed = url::Url::parse(&team_domain).map_err(|_| {
                    "CF_ACCESS_TEAM_DOMAIN must be a valid https:// URL".to_string()
                })?;
                if parsed.scheme() != "https" || parsed.host_str().is_none() {
                    return Err(
                        "CF_ACCESS_TEAM_DOMAIN must start with https:// and include a host"
                            .to_string(),
                    );
                }
                Some(CfAccessConfig { team_domain, aud })
            }
            (None, None) => None,
            _ => {
                return Err(
                    "CF_ACCESS_TEAM_DOMAIN and CF_ACCESS_AUD must either both be set or both be unset"
                        .to_string(),
                );
            }
        };

        let forward_auth = match vars.get("FORWARD_AUTH_SECRET").map(String::as_str) {
            None | Some("") => None,
            Some(secret) => {
                if !secret.bytes().all(|b| b.is_ascii_graphic()) {
                    return Err(
                        "FORWARD_AUTH_SECRET must contain only printable ASCII characters without spaces"
                            .to_string(),
                    );
                }
                if secret.len() < MIN_FORWARD_AUTH_SECRET_LEN {
                    return Err(format!(
                        "FORWARD_AUTH_SECRET must be at least {MIN_FORWARD_AUTH_SECRET_LEN} characters"
                    ));
                }
                Some(ForwardAuthConfig {
                    secret: secret.to_string(),
                })
            }
        };

        if cf_access.is_some() && forward_auth.is_some() {
            return Err(
                "CF_ACCESS_* and FORWARD_AUTH_SECRET cannot both be configured".to_string(),
            );
        }

        if secure_cookies && forward_auth.is_none() && cf_access.is_none() && !allow_local_auth {
            return Err(
                "APP_ENV=production requires FORWARD_AUTH_SECRET or CF_ACCESS_* (set ALLOW_LOCAL_AUTH=true to explicitly allow local password auth in production)"
                    .to_string(),
            );
        }

        let household_users_file = vars
            .get("HOUSEHOLD_USERS_FILE")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);

        let default_timezone = parse_default_timezone(vars)?;

        let upload_dir = vars
            .get("UPLOAD_DIR")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);

        let upload_max_bytes = parse_upload_max_bytes(vars)?;

        let vapid = parse_vapid_config(vars)?;

        Ok(Self {
            database_url,
            listen_addr,
            secure_cookies,
            allow_local_auth,
            cf_access,
            forward_auth,
            household_users_file,
            default_timezone,
            upload_dir,
            upload_max_bytes,
            vapid,
        })
    }
}

fn parse_vapid_config(vars: &BTreeMap<String, String>) -> Result<Option<VapidConfig>, String> {
    let pub_key = vars
        .get("VAPID_PUBLIC_KEY")
        .map(String::as_str)
        .filter(|v| !v.is_empty());
    let priv_key = vars
        .get("VAPID_PRIVATE_KEY")
        .map(String::as_str)
        .filter(|v| !v.is_empty());
    let subject = vars
        .get("VAPID_SUBJECT")
        .map(String::as_str)
        .filter(|v| !v.is_empty());

    match (pub_key, priv_key, subject) {
        (None, None, None) => Ok(None),
        (Some(p), Some(s), Some(sub)) => VapidConfig::from_raw(p, s, sub).map(Some),
        _ => Err(
            "VAPID_PUBLIC_KEY, VAPID_PRIVATE_KEY, and VAPID_SUBJECT must either all be set or all be unset"
                .to_string(),
        ),
    }
}

fn parse_upload_max_bytes(vars: &BTreeMap<String, String>) -> Result<usize, String> {
    let Some(raw) = vars
        .get("UPLOAD_MAX_BYTES")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    else {
        return Ok(DEFAULT_UPLOAD_MAX_BYTES);
    };
    let parsed = raw
        .parse::<usize>()
        .map_err(|_| format!("invalid UPLOAD_MAX_BYTES '{raw}': must be a positive integer"))?;
    if parsed == 0 || i64::try_from(parsed).is_err() {
        return Err(format!(
            "invalid UPLOAD_MAX_BYTES '{raw}': must be between 1 and {} bytes",
            i64::MAX
        ));
    }
    Ok(parsed)
}

fn parse_default_timezone(vars: &BTreeMap<String, String>) -> Result<Tz, String> {
    if let Some(raw) = vars
        .get("DEFAULT_TIMEZONE")
        .map(String::as_str)
        .filter(|v| !v.trim().is_empty())
    {
        return parse_timezone(raw).map_err(|err| format!("invalid DEFAULT_TIMEZONE: {err}"));
    }

    if let Some(raw_tz) = vars
        .get("TZ")
        .map(String::as_str)
        .filter(|v| !v.trim().is_empty())
    {
        let candidate = raw_tz.trim().strip_prefix(':').unwrap_or(raw_tz);
        match parse_timezone(candidate) {
            Ok(tz) => return Ok(tz),
            Err(err) => {
                tracing::warn!(
                    tz = %raw_tz,
                    %err,
                    "ignoring non-IANA TZ environment variable; falling back to UTC (set DEFAULT_TIMEZONE to override)"
                );
            }
        }
    }

    Ok(DEFAULT_TIMEZONE)
}

pub fn parse_listen_addr(raw: &str) -> Result<SocketAddr, String> {
    let normalized = if let Some(port) = raw.strip_prefix(':') {
        format!("0.0.0.0:{port}")
    } else {
        raw.to_string()
    };
    normalized
        .parse::<SocketAddr>()
        .map_err(|err| format!("invalid ADDR '{raw}': {err}"))
}

pub fn healthcheck_url_from_env() -> Result<String, String> {
    let _ = dotenvy::dotenv();
    let raw_addr = env::var("ADDR").unwrap_or_else(|_| ":8080".to_string());
    healthcheck_url_for_addr(raw_addr.trim())
}

pub fn healthcheck_url_for_addr(raw_addr: &str) -> Result<String, String> {
    let addr = parse_listen_addr(if raw_addr.is_empty() {
        ":8080"
    } else {
        raw_addr
    })?;
    let host = match addr {
        SocketAddr::V4(v4) if v4.ip().is_unspecified() => "127.0.0.1".to_string(),
        SocketAddr::V4(v4) => v4.ip().to_string(),
        SocketAddr::V6(v6) if v6.ip().is_unspecified() => "[::1]".to_string(),
        SocketAddr::V6(v6) => format!("[{}]", v6.ip()),
    };
    Ok(format!("http://{host}:{}/healthz", addr.port()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_shorthand_and_explicit_addrs() {
        assert_eq!(
            parse_listen_addr(":8080").unwrap().to_string(),
            "0.0.0.0:8080"
        );
        assert_eq!(
            parse_listen_addr("127.0.0.1:9090").unwrap().to_string(),
            "127.0.0.1:9090"
        );
        assert_eq!(
            healthcheck_url_for_addr(":8080").unwrap(),
            "http://127.0.0.1:8080/healthz"
        );
        assert_eq!(
            healthcheck_url_for_addr("[::]:3000").unwrap(),
            "http://[::1]:3000/healthz"
        );
    }

    #[test]
    fn validates_env_map() {
        let mut vars = BTreeMap::new();
        assert!(Config::from_map(&vars).is_err());

        vars.insert(
            "DATABASE_URL".into(),
            "postgres://localhost/rust_home_server".into(),
        );
        let cfg = Config::from_map(&vars).unwrap();
        assert!(!cfg.secure_cookies);
        assert!(!cfg.allow_local_auth);

        // Production fails closed without FORWARD_AUTH_SECRET, CF_ACCESS_*, or ALLOW_LOCAL_AUTH=true.
        vars.insert("APP_ENV".into(), "production".into());
        assert!(Config::from_map(&vars).is_err());

        // Explicit ALLOW_LOCAL_AUTH=true permits local password auth in production.
        vars.insert("ALLOW_LOCAL_AUTH".into(), "true".into());
        let prod = Config::from_map(&vars).unwrap();
        assert!(prod.secure_cookies);
        assert!(prod.allow_local_auth);

        // FORWARD_AUTH_SECRET satisfies production auth requirement without ALLOW_LOCAL_AUTH.
        vars.remove("ALLOW_LOCAL_AUTH");
        vars.insert("FORWARD_AUTH_SECRET".into(), "s".repeat(32));
        let prod_fa = Config::from_map(&vars).unwrap();
        assert!(prod_fa.secure_cookies);
        assert!(prod_fa.forward_auth.is_some());

        // Invalid ALLOW_LOCAL_AUTH value fails.
        vars.insert("ALLOW_LOCAL_AUTH".into(), "maybe".into());
        assert!(Config::from_map(&vars).is_err());
        vars.remove("ALLOW_LOCAL_AUTH");

        vars.insert("APP_ENV".into(), "prod".into());
        assert!(Config::from_map(&vars).is_err());
    }

    #[test]
    fn validates_cloudflare_access_config() {
        let mut vars = BTreeMap::new();
        vars.insert(
            "DATABASE_URL".into(),
            "postgres://localhost/rust_home_server".into(),
        );
        vars.insert(
            "CF_ACCESS_TEAM_DOMAIN".into(),
            "https://example.cloudflareaccess.com/".into(),
        );
        assert!(Config::from_map(&vars).is_err());

        vars.insert("CF_ACCESS_AUD".into(), "aud-tag-123".into());
        let cfg = Config::from_map(&vars).unwrap();
        assert_eq!(
            cfg.cf_access,
            Some(CfAccessConfig {
                team_domain: "https://example.cloudflareaccess.com".into(),
                aud: "aud-tag-123".into(),
            })
        );

        vars.insert(
            "CF_ACCESS_TEAM_DOMAIN".into(),
            "http://example.cloudflareaccess.com".into(),
        );
        assert!(Config::from_map(&vars).is_err());
    }

    #[test]
    fn parses_optional_household_users_file() {
        let mut vars = BTreeMap::new();
        vars.insert(
            "DATABASE_URL".into(),
            "postgres://localhost/rust_home_server".into(),
        );
        assert_eq!(Config::from_map(&vars).unwrap().household_users_file, None);

        vars.insert(
            "HOUSEHOLD_USERS_FILE".into(),
            "  /etc/household/users.yaml  ".into(),
        );
        assert_eq!(
            Config::from_map(&vars).unwrap().household_users_file,
            Some(PathBuf::from("/etc/household/users.yaml"))
        );
    }

    #[test]
    fn validates_forward_auth_config_and_mutual_exclusion() {
        let mut vars = BTreeMap::new();
        vars.insert(
            "DATABASE_URL".into(),
            "postgres://localhost/rust_home_server".into(),
        );
        assert_eq!(Config::from_map(&vars).unwrap().forward_auth, None);

        // Empty string stays disabled
        vars.insert("FORWARD_AUTH_SECRET".into(), String::new());
        assert_eq!(Config::from_map(&vars).unwrap().forward_auth, None);

        // Whitespace-only must fail instead of silently disabling auth
        vars.insert("FORWARD_AUTH_SECRET".into(), "   ".into());
        assert!(Config::from_map(&vars).is_err());

        // Too short
        vars.insert("FORWARD_AUTH_SECRET".into(), "short-secret".into());
        assert!(Config::from_map(&vars).is_err());

        // Contains whitespace (interior and leading/trailing)
        vars.insert(
            "FORWARD_AUTH_SECRET".into(),
            "a".repeat(16) + " " + &"b".repeat(16),
        );
        assert!(Config::from_map(&vars).is_err());
        vars.insert(
            "FORWARD_AUTH_SECRET".into(),
            format!(" {} ", "s".repeat(32)),
        );
        assert!(Config::from_map(&vars).is_err());

        // Valid secret
        let valid_secret = "s".repeat(32);
        vars.insert("FORWARD_AUTH_SECRET".into(), valid_secret.clone());
        let cfg = Config::from_map(&vars).unwrap();
        assert_eq!(
            cfg.forward_auth,
            Some(ForwardAuthConfig {
                secret: valid_secret.clone(),
            })
        );
        assert!(
            !format!("{:?}", cfg.forward_auth).contains(&valid_secret),
            "Debug formatting must redact secret"
        );

        // Mutually exclusive with CF_ACCESS_*
        vars.insert(
            "CF_ACCESS_TEAM_DOMAIN".into(),
            "https://example.cloudflareaccess.com".into(),
        );
        vars.insert("CF_ACCESS_AUD".into(), "aud-tag-123".into());
        assert!(Config::from_map(&vars).is_err());
    }

    #[test]
    fn resolves_default_timezone_from_default_timezone_or_tz() {
        let mut vars = BTreeMap::new();
        vars.insert(
            "DATABASE_URL".into(),
            "postgres://localhost/rust_home_server".into(),
        );
        assert_eq!(
            Config::from_map(&vars).unwrap().default_timezone,
            chrono_tz::UTC
        );

        // Valid TZ is used when DEFAULT_TIMEZONE is unset.
        vars.insert("TZ".into(), "America/Los_Angeles".into());
        assert_eq!(
            Config::from_map(&vars).unwrap().default_timezone,
            chrono_tz::America::Los_Angeles
        );

        // Leading colon in TZ (e.g. ":America/New_York") is accepted.
        vars.insert("TZ".into(), ":America/New_York".into());
        assert_eq!(
            Config::from_map(&vars).unwrap().default_timezone,
            chrono_tz::America::New_York
        );

        // Ambient non-IANA TZ (POSIX path or "Local") falls back to UTC instead of failing boot.
        for ambient in [":/etc/localtime", "Local", "EST5EDT_POSIX"] {
            vars.insert("TZ".into(), ambient.into());
            assert_eq!(
                Config::from_map(&vars).unwrap().default_timezone,
                chrono_tz::UTC,
                "ambient TZ={ambient} should fall back to UTC"
            );
        }

        // DEFAULT_TIMEZONE overrides TZ (even an invalid TZ).
        vars.insert("DEFAULT_TIMEZONE".into(), "Europe/London".into());
        assert_eq!(
            Config::from_map(&vars).unwrap().default_timezone,
            chrono_tz::Europe::London
        );

        // Invalid DEFAULT_TIMEZONE fails fast.
        for bad in ["Local", "Not/A_Zone", "UTC\n"] {
            vars.insert("DEFAULT_TIMEZONE".into(), bad.into());
            assert!(
                Config::from_map(&vars).is_err(),
                "DEFAULT_TIMEZONE={bad} must fail startup"
            );
        }
    }

    #[test]
    fn parses_optional_upload_config() {
        let mut vars = BTreeMap::new();
        vars.insert(
            "DATABASE_URL".into(),
            "postgres://localhost/rust_home_server".into(),
        );
        let cfg = Config::from_map(&vars).unwrap();
        assert_eq!(cfg.upload_dir, None);
        assert_eq!(cfg.upload_max_bytes, DEFAULT_UPLOAD_MAX_BYTES);

        vars.insert("UPLOAD_DIR".into(), "  /var/lib/uploads  ".into());
        vars.insert("UPLOAD_MAX_BYTES".into(), "10485760".into());
        let cfg = Config::from_map(&vars).unwrap();
        assert_eq!(cfg.upload_dir, Some(PathBuf::from("/var/lib/uploads")));
        assert_eq!(cfg.upload_max_bytes, 10 * 1024 * 1024);

        for bad in ["0", "-5", "abc", "10MB"] {
            vars.insert("UPLOAD_MAX_BYTES".into(), bad.into());
            assert!(
                Config::from_map(&vars).is_err(),
                "UPLOAD_MAX_BYTES={bad} must fail"
            );
        }
    }

    #[test]
    fn validates_optional_vapid_config() {
        let mut vars = BTreeMap::new();
        vars.insert(
            "DATABASE_URL".into(),
            "postgres://localhost/rust_home_server".into(),
        );
        assert_eq!(Config::from_map(&vars).unwrap().vapid, None);

        // Empty strings stay cleanly disabled.
        vars.insert("VAPID_PUBLIC_KEY".into(), String::new());
        vars.insert("VAPID_PRIVATE_KEY".into(), String::new());
        vars.insert("VAPID_SUBJECT".into(), String::new());
        assert_eq!(Config::from_map(&vars).unwrap().vapid, None);

        // Whitespace-only must fail instead of silently disabling push.
        vars.insert("VAPID_SUBJECT".into(), "   ".into());
        assert!(Config::from_map(&vars).is_err());

        let (pub_b64, priv_b64) = crate::notify::crypto::tests::generate_test_vapid_pair();

        // Partial subsets fail loudly.
        vars.clear();
        vars.insert(
            "DATABASE_URL".into(),
            "postgres://localhost/rust_home_server".into(),
        );
        vars.insert("VAPID_PUBLIC_KEY".into(), pub_b64.clone());
        assert!(Config::from_map(&vars).is_err());

        vars.insert("VAPID_PRIVATE_KEY".into(), priv_b64.clone());
        assert!(Config::from_map(&vars).is_err());

        // Complete valid config succeeds and redacts private key in Debug.
        vars.insert("VAPID_SUBJECT".into(), "mailto:alerts@example.com".into());
        let cfg = Config::from_map(&vars).unwrap();
        let vapid = cfg.vapid.as_ref().expect("vapid enabled");
        assert_eq!(vapid.public_key, pub_b64);
        assert_eq!(vapid.subject, "mailto:alerts@example.com");
        assert!(!format!("{vapid:?}").contains(&priv_b64));

        // Mismatched keypair fails loudly.
        let (other_pub, _) = crate::notify::crypto::tests::generate_test_vapid_pair();
        vars.insert("VAPID_PUBLIC_KEY".into(), other_pub);
        assert!(Config::from_map(&vars).is_err());
    }
}
