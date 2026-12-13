use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    Some((width, height))
}

fn write_solid_rgba_png(path: &Path, width: u32, height: u32, rgba: [u8; 4]) {
    let mut img = image::RgbaImage::new(width, height);
    for pixel in img.pixels_mut() {
        *pixel = image::Rgba(rgba);
    }
    img.save_with_format(path, image::ImageFormat::Png)
        .expect("write test PNG");
}

/// Copy the current working tree (excluding target/node_modules/web/build/.git)
/// into a temporary git repository, commit everything, and tag `v0.1.0`.
fn snapshot_workspace_as_git_repo(tag: Option<&str>) -> (tempfile::TempDir, String) {
    let root = workspace_root();
    let dir = tempfile::tempdir().expect("tempdir for workspace snapshot");

    fn copy_tree(root: &Path, src: &Path, dst: &Path) {
        fs::create_dir_all(dst).expect("mkdir dst");
        for entry in fs::read_dir(src).expect("read_dir") {
            let entry = entry.expect("dir entry");
            let src_path = entry.path();
            let rel = src_path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if matches!(
                rel.as_str(),
                ".git"
                    | "target"
                    | "bin"
                    | ".bin"
                    | ".env"
                    | "template/bin"
                    | "template/.bin"
                    | "template/.env"
                    | "template/web/node_modules"
                    | "template/web/build"
            ) {
                continue;
            }
            let dst_path = dst.join(entry.file_name());
            let ft = entry.file_type().expect("file_type");
            if ft.is_dir() {
                copy_tree(root, &src_path, &dst_path);
            } else if ft.is_file() {
                fs::copy(&src_path, &dst_path).expect("copy file");
                #[cfg(unix)]
                {
                    let perms = fs::metadata(&src_path).unwrap().permissions();
                    fs::set_permissions(&dst_path, perms).unwrap();
                }
            }
        }
    }

    copy_tree(&root, &root, dir.path());

    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };

    run_git(&["init", "-q", "-b", "main"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "snapshot"]);
    let sha = run_git(&["rev-parse", "HEAD"]);
    if let Some(tag_name) = tag {
        run_git(&["tag", tag_name]);
    }
    (dir, sha)
}

