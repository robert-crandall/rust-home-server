use std::collections::BTreeMap;
use std::net::TcpListener as StdTcpListener;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use reqwest::StatusCode;
use reqwest::header::{COOKIE, ORIGIN};
use rust_home_server::apiclient::{ClientConfig, mint_token_via_login};
use rust_home_server::db;
use rust_home_server::routes::AppState;
use serde_json::{Value, json};
use sqlx::{Connection, Executor, PgConnection, PgPool};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use uuid::Uuid;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn openapi_spec_matches_committed_file() {
    let mut generated = app::openapi_spec()
        .to_pretty_json()
        .expect("generate openapi json");
    generated.push('\n');
    let committed_path = repo_root().join("docs/openapi.json");
    let committed = std::fs::read_to_string(&committed_path).expect("read docs/openapi.json");
    assert_eq!(
        generated, committed,
        "docs/openapi.json is out of date; run `make spec`"
    );
}

#[test]
fn bun_lockfile_uses_default_registry_resolution() {
    let lock_path = repo_root().join("web/bun.lock");
    let lock = std::fs::read_to_string(&lock_path).expect("read web/bun.lock");
    assert!(
        !lock.contains("https://"),
        "web/bun.lock pins explicit tarball URLs; strip private registry URLs to \"\" so CI and Docker can resolve packages"
    );
}

#[test]
fn app_migrations_use_utc_timestamp_prefixes() {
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

    let mut seen_versions = BTreeMap::<i64, String>::new();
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
            "migration {name} must start with a valid 14-digit UTC timestamp"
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

#[test]
fn make_migration_creates_valid_timestamped_file_and_rejects_invalid_names() {
    let temp = tempfile::tempdir().expect("tempdir");
    let makefile = repo_root().join("Makefile");

    for bad in ["", "BadName", "123_start", "bad-dash", "../escape"] {
        let output = std::process::Command::new("make")
            .arg("-f")
            .arg(&makefile)
            .arg("migration")
            .arg(format!("NAME={bad}"))
            .current_dir(temp.path())
            .output()
            .expect("run make migration");
        assert!(
            !output.status.success(),
            "expected make migration NAME={bad:?} to fail"
        );
    }

    let output = std::process::Command::new("make")
        .arg("--no-print-directory")
        .arg("-f")
        .arg(&makefile)
        .arg("migration")
        .arg("NAME=add_sample_items")
        .current_dir(temp.path())
        .output()
        .expect("run make migration");
    assert!(
        output.status.success(),
        "make migration failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let rel_path = stdout
        .lines()
        .find_map(|line| line.strip_prefix("created "))
        .expect("stdout includes 'created <path>'");
    let file_name = rel_path
        .strip_prefix("migrations/")
        .expect("file created under migrations/");
    let (ts, rest) = file_name
        .split_once('_')
        .expect("timestamp prefix separator");
    assert_eq!(ts.len(), 14);
    assert!(chrono::NaiveDateTime::parse_from_str(ts, "%Y%m%d%H%M%S").is_ok());
    assert_eq!(rest, "add_sample_items.sql");
    assert!(temp.path().join(rel_path).is_file());
    assert!(!temp.path().join(format!("migrations/.{ts}.lock")).exists());

    // Pin `date` via a PATH stub so same-second collision tests are deterministic.
    const FIXED_TS: &str = "20261205010203";
    let fake_bin = temp.path().join("bin");
    std::fs::create_dir(&fake_bin).expect("create fake bin");
    let fake_date = fake_bin.join("date");
    std::fs::write(&fake_date, format!("#!/bin/sh\necho {FIXED_TS}\n")).expect("write fake date");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_date, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake date");
    }
    let stubbed_path = std::env::join_paths(
        std::iter::once(fake_bin).chain(
            std::env::var_os("PATH")
                .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
                .unwrap_or_default(),
        ),
    )
    .expect("join PATH");

    std::fs::write(
        temp.path()
            .join(format!("migrations/{FIXED_TS}_existing_other.sql")),
        "",
    )
    .expect("seed colliding timestamp file");
    let collide = std::process::Command::new("make")
        .arg("-f")
        .arg(&makefile)
        .arg("migration")
        .arg("NAME=different_name_same_second")
        .env("PATH", &stubbed_path)
        .current_dir(temp.path())
        .output()
        .expect("run colliding make migration");
    assert!(
        !collide.status.success(),
        "expected make migration to reject duplicate timestamp version even with a different NAME"
    );
    assert!(
        !temp
            .path()
            .join(format!("migrations/.{FIXED_TS}.lock"))
            .exists(),
        "collision failure should clean up its timestamp lock"
    );

    // Pre-seed timestamp lock dir to verify concurrent callers fail without
    // creating a duplicate migration or removing another caller's lock.
    let lock_temp = tempfile::tempdir().expect("lock tempdir");
    let lock_dir = lock_temp
        .path()
        .join(format!("migrations/.{FIXED_TS}.lock"));
    std::fs::create_dir_all(&lock_dir).expect("seed timestamp lock dir");
    let locked = std::process::Command::new("make")
        .arg("-f")
        .arg(&makefile)
        .arg("migration")
        .arg("NAME=concurrent_second_caller")
        .env("PATH", &stubbed_path)
        .current_dir(lock_temp.path())
        .output()
        .expect("run locked make migration");
    assert!(
        !locked.status.success(),
        "expected make migration to fail when timestamp lock is held"
    );
    assert!(lock_dir.is_dir());
    let created_sql: Vec<_> = std::fs::read_dir(lock_temp.path().join("migrations"))
        .expect("read locked migrations dir")
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".sql"))
        .collect();
    assert!(created_sql.is_empty());
}

