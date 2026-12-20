#!/bin/sh
# Install the obsidian-agent binary from a GitHub release.
#
#   curl -fsSL https://raw.githubusercontent.com/sukovanej/obsidian-agent/main/install.sh | sh
#
# Settings, all optional, as environment variables:
#   OA_VERSION       release to install, for example 0.3.0 (default: latest)
#   OA_INSTALL_DIR   where to put the binary (default: ~/.local/bin). The
#                    daemon updates itself, so it needs write access here.
#   OA_RELEASES_URL  release download base, for testing
#                    (default: https://github.com/sukovanej/obsidian-agent/releases)
#
# Downloads with curl leave no quarantine flag, so macOS runs the binary
# without a Gatekeeper prompt.

set -eu

releases="${OA_RELEASES_URL:-https://github.com/sukovanej/obsidian-agent/releases}"
version="${OA_VERSION:-latest}"
dir="${OA_INSTALL_DIR:-$HOME/.local/bin}"

fail() {
	echo "error: $*" >&2
	exit 1
}

case "$(uname -s)" in
Darwin) os=apple-darwin ;;
Linux) os=unknown-linux-musl ;;
MINGW* | MSYS* | CYGWIN*)
	fail "on Windows, download obsidian-agent-x86_64-pc-windows-msvc.exe from $releases/latest"
	;;
*) fail "no release binary for $(uname -s)" ;;
esac
case "$(uname -m)" in
arm64 | aarch64) arch=aarch64 ;;
x86_64 | amd64) arch=x86_64 ;;
*) fail "no release binary for $(uname -m)" ;;
esac
# A shell running under Rosetta reports x86_64; take the native binary.
if [ "$os" = apple-darwin ] && [ "$arch" = x86_64 ] &&
	[ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 1 ]; then
	arch=aarch64
fi
asset="obsidian-agent-$arch-$os"

if [ "$version" = latest ]; then
	url="$releases/latest/download/$asset"
else
	url="$releases/download/${version#v}/$asset"
fi

if command -v sha256sum >/dev/null 2>&1; then
	sha256() { sha256sum "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then
	sha256() { shasum -a 256 "$1" | cut -d' ' -f1; }
else
	fail "need sha256sum or shasum to verify the download"
fi

mkdir -p "$dir"
# In the install folder, so the final step is a rename.
tmp="$(mktemp "$dir/.obsidian-agent-update-XXXXXX")"
trap 'rm -f "$tmp" "$tmp.sha256"' EXIT
trap 'exit 1' INT TERM

echo "downloading $url"
curl -fsSL -o "$tmp" "$url" || fail "download failed: $url"
curl -fsSL -o "$tmp.sha256" "$url.sha256" || fail "download failed: $url.sha256"

expected="$(cut -d' ' -f1 <"$tmp.sha256")"
actual="$(sha256 "$tmp")"
[ "$expected" = "$actual" ] || fail "checksum mismatch: expected $expected, got $actual"

chmod 0755 "$tmp"
installed="$("$tmp" --version)" || fail "the downloaded binary does not run"
mv -f "$tmp" "$dir/obsidian-agent"
echo "installed $installed to $dir/obsidian-agent"

case ":$PATH:" in
*":$dir:"*) ;;
*) echo "note: $dir is not on your PATH" ;;
esac
