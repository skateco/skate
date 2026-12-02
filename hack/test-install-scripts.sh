#!/bin/bash
# Offline checks for hack/install-skate.sh and hack/install-skatelet.sh.
# curl, uname and sudo are stubbed on PATH, so no network or root is needed.
set -euo pipefail

HACK_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

stubs="$work/stubs"
mkdir -p "$stubs"

# curl stub: serves a tar containing a fake binary for URLs listed in $STUB_ASSETS
# (space separated), and fails like `curl -f` on a 404 otherwise. Logs each URL.
cat >"$stubs/curl" <<'EOF'
#!/bin/bash
out="" url=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    -H|--retry|--retry-max-time) shift 2 ;;
    -*) shift ;;
    *) url="$1"; shift ;;
  esac
done
echo "$url" >>"$STUB_LOG"
for asset in ${STUB_ASSETS:-}; do
  if [[ "$asset" == "$url" ]]; then
    name=$(basename "$url" | cut -d- -f1)
    src=$(mktemp -d)
    printf 'new %s from %s\n' "$name" "$url" >"$src/$name"
    tar -cf "$out" -C "$src" "$name"
    rm -rf "$src"
    exit 0
  fi
done
echo "curl: (22) The requested URL returned error: 404" >&2
exit 22
EOF
cat >"$stubs/uname" <<'EOF'
#!/bin/bash
case "$1" in
  -o) echo GNU/Linux ;;
  -m) echo x86_64 ;;
esac
EOF
cat >"$stubs/sudo" <<'EOF'
#!/bin/bash
exec "$@"
EOF
chmod +x "$stubs"/*

failures=0
pass() { echo "ok   - $1"; }
fail() { echo "FAIL - $1"; failures=$((failures + 1)); }

# run_installer <script> <installed-name> [VERSION]; sets $status, $output, $installed
run_installer() {
  local script=$1 bin=$2 version=${3:-}
  local dest="$work/bin-$RANDOM"
  mkdir -p "$dest"
  echo "old $bin" >"$dest/$bin"
  : >"$work/curl.log"
  set +e
  output=$(env -u GITHUB_TOKEN PATH="$stubs:$PATH" STUB_LOG="$work/curl.log" \
    STUB_ASSETS="${STUB_ASSETS:-}" INSTALL_PATH="$dest" VERSION="$version" \
    /bin/bash "$HACK_DIR/$script" 2>&1)
  status=$?
  set -e
  installed=$(cat "$dest/$bin")
  requested=$(cat "$work/curl.log")
}

base="https://github.com/skateco/skate/releases"

for pair in "install-skate.sh:skate" "install-skatelet.sh:skatelet"; do
  script=${pair%%:*}
  bin=${pair##*:}
  asset="$bin-x86_64-unknown-linux-gnu.tar.gz"
  pre_url="$base/download/v1.2.0-rc.1/$asset"
  latest_url="$base/latest/download/$asset"

  STUB_ASSETS="$pre_url $latest_url"
  run_installer "$script" "$bin" v1.2.0-rc.1
  if [[ $status -eq 0 && "$requested" == "$pre_url" && "$installed" == "new $bin from $pre_url" ]]; then
    pass "$script installs the selected prerelease tag"
  else
    fail "$script installs the selected prerelease tag (status=$status requested=$requested installed=$installed): $output"
  fi

  run_installer "$script" "$bin"
  if [[ $status -eq 0 && "$requested" == "$latest_url" && "$installed" == "new $bin from $latest_url" ]]; then
    pass "$script defaults to the latest stable release"
  else
    fail "$script defaults to the latest stable release (status=$status requested=$requested installed=$installed): $output"
  fi

  STUB_ASSETS="$latest_url"
  run_installer "$script" "$bin" v1.2.0-rc.1
  if [[ $status -ne 0 && "$installed" == "old $bin" && "$output" == *"v1.2.0-rc.1"* && "$output" == *"$asset"* ]]; then
    pass "$script fails on a missing platform asset without touching the installed binary"
  else
    fail "$script fails on a missing platform asset (status=$status installed=$installed): $output"
  fi
done

if [[ $failures -gt 0 ]]; then
  echo "$failures installer check(s) failed"
  exit 1
fi
echo "all installer checks passed"
