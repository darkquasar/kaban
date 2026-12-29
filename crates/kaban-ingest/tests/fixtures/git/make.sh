#!/bin/sh
# The git history fixture (spec 11 T19, S5's shape): three commits in a new repository at "$1".
#   1  Rust only (root commit)
#   2  Rust plus Markdown
#   3  Rust plus Markdown: a line outside any symbol, a pure deletion, a subject with a redacted
#      word and a file whose path the test policy refuses
# Plain POSIX sh and git, fixed identity and dates, no user or system configuration.
set -eu
GIT_CONFIG_NOSYSTEM=1
GIT_CONFIG_GLOBAL=/dev/null
GIT_AUTHOR_NAME=fixture
GIT_AUTHOR_EMAIL=fixture@example.invalid
GIT_COMMITTER_NAME=fixture
GIT_COMMITTER_EMAIL=fixture@example.invalid
export GIT_CONFIG_NOSYSTEM GIT_CONFIG_GLOBAL GIT_AUTHOR_NAME GIT_AUTHOR_EMAIL
export GIT_COMMITTER_NAME GIT_COMMITTER_EMAIL

mkdir -p "$1"
cd "$1"
git init -q .

commit() {
    GIT_AUTHOR_DATE="$1 +0000" GIT_COMMITTER_DATE="$1 +0000" \
        git -c commit.gpgsign=false commit -q -m "$2"
}

mkdir -p src docs
printf 'pub fn alpha_fn() -> u32 {\n    1\n}\n\npub fn BetaFn() -> u32 {\n    2\n}\n' > src/lib.rs
git add -A
commit '2026-01-01T00:00:00' 'Add alpha_fn and BetaFn'

printf 'pub fn alpha_fn() -> u32 {\n    10\n}\n\npub fn BetaFn() -> u32 {\n    2\n}\n' > src/lib.rs
printf '# Notes\n\nalpha_fn returns ten.\n' > docs/notes.md
git add -A
commit '2026-01-02T00:00:00' 'Return ten from alpha_fn'

printf '// header\npub fn alpha_fn() -> u32 {\n    10\n}\n\npub fn BetaFn() -> u32 {\n}\n' > src/lib.rs
printf '# Notes\n\nalpha_fn returns ten.\nBetaFn returns nothing.\n' > docs/notes.md
printf 'hidden\n' > docs/secretword.md
git add -A
commit '2026-01-03T00:00:00' 'Empty BetaFn redactme'
