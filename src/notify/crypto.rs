use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use ring::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::agreement::{self, ECDH_P256, EphemeralPrivateKey, UnparsedPublicKey};
use ring::hkdf;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
use serde::Serialize;
use url::Url;

/// Maximum plaintext payload length that fits in a single 4096-byte RFC 8291
/// `aes128gcm` HTTP request body (86B header + plaintext + 1B delimiter + 16B tag).
pub const MAX_PUSH_PLAINTEXT_BYTES: usize = 3993;

const AES128GCM_RECORD_SIZE: u32 = 4096;
const P256_UNCOMPRESSED_KEY_LEN: usize = 65;
const P256_SCALAR_LEN: usize = 32;
const AUTH_SECRET_LEN: usize = 16;
const SALT_LEN: usize = 16;
const CEK_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const VAPID_JWT_LIFETIME_SECS: i64 = 12 * 3600;

#[derive(Clone, PartialEq, Eq)]
pub struct VapidConfig {
    /// Canonical unpadded base64url-encoded 65-byte uncompressed P-256 public key.
    pub public_key: String,
    /// Raw 32-byte P-256 private scalar.
    private_key: [u8; P256_SCALAR_LEN],
    /// Raw 65-byte uncompressed P-256 public point.
    public_key_bytes: [u8; P256_UNCOMPRESSED_KEY_LEN],
    /// Contact URI (`mailto:...` or `https://...`).
    pub subject: String,
}

impl std::fmt::Debug for VapidConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VapidConfig")
            .field("public_key", &self.public_key)
            .field("private_key", &"[REDACTED]")
            .field("subject", &self.subject)
            .finish()
    }
}

impl VapidConfig {
    pub fn from_raw(
        public_key_raw: &str,
        private_key_raw: &str,
        subject_raw: &str,
    ) -> Result<Self, String> {
        let public_trimmed = public_key_raw.trim();
        let private_trimmed = private_key_raw.trim();
        let subject_trimmed = subject_raw.trim();

        let public_bytes = decode_strict_base64url(public_trimmed)
            .map_err(|err| format!("invalid VAPID_PUBLIC_KEY: {err}"))?;
        if public_bytes.len() != P256_UNCOMPRESSED_KEY_LEN || public_bytes[0] != 0x04 {
            return Err(
                "invalid VAPID_PUBLIC_KEY: must decode to a 65-byte uncompressed P-256 public key (0x04 prefix)"
                    .to_string(),
            );
        }

        let private_bytes = decode_strict_base64url(private_trimmed)
            .map_err(|err| format!("invalid VAPID_PRIVATE_KEY: {err}"))?;
        if private_bytes.len() != P256_SCALAR_LEN {
            return Err(
                "invalid VAPID_PRIVATE_KEY: must decode to a 32-byte P-256 private scalar"
                    .to_string(),
            );
        }

        // Verify the private scalar is valid on P-256 AND derives the exact supplied public point.
        let rng = SystemRandom::new();
        EcdsaKeyPair::from_private_key_and_public_key(
            &ECDSA_P256_SHA256_FIXED_SIGNING,
            &private_bytes,
            &public_bytes,
            &rng,
        )
        .map_err(|_| {
            "VAPID_PUBLIC_KEY and VAPID_PRIVATE_KEY do not form a valid matching P-256 keypair"
                .to_string()
        })?;

        validate_vapid_subject(subject_trimmed)?;

        let mut private_arr = [0u8; P256_SCALAR_LEN];
        private_arr.copy_from_slice(&private_bytes);
        let mut public_arr = [0u8; P256_UNCOMPRESSED_KEY_LEN];
        public_arr.copy_from_slice(&public_bytes);

        Ok(Self {
            public_key: URL_SAFE_NO_PAD.encode(public_arr),
            private_key: private_arr,
            public_key_bytes: public_arr,
            subject: subject_trimmed.to_string(),
        })
    }

    pub fn build_key_pair(&self) -> Result<EcdsaKeyPair, String> {
        let rng = SystemRandom::new();
        EcdsaKeyPair::from_private_key_and_public_key(
            &ECDSA_P256_SHA256_FIXED_SIGNING,
            &self.private_key,
            &self.public_key_bytes,
            &rng,
        )
        .map_err(|_| "failed to construct VAPID signing keypair".to_string())
    }
}

