use std::collections::BTreeMap;
use std::net::TcpListener as StdTcpListener;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use app::apiclient::{ClientConfig, mint_token_via_login};
use app::db;
use app::routes::{self, AppState, build_router};
use reqwest::StatusCode;
use reqwest::header::{AUTHORIZATION, COOKIE, ORIGIN};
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
    let mut generated = routes::openapi_spec()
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
                ("REPOSITORY", "Robert-Crandall/Rust-Home-Server"),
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
                ("REPOSITORY", "robert-crandall/rust-home-server"),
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
                ("REPOSITORY", "robert-crandall/rust-home-server"),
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
                ("REPOSITORY", "robert-crandall/rust-home-server"),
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
                ("REPOSITORY", "robert-crandall/rust-home-server"),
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
                ("REPOSITORY", "robert-crandall/rust-home-server"),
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
                ("REPOSITORY", "robert-crandall/rust-home-server"),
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
            Some("ghcr.io/robert-crandall/rust-home-server"),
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

fn copy_template_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = repo_root();

    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg("tar -cf - --exclude=./target --exclude=./bin --exclude=./.bin --exclude=./web/node_modules --exclude=./web/build --exclude=./.git . | (cd \"$1\" && tar -xf -)")
        .arg("copy-template")
        .arg(dir.path())
        .current_dir(&root)
        .status()
        .expect("copy template tree");
    assert!(status.success(), "copy template tree failed");

    let git_init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .status()
        .expect("git init");
    assert!(git_init.success());

    let git_add = std::process::Command::new("git")
        .args(["add", "-A"])
        .current_dir(dir.path())
        .status()
        .expect("git add");
    assert!(git_add.success());

    dir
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
fn init_script_renames_template_cleanly() {
    if env!("CARGO_PKG_NAME") != concat!("rust-home-", "server") {
        return;
    }
    let dir = copy_template_repo();
    let orig_512 = std::fs::read(dir.path().join("web/public/icon-512.png")).expect("orig 512");
    let orig_192 = std::fs::read(dir.path().join("web/public/icon-192.png")).expect("orig 192");

    // Plant a tracked binary PNG (uppercase .PNG) containing the template name bytes to verify
    // case-insensitive binary PNG exclusion.
    let planted_path = dir.path().join("web/public/keep-binary.PNG");
    let marker = "Rust Home Server rust-home-server";
    let mut planted_bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    planted_bytes.extend_from_slice(marker.as_bytes());
    std::fs::write(&planted_path, &planted_bytes).expect("write planted png");
    assert!(
        std::process::Command::new("git")
            .args(["add", "web/public/keep-binary.PNG"])
            .current_dir(dir.path())
            .status()
            .expect("git add planted png")
            .success()
    );

    let icon_dir = tempfile::tempdir().expect("icon tempdir");
    let custom_icon = icon_dir.path().join("my app icon.png");
    write_solid_rgba_png(&custom_icon, 600, 600, [40, 120, 210, 255]);

    let output = std::process::Command::new("bash")
        .args([
            "scripts/init.sh",
            "github.com/acme/chore-board",
            "Chore Board",
            "",
            custom_icon.to_str().expect("custom icon path"),
        ])
        .env_remove("TEMPLATE_SHA")
        .current_dir(dir.path())
        .output()
        .expect("run scripts/init.sh");
    assert!(
        output.status.success(),
        "scripts/init.sh failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let cargo_toml =
        std::fs::read_to_string(dir.path().join("Cargo.toml")).expect("read renamed Cargo.toml");
    assert!(cargo_toml.contains("name = \"chore-board\""));
    assert!(cargo_toml.contains("name = \"chore-board-mcp\""));
    assert!(cargo_toml.contains("name = \"app\""));

    let apiclient_rs = std::fs::read_to_string(dir.path().join("src/apiclient.rs"))
        .expect("read renamed src/apiclient.rs");
    assert!(apiclient_rs.contains("pub const APP_SLUG: &str = \"chore-board\";"));

    let auth_rs =
        std::fs::read_to_string(dir.path().join("src/auth.rs")).expect("read renamed src/auth.rs");
    assert!(auth_rs.contains("pub const SESSION_COOKIE_NAME: &str = \"chore_board_session\";"));

    let manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("web/public/manifest.webmanifest"))
            .expect("read renamed manifest.webmanifest"),
    )
    .expect("renamed manifest.webmanifest must be valid JSON");
    assert_eq!(manifest["name"].as_str(), Some("Chore Board"));
    assert_eq!(manifest["short_name"].as_str(), Some("Chore Board"));

    let new_512 = std::fs::read(dir.path().join("web/public/icon-512.png")).expect("new 512");
    let new_192 = std::fs::read(dir.path().join("web/public/icon-192.png")).expect("new 192");
    assert_eq!(png_dimensions(&new_512), Some((512, 512)));
    assert_eq!(png_dimensions(&new_192), Some((192, 192)));
    assert_ne!(new_512, orig_512, "icon-512.png must be replaced");
    assert_ne!(new_192, orig_192, "icon-192.png must be replaced");
    let check_color = r#"
