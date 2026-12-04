#!/usr/bin/env bash
set -euo pipefail

MODULE="${1:-}"
NAME="${2:-}"
SLUG="${3:-}"
ICON="${4:-${ICON:-}}"
TEMPLATE_SHA="${TEMPLATE_SHA:-}"

if [[ -z "$MODULE" || -z "$NAME" || -z "$ICON" ]]; then
  echo "Usage: make init MODULE=github.com/you/my-app NAME=\"My App\" ICON=path/to/icon.png [SLUG=my-app] [TEMPLATE_SHA=<40-char-sha>]" >&2
  exit 1
fi

if [[ -n "$TEMPLATE_SHA" && ! "$TEMPLATE_SHA" =~ ^[0-9a-f]{40}$ ]]; then
  echo "Error: TEMPLATE_SHA must be a 40-character lowercase hex commit SHA." >&2
  exit 1
fi

if [[ "$NAME" == *\"* || "$NAME" == *\\* || "$NAME" == *[[:cntrl:]]* ]]; then
  echo "Error: NAME must not contain quotes, backslashes, or control characters." >&2
  exit 1
fi

if [[ -z "$SLUG" ]]; then
  SLUG="$(basename "$MODULE")"
fi

if [[ ! "$SLUG" =~ ^[a-z0-9][a-z0-9_-]*$ ]]; then
  echo "Error: SLUG '$SLUG' must start with [a-z0-9] and contain only lowercase letters, digits, hyphens, or underscores." >&2
  exit 1
fi

CRATE_SLUG="${SLUG//-/_}"
if [[ "$CRATE_SLUG" =~ ^[0-9] ]]; then
  CRATE_SLUG="_${CRATE_SLUG}"
fi

OLD_REPO="robert-crandall/rust-home-server"
OLD_NAME="Rust Home Server"
OLD_SLUG="rust-home-server"
OLD_CRATE="rust_home_server"

NEW_REPO="${MODULE#github.com/}"

echo "Initializing project:"
echo "  Repository : $OLD_REPO -> $NEW_REPO"
echo "  App Name   : $OLD_NAME -> $NAME"
echo "  Slug       : $OLD_SLUG -> $SLUG"
echo "  Crate/DB   : $OLD_CRATE -> $CRATE_SLUG"
echo "  Icon       : $ICON"

# Validate and render the new app icon before rewriting any tracked text files.
TEMPLATE_ICON_SHA256="5fb0b4ada14a40a07f1232a096f3a154e86ed011f287a13b29763282da973a4d"
python3 -B scripts/render-icons.py --reject-sha256 "$TEMPLATE_ICON_SHA256" -- "$ICON"

if [[ -z "$TEMPLATE_SHA" ]]; then
  ORIGIN_URL="$(git remote get-url origin 2>/dev/null || true)"
  ORIGIN_URL_LOWER="$(printf '%s' "$ORIGIN_URL" | tr '[:upper:]' '[:lower:]')"
  if [[ "$ORIGIN_URL_LOWER" =~ ^(https?://([^/@]+@)?github\.com/|ssh://git@github\.com/|git@github\.com:)${OLD_REPO}(\.git)?/?$ ]]; then
    if git rev-parse --verify -q refs/remotes/origin/main >/dev/null 2>&1; then
      TEMPLATE_SHA="$(git merge-base HEAD refs/remotes/origin/main 2>/dev/null || true)"
    else
      TEMPLATE_SHA="$(git rev-parse --verify -q HEAD 2>/dev/null || true)"
    fi
  elif [[ -n "$ORIGIN_URL_LOWER" ]]; then
    ROOT_TREE="$(git rev-parse --verify -q 'HEAD^{tree}' 2>/dev/null || true)"
    if [[ -n "$ROOT_TREE" ]]; then
      TMP_UPSTREAM="$(mktemp -d -t rhs-template-sha.XXXXXX)"
      if GIT_TERMINAL_PROMPT=0 git clone --quiet --bare --filter=blob:none --no-tags --single-branch --branch main -- "https://github.com/${OLD_REPO}.git" "$TMP_UPSTREAM" 2>/dev/null; then
        TEMPLATE_SHA="$(git -C "$TMP_UPSTREAM" log --format='%H %T' refs/heads/main 2>/dev/null | awk -v tree="$ROOT_TREE" '$2 == tree { print $1; exit }' || true)"
      fi
      rm -rf "$TMP_UPSTREAM"
    fi
  fi
fi

FILES=()
while IFS= read -r file; do
  FILES+=("$file")
done < <(git ls-files | grep -Ev '^(\.template-version|scripts/init\.sh|docs/tech-stack\.md|.*\.[pP][nN][gG])$')

OLD_REPO="$OLD_REPO" NEW_REPO="$NEW_REPO" \
OLD_NAME="$OLD_NAME" NAME="$NAME" \
OLD_SLUG="$OLD_SLUG" SLUG="$SLUG" \
OLD_CRATE="$OLD_CRATE" CRATE_SLUG="$CRATE_SLUG" \
perl -i -pe '
  s/\Q$ENV{OLD_REPO}\E/$ENV{NEW_REPO}/gi;
  s/\Q$ENV{OLD_NAME}\E/$ENV{NAME}/g;
  s/\Q$ENV{OLD_SLUG}\E/$ENV{SLUG}/g;
  s/\Q$ENV{OLD_CRATE}\E/$ENV{CRATE_SLUG}/g;
' "${FILES[@]}"

LEFTOVERS="$(git grep -I -n -i -E "${OLD_REPO}|${OLD_NAME}|${OLD_SLUG}|${OLD_CRATE}" -- . ':(exclude).template-version' ':(exclude)scripts/init.sh' ':(exclude)docs/tech-stack.md' ':(exclude,icase)*.png' || true)"
if [[ -n "$LEFTOVERS" ]]; then
  echo "Error: leftover template references found:" >&2
  echo "$LEFTOVERS" >&2
  exit 1
fi

if [[ "$TEMPLATE_SHA" =~ ^[0-9a-f]{40}$ ]]; then
  printf '%s\n' "$TEMPLATE_SHA" > .template-version
  git add .template-version
  echo "  Template   : $TEMPLATE_SHA (written to .template-version)"
else
  echo "Warning: could not resolve ${OLD_REPO} commit SHA; write the 40-char SHA to .template-version manually (or pass TEMPLATE_SHA=<sha>)." >&2
fi

echo "Done! Next steps:"
echo "  1. Review git diff"
echo "  2. Run: make check && make test"