#[test]
fn built_spa_includes_compiled_daisyui_themes() {
    let build_dir = repo_root().join("web/build");
    let index_html =
        std::fs::read_to_string(build_dir.join("index.html")).expect("read web/build/index.html");
    let (head, _) = index_html
        .split_once("</head>")
        .expect("index.html has </head>");
    assert!(
        head.contains("<script src=\"/theme.js\"></script>"),
        "web/build/index.html must load /theme.js blocking in <head> before paint"
    );

    let css_files: Vec<PathBuf> = std::fs::read_dir(build_dir.join("assets"))
        .expect("read web/build/assets")
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            (path.extension().and_then(|e| e.to_str()) == Some("css")).then_some(path)
        })
        .collect();
    assert!(
        !css_files.is_empty(),
        "expected compiled CSS bundle in web/build/assets"
    );

    let combined_css = css_files
        .iter()
        .map(|path| std::fs::read_to_string(path).expect("read compiled css"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        combined_css.contains("data-theme=light")
            && combined_css.contains("data-theme=dark")
            && combined_css.contains("prefers-color-scheme:dark")
            && combined_css.contains(":root:not([data-theme])")
            && combined_css.contains("--color-base-100")
            && combined_css.contains("--color-primary"),
        "compiled CSS must include DaisyUI light, dark, and prefers-color-scheme:dark theme rules"
    );
    assert!(
        !combined_css.contains("@plugin") && !combined_css.contains("@theme"),
        "compiled CSS must not contain unprocessed Tailwind/DaisyUI @plugin or @theme directives"
    );
}