fn decode_strict_base64url(raw: &str) -> Result<Vec<u8>, String> {
    if raw.is_empty() {
        return Err("value is empty".to_string());
    }
    if raw.contains('=') {
        URL_SAFE
            .decode(raw)
            .map_err(|_| "must be valid base64url".to_string())
    } else {
        URL_SAFE_NO_PAD
            .decode(raw)
            .map_err(|_| "must be valid base64url".to_string())
    }
}

fn decode_web_push_key(raw: &str) -> Result<Vec<u8>, String> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("must be base64-encoded".to_string());
    }
    if raw.contains('=') {
        URL_SAFE
            .decode(raw)
            .or_else(|_| STANDARD.decode(raw))
            .map_err(|_| "must be base64-encoded".to_string())
    } else {
        URL_SAFE_NO_PAD
            .decode(raw)
            .or_else(|_| STANDARD_NO_PAD.decode(raw))
            .map_err(|_| "must be base64-encoded".to_string())
    }
}

pub fn validate_vapid_subject(subject: &str) -> Result<(), String> {
    if subject.is_empty() || !subject.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(
            "VAPID_SUBJECT must be a valid mailto: or https:// URI with no whitespace".to_string(),
        );
    }
    if let Some(addr) = subject.strip_prefix("mailto:") {
        let lower = addr.to_ascii_lowercase();
        if lower.starts_with("mailto:") || lower.starts_with("http:") || lower.starts_with("https:")
        {
            return Err("VAPID_SUBJECT mailto: address must not include a nested URI".to_string());
        }
        let Some((local, domain)) = addr.split_once('@') else {
            return Err("VAPID_SUBJECT mailto: must contain a valid email address".to_string());
        };
        let is_valid_local = !local.is_empty()
            && !local.starts_with('.')
            && !local.ends_with('.')
            && !local.contains("..")
            && local.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'.' | b'!'
                            | b'#'
                            | b'$'
                            | b'%'
                            | b'&'
                            | b'\''
                            | b'*'
                            | b'+'
                            | b'-'
                            | b'/'
                            | b'='
                            | b'?'
                            | b'^'
                            | b'_'
                            | b'`'
                            | b'{'
                            | b'|'
                            | b'}'
                            | b'~'
                    )
            });
        let is_valid_domain = !domain.is_empty()
            && domain.contains('.')
            && domain.split('.').all(|label| {
                !label.is_empty()
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
        if !is_valid_local || !is_valid_domain {
            return Err("VAPID_SUBJECT mailto: must contain a valid email address".to_string());
        }
        return Ok(());
    }
    if subject.starts_with("https://") {
        let parsed = Url::parse(subject)
            .map_err(|_| "VAPID_SUBJECT must be a valid https:// URL".to_string())?;
        if parsed.scheme() != "https" || parsed.host_str().is_none() {
            return Err("VAPID_SUBJECT https:// URL must include a host".to_string());
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err("VAPID_SUBJECT must not contain userinfo".to_string());
        }
        return Ok(());
    }
    Err("VAPID_SUBJECT must start with 'mailto:' or 'https://'".to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedSubscriptionKeys {
    pub p256dh: [u8; P256_UNCOMPRESSED_KEY_LEN],
    pub auth: [u8; AUTH_SECRET_LEN],
}

/// Validates and decodes a browser subscription's P-256 public key (`p256dh`)
/// and RFC 8291 16-byte authentication secret (`auth`).
pub fn validate_subscription_keys(
    p256dh: &str,
    auth: &str,
) -> Result<DecodedSubscriptionKeys, String> {
    let dh_bytes = decode_web_push_key(p256dh).map_err(|err| format!("keys.p256dh {err}"))?;
    if dh_bytes.len() != P256_UNCOMPRESSED_KEY_LEN || dh_bytes[0] != 0x04 {
        return Err("keys.p256dh must be a 65-byte uncompressed P-256 public key".to_string());
    }

    // `UnparsedPublicKey::new` does not validate curve membership; execute a
    // P-256 ECDH agreement to confirm the point lies on the curve.
    let rng = SystemRandom::new();
    let probe_private = EphemeralPrivateKey::generate(&ECDH_P256, &rng)
        .map_err(|_| "failed to initialize P-256 key validation".to_string())?;
    let peer = UnparsedPublicKey::new(&ECDH_P256, &dh_bytes);
    agreement::agree_ephemeral(probe_private, &peer, |_| ())
        .map_err(|_| "keys.p256dh is not a valid P-256 public key".to_string())?;

    let auth_bytes = decode_web_push_key(auth).map_err(|err| format!("keys.auth {err}"))?;
    if auth_bytes.len() != AUTH_SECRET_LEN {
        return Err("keys.auth must be a 16-byte secret".to_string());
    }

    let mut p256dh_arr = [0u8; P256_UNCOMPRESSED_KEY_LEN];
    p256dh_arr.copy_from_slice(&dh_bytes);
    let mut auth_arr = [0u8; AUTH_SECRET_LEN];
    auth_arr.copy_from_slice(&auth_bytes);

    Ok(DecodedSubscriptionKeys {
        p256dh: p256dh_arr,
        auth: auth_arr,
    })
}

struct HkdfLen(usize);

impl hkdf::KeyType for HkdfLen {
    fn len(&self) -> usize {
        self.0
    }
}

fn hkdf_expand_fixed<const N: usize>(prk: &hkdf::Prk, info: &[u8]) -> Result<[u8; N], String> {
    let info_slices = [info];
    let okm = prk
        .expand(&info_slices, HkdfLen(N))
        .map_err(|_| "HKDF expansion failed".to_string())?;
    let mut out = [0u8; N];
    okm.fill(&mut out)
        .map_err(|_| "HKDF output fill failed".to_string())?;
    Ok(out)
}

/// Encrypts `plaintext` using RFC 8291 `aes128gcm` content coding.
pub fn encrypt_aes128gcm(
    keys: &DecodedSubscriptionKeys,
    plaintext: &[u8],
) -> Result<Vec<u8>, String> {
    if plaintext.len() > MAX_PUSH_PLAINTEXT_BYTES {
        return Err(format!(
            "push payload exceeds maximum encrypted size ({MAX_PUSH_PLAINTEXT_BYTES} bytes)"
        ));
    }

    let rng = SystemRandom::new();
    let mut salt = [0u8; SALT_LEN];
    rng.fill(&mut salt)
        .map_err(|_| "failed to generate encryption salt".to_string())?;

    let as_private = EphemeralPrivateKey::generate(&ECDH_P256, &rng)
        .map_err(|_| "failed to generate ephemeral P-256 keypair".to_string())?;
    let as_public = as_private
        .compute_public_key()
        .map_err(|_| "failed to compute ephemeral P-256 public key".to_string())?;
    let as_public_bytes: [u8; P256_UNCOMPRESSED_KEY_LEN] = as_public
        .as_ref()
        .try_into()
        .map_err(|_| "unexpected ephemeral P-256 public key length".to_string())?;

    let ua_peer = UnparsedPublicKey::new(&ECDH_P256, &keys.p256dh);
    let ecdh_secret: [u8; P256_SCALAR_LEN] =
        agreement::agree_ephemeral(as_private, &ua_peer, |s| {
            let mut out = [0u8; P256_SCALAR_LEN];
            out.copy_from_slice(s);
            out
        })
        .map_err(|_| "ECDH agreement failed for subscriber public key".to_string())?;

    encrypt_aes128gcm_with_inputs(
        &keys.p256dh,
        &keys.auth,
        &as_public_bytes,
        &ecdh_secret,
        &salt,
        plaintext,
    )
}

pub(crate) fn encrypt_aes128gcm_with_inputs(
    ua_public: &[u8; P256_UNCOMPRESSED_KEY_LEN],
    auth_secret: &[u8; AUTH_SECRET_LEN],
    as_public: &[u8; P256_UNCOMPRESSED_KEY_LEN],
    ecdh_secret: &[u8; P256_SCALAR_LEN],
    salt: &[u8; SALT_LEN],
    plaintext: &[u8],
) -> Result<Vec<u8>, String> {
    if plaintext.len() > MAX_PUSH_PLAINTEXT_BYTES {
        return Err(format!(
            "push payload exceeds maximum encrypted size ({MAX_PUSH_PLAINTEXT_BYTES} bytes)"
        ));
    }

    // RFC 8291 §3.3: IKM = HKDF-Expand(HKDF-Extract(auth_secret, ecdh_secret), key_info, 32)
    let prk_key = hkdf::Salt::new(hkdf::HKDF_SHA256, auth_secret).extract(ecdh_secret);
    let mut key_info = Vec::with_capacity(14 + P256_UNCOMPRESSED_KEY_LEN * 2);
    key_info.extend_from_slice(b"WebPush: info\x00");
    key_info.extend_from_slice(ua_public);
    key_info.extend_from_slice(as_public);
    let ikm: [u8; 32] = hkdf_expand_fixed(&prk_key, &key_info)?;

    // RFC 8291 §3.4: CEK (16B) and NONCE (12B)
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(&ikm);
    let cek: [u8; CEK_LEN] = hkdf_expand_fixed(&prk, b"Content-Encoding: aes128gcm\x00")?;
    let nonce_bytes: [u8; NONCE_LEN] = hkdf_expand_fixed(&prk, b"Content-Encoding: nonce\x00")?;

    let unbound = UnboundKey::new(&AES_128_GCM, &cek)
        .map_err(|_| "failed to construct AES-128-GCM key".to_string())?;
    let sealing_key = LessSafeKey::new(unbound);
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);

    // Single final record: plaintext || 0x02 delimiter, then append 16-byte GCM tag.
    let mut record = Vec::with_capacity(plaintext.len() + 1 + AES_128_GCM.tag_len());
    record.extend_from_slice(plaintext);
    record.push(0x02);
    sealing_key
        .seal_in_place_append_tag(nonce, Aad::empty(), &mut record)
        .map_err(|_| "AES-128-GCM encryption failed".to_string())?;

    // RFC 8188 §2.1 header: salt (16B) || rs (4B BE) || idlen (1B = 65) || keyid (65B)
    let mut body = Vec::with_capacity(SALT_LEN + 4 + 1 + P256_UNCOMPRESSED_KEY_LEN + record.len());
    body.extend_from_slice(salt);
    body.extend_from_slice(&AES128GCM_RECORD_SIZE.to_be_bytes());
    body.push(P256_UNCOMPRESSED_KEY_LEN as u8);
    body.extend_from_slice(as_public);
    body.extend_from_slice(&record);
    Ok(body)
}

#[derive(Serialize)]
struct VapidJwtHeader<'a> {
    typ: &'a str,
    alg: &'a str,
}

