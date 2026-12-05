use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use axum::body::Bytes;
use base64::Engine as _;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::auth::User;
use crate::timezone::{Tz, parse_timezone};

const MAX_AVATAR_BYTES: usize = 2 * 1024 * 1024;
const MAX_NAME_LEN: usize = 120;
const ERROR_LOG_COOLDOWN: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvatarAsset {
    pub bytes: Bytes,
    pub content_type: &'static str,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HouseholdProfile {
    pub name: Option<String>,
    pub timezone: Option<Tz>,
    pub avatar: Option<Arc<AvatarAsset>>,
}

#[derive(Debug, Deserialize)]
struct ManifestFile {
    #[serde(default)]
    users: HashMap<String, ManifestUserEntry>,
}

#[derive(Debug, Deserialize)]
struct ManifestUserEntry {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    timezone: Option<String>,
    #[serde(default)]
    avatar: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    modified: SystemTime,
    len: u64,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl FileStamp {
    fn from_metadata(meta: &std::fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;

        Some(Self {
            modified: meta.modified().ok()?,
            len: meta.len(),
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
        })
    }
}

#[derive(Default)]
struct CachedManifest {
    stamp: Option<FileStamp>,
    last_error_logged: Option<Instant>,
    entries: HashMap<String, HouseholdProfile>,
}

struct HouseholdProfilesInner {
    path: PathBuf,
    cache: Mutex<CachedManifest>,
}

#[derive(Clone)]
pub struct HouseholdProfiles {
    inner: Arc<HouseholdProfilesInner>,
}

impl HouseholdProfiles {
    pub fn new(path: PathBuf) -> Self {
        Self {
            inner: Arc::new(HouseholdProfilesInner {
                path,
                cache: Mutex::new(CachedManifest::default()),
            }),
        }
    }

    pub fn profile_for(&self, email: &str) -> Option<HouseholdProfile> {
        self.lookup_profile(email)
    }

    pub async fn profile_for_async(&self, email: String) -> Option<HouseholdProfile> {
        let profiles = self.clone();
        tokio::task::spawn_blocking(move || profiles.profile_for(&email))
            .await
            .unwrap_or(None)
    }

    pub fn display_name_for(&self, email: &str) -> Option<String> {
        self.lookup_profile(email).and_then(|p| p.name)
    }

    pub async fn display_name_for_async(&self, email: String) -> Option<String> {
        let profiles = self.clone();
        tokio::task::spawn_blocking(move || profiles.display_name_for(&email))
            .await
            .unwrap_or(None)
    }

    pub fn apply_to_user(&self, user: &mut User) {
        let Some(profile) = self.lookup_profile(&user.email) else {
            user.avatar_url = None;
            return;
        };
        if let Some(name) = profile.name {
            user.name = name;
        }
        user.avatar_url = profile
            .avatar
            .as_ref()
            .map(|avatar| format!("/api/users/{}/avatar?v={}", user.id, avatar.version));
    }

    pub async fn apply_to_user_async(&self, mut user: User) -> User {
        let profiles = self.clone();
        match tokio::task::spawn_blocking(move || {
            profiles.apply_to_user(&mut user);
            user
        })
        .await
        {
            Ok(hydrated) => hydrated,
            Err(err) => {
                tracing::warn!(?err, "household profile hydration task panicked");
                unreachable!("household profile hydration task should not panic");
            }
        }
    }

    pub fn load_avatar(&self, email: &str) -> Option<Arc<AvatarAsset>> {
        self.lookup_profile(email)?.avatar
    }

    pub async fn load_avatar_async(&self, email: String) -> Option<Arc<AvatarAsset>> {
        let profiles = self.clone();
        tokio::task::spawn_blocking(move || profiles.load_avatar(&email))
            .await
            .unwrap_or(None)
    }