#[test]
fn publish_plan_script_matrix() {
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let other_sha = "fedcba9876543210fedcba9876543210fedcba98";

    struct Case {
        name: &'static str,
        env: Vec<(&'static str, &'static str)>,
        want_publish: &'static str,
        want_promote: &'static str,
        want_ref: &'static str,
        want_sha_tag: &'static str,
        want_version: &'static str,
    }

    let cases = vec![
        Case {
            name: "green push CI at main tip publishes and promotes",
            env: vec![
                ("EVENT_NAME", "workflow_run"),
                ("REPOSITORY", "Example-Org/Mixed-Case-App"),
                ("RUN_EVENT", "push"),
                ("RUN_CONCLUSION", "success"),
                ("RUN_HEAD_SHA", sha),
                ("BRANCH_TIP", sha),
            ],
            want_publish: "true",
            want_promote: "true",
            want_ref: sha,
            want_sha_tag: "sha-0123456789abcdef0123456789abcdef01234567",
            want_version: "",
        },
        Case {
            name: "pull_request CI run never publishes even if tip matches",
            env: vec![
                ("EVENT_NAME", "workflow_run"),
                ("REPOSITORY", "Example-Org/Mixed-Case-App"),
                ("RUN_EVENT", "pull_request"),
                ("RUN_CONCLUSION", "success"),
                ("RUN_HEAD_SHA", sha),
                ("BRANCH_TIP", sha),
            ],
            want_publish: "false",
            want_promote: "false",
            want_ref: "",
            want_sha_tag: "",
            want_version: "",
        },
        Case {
            name: "stale main CI run declines when main moved",
            env: vec![
                ("EVENT_NAME", "workflow_run"),
                ("REPOSITORY", "Example-Org/Mixed-Case-App"),
                ("RUN_EVENT", "push"),
                ("RUN_CONCLUSION", "success"),
                ("RUN_HEAD_SHA", sha),
                ("BRANCH_TIP", other_sha),
            ],
            want_publish: "false",
            want_promote: "false",
            want_ref: "",
            want_sha_tag: "",
            want_version: "",
        },
        Case {
            name: "failed CI run declines",
            env: vec![
                ("EVENT_NAME", "workflow_run"),
                ("REPOSITORY", "Example-Org/Mixed-Case-App"),
                ("RUN_EVENT", "push"),
                ("RUN_CONCLUSION", "failure"),
                ("RUN_HEAD_SHA", sha),
                ("BRANCH_TIP", sha),
            ],
            want_publish: "false",
            want_promote: "false",
            want_ref: "",
            want_sha_tag: "",
            want_version: "",
        },
        Case {
            name: "version tag push publishes immutable tag without moving main",
            env: vec![
                ("EVENT_NAME", "push"),
                ("REPOSITORY", "Example-Org/Mixed-Case-App"),
                ("GITHUB_REF", "refs/tags/v0.2.0"),
                ("SHA", sha),
            ],
            want_publish: "true",
            want_promote: "false",
            want_ref: sha,
            want_sha_tag: "",
            want_version: "v0.2.0",
        },
        Case {
            name: "workflow_dispatch on main publishes and promotes",
            env: vec![
                ("EVENT_NAME", "workflow_dispatch"),
                ("REPOSITORY", "Example-Org/Mixed-Case-App"),
                ("GITHUB_REF", "refs/heads/main"),
                ("SHA", sha),
            ],
            want_publish: "true",
            want_promote: "true",
            want_ref: sha,
            want_sha_tag: "sha-0123456789abcdef0123456789abcdef01234567",
            want_version: "",
        },
        Case {
            name: "workflow_dispatch on feature branch is rejected",
            env: vec![
                ("EVENT_NAME", "workflow_dispatch"),
                ("REPOSITORY", "Example-Org/Mixed-Case-App"),
                ("GITHUB_REF", "refs/heads/feature-branch"),
                ("SHA", sha),
            ],
            want_publish: "false",
            want_promote: "false",
            want_ref: "",
            want_sha_tag: "",
            want_version: "",
        },
    ];

    let script = repo_root().join("scripts/ci/publish-plan.sh");
    for tc in cases {
        let output = std::process::Command::new(&script)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .envs(tc.env)
            .output()
            .expect("run publish-plan.sh");
        assert!(
            output.status.success(),
            "case '{}' exited non-zero: {}",
            tc.name,
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
        let parsed: BTreeMap<&str, &str> = stdout
            .lines()
            .map(|line| line.split_once('=').expect("key=value line"))
            .collect();

        assert_eq!(
            parsed.get("image").copied(),
            Some("ghcr.io/example-org/mixed-case-app"),
            "case '{}': image must be lowercased",
            tc.name
        );
        assert_eq!(
            parsed.get("publish").copied(),
            Some(tc.want_publish),
            "{}",
            tc.name
        );
        assert_eq!(
            parsed.get("promote_main").copied(),
            Some(tc.want_promote),
            "{}",
            tc.name
        );
        assert_eq!(parsed.get("ref").copied(), Some(tc.want_ref), "{}", tc.name);
        assert_eq!(
            parsed.get("sha_tag").copied(),
            Some(tc.want_sha_tag),
            "{}",
            tc.name
        );
        assert_eq!(
            parsed.get("version").copied(),
            Some(tc.want_version),
            "{}",
            tc.name
        );
    }
}

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    Some((width, height))
}