#[derive(Serialize)]
struct VapidJwtClaims<'a> {
    aud: &'a str,
    exp: i64,
    sub: &'a str,
}

/// Builds the RFC 8292 `Authorization` header value (`vapid t=<jwt>, k=<pub>`).
pub fn build_vapid_authorization(
    key_pair: &EcdsaKeyPair,
    public_key_b64: &str,
    subject: &str,
    endpoint: &Url,
    now_unix_secs: i64,
) -> Result<String, String> {
    let aud = endpoint.origin().ascii_serialization();
    if aud == "null" {
        return Err("push endpoint has opaque origin".to_string());
    }

    let header_json = serde_json::to_vec(&VapidJwtHeader {
        typ: "JWT",
        alg: "ES256",
    })
    .map_err(|_| "failed to serialize VAPID JWT header".to_string())?;
    let claims_json = serde_json::to_vec(&VapidJwtClaims {
        aud: &aud,
        exp: now_unix_secs.saturating_add(VAPID_JWT_LIFETIME_SECS),
        sub: subject,
    })
    .map_err(|_| "failed to serialize VAPID JWT claims".to_string())?;

    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header_json),
        URL_SAFE_NO_PAD.encode(claims_json)
    );

    let rng = SystemRandom::new();
    let signature = key_pair
        .sign(&rng, signing_input.as_bytes())
        .map_err(|_| "failed to sign VAPID JWT".to_string())?;
    let jwt = format!(
        "{signing_input}.{}",
        URL_SAFE_NO_PAD.encode(signature.as_ref())
    );
    Ok(format!("vapid t={jwt}, k={public_key_b64}"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ring::signature::{
        ECDSA_P256_SHA256_FIXED, KeyPair as _, UnparsedPublicKey as SigPublicKey,
    };

    pub(crate) fn generate_test_vapid_pair() -> (String, String) {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap();
        let pub_bytes = kp.public_key().as_ref();
        assert_eq!(pub_bytes.len(), 65);
        let der = pkcs8.as_ref();
        let pos = der
            .windows(2)
            .position(|w| w == [0x04, 0x20])
            .expect("P-256 scalar octet string in PKCS#8");
        let priv_bytes = &der[pos + 2..pos + 34];
        (
            URL_SAFE_NO_PAD.encode(pub_bytes),
            URL_SAFE_NO_PAD.encode(priv_bytes),
        )
    }

    #[test]
    fn validates_vapid_config_and_redacts_private_key() {
        let (pub_b64, priv_b64) = generate_test_vapid_pair();
        let cfg = VapidConfig::from_raw(&pub_b64, &priv_b64, "mailto:alerts@example.com").unwrap();
        assert_eq!(cfg.public_key, pub_b64);
        assert_eq!(cfg.subject, "mailto:alerts@example.com");

        let debug_str = format!("{cfg:?}");
        assert!(debug_str.contains("[REDACTED]"));
        assert!(!debug_str.contains(&priv_b64));

        // HTTPS subject is valid too.
        VapidConfig::from_raw(&pub_b64, &priv_b64, "https://app.example.com").unwrap();

        // Mismatched public/private keypair fails loudly.
        let (other_pub, _) = generate_test_vapid_pair();
        assert!(VapidConfig::from_raw(&other_pub, &priv_b64, "mailto:alerts@example.com").is_err());

        // Invalid subjects fail loudly.
        for bad in [
            "",
            "alerts@example.com",
            "http://app.example.com",
            "mailto:not-an-email",
            "mailto:https://app.example.com",
            "mailto:Alerts<alerts@example.com>",
            "mailto:a@b,c@d.com",
            "mailto:alerts@localhost",
            "mailto:alerts@example.com ",
            "https://user:pass@app.example.com",
        ] {
            assert!(
                validate_vapid_subject(bad).is_err(),
                "subject {bad:?} should fail"
            );
        }
    }

    #[test]
    fn validates_subscriber_p256_and_auth_keys() {
        let (pub_b64, _) = generate_test_vapid_pair();
        let auth_b64 = URL_SAFE_NO_PAD.encode([7u8; 16]);
        let decoded = validate_subscription_keys(&pub_b64, &auth_b64).unwrap();
        assert_eq!(decoded.p256dh[0], 0x04);
        assert_eq!(decoded.auth, [7u8; 16]);

        // Off-curve 65-byte point starting with 0x04 must be rejected.
        let mut off_curve = [0u8; 65];
        off_curve[0] = 0x04;
        let off_curve_b64 = URL_SAFE_NO_PAD.encode(off_curve);
        assert!(validate_subscription_keys(&off_curve_b64, &auth_b64).is_err());

        // Wrong auth length must be rejected.
        let short_auth = URL_SAFE_NO_PAD.encode([1u8; 15]);
        assert!(validate_subscription_keys(&pub_b64, &short_auth).is_err());
    }

    #[test]
    fn matches_rfc_8291_appendix_a_test_vector() {
        // Exact test vector from RFC 8291 Appendix A ("Example"):
        // Plaintext: "When I grow up, I want to be a watermelon"
        let plaintext = b"When I grow up, I want to be a watermelon";
        let ua_public: [u8; 65] = URL_SAFE_NO_PAD
            .decode("BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4")
            .unwrap()
            .try_into()
            .unwrap();
        let as_public: [u8; 65] = URL_SAFE_NO_PAD
            .decode("BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8")
            .unwrap()
            .try_into()
            .unwrap();
        let auth_secret: [u8; 16] = URL_SAFE_NO_PAD
            .decode("BTBZMqHH6r4Tts7J_aSIgg")
            .unwrap()
            .try_into()
            .unwrap();
        let salt: [u8; 16] = URL_SAFE_NO_PAD
            .decode("DGv6ra1nlYgDCS1FRnbzlw")
            .unwrap()
            .try_into()
            .unwrap();
        let ecdh_secret: [u8; 32] = URL_SAFE_NO_PAD
            .decode("kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs")
            .unwrap()
            .try_into()
            .unwrap();

        let mut expected_body = URL_SAFE_NO_PAD
            .decode(
                "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8",
            )
            .unwrap();
        expected_body.extend_from_slice(
            &URL_SAFE_NO_PAD
                .decode(
                    "8pfeW0KbunFT06SuDKoJH9Ql87S1QUrdirN6GcG7sFz1y1sqLgVi1VhjVkHsUoEsbI_0LpXMuGvnzQ",
                )
                .unwrap(),
        );

        let actual = encrypt_aes128gcm_with_inputs(
            &ua_public,
            &auth_secret,
            &as_public,
            &ecdh_secret,
            &salt,
            plaintext,
        )
        .unwrap();
        assert_eq!(actual, expected_body);
    }

    #[test]
    fn round_trips_ephemeral_ecdh_encryption_and_decryption() {
        let rng = SystemRandom::new();
        let ua_private = EphemeralPrivateKey::generate(&ECDH_P256, &rng).unwrap();
        let ua_public_bytes: [u8; 65] = ua_private
            .compute_public_key()
            .unwrap()
            .as_ref()
            .try_into()
            .unwrap();
        let auth_secret = [0x5Au8; 16];
        let keys = DecodedSubscriptionKeys {
            p256dh: ua_public_bytes,
            auth: auth_secret,
        };

        let plaintext = br#"{"title":"Reminder","body":"Check backup","url":"/"}"#;
        let wire = encrypt_aes128gcm(&keys, plaintext).unwrap();
        assert!(wire.len() <= 4096);

        // Parse header: salt(16) || rs(4) || idlen(1) || as_public(65) || ciphertext
        let salt = &wire[0..16];
        let rs = u32::from_be_bytes(wire[16..20].try_into().unwrap());
        assert_eq!(rs, 4096);
        assert_eq!(wire[20], 65);
        let as_public = &wire[21..86];
        let mut ciphertext = wire[86..].to_vec();

        // Decrypt as the user agent using its private key and the header's sender public key.
        let ecdh: [u8; 32] = agreement::agree_ephemeral(
            ua_private,
            &UnparsedPublicKey::new(&ECDH_P256, as_public),
            |s| s.try_into().unwrap(),
        )
        .unwrap();
        let prk_key = hkdf::Salt::new(hkdf::HKDF_SHA256, &auth_secret).extract(&ecdh);
        let mut key_info = Vec::new();
        key_info.extend_from_slice(b"WebPush: info\x00");
        key_info.extend_from_slice(&ua_public_bytes);
        key_info.extend_from_slice(as_public);
        let ikm: [u8; 32] = hkdf_expand_fixed(&prk_key, &key_info).unwrap();
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(&ikm);
        let cek: [u8; 16] = hkdf_expand_fixed(&prk, b"Content-Encoding: aes128gcm\x00").unwrap();
        let nonce_bytes: [u8; 12] =
            hkdf_expand_fixed(&prk, b"Content-Encoding: nonce\x00").unwrap();

        let key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &cek).unwrap());
        let decrypted = key
            .open_in_place(
                Nonce::assume_unique_for_key(nonce_bytes),
                Aad::empty(),
                &mut ciphertext,
            )
            .unwrap();
        assert_eq!(decrypted.last().copied(), Some(0x02));
        assert_eq!(&decrypted[..decrypted.len() - 1], plaintext);
    }

    #[test]
    fn signs_and_verifies_vapid_jwt_authorization_header() {
        let (pub_b64, priv_b64) = generate_test_vapid_pair();
        let cfg = VapidConfig::from_raw(&pub_b64, &priv_b64, "mailto:alerts@example.com").unwrap();
        let kp = cfg.build_key_pair().unwrap();
        let endpoint = Url::parse("https://push.example.com:443/wpush/v2/token-abc").unwrap();

        let header =
            build_vapid_authorization(&kp, &cfg.public_key, &cfg.subject, &endpoint, 1_700_000_000)
                .unwrap();
        let rest = header.strip_prefix("vapid t=").unwrap();
        let (jwt, key_part) = rest.split_once(", k=").unwrap();
        assert_eq!(key_part, cfg.public_key);

        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        let sig = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        assert_eq!(sig.len(), 64);

        let verifier = SigPublicKey::new(&ECDSA_P256_SHA256_FIXED, &cfg.public_key_bytes);
        verifier.verify(signing_input.as_bytes(), &sig).unwrap();

        let claims: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(claims["aud"], "https://push.example.com");
        assert_eq!(claims["sub"], "mailto:alerts@example.com");
        assert_eq!(claims["exp"], 1_700_000_000 + VAPID_JWT_LIFETIME_SECS);
    }
}
