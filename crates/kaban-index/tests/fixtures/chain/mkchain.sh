#!/usr/bin/env bash
# T16 fixture chain producer: six scripted go-drivers commits, two SCIP runs per commit.
#
# Starts from the committed go-drivers C1 tree (`fixtures/codegraph/go-drivers/repo`) and replays
# that fixture's C1..C3 with the same fixed identities and dates, so C1..C3 have the ids in
# `fixtures/codegraph/go-drivers/COMMITS` (asserted) and C2 is the golden commit. C4..C6 add:
#   C4 removal: drivers/wrapped.go deleted (file, Wrapped type, embedded field);
#      body edit in sqlite.Driver.Open.
#   C5 new files: new package mysql (a third DatabaseDriver implementer, imports drivers) and
#      drivers/pool.go (Pool type holding a DatabaseDriver; references across files).
#   C6 tests and signatures: HttpDriver.Open changes to return (Conn, error), so HttpDriver now
#      implements DatabaseDriver (edge change, same nodes); new drivers/memory_test.go;
#      postgres_test.go test renamed TestPostgresOpen -> TestPostgresOpenClose.
# Each commit is indexed at its own checkout with scip-go 0.2.7, with tests (index.scip) and
# with --skip-tests (index-notest.scip), as the go-drivers goldens are built from both runs.
# C2's two runs are written, not committed: the test reads `go-drivers/index*.scip`, which
# carry the same symbols (only `project_root` differs), so the golden anchor is exact.
#
# Usage: GO_ROOT=<Go 1.26.0 root> SCIP_GO=<scip-go 0.2.7> bash mkchain.sh <go-drivers repo> <out>
#        (from this directory: ../../../../../fixtures/codegraph/go-drivers/repo).
# Go must be exactly 1.26.0: scip-go 0.2.7 under a newer Go exits 0 but silently drops stdlib
# resolution (no `net/http` Handler reference, no stdlib implementers), and C2 then no longer
# matches the goldens.
set -euo pipefail
src="$(cd "$1" && pwd)"
out="$(mkdir -p "$2" && cd "$2" && pwd)"
SCIP_GO="${SCIP_GO:?set SCIP_GO to the pinned scip-go 0.2.7}"
GO_ROOT="${GO_ROOT:?set GO_ROOT to a Go 1.26.0 root}"
export GOROOT="$GO_ROOT" PATH="$GO_ROOT/bin:$PATH"
go_version="$(go env GOVERSION)"
[ "$go_version" = "go1.26.0" ] || { echo "$go_version, need go1.26.0" >&2; exit 4; }
PIN="0.2.7"
version="$("$SCIP_GO" --version)"
[ "$version" = "$PIN" ] || { echo "scip-go $version, pin $PIN" >&2; exit 4; }

# Fixed scratch path: scip-go embeds project_root and argv in the index metadata, so a per-run
# directory would change the bytes. A run claims it with an exclusive mkdir and never removes
# another run's directory; a leftover of a killed run is removed by hand.
scratch="/tmp/kaban-fixture-go-drivers-chain"
mkdir "$scratch" || { echo "$scratch exists: another run holds it, or remove a stale one" >&2; exit 1; }
trap 'rm -rf "$scratch"' EXIT
repo="$scratch/go-drivers"
cp -R "$src" "$repo"
cd "$repo"

export GIT_AUTHOR_NAME="kaban fixture" GIT_AUTHOR_EMAIL="fixture@kaban.invalid"
export GIT_COMMITTER_NAME="kaban fixture" GIT_COMMITTER_EMAIL="fixture@kaban.invalid"
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
tab="$(printf '\t')"
# a newline in a sed replacement, as POSIX spells it (GNU and BSD sed alike)
nl='\
'
edit() { # <file> <sed script>: in place without `sed -i`, whose form differs on BSD sed
  sed "$2" "$1" > "$1.edit"
  mv "$1.edit" "$1"
}
commit() { # <date> <message>
  git add -A
  GIT_AUTHOR_DATE="$1" GIT_COMMITTER_DATE="$1" git commit -q -m "$2"
  git rev-parse HEAD
}

git init -q -b main
c1="$(commit 2026-10-26T08:16:02Z "C1: drivers fixture")"

git mv drivers/mem.go drivers/memory.go
edit drivers/postgres.go "s|^${tab}_ = marker\$|${tab}_ = marker${nl}${tab}_ = dsn|"
grep -q "^${tab}_ = dsn\$" drivers/postgres.go
c2="$(commit 2026-10-26T09:04:36Z "C2: rename mem.go, extend PostgresDriver.Open")"

edit drivers/memory.go 's/MemDriver/MemoryDriver/g'
grep -q MemoryDriver drivers/memory.go
c3="$(commit 2026-10-26T09:53:10Z "C3: rename MemDriver to MemoryDriver")"

