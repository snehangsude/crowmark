#!/bin/sh
# Install Crowmark on macOS (Apple silicon) or Linux (x64, arm64):
#
#   curl -fsSL https://raw.githubusercontent.com/snehangsude/crowmark/main/install.sh | sh
#
# Downloads the latest release (or CROWMARK_VERSION, e.g. v0.1.0), checks it
# against the release's SHA256SUMS and puts `crowmark` in ~/.local/bin (or
# CROWMARK_INSTALL_DIR). No sudo. Over https only, redirects included.
# CROWMARK_RELEASES_URL points it at another copy of the releases: https, or
# http on this machine (127.0.0.1 / localhost: tests use a local one).
#
# SHA256SUMS comes from the same release as the binary: it shows the
# download arrived whole, not who made it.

set -eu

say() { printf '%s\n' "$*"; }
die() { printf 'crowmark install: %s\n' "$*" >&2; exit 1; }

# The one protocol downloads (and their redirects) may use: https, or http
# when the releases URL is this machine's.
PROTO=https

# fetch URL FILE
fetch() {
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --proto "=$PROTO" --proto-redir "=$PROTO" -o "$2" "$1"
    elif command -v wget >/dev/null 2>&1; then
        if [ "$PROTO" = https ]; then wget -q --https-only -O "$2" "$1"; else wget -q -O "$2" "$1"; fi
    else
        die "needs curl or wget"
    fi
}

# The tag GitHub's releases/latest redirects to.
latest_tag() {
    if command -v curl >/dev/null 2>&1; then
        url=$(curl -fsSL --proto "=$PROTO" --proto-redir "=$PROTO" -o /dev/null -w '%{url_effective}' "$1/latest") || return 1
    elif [ "$PROTO" = https ]; then
        url=$(wget --https-only -S --spider "$1/latest" 2>&1 | sed -n 's/^ *[Ll]ocation: *//p' | tail -n 1 | tr -d '\r')
    else
        url=$(wget -S --spider "$1/latest" 2>&1 | sed -n 's/^ *[Ll]ocation: *//p' | tail -n 1 | tr -d '\r')
    fi
    case "$url" in
        */tag/*) printf '%s\n' "${url##*/tag/}" ;;
        *) return 1 ;;
    esac
}

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d ' ' -f 1
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | cut -d ' ' -f 1
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 -r "$1" | cut -d ' ' -f 1
    else
        die "needs sha256sum, shasum or openssl to check the download"
    fi
}

target_triple() {
    os=$(uname -s)
    arch=$(uname -m)
    case "$os" in
        Linux)
            if ldd --version 2>&1 | grep -qi musl; then
                die "this Linux uses musl libc; the release binaries need glibc. Build from source instead."
            fi
            case "$arch" in
                x86_64 | amd64) echo x86_64-unknown-linux-gnu ;;
                aarch64 | arm64) echo aarch64-unknown-linux-gnu ;;
                *) die "no release for Linux on $arch (x86_64 and arm64 only)" ;;
            esac
            ;;
        Darwin)
            # A shell under Rosetta reports x86_64 on Apple silicon.
            if [ "$arch" = arm64 ] || [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" = 1 ]; then
                echo aarch64-apple-darwin
            else
                die "this is an Intel Mac: sbx (Docker Sandboxes) needs Apple silicon, so Crowmark can't run here"
            fi
            ;;
        MINGW* | MSYS* | CYGWIN* | Windows_NT)
            die "on Windows, run in PowerShell: irm https://raw.githubusercontent.com/snehangsude/crowmark/main/install.ps1 | iex"
            ;;
        *) die "no release for $os (macOS and Linux here, Windows via install.ps1)" ;;
    esac
}

platform_name() {
    case "$1" in
        *-apple-darwin) echo macOS ;;
        x86_64-*-linux-*) echo "Linux x64" ;;
        aarch64-*-linux-*) echo "Linux arm64" ;;
        *) echo "$1" ;;
    esac
}