#[test]
fn scaffold_rejects_invalid_inputs_without_creating_destination() {
    let (repo_dir, _sha) = snapshot_workspace_as_git_repo(Some("v0.1.0"));
    let script = repo_dir.path().join("scripts/scaffold.sh");
    let work = tempfile::tempdir().expect("work tempdir");

    let valid_icon = work.path().join("valid.png");
    write_solid_rgba_png(&valid_icon, 512, 512, [20, 120, 200, 255]);
    let small_icon = work.path().join("small.png");
    write_solid_rgba_png(&small_icon, 192, 192, [20, 120, 200, 255]);
    let template_icon = repo_dir.path().join("template/web/public/icon-512.png");

    let existing_nonempty = work.path().join("occupied");
    fs::create_dir_all(&existing_nonempty).unwrap();
    fs::write(existing_nonempty.join("keep.txt"), "precious").unwrap();

    struct InvalidCase<'a> {
        label: &'a str,
        dest: PathBuf,
        args: &'a [&'a str],
        envs: &'a [(&'a str, &'a str)],
    }

    let cases = [
        InvalidCase {
            label: "default template icon",
            dest: work.path().join("bad-default-icon"),
            args: &[
                "github.com/acme/chores",
                "Chores",
                template_icon.to_str().unwrap(),
            ],
            envs: &[("SKIP_LOCKFILE", "1")],
        },
        InvalidCase {
            label: "too-small icon",
            dest: work.path().join("bad-small-icon"),
            args: &[
                "github.com/acme/chores",
                "Chores",
                small_icon.to_str().unwrap(),
            ],
            envs: &[("SKIP_LOCKFILE", "1")],
        },
        InvalidCase {
            label: "colliding slug rust-home-server",
            dest: work.path().join("bad-slug"),
            args: &[
                "github.com/acme/rust-home-server",
                "Chores",
                valid_icon.to_str().unwrap(),
            ],
            envs: &[("SKIP_LOCKFILE", "1")],
        },
        InvalidCase {
            label: "colliding slug openapi",
            dest: work.path().join("bad-openapi-slug"),
            args: &[
                "github.com/acme/openapi",
                "Chores",
                valid_icon.to_str().unwrap(),
            ],
            envs: &[("SKIP_LOCKFILE", "1")],
        },
        InvalidCase {
            label: "whitespace-only NAME",
            dest: work.path().join("bad-name-blank"),
            args: &[
                "github.com/acme/chores",
                "   ",
                valid_icon.to_str().unwrap(),
            ],
            envs: &[("SKIP_LOCKFILE", "1")],
        },
        InvalidCase {
            label: "JSX braces in NAME",
            dest: work.path().join("bad-name-braces"),
            args: &[
                "github.com/acme/chores",
                "My {Household}",
                valid_icon.to_str().unwrap(),
            ],
            envs: &[("SKIP_LOCKFILE", "1")],
        },
        InvalidCase {
            label: "HTML angle brackets in NAME",
            dest: work.path().join("bad-name-angles"),
            args: &[
                "github.com/acme/chores",
                "My <App>",
                valid_icon.to_str().unwrap(),
            ],
            envs: &[("SKIP_LOCKFILE", "1")],
        },
        InvalidCase {
            label: "both CORE_TAG and CORE_REV",
            dest: work.path().join("bad-both-refs"),
            args: &[
                "github.com/acme/chores",
                "Chores",
                valid_icon.to_str().unwrap(),
            ],
            envs: &[
                ("SKIP_LOCKFILE", "1"),
                ("CORE_TAG", "v0.1.0"),
                ("CORE_REV", "0123456789abcdef0123456789abcdef01234567"),
            ],
        },
        InvalidCase {
            label: "bad TEMPLATE_SHA",
            dest: work.path().join("bad-template-sha"),
            args: &[
                "github.com/acme/chores",
                "Chores",
                valid_icon.to_str().unwrap(),
            ],
            envs: &[("SKIP_LOCKFILE", "1"), ("TEMPLATE_SHA", "not-a-sha")],
        },
        InvalidCase {
            label: "non-empty destination",
            dest: existing_nonempty.clone(),
            args: &[
                "github.com/acme/chores",
                "Chores",
                valid_icon.to_str().unwrap(),
            ],
            envs: &[("SKIP_LOCKFILE", "1")],
        },
    ];

    for tc in &cases {
        let mut cmd = Command::new(&script);
        cmd.arg(&tc.dest).args(tc.args).current_dir(repo_dir.path());
        for (k, v) in tc.envs {
            cmd.env(k, v);
        }
        let out = cmd.output().expect("run scaffold.sh");
        assert!(
            !out.status.success(),
            "expected scaffold.sh to fail for {}",
            tc.label
        );
        if tc.dest != existing_nonempty {
            assert!(
                !tc.dest.exists(),
                "destination must not be created on failure ({})",
                tc.label
            );
        }
    }
    assert_eq!(
        fs::read_to_string(existing_nonempty.join("keep.txt")).unwrap(),
        "precious"
    );
}