git rm -q drivers/wrapped.go
edit sqlite/sqlite.go 's|^func (d \*Driver) Open(dsn string) (drivers.Conn, error) { return &conn{}, nil }$|func (d *Driver) Open(dsn string) (drivers.Conn, error) {'"$nl$tab"'_ = dsn'"$nl$tab"'return \&conn{}, nil'"$nl"'}|'
grep -q "^${tab}_ = dsn\$" sqlite/sqlite.go
c4="$(commit 2026-10-26T10:41:27Z "C4: remove Wrapped, extend sqlite Driver.Open")"

mkdir -p mysql
cat > mysql/mysql.go <<'EOF'
package mysql

import "example.com/drivers/drivers"

// Driver is a second sibling-package implementer of drivers.DatabaseDriver.
type Driver struct{ addr string }

type conn struct{ d *Driver }

func (c *conn) Close() error { return nil }

// Open opens a connection.
func (d *Driver) Open(dsn string) (drivers.Conn, error) {
	d.addr = dsn
	return &conn{d: d}, nil
}

// Close releases the driver.
func (d *Driver) Close() error { return nil }
EOF
cat > drivers/pool.go <<'EOF'
package drivers

// Pool hands out connections from one DatabaseDriver.
type Pool struct {
	Driver DatabaseDriver
	open   []Conn
}

// Get opens a connection and keeps it in the pool.
func (p *Pool) Get(dsn string) (Conn, error) {
	c, err := p.Driver.Open(dsn)
	if err != nil {
		return nil, err
	}
	p.open = append(p.open, c)
	return c, nil
}

// NewMemoryPool returns a pool over a MemoryDriver.
func NewMemoryPool() *Pool { return &Pool{Driver: MemoryDriver{}} }
EOF
c5="$(commit 2026-10-26T11:20:05Z "C5: add mysql driver and Pool")"

edit drivers/http.go 's|^func (h \*HttpDriver) Open(dsn string) (http.Handler, error) { return nil, nil }$|func (h *HttpDriver) Open(dsn string) (Conn, error) { return nil, nil }'"$nl$nl"'// Handler returns the HTTP handler.'"$nl"'func (h *HttpDriver) Handler() http.Handler { return nil }|'
edit drivers/http.go 's|^// HttpDriver has the method names but not the signatures of DatabaseDriver.$|// HttpDriver implements DatabaseDriver since C6.|; s|^// Open returns a handler, so HttpDriver does not implement DatabaseDriver.$|// Open returns a connection.|'
grep -q "Handler() http.Handler" drivers/http.go
edit drivers/postgres_test.go 's|^func TestPostgresOpen(t \*testing.T) { (&PostgresDriver{}).Open("x") }$|func TestPostgresOpenClose(t *testing.T) {'"$nl$tab"'d := \&PostgresDriver{}'"$nl$tab"'d.Open("x")'"$nl$tab"'d.Close()'"$nl"'}|'
grep -q TestPostgresOpenClose drivers/postgres_test.go
cat > drivers/memory_test.go <<'EOF'
package drivers

import "testing"

func TestMemoryPool(t *testing.T) {
	p := NewMemoryPool()
	if _, err := p.Get("mem"); err != nil {
		t.Fatal(err)
	}
}
EOF
c6="$(commit 2026-10-26T12:02:44Z "C6: HttpDriver implements DatabaseDriver; memory and postgres tests")"

export GOFLAGS=-mod=readonly GOPROXY=off GOTOOLCHAIN=local CGO_ENABLED=0
export GOCACHE="$scratch/gocache" GOPATH="$scratch/gopath"
: > "$out/COMMITS"
k=0
for c in "$c1" "$c2" "$c3" "$c4" "$c5" "$c6"; do
  k=$((k + 1))
  git checkout -q "$c"
  go vet ./... # every commit compiles, tests included
  d="$out/C$k"; mkdir -p "$d"
  # relative output names: argv is embedded in the metadata
  "$SCIP_GO" index -q --module-version "$c" --output index.scip
  "$SCIP_GO" index -q --module-version "$c" --skip-tests --output index-notest.scip
  mv index.scip index-notest.scip "$d/"
  echo "C$k $c" >> "$out/COMMITS"
done
git checkout -q main
if [ -f "$src/../COMMITS" ]; then
  [ "$(head -3 "$out/COMMITS")" = "$(cat "$src/../COMMITS")" ] \
    || { echo "C1..C3 differ from go-drivers COMMITS" >&2; exit 1; }
fi
git log --reverse --name-status --format='== %s' > "$out/CHANGES"
cat "$out/COMMITS"