main() {
    releases=${CROWMARK_RELEASES_URL:-https://github.com/snehangsude/crowmark/releases}
    case "$releases" in
        https://*) PROTO=https ;;
        http://127.0.0.1:* | http://127.0.0.1/* | http://localhost:* | http://localhost/* | "http://[::1]:"*) PROTO=http ;;
        *) die "CROWMARK_RELEASES_URL must be https:// (http:// only for 127.0.0.1 or localhost); got $releases" ;;
    esac
    dir=${CROWMARK_INSTALL_DIR:-${HOME:?HOME is not set}/.local/bin}
    target=$(target_triple)

    tag=${CROWMARK_VERSION:-}
    if [ -z "$tag" ]; then
        tag=$(latest_tag "$releases") || die "couldn't find the latest release at $releases (none published yet?). Set CROWMARK_VERSION=v0.1.0, or build from source."
    fi
    case "$tag" in
        v*) ;;
        *) tag="v$tag" ;;
    esac
    case "$tag" in
        v[0-9]*) ;;
        *) die "CROWMARK_VERSION should look like v0.1.0 (got $tag)" ;;
    esac
    case "$tag" in
        */* | *[!A-Za-z0-9._+-]*) die "odd release tag: $tag" ;;
    esac

    name="crowmark-$tag-$target"
    asset="$name.tar.gz"
    tmp=$(mktemp -d 2>/dev/null || mktemp -d -t crowmark)
    new=
    trap 'rm -rf "$tmp"; [ -z "$new" ] || rm -f "$new"' EXIT
    trap 'exit 130' INT TERM

    say "Downloading Crowmark $tag for $target"
    fetch "$releases/download/$tag/SHA256SUMS" "$tmp/SHA256SUMS" ||
        die "download failed: $releases/download/$tag/SHA256SUMS (is there a release $tag?)"
    want=$(awk -v f="$asset" '$2 == f || $2 == "*" f { print $1; exit }' "$tmp/SHA256SUMS")
    if [ -n "$want" ]; then
        fetch "$releases/download/$tag/$asset" "$tmp/$asset" || die "download failed: $releases/download/$tag/$asset"
    elif ! fetch "$releases/download/$tag/$asset" "$tmp/$asset" 2>/dev/null; then
        # SHA256SUMS lists what the release has attached. The macOS build is
        # attached after the others, sometimes much later.
        die "the $(platform_name "$target") build for $tag isn't attached to the release yet ($releases/tag/$tag); try again later, or build from source"
    fi
    [ -n "$want" ] || die "$asset isn't listed in SHA256SUMS; not installing it"
    got=$(sha256 "$tmp/$asset")
    if [ "$got" != "$want" ]; then
        die "checksum mismatch for $asset (expected $want, got $got); not installing it"
    fi
    say "Checksum OK"

    tar -xzf "$tmp/$asset" -C "$tmp"
    [ -f "$tmp/$name/crowmark" ] || die "$asset has no $name/crowmark"

    mkdir -p "$dir"
    # Copy then rename: replaces a running crowmark safely. Into a file of
    # its own that mktemp makes (a name nobody can have put a link at).
    new=$(mktemp "$dir/.crowmark.XXXXXXXX") || die "can't write in $dir"
    cp "$tmp/$name/crowmark" "$new"
    chmod 755 "$new"
    mv -f "$new" "$dir/crowmark"
    new=
    version=$("$dir/crowmark" --version 2>/dev/null) || die "installed $dir/crowmark, but it doesn't run on this machine"
    say "Installed $version to $dir/crowmark"

    case ":${PATH:-}:" in
        *":$dir:"*) ;;
        *)
            case "${SHELL:-}" in
                */zsh) rc="$HOME/.zshrc" ;;
                */bash) rc="$HOME/.bashrc" ;;
                *) rc="$HOME/.profile" ;;
            esac
            say ""
            say "$dir isn't on your PATH. Add it:"
            say "  echo 'export PATH=\"$dir:\$PATH\"' >> $rc"
            say "then open a new terminal."
            ;;
    esac

    say ""
    if ! command -v sbx >/dev/null 2>&1; then
        say "Crowmark needs Docker's sbx: https://docs.docker.com/sandboxes-cli/install/ (then sbx login)"
    fi
    say "Next:"
    say "  crowmark doctor            # check sbx, virtualization, git"
    say "  crowmark service install   # start it now and at every login"
    say "  crowmark token show        # then open http://127.0.0.1:7878 and paste it"
}

main "$@"
