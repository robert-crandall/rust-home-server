#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

DEST="${1:-}"
MODULE="${2:-}"
NAME="${3:-}"
ICON="${4:-}"
SLUG="${5:-${SLUG:-}}"
CORE_TAG="${CORE_TAG:-}"
CORE_REV="${CORE_REV:-}"
CORE_GIT="${CORE_GIT:-https://github.com/robert-crandall/rust-home-server}"
TEMPLATE_SHA="${TEMPLATE_SHA:-}"
SKIP_LOCKFILE="${SKIP_LOCKFILE:-0}"

usage() {
  echo "Usage: make scaffold DEST=../my-app MODULE=github.com/you/my-app NAME=\"My App\" ICON=path/to/icon.png [SLUG=my-app] [CORE_TAG=v0.1.0 | CORE_REV=<40-char-sha>]" >&2
}

if [[ -z "$DEST" || -z "$MODULE" || -z "$NAME" || -z "$ICON" ]]; then
  usage
  exit 1
fi

if [[ -n "$CORE_TAG" && -n "$CORE_REV" ]]; then
  echo "Error: set either CORE_TAG or CORE_REV, not both." >&2
  exit 1
fi

if [[ -n "$CORE_REV" && ! "$CORE_REV" =~ ^[0-9a-f]{40}$ ]]; then
  echo "Error: CORE_REV must be a 40-character lowercase hex commit SHA." >&2
  exit 1
fi