import importlib.util, sys
from pathlib import Path
spec = importlib.util.spec_from_file_location("ri", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
w, h, rgba, _ = mod.decode_png_rgba8(Path(sys.argv[2]).read_bytes())
idx = ((h // 2) * w + (w // 2)) * 4
assert list(rgba[idx:idx+4]) == [40, 120, 210, 255], f"unexpected pixel {list(rgba[idx:idx+4])}"
"#;
    assert!(
        std::process::Command::new("python3")
            .args([
                "-B",
                "-c",
                check_color,
                dir.path().join("scripts/render-icons.py").to_str().unwrap(),
                dir.path().join("web/public/icon-192.png").to_str().unwrap(),
            ])
            .status()
            .expect("verify rendered pixel color")
            .success(),
        "rendered icon-192.png did not contain the supplied input icon color"
    );

    assert_eq!(
        std::fs::read(&planted_path).expect("read planted png"),
        planted_bytes,
        "unrelated tracked PNG must stay byte-identical"
    );
}

#[test]
fn init_script_requires_new_icon_without_modifying_tree() {
    if env!("CARGO_PKG_NAME") != concat!("rust-home-", "server") {
        return;
    }
    let dir = copy_template_repo();
    assert!(
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "baseline",
            ])
            .current_dir(dir.path())
            .status()
            .expect("git commit baseline")
            .success()
    );

    let cases: [(&str, Vec<&str>, &str); 7] = [
        (
            "missing ICON",
            vec![
                "scripts/init.sh",
                "github.com/acme/chore-board",
                "Chore Board",
            ],
            "Usage:",
        ),
        (
            "flag-like ICON (--help)",
            vec![
                "scripts/init.sh",
                "github.com/acme/chore-board",
                "Chore Board",
                "",
                "--help",
            ],
            "icon file not found",
        ),
        (
            "unchanged template icon",
            vec![
                "scripts/init.sh",
                "github.com/acme/chore-board",
                "Chore Board",
                "",
                "web/public/icon-512.png",
            ],
            "default template icon",
        ),
        (
            "quoted NAME",
            vec![
                "scripts/init.sh",
                "github.com/acme/chore-board",
                "Chore \"Board\"",
                "",
                "web/public/icon-512.png",
            ],
            "NAME must not contain",
        ),
        (
            "backslash NAME",
            vec![
                "scripts/init.sh",
                "github.com/acme/chore-board",
                "Chore\\Board",
                "",
                "web/public/icon-512.png",
            ],
            "NAME must not contain",
        ),
        (
            "tab NAME",
            vec![
                "scripts/init.sh",
                "github.com/acme/chore-board",
                "Chore\tBoard",
                "",
                "web/public/icon-512.png",
            ],
            "NAME must not contain",
        ),
        (
            "newline NAME",
            vec![
                "scripts/init.sh",
                "github.com/acme/chore-board",
                "Chore\nBoard",
                "",
                "web/public/icon-512.png",
            ],
            "NAME must not contain",
        ),
    ];

    for (label, args, want_stderr) in cases {
        let output = std::process::Command::new("bash")
            .args(&args)
            .env_remove("ICON")
            .env_remove("TEMPLATE_SHA")
            .current_dir(dir.path())
            .output()
            .expect("run scripts/init.sh");
        assert!(
            !output.status.success(),
            "expected scripts/init.sh to fail for {label}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(want_stderr),
            "expected stderr for {label} to contain {want_stderr:?}, got: {stderr}"
        );

        let status_out = std::process::Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(dir.path())
            .output()
            .expect("git status");
        assert!(
            status_out.stdout.is_empty(),
            "failed init ({label}) left modified files: {}",
            String::from_utf8_lossy(&status_out.stdout)
        );
    }

    // Invalid TEMPLATE_SHA must fail before rendering icons or rewriting files.
    let icon_dir = tempfile::tempdir().expect("icon tempdir");
    let custom_icon = icon_dir.path().join("valid.png");
    write_solid_rgba_png(&custom_icon, 512, 512, [15, 90, 180, 255]);
    let bad_sha = std::process::Command::new("bash")
        .args([
            "scripts/init.sh",
            "github.com/acme/chore-board",
            "Chore Board",
            "",
            custom_icon.to_str().expect("custom icon path"),
        ])
        .env("TEMPLATE_SHA", "not-a-valid-sha")
        .current_dir(dir.path())
        .output()
        .expect("run scripts/init.sh with bad TEMPLATE_SHA");
    assert!(!bad_sha.status.success());
    assert!(
        String::from_utf8_lossy(&bad_sha.stderr).contains("TEMPLATE_SHA must be"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&bad_sha.stderr)
    );
    let status_out = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(dir.path())
        .output()
        .expect("git status");
    assert!(
        status_out.stdout.is_empty(),
        "invalid TEMPLATE_SHA modified files: {}",
        String::from_utf8_lossy(&status_out.stdout)
    );
}

