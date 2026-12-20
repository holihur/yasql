#!/bin/sh
# yasql one-click Linux installer.
#
# Downloads a GitHub Release binary, verifies it against SHA256SUMS, and
# installs `yasql` into a writable bin directory.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/holihur/yasql/main/scripts/install.sh | sh
#   curl -fsSL https://raw.githubusercontent.com/holihur/yasql/main/scripts/install.sh | sh -s -- --version v1.0.0
#
# Options:
#   -v, --version <tag>        Release tag or version (default: latest)
#       --install-dir <dir>    Installation directory (default: /usr/local/bin
#                              for root/writable prefix, else ~/.local/bin)
#   -h, --help                 Show this help
#
# Environment:
#   YASQL_VERSION              Same as --version
#   YASQL_INSTALL_DIR          Same as --install-dir
#   YASQL_REPO                 GitHub repo (default: holihur/yasql)
#   YASQL_API_URL              Override GitHub API base URL
#   YASQL_BASE_URL             Override release download base URL
set -eu

REPO="${YASQL_REPO:-holihur/yasql}"
TAG="${YASQL_VERSION:-}"
INSTALL_DIR="${YASQL_INSTALL_DIR:-}"
ARCH=""

usage() {
    cat <<'EOF'
yasql one-click Linux installer

Usage:
  curl -fsSL https://raw.githubusercontent.com/holihur/yasql/main/scripts/install.sh | sh
  curl -fsSL https://raw.githubusercontent.com/holihur/yasql/main/scripts/install.sh | sh -s -- --version v1.0.0

Options:
  -v, --version <tag>       Release tag or version to install (default: latest)
      --install-dir <dir>   Installation directory
  -h, --help                Show this help

Environment:
  YASQL_VERSION, YASQL_INSTALL_DIR, YASQL_REPO, YASQL_API_URL, YASQL_BASE_URL
EOF
}

say() {
    printf 'yasql installer: %s\n' "$*"
}

die() {
    printf 'yasql installer: error: %s\n' "$*" >&2
    exit 1
}

need_arg() {
    [ "$#" -ge 2 ] || die "option '$1' requires a value"
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        -h|--help)
            usage
            exit 0
            ;;
        -v|--version)
            need_arg "$@"
            TAG="$2"
            shift 2
            ;;
        --version=*)
            TAG="${1#*=}"
            [ -n "$TAG" ] || die "--version requires a non-empty value"
            shift
            ;;
        --install-dir)
            need_arg "$@"
            INSTALL_DIR="$2"
            shift 2
            ;;
        --install-dir=*)
            INSTALL_DIR="${1#*=}"
            [ -n "$INSTALL_DIR" ] || die "--install-dir requires a non-empty value"
            shift
            ;;
        --)
            shift
            [ "$#" -eq 0 ] || die "unexpected argument: $1"
            ;;
        -*)
            die "unknown option '$1' (use --help)"
            ;;
        *)
            [ -z "$TAG" ] || die "unexpected extra argument: $1"
            TAG="$1"
            shift
            ;;
    esac
done

os=$(uname -s 2>/dev/null || true)
[ "$os" = "Linux" ] || die "only Linux release artifacts are published (detected: ${os:-unknown})"

machine=$(uname -m 2>/dev/null || true)
case "$machine" in
    x86_64|amd64) ARCH="x86_64" ;;
    *) die "unsupported architecture '${machine:-unknown}' (only Linux x86_64 is published; build from source for other platforms)" ;;
esac

if command -v curl >/dev/null 2>&1; then
    fetch() {
        curl -fsSL --retry 3 --retry-connrefused -o "$2" "$1"
    }
    fetch_stdout() {
        curl -fsSL --retry 3 --retry-connrefused "$1"
    }
elif command -v wget >/dev/null 2>&1; then
    fetch() {
        wget -q -O "$2" "$1"
    }
    fetch_stdout() {
        wget -q -O - "$1"
    }
else
    die "curl or wget is required to download release assets"
fi

if [ -z "$TAG" ] || [ "$TAG" = "latest" ]; then
    api="${YASQL_API_URL:-https://api.github.com/repos/$REPO}/releases/latest"
    latest_json=$(fetch_stdout "$api") || die "failed to resolve latest release from $api"
    TAG=$(printf '%s\n' "$latest_json" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)
    [ -n "$TAG" ] || die "could not parse latest release tag from $api"
fi

case "$TAG" in
    v*) VER="${TAG#v}" ;;
    *)  TAG="v$TAG"; VER="$TAG"; VER="${VER#v}" ;;
esac
[ -n "$VER" ] || die "invalid release tag '$TAG'"

asset="yasql-${VER}-linux-${ARCH}.tar.gz"
base="${YASQL_BASE_URL:-https://github.com/$REPO/releases/download}/$TAG"
work=$(mktemp -d "${TMPDIR:-/tmp}/yasql-install.XXXXXX") || die "cannot create temporary directory"
cleanup() {
    rm -rf "$work"
}
trap cleanup EXIT INT TERM

say "downloading yasql $TAG (Linux $ARCH)..."
fetch "$base/$asset" "$work/$asset" || die "failed to download $base/$asset"
fetch "$base/SHA256SUMS" "$work/SHA256SUMS" || die "failed to download $base/SHA256SUMS"

expected=$(awk -v f="$asset" '{name=$2; sub(/^\*/, "", name); if (name == f) {print $1; exit}}' "$work/SHA256SUMS")
[ -n "$expected" ] || die "SHA256SUMS does not contain an entry for $asset"
if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum "$work/$asset" | awk '{print $1}')
elif command -v shasum >/dev/null 2>&1; then
    actual=$(shasum -a 256 "$work/$asset" | awk '{print $1}')
else
    die "sha256sum or shasum is required to verify the download"
fi
[ "$actual" = "$expected" ] || die "SHA256 checksum mismatch for $asset (expected $expected, got $actual)"
say "checksum verified"

dir="$work/yasql-${VER}-linux-${ARCH}"
src="$dir/yasql"
tar -xzf "$work/$asset" -C "$work" || die "failed to extract $asset"
[ -f "$src" ] || die "unexpected archive layout: missing yasql-${VER}-linux-${ARCH}/yasql"

if [ -z "$INSTALL_DIR" ]; then
    if [ "$(id -u)" = "0" ] || [ -w /usr/local/bin ]; then
        INSTALL_DIR="/usr/local/bin"
    else
        INSTALL_DIR="${HOME:-/tmp}/.local/bin"
    fi
fi

mkdir -p "$INSTALL_DIR" || die "cannot create install directory $INSTALL_DIR (use --install-dir or sudo)"
[ -w "$INSTALL_DIR" ] || die "install directory $INSTALL_DIR is not writable (use --install-dir or sudo)"
target="$INSTALL_DIR/yasql"
tmp_target="$INSTALL_DIR/.yasql.install.$$"
cp "$src" "$tmp_target" || die "failed to copy yasql binary"
chmod 0755 "$tmp_target" || die "failed to make yasql executable"
mv -f "$tmp_target" "$target" || die "failed to install $target"

"$target" --version

case ":${PATH:-}:" in
    *":$INSTALL_DIR:"*) ;;
    *)
        say "note: $INSTALL_DIR is not in PATH; add it with:"
        printf '  export PATH="%s:$PATH"\n' "$INSTALL_DIR"
        ;;
esac

say "installed to $target"
say "quick start: yasql --storage wal --data-dir ./data --redis-port 6379"