fn write_solid_rgba_png(path: &std::path::Path, width: u32, height: u32, rgba: [u8; 4]) {
    let script = r#"
import struct, sys, zlib
path, w, h, r, g, b, a = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4]), int(sys.argv[5]), int(sys.argv[6]), int(sys.argv[7])
def chunk(t, d):
    return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xFFFFFFFF)
ihdr = struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0)
row = b"\x00" + bytes((r, g, b, a)) * w
idat = zlib.compress(row * h, level=1)
with open(path, "wb") as f:
    f.write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", idat) + chunk(b"IEND", b""))
"#;
    let status = std::process::Command::new("python3")
        .args([
            "-c",
            script,
            path.to_str().expect("utf8 path"),
            &width.to_string(),
            &height.to_string(),
            &rgba[0].to_string(),
            &rgba[1].to_string(),
            &rgba[2].to_string(),
            &rgba[3].to_string(),
        ])
        .status()
        .expect("write test png");
    assert!(status.success(), "failed to write test PNG");
}

#[test]
fn render_icons_script_validates_and_renders_variants() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let script = repo_root().join("scripts/render-icons.py");
    let out_dir = tmp.path().join("out");

    // 1. Reject non-PNG (e.g. SVG)
    let svg_path = tmp.path().join("icon.svg");
    std::fs::write(&svg_path, "<svg xmlns=\"http://www.w3.org/2000/svg\"/>").unwrap();
    assert!(
        !std::process::Command::new("python3")
            .args([
                script.to_str().unwrap(),
                "--out-dir",
                out_dir.to_str().unwrap(),
                svg_path.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success(),
        "SVG input should be rejected"
    );

    // 2. Reject non-square and too-small PNGs
    let rect_png = tmp.path().join("rect.png");
    write_solid_rgba_png(&rect_png, 600, 512, [10, 20, 30, 255]);
    assert!(
        !std::process::Command::new("python3")
            .args([
                script.to_str().unwrap(),
                "--out-dir",
                out_dir.to_str().unwrap(),
                rect_png.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success(),
        "non-square PNG should be rejected"
    );

    let small_png = tmp.path().join("small.png");
    write_solid_rgba_png(&small_png, 192, 192, [10, 20, 30, 255]);
    assert!(
        !std::process::Command::new("python3")
            .args([
                script.to_str().unwrap(),
                "--out-dir",
                out_dir.to_str().unwrap(),
                small_png.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success(),
        "< 512x512 PNG should be rejected"
    );

    // 3. Valid indexed palette + tRNS PNG renders 512 and 192 preserving alpha
    let pal_png = tmp.path().join("palette.png");
    let make_variants = r#"
import struct, sys, zlib
def chunk(t, d):
    return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xFFFFFFFF)

# 512x512 indexed PNG: index 0 = transparent, index 1 = opaque teal
plte = bytes([0, 0, 0, 20, 180, 140])
trns = bytes([0, 255])
rows = bytearray()
for y in range(512):
    rows.append(0)
    if y < 64:
        rows.extend(b"\x00" * 512)
    else:
        rows.extend(b"\x01" * 512)
ihdr = struct.pack(">IIBBBBB", 512, 512, 8, 3, 0, 0, 0)
with open(sys.argv[1], "wb") as f:
    f.write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"PLTE", plte) + chunk(b"tRNS", trns) + chunk(b"IDAT", zlib.compress(bytes(rows), 1)) + chunk(b"IEND", b""))

# 512x512 16-bit RGB PNG with linear gAMA=1.0 chunk
ihdr16 = struct.pack(">IIBBBBB", 512, 512, 16, 2, 0, 0, 0)
gama16 = struct.pack(">I", 100000)
row16 = b"\x00" + struct.pack(">HHH", 0x3300, 0x6600, 0x9900) * 512
with open(sys.argv[2], "wb") as f:
    f.write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr16) + chunk(b"gAMA", gama16) + chunk(b"IDAT", zlib.compress(row16 * 512, 1)) + chunk(b"IEND", b""))
"#;
    let rgb16_png = tmp.path().join("rgb16.png");
    assert!(
        std::process::Command::new("python3")
            .args([
                "-c",
                make_variants,
                pal_png.to_str().unwrap(),
                rgb16_png.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success()
    );

    for (label, path) in [("palette+tRNS", &pal_png), ("16-bit RGB", &rgb16_png)] {
        let out = std::process::Command::new("python3")
            .args([
                script.to_str().unwrap(),
                "--out-dir",
                out_dir.to_str().unwrap(),
                path.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "render-icons.py failed for {label}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            png_dimensions(&std::fs::read(out_dir.join("icon-512.png")).unwrap()),
            Some((512, 512))
        );
        assert_eq!(
            png_dimensions(&std::fs::read(out_dir.join("icon-192.png")).unwrap()),
            Some((192, 192))
        );
        if label == "palette+tRNS" {
            let check_alpha = r#"
import importlib.util, sys
from pathlib import Path
spec = importlib.util.spec_from_file_location("ri", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
w, h, rgba, _ = mod.decode_png_rgba8(Path(sys.argv[2]).read_bytes())
assert (w, h) == (192, 192)
assert rgba[3] == 0, f"expected transparent top-left pixel, got alpha={rgba[3]}"
center = (100 * w + 100) * 4
assert rgba[center + 3] == 255, f"expected opaque center pixel, got alpha={rgba[center + 3]}"
"#;
            let status = std::process::Command::new("python3")
                .args([
                    "-B",
                    "-c",
                    check_alpha,
                    script.to_str().unwrap(),
                    out_dir.join("icon-192.png").to_str().unwrap(),
                ])
                .status()
                .unwrap();
            assert!(
                status.success(),
                "palette+tRNS transparency was not preserved"
            );
        }
        if label == "16-bit RGB" {
            let check_gama = r#"
import importlib.util, struct, sys
from pathlib import Path
spec = importlib.util.spec_from_file_location("ri", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
for p in sys.argv[2:]:
    _, _, _, chunks = mod.decode_png_rgba8(Path(p).read_bytes())
    assert (b"gAMA", struct.pack(">I", 100000)) in chunks, f"gAMA missing in {p}: {chunks}"
"#;
            let status = std::process::Command::new("python3")
                .args([
                    "-B",
                    "-c",
                    check_gama,
                    script.to_str().unwrap(),
                    out_dir.join("icon-512.png").to_str().unwrap(),
                    out_dir.join("icon-192.png").to_str().unwrap(),
                ])
                .status()
                .unwrap();
            assert!(status.success(), "gAMA color-space chunk was not preserved");
        }
    }

    // 4. Reject identical icon when --reject-sha256 matches rendered RGBA pixels
    let digest_out = std::process::Command::new("python3")
        .args([
            "-B",
            "-c",
            r#"
import hashlib, importlib.util, sys
from pathlib import Path
spec = importlib.util.spec_from_file_location("ri", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
_, _, rgba, _ = mod.decode_png_rgba8(Path(sys.argv[2]).read_bytes())
print(hashlib.sha256(rgba).hexdigest(), end="")
"#,
            script.to_str().unwrap(),
            out_dir.join("icon-512.png").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(digest_out.status.success());
    let digest = String::from_utf8(digest_out.stdout).unwrap();
    assert!(
        !std::process::Command::new("python3")
            .args([
                "-B",
                script.to_str().unwrap(),
                "--out-dir",
                out_dir.to_str().unwrap(),
                "--reject-sha256",
                &digest,
                rgb16_png.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success(),
        "--reject-sha256 should reject an identical rendered icon"
    );
}

struct TestDb {
    admin_url: String,
    db_name: String,
    db_url: String,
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
        let db_name = format!("home_app_test_{}", Uuid::new_v4().simple());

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

        let pool = db::connect_and_migrate_with(
            &db_url,
            &app::APP_MIGRATOR,
            app::LEGACY_SKIP_CORE_MIGRATIONS,
        )
        .await
        .expect("connect and run sqlx migrations");

        Some(Self {
            admin_url: base_url,
            db_name,
            db_url,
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

#[tokio::test]
async fn production_requires_edge_auth_unless_local_auth_enabled() {
    let Some(tdb) = TestDb::setup().await else {
        return;
    };
    let server_bin = env!("CARGO_BIN_EXE_home-app");
    let temp_dir = tempfile::tempdir().expect("tempdir");

    // APP_ENV=production without FORWARD_AUTH_SECRET, CF_ACCESS_*, or ALLOW_LOCAL_AUTH=true fails startup.
    let child = Command::new(server_bin)
        .current_dir(temp_dir.path())
        .env("DATABASE_URL", &tdb.db_url)
        .env("APP_ENV", "production")
        .env("FORWARD_AUTH_SECRET", "")
        .env("CF_ACCESS_TEAM_DOMAIN", "")
        .env("CF_ACCESS_AUD", "")
        .env("ALLOW_LOCAL_AUTH", "false")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn home-app binary");
    let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .expect("production rejection must exit promptly without hanging")
        .expect("wait for home-app binary");
    assert!(
        !output.status.success(),
        "production startup must fail without edge auth or ALLOW_LOCAL_AUTH=true"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("FORWARD_AUTH_SECRET"),
        "expected helpful error mentioning FORWARD_AUTH_SECRET, got: {stderr}"
    );

    // Production CF Access mode (secure_cookies=true, allow_local_auth=false) rejects local register/login/cookie auth.
    let prod_cf_state = AppState {
        secure_cookies: true,
        cf_access: Some(rust_home_server::auth::CfAccessAuth::new(
            rust_home_server::config::CfAccessConfig {
                team_domain: "https://example.cloudflareaccess.com".to_string(),
                aud: "aud-tag".to_string(),
            },
        )),
        ..AppState::new(tdb.pool.clone()).with_meta(app::META)
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app::build_router(prod_cf_state)).await;
    });
    let client = reqwest::Client::new();
    let app_info_resp = client
        .get(format!("http://{addr}/api/app"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        app_info_resp
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private, no-store")
    );
    let app_info: Value = app_info_resp.json().await.unwrap();
    assert_eq!(app_info["registrationOpen"], json!(false));

    let healthz_resp = client
        .get(format!("http://{addr}/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(healthz_resp.status(), StatusCode::OK);
    assert!(
        healthz_resp
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .is_none(),
        "/healthz should not receive forced /api/* Cache-Control header"
    );

    // Production (secure_cookies=true) rejects same-host http:// Origin on unsafe requests,
    // while allowing same-host https:// Origin.
    let http_origin_logout = client
        .post(format!("http://{addr}/api/auth/logout"))
        .header(ORIGIN, format!("http://{addr}"))
        .send()
        .await
        .unwrap();
    assert_eq!(http_origin_logout.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        http_origin_logout
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private, no-store")
    );

    let https_origin_logout = client
        .post(format!("http://{addr}/api/auth/logout"))
        .header(ORIGIN, format!("https://{addr}"))
        .send()
        .await
        .unwrap();
    assert_eq!(https_origin_logout.status(), StatusCode::OK);
    assert_eq!(
        https_origin_logout
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private, no-store")
    );

    let reg = client
        .post(format!("http://{addr}/api/auth/register"))
        .json(&json!({"email": "bypass@example.com", "password": "strong-passphrase"}))
        .send()
        .await
        .unwrap();
    assert_eq!(reg.status(), StatusCode::CONFLICT);

    let login = client
        .post(format!("http://{addr}/api/auth/login"))
        .json(&json!({"email": "bypass@example.com", "password": "strong-passphrase"}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::CONFLICT);

    // Seed a real user + session cookie directly in Postgres and verify cookie fallback is rejected.
    let pw = rust_home_server::auth::hash_password("strong-passphrase".to_string())
        .await
        .unwrap();
    let (_user, raw_session) = rust_home_server::auth::register_user_with_session(
        &tdb.pool,
        "seeded@example.com",
        &pw,
        "Seeded",
        rust_home_server::timezone::DEFAULT_TIMEZONE_NAME,
    )
    .await
    .unwrap();
    let me = client
        .get(format!("http://{addr}/api/auth/me"))
        .header(COOKIE, format!("home_app_session={raw_session}"))
        .send()
        .await
        .unwrap();
    assert_eq!(me.status(), StatusCode::UNAUTHORIZED);

    tdb.teardown().await;
}

#[tokio::test]
async fn binaries_spa_healthcheck_and_mcp_stdio_end_to_end() {
    let Some(tdb) = TestDb::setup().await else {
        return;
    };

    // Reserve a free port for the compiled `home-app` server binary
    let probe = StdTcpListener::bind("127.0.0.1:0").expect("reserve port");
    let addr = probe.local_addr().expect("local addr");
    drop(probe);

    let temp_dir = std::env::temp_dir().join(format!("home-app-mcp-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).expect("create temp test dir");

    let server_bin = env!("CARGO_BIN_EXE_home-app");
    let mut server_child = Command::new(server_bin)
        .current_dir(&temp_dir)
        .env("DATABASE_URL", &tdb.db_url)
        .env("ADDR", addr.to_string())
        .env("APP_ENV", "development")
        .env_remove("FORWARD_AUTH_SECRET")
        .env_remove("CF_ACCESS_TEAM_DOMAIN")
        .env_remove("CF_ACCESS_AUD")
        .env_remove("ALLOW_LOCAL_AUTH")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn home-app binary");

    let base_url = format!("http://{addr}");
    let http = reqwest::Client::builder()
        .cookie_store(true)
        .build()
        .unwrap();

    let mut healthy = false;
    for _ in 0..50 {
        if let Ok(resp) = http.get(format!("{base_url}/healthz")).send().await
            && resp.status() == StatusCode::OK
        {
            healthy = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        healthy,
        "home-app binary did not become healthy on {base_url}"
    );

    // 1. Embedded Solid 2.0 SPA assets + client-side route fallback + API 404 boundary
    let root_html = http.get(&base_url).send().await.unwrap();
    assert_eq!(root_html.status(), StatusCode::OK);
    let body = root_html.text().await.unwrap();
    assert!(body.contains("<div id=\"app\"></div>"));

    let spa_route = http.get(format!("{base_url}/login")).send().await.unwrap();
    assert_eq!(spa_route.status(), StatusCode::OK);

    let theme_js = http
        .get(format!("{base_url}/theme.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(theme_js.status(), StatusCode::OK);

    let manifest_resp = http
        .get(format!("{base_url}/manifest.webmanifest"))
        .send()
        .await
        .unwrap();
    assert_eq!(manifest_resp.status(), StatusCode::OK);
    assert_eq!(
        manifest_resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/manifest+json")
    );

    let icon_resp = http
        .get(format!("{base_url}/icon-192.png"))
        .send()
        .await
        .unwrap();
    assert_eq!(icon_resp.status(), StatusCode::OK);
    assert_eq!(
        icon_resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );

    let api_404 = http
        .get(format!("{base_url}/api/does-not-exist"))
        .send()
        .await
        .unwrap();
    assert_eq!(api_404.status(), StatusCode::NOT_FOUND);

    // 2. Built-in container healthcheck subcommand (`home-app healthcheck`)
    let hc_status = Command::new(server_bin)
        .arg("healthcheck")
        .env("ADDR", addr.to_string())
        .status()
        .await
        .expect("run home-app healthcheck");
    assert!(hc_status.success(), "home-app healthcheck failed");

    // 3. Register a user, mint MCP config (0600), and exercise home-app-mcp over stdio
    let reg = http
        .post(format!("{base_url}/api/auth/register"))
        .json(&json!({
            "email": "agent@example.com",
            "password": "mcp-strong-passphrase",
            "name": "Homelab Agent"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(reg.status(), StatusCode::CREATED);

    let second_reg = reqwest::Client::new()
        .post(format!("{base_url}/api/auth/register"))
        .json(&json!({
            "email": "second@example.com",
            "password": "second-strong-passphrase"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(second_reg.status(), StatusCode::CREATED);

    let minted = mint_token_via_login(
        &base_url,
        "agent@example.com",
        "mcp-strong-passphrase",
        "stdio-test",
        None,
        None,
    )
    .await
    .expect("mint token via login");

    let cfg_path = temp_dir.join("home-app.json");
    let cfg = ClientConfig {
        app_url: base_url.clone(),
        token: minted.token.clone(),
        cf_access_client_id: None,
        cf_access_client_secret: None,
    };
    cfg.write_atomic(&cfg_path)
        .expect("write atomic mcp config");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "MCP config must be written with 0600 permissions"
        );
    }

    // Invoke `home-app-mcp --config <path>` without `serve` to verify default subcommand dispatch
    let mcp_bin = env!("CARGO_BIN_EXE_home-app-mcp");
    let mut mcp_child = Command::new(mcp_bin)
        .arg("--config")
        .arg(&cfg_path)
        .env_remove("MCP_APP_URL")
        .env_remove("MCP_APP_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn home-app-mcp");

    let mut mcp_stdin = mcp_child.stdin.take().unwrap();
    let mut mcp_lines = BufReader::new(mcp_child.stdout.take().unwrap()).lines();

    // JSON-RPC 1: initialize
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "integration-test", "version": "0.1.0" }
        }
    });
    mcp_stdin
        .write_all(format!("{init_req}\n").as_bytes())
        .await
        .unwrap();
    mcp_stdin.flush().await.unwrap();

    let init_line = tokio::time::timeout(Duration::from_secs(5), mcp_lines.next_line())
        .await
        .expect("initialize timeout")
        .expect("read initialize line")
        .expect("initialize eof");
    let init_resp: Value = serde_json::from_str(&init_line).unwrap();
    assert_eq!(init_resp["id"], 1);
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "home-app-mcp");

    // JSON-RPC notification: notifications/initialized
    let initialized_notif = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    mcp_stdin
        .write_all(format!("{initialized_notif}\n").as_bytes())
        .await
        .unwrap();

    // JSON-RPC 2: tools/call whoami
    let call_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "whoami",
            "arguments": {}
        }
    });
    mcp_stdin
        .write_all(format!("{call_req}\n").as_bytes())
        .await
        .unwrap();
    mcp_stdin.flush().await.unwrap();

    let call_line = tokio::time::timeout(Duration::from_secs(5), mcp_lines.next_line())
        .await
        .expect("whoami timeout")
        .expect("read whoami line")
        .expect("whoami eof");
    let call_resp: Value = serde_json::from_str(&call_line).unwrap();
    assert_eq!(call_resp["id"], 2);
    let text = call_resp["result"]["content"][0]["text"]
        .as_str()
        .expect("whoami text content");
    let whoami_user: Value = serde_json::from_str(text).expect("whoami json user");
    assert_eq!(whoami_user["email"], "agent@example.com");
    assert_eq!(whoami_user["name"], "Homelab Agent");

    drop(mcp_stdin);
    let _ = mcp_child.kill().await;
    let _ = std::fs::remove_dir_all(&temp_dir);
    let _ = server_child.kill().await;
    tdb.teardown().await;
}
