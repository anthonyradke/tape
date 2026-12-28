#!/bin/sh
# Release tape: scripts/release.sh 0.4.0
# Takes the list in UNRELEASED.md as the release notes (the tag message, which CI publishes with the
# installer and the in-app update shows), bumps the version, empties the list, commits, tags and
# pushes. CI then builds and publishes the release.
# Everything that can stop it is checked before a file changes, and anything that fails or stops it
# after that, a refused push included, takes the changes, commit and tag back, so a failed run leaves
# the checkout as it was.
set -e
cd "$(dirname "$0")/.."
fail() {
  echo "$*" >&2
  exit 1
}

v=${1:?usage: scripts/release.sh X.Y.Z}
printf '%s\n' "$v" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' || fail "the version is X.Y.Z, without a v: got $v"
notes=$(sed -n '/^- /,$p' UNRELEASED.md)
[ -n "$notes" ] || fail "UNRELEASED.md has no changes listed"

# Only main, clean and level with GitHub: anything else would tag a commit main doesn't have, or
# push a main that leaves the release behind.
[ "$(git symbolic-ref -q --short HEAD)" = main ] || fail "releases are made from main, not $(git symbolic-ref -q --short HEAD || echo 'a detached HEAD')"
[ -z "$(git status --porcelain)" ] || fail "commit or stash your changes first"
start=$(git rev-parse HEAD)
git fetch -q origin main
[ "$start" = "$(git rev-parse origin/main)" ] || fail "main isn't the same as origin/main: pull or push first"
git rev-parse -q --verify "refs/tags/v$v" >/dev/null && fail "v$v already exists"
remote_tag=$(git ls-remote --tags origin "refs/tags/v$v") || fail "could not check remote tags"
[ -z "$remote_tag" ] || fail "v$v already exists on GitHub"
printf '%s\n' "$notes" | grep -iq 'co-authored-by' && fail "UNRELEASED.md has a co-author line"

# A tag can overtake a running check. Require a passing push on this exact main commit.
ci=$(gh run list --workflow ci.yml --branch main --event push --commit "$start" --limit 1 \
    --json status,conclusion --jq '.[0] | if .status == "completed" then .conclusion else .status // "missing" end') ||
    fail "could not verify CI on GitHub, check your gh login and connection"
[ "$ci" = success ] || fail "CI for $start is ${ci:-missing}. Wait for a successful main run before releasing."

cargo test -q --locked -p tape-core -p tape-engine -p nvenc || fail "tests failed, nothing was changed"
# On Windows that's a plain check; elsewhere cargo-xwin cross-checks with Microsoft's libraries.
case "$(uname -s)" in
MINGW* | MSYS* | CYGWIN*) windows_check() { cargo check -q --locked --target x86_64-pc-windows-msvc --workspace --all-targets; } ;;
*) windows_check() { XWIN_ACCEPT_LICENSE=1 cargo xwin check -q --locked --target x86_64-pc-windows-msvc --workspace --all-targets; } ;;
esac
windows_check || fail "tape doesn't build for Windows, nothing was changed"

# The checks take minutes, and what they checked is what gets released.
[ -z "$(git status --porcelain)" ] && [ "$(git rev-parse HEAD)" = "$start" ] || fail "the checkout changed while it was being checked, nothing was released"

files="UNRELEASED.md Cargo.lock app/src-tauri/Cargo.toml crates/engine/Cargo.toml app/src-tauri/tauri.conf.json"
# --keep leaves work in other files alone, where --hard would throw it away.
undo() {
  code=$?
  trap - EXIT
  trap '' INT TERM HUP
  # Only a tag on the release commit, which is this run's own.
  if [ "$(git rev-parse HEAD)" != "$start" ] && [ "$(git rev-parse -q --verify "v$v^{commit}")" = "$(git rev-parse HEAD)" ]; then
    git tag -d "v$v" >/dev/null || :
  fi
  if { [ "$(git rev-parse HEAD)" = "$start" ] || git reset -q --keep "$start"; } && git checkout -q "$start" -- $files; then
    echo "The release didn't go through. Its changes, commit and tag were undone." >&2
  else
    echo "The release didn't go through, and undoing it failed: main was at $start before it." >&2
  fi
  exit "$code"
}
trap undo EXIT
# sh only runs an EXIT trap on a signal that is turned into an exit.
trap 'exit 130' INT
trap 'exit 143' TERM HUP

# perl rather than sed -i, whose options differ between GNU and macOS. No /g: only the package's own
# version, the first one in each file.
perl -0pi -e "s/^version = \"[^\"]*\"/version = \"$v\"/m" app/src-tauri/Cargo.toml crates/engine/Cargo.toml
perl -0pi -e "s/\"version\": \"[^\"]*\"/\"version\": \"$v\"/" app/src-tauri/tauri.conf.json
cargo update -p tape -p tape-engine --offline -q
perl -0pi -e 's/^- .*\z//ms' UNRELEASED.md

git add $files
git commit -qm "release $v"
# Or git takes a line of the notes starting with # for a comment.
printf '%s\n' "$notes" | git tag -a "v$v" --cleanup=whitespace -F -

# The project's rules for what reaches GitHub.
[ -z "$(git log origin/main..HEAD --format=%B | grep -i 'co-authored-by')" ] || fail "A commit message has a co-author line."
git log origin/main..HEAD --format='%ae%n%ce' | grep -qv '@users\.noreply\.github\.com$' && fail "A commit isn't authored with the GitHub noreply address."

# Both or neither, so a refused push can't leave a tag on GitHub for a commit main doesn't have.
git push -q --atomic origin main "v$v" || fail "The push was refused."
trap - EXIT INT TERM HUP
echo "pushed v$v; CI is building the release:"
printf '%s\n' "$notes"