    fn lookup_profile(&self, email: &str) -> Option<HouseholdProfile> {
        let key = email.trim().to_ascii_lowercase();
        let manifest_path = &self.inner.path;

        let mut guard = self.inner.cache.lock().unwrap_or_else(|e| e.into_inner());
        match std::fs::metadata(manifest_path) {
            Ok(meta) => {
                let stamp = FileStamp::from_metadata(&meta);
                if stamp.is_none() || stamp != guard.stamp {
                    match std::fs::read_to_string(manifest_path) {
                        Ok(raw) => match serde_yaml_ng::from_str::<ManifestFile>(&raw) {
                            Ok(parsed) => {
                                guard.entries = normalize_manifest(parsed);
                                guard.stamp = stamp;
                                guard.last_error_logged = None;
                            }
                            Err(err) => {
                                tracing::warn!(
                                    path = %manifest_path.display(),
                                    ?err,
                                    "failed to parse household users YAML; keeping previous profiles"
                                );
                                guard.stamp = stamp;
                            }
                        },
                        Err(err) => {
                            if should_log_error(&mut guard.last_error_logged) {
                                tracing::warn!(
                                    path = %manifest_path.display(),
                                    ?err,
                                    "failed to read household users YAML; keeping previous profiles"
                                );
                            }
                        }
                    }
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                guard.stamp = None;
                guard.last_error_logged = None;
                guard.entries.clear();
            }
            Err(err) => {
                if should_log_error(&mut guard.last_error_logged) {
                    tracing::warn!(
                        path = %manifest_path.display(),
                        ?err,
                        "failed to stat household users YAML; keeping previous profiles"
                    );
                }
            }
        }

        guard.entries.get(&key).cloned()
    }
}

fn should_log_error(last_logged: &mut Option<Instant>) -> bool {
    let now = Instant::now();
    match *last_logged {
        Some(prev) if now.duration_since(prev) < ERROR_LOG_COOLDOWN => false,
        _ => {
            *last_logged = Some(now);
            true
        }
    }
}

fn normalize_manifest(manifest: ManifestFile) -> HashMap<String, HouseholdProfile> {
    let mut out = HashMap::with_capacity(manifest.users.len());
    for (raw_email, entry) in manifest.users {
        let email = raw_email.trim().to_ascii_lowercase();
        if email.is_empty() {
            continue;
        }
        let name = entry
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty() && n.chars().count() <= MAX_NAME_LEN)
            .filter(|n| !n.chars().any(char::is_control))
            .map(ToString::to_string);
        let timezone = entry.timezone.as_deref().and_then(|raw| {
            if raw.trim().is_empty() {
                return None;
            }
            match parse_timezone(raw) {
                Ok(tz) => Some(tz),
                Err(err) => {
                    tracing::warn!(
                        email = %email,
                        timezone = %raw,
                        %err,
                        "ignoring invalid timezone in household users YAML"
                    );
                    None
                }
            }
        });
        let avatar = entry.avatar.as_deref().and_then(|raw| {
            let decoded = decode_base64_avatar(raw);
            if decoded.is_none() && !raw.trim().is_empty() {
                tracing::warn!(
                    email = %email,
                    "ignoring invalid or unsupported base64 avatar in household users YAML"
                );
            }
            decoded.map(Arc::new)
        });
        out.insert(
            email,
            HouseholdProfile {
                name,
                timezone,
                avatar,
            },
        );
    }
    out
}

/// Decodes either a `data:image/<fmt>;base64,<payload>` data URI or raw base64-encoded
/// raster image (`png`, `jpeg`, `webp`, `gif`, `avif`), sniffing magic bytes so SVG and
/// non-image payloads are rejected.
fn decode_base64_avatar(raw: &str) -> Option<AvatarAsset> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let (declared_mime, b64_part) = if let Some(rest) = trimmed.strip_prefix("data:") {
        let (meta, payload) = rest.split_once(',')?;
        let mime = meta.strip_suffix(";base64")?.trim().to_ascii_lowercase();
        let normalized_mime = match mime.as_str() {
            "image/png" => "image/png",
            "image/jpeg" | "image/jpg" => "image/jpeg",
            "image/webp" => "image/webp",
            "image/gif" => "image/gif",
            "image/avif" => "image/avif",
            _ => return None,
        };
        (Some(normalized_mime), payload)
    } else {
        (None, trimmed)
    };