#[test]
fn init_script_writes_template_version() {
    if env!("CARGO_PKG_NAME") != concat!("rust-home-", "server") {
        return;
    }

    let icon_dir = tempfile::tempdir().expect("icon tempdir");
    let custom_icon = icon_dir.path().join("app-icon.png");
    write_solid_rgba_png(&custom_icon, 512, 512, [30, 140, 90, 255]);

    // 1. Explicit TEMPLATE_SHA writes .template-version verbatim.
    let explicit_dir = copy_template_repo();
    let pinned_sha = "0123456789abcdef0123456789abcdef01234567";
    let output = std::process::Command::new("bash")
        .args([
            "scripts/init.sh",
            "github.com/acme/chore-board",
            "Chore Board",
            "",
            custom_icon.to_str().unwrap(),
        ])
        .env("TEMPLATE_SHA", pinned_sha)
        .current_dir(explicit_dir.path())
        .output()
        .expect("run scripts/init.sh with explicit TEMPLATE_SHA");
    assert!(
        output.status.success(),
        "explicit TEMPLATE_SHA init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(explicit_dir.path().join(".template-version"))
            .expect("read .template-version"),
        format!("{pinned_sha}\n")
    );

    // 2. Direct clone of template origin records merge-base with origin/main (ignoring local commits).
    let cloned_dir = copy_template_repo();
    assert!(
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "template commit",
            ])
            .current_dir(cloned_dir.path())
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "https://github.com/robert-crandall/rust-home-server.git",
            ])
            .current_dir(cloned_dir.path())
            .status()
            .unwrap()
            .success()
    );
    let template_base_sha = String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(cloned_dir.path())
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let template_base_sha = template_base_sha.trim();
    assert!(
        std::process::Command::new("git")
            .args(["update-ref", "refs/remotes/origin/main", template_base_sha,])
            .current_dir(cloned_dir.path())
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(cloned_dir.path().join("LOCAL.txt"), "local work\n").unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["add", "LOCAL.txt"])
            .current_dir(cloned_dir.path())
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "unpushed local commit",
            ])
            .current_dir(cloned_dir.path())
            .status()
            .unwrap()
            .success()
    );
    let output = std::process::Command::new("bash")
        .args([
            "scripts/init.sh",
            "github.com/acme/chore-board",
            "Chore Board",
            "",
            custom_icon.to_str().unwrap(),
        ])
        .env_remove("TEMPLATE_SHA")
        .current_dir(cloned_dir.path())
        .output()
        .expect("run scripts/init.sh from template origin");
    assert!(
        output.status.success(),
        "template origin init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(cloned_dir.path().join(".template-version"))
            .expect("read .template-version"),
        format!("{template_base_sha}\n")
    );

    // 3. Downstream origin (e.g. GitHub "Use this template") matches HEAD^{tree} against
    // upstream main history so advancing upstream commits after repo creation are not skipped.
    let downstream_dir = copy_template_repo();
    assert!(
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "initial from template",
            ])
            .current_dir(downstream_dir.path())
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "https://github.com/acme/chore-board.git",
            ])
            .current_dir(downstream_dir.path())
            .status()
            .unwrap()
            .success()
    );
    let downstream_head = String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(downstream_dir.path())
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let downstream_head = downstream_head.trim();

    // Build a local non-bare upstream repo whose first commit has the exact same tree as
    // downstream_dir, followed by a newer upstream commit on main.
    let upstream_root = tempfile::tempdir().expect("upstream repo root");
    let upstream_repo = upstream_root
        .path()
        .join("robert-crandall/rust-home-server.git");
    std::fs::create_dir_all(upstream_repo.parent().unwrap()).unwrap();
    let upstream_copy = copy_template_repo();
    std::fs::rename(upstream_copy.path(), &upstream_repo).expect("move upstream copy");
    assert!(
        std::process::Command::new("git")
            .args(["config", "uploadpack.allowFilter", "true"])
            .current_dir(&upstream_repo)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args(["checkout", "-q", "-B", "main"])
            .current_dir(&upstream_repo)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Upstream",
                "-c",
                "user.email=upstream@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "template snapshot commit A",
            ])
            .current_dir(&upstream_repo)
            .status()
            .unwrap()
            .success()
    );
    let commit_a_sha = String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&upstream_repo)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let commit_a_sha = commit_a_sha.trim();
    assert_ne!(downstream_head, commit_a_sha);

    std::fs::write(upstream_repo.join("LATER.txt"), "newer upstream commit\n").unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["add", "LATER.txt"])
            .current_dir(&upstream_repo)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Upstream",
                "-c",
                "user.email=upstream@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "later template commit B",
            ])
            .current_dir(&upstream_repo)
            .status()
            .unwrap()
            .success()
    );

    let redirect = format!("file://{}/", upstream_root.path().display());
    let output = std::process::Command::new("bash")
        .args([
            "scripts/init.sh",
            "github.com/acme/chore-board",
            "Chore Board",
            "",
            custom_icon.to_str().unwrap(),
        ])
        .env_remove("TEMPLATE_SHA")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", format!("url.{redirect}.insteadOf"))
        .env("GIT_CONFIG_VALUE_0", "https://github.com/")
        .current_dir(downstream_dir.path())
        .output()
        .expect("run scripts/init.sh from downstream origin");
    assert!(
        output.status.success(),
        "downstream origin init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(downstream_dir.path().join(".template-version"))
            .expect("read .template-version"),
        format!("{commit_a_sha}\n"),
        "should record matching upstream snapshot commit A, not newer commit B or downstream HEAD"
    );

    // 4. Missing origin remote does not record unrelated local HEAD.
    let no_origin_dir = copy_template_repo();
    assert!(
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "local commit without origin",
            ])
            .current_dir(no_origin_dir.path())
            .status()
            .unwrap()
            .success()
    );
    let output = std::process::Command::new("bash")
        .args([
            "scripts/init.sh",
            "github.com/acme/chore-board",
            "Chore Board",
            "",
            custom_icon.to_str().unwrap(),
        ])
        .env_remove("TEMPLATE_SHA")
        .current_dir(no_origin_dir.path())
        .output()
        .expect("run scripts/init.sh without origin");
    assert!(output.status.success());
    assert!(
        !no_origin_dir.path().join(".template-version").exists(),
        "missing origin must not write unrelated local HEAD to .template-version"
    );

    // 5. Downstream origin with unreachable upstream warns and does NOT write downstream HEAD.
    let offline_dir = copy_template_repo();
    assert!(
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "initial from template",
            ])
            .current_dir(offline_dir.path())
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "https://github.com/acme/chore-board.git",
            ])
            .current_dir(offline_dir.path())
            .status()
            .unwrap()
            .success()
    );
    let output = std::process::Command::new("bash")
        .args([
            "scripts/init.sh",
            "github.com/acme/chore-board",
            "Chore Board",
            "",
            custom_icon.to_str().unwrap(),
        ])
        .env_remove("TEMPLATE_SHA")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_COUNT", "1")
        .env(
            "GIT_CONFIG_KEY_0",
            "url.file:///nonexistent-rhs-test/.insteadOf",
        )
        .env("GIT_CONFIG_VALUE_0", "https://github.com/")
        .current_dir(offline_dir.path())
        .output()
        .expect("run scripts/init.sh with unreachable upstream");
    assert!(
        output.status.success(),
        "offline downstream init should still succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !offline_dir.path().join(".template-version").exists(),
        "must not write downstream HEAD to .template-version when upstream is unreachable"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Warning: could not resolve"),
        "expected warning on stderr, got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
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
async fn production_requires_edge_auth_unless_local_auth_enabled() {
    let Some(tdb) = TestDb::setup().await else {
        return;
    };
    let server_bin = env!("CARGO_BIN_EXE_rust-home-server");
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
        .expect("spawn rust-home-server binary");
    let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .expect("production rejection must exit promptly without hanging")
        .expect("wait for rust-home-server binary");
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
        cf_access: Some(app::auth::CfAccessAuth::new(app::config::CfAccessConfig {
            team_domain: "https://example.cloudflareaccess.com".to_string(),
            aud: "aud-tag".to_string(),
        })),
        ..AppState::new(tdb.pool.clone())
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, build_router(prod_cf_state)).await;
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
    let pw = app::auth::hash_password("strong-passphrase".to_string())
        .await
        .unwrap();
    let (_user, raw_session) = app::auth::register_user_with_session(
        &tdb.pool,
        "seeded@example.com",
        &pw,
        "Seeded",
        app::timezone::DEFAULT_TIMEZONE_NAME,
    )
    .await
    .unwrap();
    let me = client
        .get(format!("http://{addr}/api/auth/me"))
        .header(COOKIE, format!("rust_home_server_session={raw_session}"))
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

    // Reserve a free port for the compiled `rust-home-server` server binary
    let probe = StdTcpListener::bind("127.0.0.1:0").expect("reserve port");
    let addr = probe.local_addr().expect("local addr");
    drop(probe);

    let temp_dir =
        std::env::temp_dir().join(format!("rust-home-server-mcp-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).expect("create temp test dir");

    let server_bin = env!("CARGO_BIN_EXE_rust-home-server");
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
        .expect("spawn rust-home-server binary");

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
        "rust-home-server binary did not become healthy on {base_url}"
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

    // 2. Built-in container healthcheck subcommand (`rust-home-server healthcheck`)
    let hc_status = Command::new(server_bin)
        .arg("healthcheck")
        .env("ADDR", addr.to_string())
        .status()
        .await
        .expect("run rust-home-server healthcheck");
    assert!(hc_status.success(), "rust-home-server healthcheck failed");

    // 3. Register a user, mint MCP config (0600), and exercise rust-home-server-mcp over stdio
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

    let cfg_path = temp_dir.join("rust-home-server.json");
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

    // Invoke `rust-home-server-mcp --config <path>` without `serve` to verify default subcommand dispatch
    let mcp_bin = env!("CARGO_BIN_EXE_rust-home-server-mcp");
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
        .expect("spawn rust-home-server-mcp");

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
    assert_eq!(
        init_resp["result"]["serverInfo"]["name"],
        "rust-home-server-mcp"
    );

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

    let cf_auth = app::auth::CfAccessAuth::with_jwks(
        app::config::CfAccessConfig {
            team_domain: team_domain.to_string(),
            aud: aud.to_string(),
        },
        jwks,
    );
    let state = AppState {
        cf_access: Some(cf_auth),
        household: Some(app::household::HouseholdProfiles::new(yaml_path.clone())),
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
    let local_session = app::auth::create_session(
        &tdb.pool,
        Uuid::parse_str(u1["id"].as_str().unwrap()).unwrap(),
    )
    .await
    .unwrap();
    let bad_cf_with_session = client
        .get(format!("{base_url}/api/auth/me"))
        .header(
            COOKIE,
            format!("{}={local_session}", app::auth::SESSION_COOKIE_NAME),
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
        household: Some(app::household::HouseholdProfiles::new(yaml_path.clone())),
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
    use axum::middleware;
    use axum::routing::post;

    let Some(tdb) = TestDb::setup().await else {
        return;
    };

    let state = AppState::new(tdb.pool.clone());

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_route = Arc::clone(&calls);

    let (base_routes, _) = app::routes::build_openapi_router().split_for_parts();
    let app = base_routes
        .route(
            "/api/test-items",
            post(
                move |app::auth::AuthenticatedUser(user): app::auth::AuthenticatedUser,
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
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            app::idempotency::idempotency_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            app::auth::security_middleware,
        ))
        .with_state(state);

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
        forward_auth: Some(app::auth::ForwardAuth::new(
            app::config::ForwardAuthConfig {
                secret: secret.to_string(),
            },
        )),
        household: Some(app::household::HouseholdProfiles::new(yaml_path.clone())),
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
    let raw_session = app::auth::create_session(&tdb.pool, alice_id)
        .await
        .unwrap();
    let cookie_only = client
        .get(format!("{base_url}/api/auth/me"))
        .header(
            reqwest::header::COOKIE,
            format!("{}={raw_session}", app::auth::SESSION_COOKIE_NAME),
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
        cf_access: Some(app::auth::CfAccessAuth::with_jwks(
            app::config::CfAccessConfig {
                team_domain: team_domain.to_string(),
                aud: aud.to_string(),
            },
            jwks,
        )),
        household: Some(app::household::HouseholdProfiles::new(yaml_path)),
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
        household: Some(app::household::HouseholdProfiles::new(yaml_path.clone())),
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
        forward_auth: Some(app::auth::ForwardAuth::new(
            app::config::ForwardAuthConfig {
                secret: secret.to_string(),
            },
        )),
        household: Some(app::household::HouseholdProfiles::new(yaml_path)),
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
    let store = app::files::UploadStore::open_optional(Some(upload_dir.path()), max_bytes)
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
    let vapid_cfg = app::notify::crypto::VapidConfig::from_raw(
        &vapid_pub,
        &vapid_priv,
        "mailto:alerts@example.com",
    )
    .unwrap();
    let push_service =
        Arc::new(app::notify::PushService::new(tdb.pool.clone(), vapid_cfg).unwrap());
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

    // Opposing concurrent re-owns between two capped users must both succeed without deadlock failure.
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
    assert_eq!(res_a.unwrap().status(), StatusCode::NO_CONTENT);
    assert_eq!(res_b.unwrap().status(), StatusCode::NO_CONTENT);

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
            .any(|s| s["endpoint"] == "https://push.example.com/user-b/00")
    );
    assert!(
        subs_b_after
            .iter()
            .any(|s| s["endpoint"] == "https://push.example.com/user-a/01")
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

    // Equivalent URLs differing only by explicit :443 canonicalize to the same row,
    // transferring ownership cleanly and supporting unsubscribe with either form.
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
    let subs_a_canon: Vec<serde_json::Value> = client_a
        .get(format!("{enabled_url}/api/push/subscriptions"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !subs_a_canon
            .iter()
            .any(|s| s["endpoint"].as_str().unwrap_or("").contains("canon-sub"))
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
