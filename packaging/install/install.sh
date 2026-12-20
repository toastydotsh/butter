#!/bin/sh
# Installs butter on Linux or macOS from its GitHub releases.
#
#   curl -fsSL https://butter-vcs.com/install.sh | sh
#   wget -qO- https://butter-vcs.com/install.sh | sh
#
# Settings, as environment variables:
#   BUTTER_VERSION      a release tag, such as v0.1.0; the latest by default
#   BUTTER_INSTALL_DIR  where `butter` and `btr` go; ~/.local/bin by default

set -eu

repo="toastydotsh/butter"
install_dir="${BUTTER_INSTALL_DIR:-$HOME/.local/bin}"
version="${BUTTER_VERSION:-latest}"

say() {
    printf '%s\n' "$*" >&2
}

fail() {
    say "error: $*"
    exit 1
}

# Downloads $1 to the file $2.
fetch() {
    if command -v curl > /dev/null 2>&1; then
        curl --proto '=https' --tlsv1.2 -fsSL "$1" -o "$2"
    elif command -v wget > /dev/null 2>&1; then
        wget --https-only -q "$1" -O "$2"
    else
        fail "butter's installer needs curl or wget"
    fi
}

detect_target() {
    os=$(uname -s)
    arch=$(uname -m)
    case "$arch" in
        x86_64 | amd64) arch=x86_64 ;;
        aarch64 | arm64) arch=aarch64 ;;
        *) fail "there's no butter build for $arch yet" ;;
    esac
    case "$os" in
        Linux) printf '%s-unknown-linux-musl' "$arch" ;;
        Darwin)
            # Under Rosetta, uname reports x86_64 on an Apple silicon Mac.
            if [ "$arch" = x86_64 ] && [ "$(sysctl -n sysctl.proc_translated 2> /dev/null)" = 1 ]; then
                arch=aarch64
            fi
            [ "$arch" = aarch64 ] || fail "there's no butter build for Intel Macs yet"
            printf 'aarch64-apple-darwin'
            ;;
        *) fail "this installer is for Linux and macOS; see https://butter-vcs.com/download" ;;
    esac
}

sha256() {
    if command -v sha256sum > /dev/null 2>&1; then
        sha256sum "$1" | cut -d ' ' -f 1
    elif command -v shasum > /dev/null 2>&1; then
        shasum -a 256 "$1" | cut -d ' ' -f 1
    else
        fail "butter's installer needs sha256sum or shasum to check the download"
    fi
}

main() {
    target=$(detect_target)
    asset="butter-$target.tar.gz"
    if [ "$version" = latest ]; then
        base="https://github.com/$repo/releases/latest/download"
    else
        base="https://github.com/$repo/releases/download/$version"
    fi

    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT INT TERM

    say "Downloading butter ($version) for $target"
    fetch "$base/$asset" "$tmp/$asset" || fail "couldn't download $base/$asset"
    fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || fail "couldn't download the checksums"

    expected=$(awk -v name="$asset" '$2 == name || $2 == "*" name { print $1 }' "$tmp/SHA256SUMS")
    [ -n "$expected" ] || fail "the checksums don't list $asset"
    [ "$(sha256 "$tmp/$asset")" = "$expected" ] || fail "$asset doesn't match its checksum"

    tar -xzf "$tmp/$asset" -C "$tmp"
    mkdir -p "$install_dir"
    for bin in butter btr; do
        # Moved into place, so a running butter keeps its old file.
        cp "$tmp/butter-$target/$bin" "$install_dir/.$bin.new"
        chmod 755 "$install_dir/.$bin.new"
        mv -f "$install_dir/.$bin.new" "$install_dir/$bin"
    done

    say "Installed $("$install_dir/butter" --version) in $install_dir"
    case ":$PATH:" in
        *":$install_dir:"*) say "Run \`butter setup\` to get started." ;;
        *)
            say "$install_dir isn't on your PATH. Add it, for example:"
            say "  export PATH=\"$install_dir:\$PATH\""
            say "Then run \`butter setup\` to get started."
            ;;
    esac
}

main "$@"