#[test]
fn scaffold_renders_non_cascading_placeholders_and_compiles_against_git_tag() {
    let (repo_dir, snap_sha) = snapshot_workspace_as_git_repo(Some("v0.1.0"));
    let script = repo_dir.path().join("scripts/scaffold.sh");
    let work = tempfile::tempdir().expect("work tempdir");

    let icon = work.path().join("chores-icon.png");
    write_solid_rgba_png(&icon, 512, 512, [45, 160, 95, 255]);

    let dest = work.path().join("chores-app");
    let file_url = format!("file://{}", repo_dir.path().display());
    let custom_template_sha = "0123456789abcdef0123456789abcdef01234567";

    // Deliberately pick MODULE containing `home-app` with a different SLUG (`chores`)
    // to prove placeholder replacement is single-pass and never cascades, and override
    // git's default branch to `master` to prove scaffolding always initializes `main`.
    let out = Command::new(&script)
        .args([
            dest.to_str().unwrap(),
            "github.com/acme/home-app",
            "Chores Portal",
            icon.to_str().unwrap(),
            "chores",
        ])
        .current_dir(repo_dir.path())
        .env("CORE_GIT", &file_url)
        .env("CORE_TAG", "v0.1.0")
        .env("TEMPLATE_SHA", custom_template_sha)
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "init.defaultBranch")
        .env("GIT_CONFIG_VALUE_0", "master")
        .output()
        .expect("run scaffold.sh");
    assert!(
        out.status.success(),
        "scaffold.sh failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Initialized branch must always be `main` so CI and publish workflows trigger.
    let branch_out = Command::new("git")
        .args(["symbolic-ref", "--short", "HEAD"])
        .current_dir(&dest)
        .output()
        .expect("check scaffolded default branch");
    assert!(branch_out.status.success());
    assert_eq!(String::from_utf8_lossy(&branch_out.stdout).trim(), "main");

    // .template-version records the copied template SHA, independent of CORE_TAG.
    assert_eq!(
        fs::read_to_string(dest.join(".template-version"))
            .unwrap()
            .trim(),
        custom_template_sha
    );
    assert_ne!(snap_sha, custom_template_sha);

    // Single-pass substitution preserved `acme/home-app` without cascading into `acme/chores`.
    let readme = fs::read_to_string(dest.join("README.md")).unwrap();
    assert!(
        readme.contains("ghcr.io/acme/home-app:main"),
        "expected non-cascaded repo path in README.md:\n{readme}"
    );
    assert!(
        !readme.contains("acme/chores"),
        "placeholder replacement cascaded into repo name"
    );

    // Cargo.toml pins the git dependency, sets app names, and appends build-override profile.
    let cargo_toml = fs::read_to_string(dest.join("Cargo.toml")).unwrap();
    assert!(cargo_toml.contains(r#"name = "chores""#));
    assert!(cargo_toml.contains(r#"name = "chores-mcp""#));
    assert!(cargo_toml.contains(&format!(
        r#"rust-home-server = {{ git = "{file_url}", tag = "v0.1.0" }}"#
    )));
    assert!(cargo_toml.contains("\n[workspace]\n"));
    assert!(cargo_toml.contains("[profile.release.build-override]"));

    // Standalone Cargo.lock was generated and web/build was excluded.
    assert!(dest.join("Cargo.lock").is_file());
    assert!(!dest.join("web/build").exists());
    assert!(!dest.join("web/node_modules").exists());

    // Icons rendered at 192x192 and 512x512.
    let icon_192 = fs::read(dest.join("web/public/icon-192.png")).unwrap();
    let icon_512 = fs::read(dest.join("web/public/icon-512.png")).unwrap();
    assert_eq!(png_dimensions(&icon_192), Some((192, 192)));
    assert_eq!(png_dimensions(&icon_512), Some((512, 512)));

    // OpenAPI generation works with --locked, no web/build, and no DATABASE_URL,
    // and matches the rendered docs/openapi.json byte-for-byte.
    let committed_spec = fs::read_to_string(dest.join("docs/openapi.json")).unwrap();
    assert!(committed_spec.contains("\"title\": \"Chores Portal API\""));
    assert!(committed_spec.contains("\"name\": \"chores_session\""));

    let regenerated_path = work.path().join("regenerated-openapi.json");
    let openapi_out = Command::new("cargo")
        .args([
            "run",
            "--locked",
            "--bin",
            "openapi",
            regenerated_path.to_str().unwrap(),
        ])
        .current_dir(&dest)
        .env_remove("DATABASE_URL")
        .output()
        .expect("run standalone openapi bin");
    assert!(
        openapi_out.status.success(),
        "standalone openapi bin failed:\n{}",
        String::from_utf8_lossy(&openapi_out.stderr)
    );
    let regenerated_spec = fs::read_to_string(&regenerated_path).unwrap();
    assert_eq!(
        regenerated_spec, committed_spec,
        "scaffolded docs/openapi.json must match regenerated OpenAPI output"
    );

    // MCP Makefile targets install into ~/.local/bin and emit a bare binary name matching .mcp.json.
    let makefile = fs::read_to_string(dest.join("Makefile")).unwrap();
    assert!(
        makefile.contains(r#"mkdir -p "$(HOME)/.local/bin""#),
        "expected ~/.local/bin install dir in scaffolded Makefile:\n{makefile}"
    );
    assert!(
        makefile.contains(r#""$(HOME)/.local/bin/chores-mcp""#),
        "expected ~/.local/bin/chores-mcp target in scaffolded Makefile:\n{makefile}"
    );
    let mcp_config_out = Command::new("make")
        .args(["--no-print-directory", "mcp-config"])
        .current_dir(&dest)
        .output()
        .expect("run make mcp-config in scaffolded app");
    assert!(
        mcp_config_out.status.success(),
        "make mcp-config failed:\n{}",
        String::from_utf8_lossy(&mcp_config_out.stderr)
    );
    let committed_mcp_json = fs::read_to_string(dest.join(".mcp.json")).unwrap();
    assert_eq!(
        String::from_utf8(mcp_config_out.stdout).unwrap(),
        committed_mcp_json,
        "make mcp-config output must match .mcp.json"
    );
    assert!(committed_mcp_json.contains(r#""command": "chores-mcp""#));

    // MCP binary compiles cleanly against the git-pinned crate with --locked.
    let check_out = Command::new("cargo")
        .args(["check", "--locked", "--bin", "chores-mcp"])
        .current_dir(&dest)
        .output()
        .expect("cargo check standalone mcp bin");
    assert!(
        check_out.status.success(),
        "standalone cargo check failed:\n{}",
        String::from_utf8_lossy(&check_out.stderr)
    );
}

#[test]
fn scaffold_defaults_to_exact_version_tag_or_head_rev() {
    let work = tempfile::tempdir().expect("work tempdir");
    let icon = work.path().join("icon.png");
    write_solid_rgba_png(&icon, 512, 512, [90, 60, 210, 255]);

    // 1. Tagged HEAD defaults to tag = "v0.2.0".
    let (tagged_repo, tagged_sha) = snapshot_workspace_as_git_repo(Some("v0.2.0"));
    let dest_tagged = work.path().join("tagged-app");
    let out = Command::new(tagged_repo.path().join("scripts/scaffold.sh"))
        .args([
            dest_tagged.to_str().unwrap(),
            "github.com/acme/tagged",
            "Tagged App",
            icon.to_str().unwrap(),
        ])
        .current_dir(tagged_repo.path())
        .env("SKIP_LOCKFILE", "1")
        .output()
        .expect("run scaffold.sh on tagged HEAD");
    assert!(
        out.status.success(),
        "tagged scaffold failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tagged_cargo = fs::read_to_string(dest_tagged.join("Cargo.toml")).unwrap();
    assert!(tagged_cargo.contains(
        r#"rust-home-server = { git = "https://github.com/robert-crandall/rust-home-server", tag = "v0.2.0" }"#
    ));
    assert_eq!(
        fs::read_to_string(dest_tagged.join(".template-version"))
            .unwrap()
            .trim(),
        tagged_sha
    );

    // 2. Untagged HEAD defaults to rev = "<HEAD SHA>".
    let (untagged_repo, untagged_sha) = snapshot_workspace_as_git_repo(None);
    let dest_untagged = work.path().join("untagged-app");
    let out = Command::new(untagged_repo.path().join("scripts/scaffold.sh"))
        .args([
            dest_untagged.to_str().unwrap(),
            "github.com/acme/untagged",
            "Untagged App",
            icon.to_str().unwrap(),
        ])
        .current_dir(untagged_repo.path())
        .env("SKIP_LOCKFILE", "1")
        .output()
        .expect("run scaffold.sh on untagged HEAD");
    assert!(
        out.status.success(),
        "untagged scaffold failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let untagged_cargo = fs::read_to_string(dest_untagged.join("Cargo.toml")).unwrap();
    assert!(untagged_cargo.contains(&format!(
        r#"rust-home-server = {{ git = "https://github.com/robert-crandall/rust-home-server", rev = "{untagged_sha}" }}"#
    )));
    assert_eq!(
        fs::read_to_string(dest_untagged.join(".template-version"))
            .unwrap()
            .trim(),
        untagged_sha
    );

    // 3. Caller-supplied CORE_GIT and CORE_TAG containing placeholder tokens are preserved verbatim.
    let dest_custom_dep = work.path().join("custom-dep-app");
    let custom_git = "https://github.com/acme/home-app-core";
    let custom_tag = "v1.0.0-home-app";
    let out = Command::new(tagged_repo.path().join("scripts/scaffold.sh"))
        .args([
            dest_custom_dep.to_str().unwrap(),
            "github.com/acme/chores",
            "Chores",
            icon.to_str().unwrap(),
        ])
        .current_dir(tagged_repo.path())
        .env("SKIP_LOCKFILE", "1")
        .env("CORE_GIT", custom_git)
        .env("CORE_TAG", custom_tag)
        .output()
        .expect("run scaffold.sh with placeholder-like CORE_GIT/CORE_TAG");
    assert!(
        out.status.success(),
        "custom dep scaffold failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let custom_cargo = fs::read_to_string(dest_custom_dep.join("Cargo.toml")).unwrap();
    assert!(
        custom_cargo.contains(&format!(
            r#"rust-home-server = {{ git = "{custom_git}", tag = "{custom_tag}" }}"#
        )),
        "expected caller CORE_GIT/CORE_TAG preserved verbatim in Cargo.toml:\n{custom_cargo}"
    );
}