if [[ -n "$CORE_TAG" && ( "$CORE_TAG" == *\"* || "$CORE_TAG" == *\\* || "$CORE_TAG" == *[[:cntrl:]]* || "$CORE_TAG" == *[[:space:]]* ) ]]; then
  echo "Error: CORE_TAG contains invalid characters." >&2
  exit 1
fi

if [[ -n "$TEMPLATE_SHA" && ! "$TEMPLATE_SHA" =~ ^[0-9a-f]{40}$ ]]; then
  echo "Error: TEMPLATE_SHA must be a 40-character lowercase hex commit SHA." >&2
  exit 1
fi

if [[ -z "${NAME//[[:space:]]/}" ]]; then
  echo "Error: NAME must not be blank or whitespace-only." >&2
  exit 1
fi

if [[ "$NAME" == *\"* || "$NAME" == *\\* || "$NAME" == *'{'* || "$NAME" == *'}'* || "$NAME" == *'<'* || "$NAME" == *'>'* || "$NAME" == *[[:cntrl:]]* ]]; then
  echo "Error: NAME must not contain quotes, backslashes, angle brackets, braces, or control characters." >&2
  exit 1
fi

if [[ -z "$SLUG" ]]; then
  SLUG="$(basename "$MODULE")"
fi

if [[ ! "$SLUG" =~ ^[a-z0-9][a-z0-9_-]*$ ]]; then
  echo "Error: SLUG '$SLUG' must start with [a-z0-9] and contain only lowercase letters, digits, hyphens, or underscores." >&2
  exit 1
fi

if [[ "$SLUG" == "rust-home-server" || "$SLUG" == "rust_home_server" || "$SLUG" == "openapi" ]]; then
  echo "Error: SLUG '$SLUG' is reserved (collides with rust-home-server or the openapi binary)." >&2
  exit 1
fi

CRATE_SLUG="${SLUG//-/_}"
if [[ "$CRATE_SLUG" =~ ^[0-9] ]]; then
  CRATE_SLUG="_${CRATE_SLUG}"
fi

NEW_REPO="${MODULE#github.com/}"
if [[ ! "$NEW_REPO" =~ ^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$ ]]; then
  echo "Error: MODULE '$MODULE' must look like github.com/<owner>/<repo> or <owner>/<repo>." >&2
  exit 1
fi

if [[ -e "$DEST" ]]; then
  if [[ ! -d "$DEST" ]] || [[ -n "$(ls -A "$DEST")" ]]; then
    echo "Error: destination '$DEST' already exists and is not empty." >&2
    exit 1
  fi
fi

# Resolve absolute paths before changing directories.
ICON_ABS="$(python3 -c 'import os, sys; print(os.path.abspath(sys.argv[1]))' "$ICON")"
DEST_ABS="$(python3 -c 'import os, sys; print(os.path.abspath(sys.argv[1]))' "$DEST")"
DEST_PARENT="$(dirname "$DEST_ABS")"

if [[ -z "$TEMPLATE_SHA" ]]; then
  TEMPLATE_SHA="$(git -C "$REPO_ROOT" rev-parse --verify HEAD 2>/dev/null || true)"
fi

if [[ -n "$CORE_TAG" ]]; then
  DEP_SPEC="rust-home-server = { git = \"${CORE_GIT}\", tag = \"${CORE_TAG}\" }"
elif [[ -n "$CORE_REV" ]]; then
  DEP_SPEC="rust-home-server = { git = \"${CORE_GIT}\", rev = \"${CORE_REV}\" }"
else
  EXACT_TAG="$(git -C "$REPO_ROOT" describe --tags --exact-match --match 'v*' HEAD 2>/dev/null || true)"
  if [[ -n "$EXACT_TAG" ]]; then
    DEP_SPEC="rust-home-server = { git = \"${CORE_GIT}\", tag = \"${EXACT_TAG}\" }"
  elif [[ "$TEMPLATE_SHA" =~ ^[0-9a-f]{40}$ ]]; then
    DEP_SPEC="rust-home-server = { git = \"${CORE_GIT}\", rev = \"${TEMPLATE_SHA}\" }"
  else
    echo "Error: could not resolve git ref for rust-home-server dependency; pass CORE_TAG or CORE_REV." >&2
    exit 1
  fi
fi

STAGING_PARENT="$(mktemp -d -t rhs-scaffold.XXXXXX)"
STAGING="${STAGING_PARENT}/app"
mkdir -p "$STAGING"
trap 'rm -rf "$STAGING_PARENT"' EXIT

# Extract committed template/ files from HEAD so copied content matches .template-version
# and never leaks uncommitted scratch files, web/build, or node_modules.
git -C "$REPO_ROOT" archive HEAD:template | tar -x -C "$STAGING"

# Validate and render the new app icon in staging before touching DEST.
TEMPLATE_ICON_SHA256="5fb0b4ada14a40a07f1232a096f3a154e86ed011f287a13b29763282da973a4d"
(
  cd "$STAGING"
  python3 -B scripts/render-icons.py --reject-sha256 "$TEMPLATE_ICON_SHA256" -- "$ICON_ABS"
)

# Render placeholders first, then rewrite Cargo.toml's workspace path dependency to the
# pinned git dependency and append the macOS build-override profile so caller-supplied
# CORE_GIT / CORE_TAG values are never altered by placeholder substitution.
STAGING_DIR="$STAGING" \
DEP_SPEC="$DEP_SPEC" \
NEW_REPO="$NEW_REPO" \
NAME="$NAME" \
SLUG="$SLUG" \
CRATE_SLUG="$CRATE_SLUG" \
python3 - <<'PY'
import os
import re
from pathlib import Path

staging = Path(os.environ["STAGING_DIR"])
dep_spec = os.environ["DEP_SPEC"]
new_repo = os.environ["NEW_REPO"]
name = os.environ["NAME"]
slug = os.environ["SLUG"]
crate_slug = os.environ["CRATE_SLUG"]

# Single-pass, non-cascading placeholder substitution (longest tokens first).
replacements = [
    ("owner/home-app", new_repo),
    ("Home App", name),
    ("home-app", slug),
    ("home_app", crate_slug),
]
rep_map = dict(replacements)
pattern = re.compile("|".join(re.escape(k) for k, _ in replacements))
ci_pattern = re.compile("|".join(re.escape(k) for k, _ in replacements), re.IGNORECASE)

unexpected_case_variants = []
for path in sorted(staging.rglob("*")):
    if not path.is_file():
        continue
    if path.suffix.lower() in {".png", ".jpg", ".jpeg", ".webp", ".gif", ".ico"}:
        continue
    try:
        text = path.read_text(encoding="utf-8")
    except UnicodeDecodeError:
        continue
    for lineno, line in enumerate(text.splitlines(), 1):
        for m in ci_pattern.finditer(line):
            if m.group(0) not in rep_map:
                unexpected_case_variants.append(
                    f"{path.relative_to(staging)}:{lineno}: unexpected placeholder casing '{m.group(0)}'"
                )
    rendered = pattern.sub(lambda m: rep_map[m.group(0)], text)
    if rendered != text:
        path.write_text(rendered, encoding="utf-8")

if unexpected_case_variants:
    raise SystemExit(
        "Error: template files contain unmapped placeholder casing:\n"
        + "\n".join(unexpected_case_variants)
    )

cargo_toml = staging / "Cargo.toml"
raw_cargo = cargo_toml.read_text()
needle = 'rust-home-server = { path = "../crates/rust-home-server" }'
if needle not in raw_cargo:
    raise SystemExit("Error: expected workspace dependency line not found in template/Cargo.toml")
updated_cargo = raw_cargo.replace(needle, dep_spec, 1)
if "[workspace]" not in updated_cargo:
    updated_cargo = updated_cargo.rstrip() + "\n\n[workspace]\n"
profile_block = """
# Keep line-table debuginfo on host proc-macros/build-scripts during release builds so
# newer Apple ld/dyld versions do not emit a mis-aligned Mach-O LINKEDIT string pool
# for libsqlx_macros.dylib (zero effect on the final release binaries).
[profile.release.build-override]
debug = 1
"""
if "[profile.release.build-override]" not in updated_cargo:
    updated_cargo = updated_cargo.rstrip() + "\n" + profile_block
cargo_toml.write_text(updated_cargo)
PY

if [[ "$TEMPLATE_SHA" =~ ^[0-9a-f]{40}$ ]]; then
  printf '%s\n' "$TEMPLATE_SHA" > "${STAGING}/.template-version"
fi

if [[ "$SKIP_LOCKFILE" != "1" ]]; then
  echo "Generating standalone Cargo.lock..."
  # Seed from HEAD:Cargo.lock so third-party crates stay on tested,
  # cooldown-vetted versions matching the archived template while Cargo updates
  # only the app & rust-home-server entries.
  if git -C "$REPO_ROOT" cat-file -e HEAD:Cargo.lock 2>/dev/null; then
    git -C "$REPO_ROOT" show HEAD:Cargo.lock > "${STAGING}/Cargo.lock"
  fi
  cargo fetch --manifest-path "${STAGING}/Cargo.toml"
fi

git -C "$STAGING" init -q -b main

mkdir -p "$DEST_PARENT"
if [[ -d "$DEST_ABS" ]]; then
  rmdir "$DEST_ABS"
fi
mv "$STAGING" "$DEST_ABS"

echo "Scaffolded new app at ${DEST}:"
echo "  Repository : ${NEW_REPO}"
echo "  App Name   : ${NAME}"
echo "  Slug       : ${SLUG}"
echo "  Crate/DB   : ${CRATE_SLUG}"
echo "  Dependency : ${DEP_SPEC}"
if [[ "$TEMPLATE_SHA" =~ ^[0-9a-f]{40}$ ]]; then
  echo "  Template   : ${TEMPLATE_SHA} (written to .template-version)"
fi
echo ""
echo "Next steps:"
echo "  1. cd ${DEST}"
echo "  2. make setup && make spec && make check && make test"