    let compact: String = b64_part.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        return None;
    }
    // Reject oversized inputs before allocating decoded bytes.
    let max_b64_len = (MAX_AVATAR_BYTES.div_ceil(3)) * 4;
    if compact.len() > max_b64_len {
        return None;
    }

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&compact)
        .ok()?;
    if bytes.is_empty() || bytes.len() > MAX_AVATAR_BYTES {
        return None;
    }

    let sniffed_mime = sniff_raster_image_mime(&bytes)?;
    if let Some(declared) = declared_mime
        && declared != sniffed_mime
    {
        return None;
    }

    let digest = Sha256::digest(&bytes);
    let version = hex::encode(&digest[..6]);
    Some(AvatarAsset {
        bytes: Bytes::from(bytes),
        content_type: sniffed_mime,
        version,
    })
}

pub(crate) fn sniff_raster_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if is_avif(bytes) {
        Some("image/avif")
    } else {
        None
    }
}

fn is_avif(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return false;
    }
    if &bytes[8..12] == b"avif" || &bytes[8..12] == b"avis" {
        return true;
    }
    let box_size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let end = box_size.min(bytes.len()).min(256);
    bytes.get(16..end).is_some_and(|brands| {
        brands
            .as_chunks::<4>()
            .0
            .iter()
            .any(|b| b == b"avif" || b == b"avis")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use uuid::Uuid;

    const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\nfake-png-payload";
    const WEBP_BYTES: &[u8] = b"RIFF\x10\x00\x00\x00WEBPfake-webp";

    fn sample_user(email: &str, name: &str) -> User {
        let now = Utc::now();
        User {
            id: Uuid::new_v4(),
            email: email.to_string(),
            name: name.to_string(),
            timezone: "UTC".to_string(),
            avatar_url: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn loads_data_uri_and_raw_base64_avatars_and_hot_reloads() {
        let dir = tempfile::tempdir().expect("tempdir");
        let yaml_path = dir.path().join("users.yaml");
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(PNG_BYTES);
        let webp_b64 = base64::engine::general_purpose::STANDARD.encode(WEBP_BYTES);

        std::fs::write(
            &yaml_path,
            format!(
                "users:\n  Alison@Example.com:\n    name: Alison\n    avatar: \"data:image/png;base64,{png_b64}\"\n  alex@example.com:\n    name: Alex\n    avatar: |\n      {}\n      {}\n",
                &webp_b64[..8],
                &webp_b64[8..]
            ),
        )
        .unwrap();

        let profiles = HouseholdProfiles::new(yaml_path.clone());
        let mut alison = sample_user("alison@example.com", "old-name");
        profiles.apply_to_user(&mut alison);

        assert_eq!(alison.name, "Alison");
        let alison_url = alison.avatar_url.clone().expect("avatar_url set");
        assert!(alison_url.starts_with(&format!("/api/users/{}/avatar?v=", alison.id)));

        let alison_asset = profiles
            .load_avatar("alison@example.com")
            .expect("alison avatar");
        assert_eq!(alison_asset.content_type, "image/png");
        assert_eq!(alison_asset.bytes, PNG_BYTES);

        let alex_asset = profiles
            .load_avatar("alex@example.com")
            .expect("alex raw base64 avatar");
        assert_eq!(alex_asset.content_type, "image/webp");
        assert_eq!(alex_asset.bytes, WEBP_BYTES);

        // Replacing avatar bytes rotates the ?v= cache-busting query string
        std::fs::write(
            &yaml_path,
            format!(
                "users:\n  alison@example.com:\n    name: Alison\n    avatar: \"{webp_b64}\"\n"
            ),
        )
        .unwrap();
        let mut replaced = sample_user("alison@example.com", "old-name");
        replaced.id = alison.id;
        profiles.apply_to_user(&mut replaced);
        let replaced_url = replaced.avatar_url.as_deref().expect("replaced avatar_url");
        assert!(replaced_url.starts_with(&format!("/api/users/{}/avatar?v=", alison.id)));
        assert_ne!(replaced_url, alison_url);
        let replaced_asset = profiles
            .load_avatar("alison@example.com")
            .expect("replaced alison avatar");
        assert_eq!(replaced_asset.content_type, "image/webp");
        assert_eq!(replaced_asset.bytes, WEBP_BYTES);

        // Update users.yaml (different size changes stamp immediately without sleep)
        std::fs::write(
            &yaml_path,
            "users:\n  alison@example.com:\n    name: Alison Smith\n",
        )
        .unwrap();

        let mut updated = sample_user("alison@example.com", "old-name");
        profiles.apply_to_user(&mut updated);
        assert_eq!(updated.name, "Alison Smith");
        assert_eq!(updated.avatar_url, None);
    }

    #[test]
    fn rejects_svg_mismatched_mime_and_non_image_base64() {
        let svg_b64 = base64::engine::general_purpose::STANDARD.encode(b"<svg><script/></svg>");
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(PNG_BYTES);
        let text_b64 = base64::engine::general_purpose::STANDARD.encode(b"not an image");

        assert!(decode_base64_avatar(&format!("data:image/svg+xml;base64,{svg_b64}")).is_none());
        assert!(decode_base64_avatar(&svg_b64).is_none());
        assert!(decode_base64_avatar(&format!("data:image/jpeg;base64,{png_b64}")).is_none());
        assert!(decode_base64_avatar(&text_b64).is_none());
        assert!(decode_base64_avatar("not-valid-base64!!!").is_none());

        // AVIF with mif1 major brand and avif in compatible brands should be accepted
        let avif_mif1 = b"\x00\x00\x00\x18ftypmif1\x00\x00\x00\x00mif1avif";
        let avif_b64 = base64::engine::general_purpose::STANDARD.encode(avif_mif1);
        let decoded = decode_base64_avatar(&avif_b64).expect("mif1+avif should decode");
        assert_eq!(decoded.content_type, "image/avif");

        // Size limit boundary: exact MAX_AVATAR_BYTES accepted, +1 byte rejected
        let mut at_limit = vec![0u8; MAX_AVATAR_BYTES];
        at_limit[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        let at_limit_b64 = base64::engine::general_purpose::STANDARD.encode(&at_limit);
        assert!(decode_base64_avatar(&at_limit_b64).is_some());

        at_limit.push(0);
        let over_limit_b64 = base64::engine::general_purpose::STANDARD.encode(&at_limit);
        assert!(decode_base64_avatar(&over_limit_b64).is_none());
    }

    #[test]
    fn keeps_previous_profiles_on_malformed_yaml_and_clears_when_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let yaml_path = dir.path().join("users.yaml");
        std::fs::write(&yaml_path, "users:\n  a@example.com:\n    name: Alice\n").unwrap();

        let profiles = HouseholdProfiles::new(yaml_path.clone());
        assert_eq!(
            profiles.display_name_for("a@example.com").as_deref(),
            Some("Alice")
        );

        // Corrupt YAML keeps the last good map
        std::fs::write(&yaml_path, "users: [not: valid: yaml\n").unwrap();
        assert_eq!(
            profiles.display_name_for("a@example.com").as_deref(),
            Some("Alice")
        );

        // Removing users.yaml clears cached entries
        std::fs::remove_file(&yaml_path).unwrap();
        assert_eq!(profiles.display_name_for("a@example.com"), None);
    }

    #[test]
    fn validates_names_without_dropping_avatars_and_reloads_on_atomic_replace() {
        let dir = tempfile::tempdir().expect("tempdir");
        let yaml_path = dir.path().join("users.yaml");
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(PNG_BYTES);
        let max_name = "a".repeat(MAX_NAME_LEN);
        let too_long = "b".repeat(MAX_NAME_LEN + 1);
        std::fs::write(
            &yaml_path,
            format!(
                "users:\n  blank@example.com:\n    name: \"   \"\n    avatar: \"{png_b64}\"\n  ctrl@example.com:\n    name: \"Bad\\u0007Name\"\n    avatar: \"{png_b64}\"\n  ok@example.com:\n    name: \"{max_name}\"\n  long@example.com:\n    name: \"{too_long}\"\n    avatar: \"{png_b64}\"\n"
            ),
        )
        .unwrap();

        let profiles = HouseholdProfiles::new(yaml_path.clone());

        for email in ["blank@example.com", "ctrl@example.com", "long@example.com"] {
            let mut u = sample_user(email, "Stored Name");
            profiles.apply_to_user(&mut u);
            assert_eq!(u.name, "Stored Name", "rejected name for {email}");
            assert!(u.avatar_url.is_some(), "valid avatar preserved for {email}");
        }
        assert_eq!(
            profiles.display_name_for("ok@example.com").as_deref(),
            Some(max_name.as_str())
        );

        // Atomic rename replacement with identical file length reloads via inode change
        std::fs::write(&yaml_path, "users:\n  a@example.com:\n    name: Alpha\n").unwrap();
        assert_eq!(
            profiles.display_name_for("a@example.com").as_deref(),
            Some("Alpha")
        );
        let tmp_path = dir.path().join("users.yaml.tmp");
        std::fs::write(&tmp_path, "users:\n  a@example.com:\n    name: Bravo\n").unwrap();
        std::fs::rename(&tmp_path, &yaml_path).unwrap();
        assert_eq!(
            profiles.display_name_for("a@example.com").as_deref(),
            Some("Bravo")
        );
    }

    #[test]
    fn parses_optional_timezone_as_seed_without_overriding_existing_user() {
        let dir = tempfile::tempdir().expect("tempdir");
        let yaml_path = dir.path().join("users.yaml");
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(PNG_BYTES);
        std::fs::write(
            &yaml_path,
            format!(
                "users:\n  valid@example.com:\n    name: Valid\n    timezone: America/Los_Angeles\n    avatar: \"{png_b64}\"\n  bad@example.com:\n    name: BadTz\n    timezone: Local\n    avatar: \"{png_b64}\"\n  unknown@example.com:\n    name: UnknownTz\n    timezone: Mars/Phobos\n"
            ),
        )
        .unwrap();

        let profiles = HouseholdProfiles::new(yaml_path);
        let valid = profiles
            .profile_for("valid@example.com")
            .expect("valid profile");
        assert_eq!(valid.name.as_deref(), Some("Valid"));
        assert_eq!(valid.timezone, Some(chrono_tz::America::Los_Angeles));

        // apply_to_user hydrates name and avatar only; timezone stays user-owned.
        let mut existing = sample_user("valid@example.com", "Old Name");
        existing.timezone = "Europe/Paris".to_string();
        profiles.apply_to_user(&mut existing);
        assert_eq!(existing.name, "Valid");
        assert_eq!(existing.timezone, "Europe/Paris");
        assert!(existing.avatar_url.is_some());

        // Invalid timezones are dropped without losing valid name/avatar fields.
        let bad = profiles
            .profile_for("bad@example.com")
            .expect("bad profile");
        assert_eq!(bad.name.as_deref(), Some("BadTz"));
        assert_eq!(bad.timezone, None);
        assert!(bad.avatar.is_some());

        let unknown = profiles
            .profile_for("unknown@example.com")
            .expect("unknown profile");
        assert_eq!(unknown.name.as_deref(), Some("UnknownTz"));
        assert_eq!(unknown.timezone, None);
    }
}
