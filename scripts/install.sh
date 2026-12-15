#!/usr/bin/env sh
# Install Krino for macOS or Linux from a GitHub Release archive (or a local .tar.gz file).
#
# Environment overrides:
#   KRINO_COMPONENT    krino (default) or krino-relay (Linux x86_64)
#   KRINO_VERSION      Release tag (e.g. "v0.7.0") or "latest" (default: latest)
#   KRINO_REPO         GitHub repo "owner/repo" (default: kayiik/krinoai)
#   KRINO_INSTALL_DIR  Destination folder for krino (default: $HOME/.local/bin)
#   KRINO_ARCHIVE      Optional local .tar.gz archive path (skips network download)
set -eu

REPO="${KRINO_REPO:-kayiik/krinoai}"
VERSION="${KRINO_VERSION:-latest}"
INSTALL_DIR="${KRINO_INSTALL_DIR:-${HOME}/.local/bin}"
ARCHIVE="${KRINO_ARCHIVE:-}"

COMPONENT="${KRINO_COMPONENT:-krino}"
case "$COMPONENT" in
    krino) ;;
    krino-relay)
        [ "$(uname -s)" = Linux ] || { echo "Relay packages require Linux." >&2; exit 1; }
        ;;
    *) echo "Unknown KRINO_COMPONENT. Choose krino or krino-relay." >&2; exit 1 ;;
esac

detect_asset() {
    os="$(uname -s)"
    arch="$(uname -m)"
    case "$os" in
        Darwin) os_tag="macos" ;;
        Linux)  os_tag="linux" ;;
        *)
            echo "Unsupported OS '$os'. On Windows, use scripts/install.ps1." >&2
            exit 1
            ;;
    esac
    case "$arch" in
        x86_64|amd64) arch_tag="x86_64" ;;
        arm64|aarch64) arch_tag="arm64" ;;
        *)
            echo "Unsupported architecture '$arch'. Install from source with: cargo install --path . --locked" >&2
            exit 1
            ;;
    esac
    if [ "$os_tag" = "linux" ] && [ "$arch_tag" = "arm64" ]; then
        echo "No prebuilt Linux arm64 archive yet. Install from source with: cargo install --git https://github.com/${REPO} --locked" >&2
        exit 1
    fi
    printf 'krino-%s-%s.tar.gz' "$os_tag" "$arch_tag"
}

download_file() {
    url="$1"
    out="$2"
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL "$url" -o "$out"
    elif command -v wget >/dev/null 2>&1; then
        wget -qO "$out" "$url"
    else
        echo "Need either curl or wget to download Krino." >&2
        exit 1
    fi
}

sha256_of() {
    file="$1"
    # Capture the tool output first so a failing tool is not masked by a
    # downstream pipeline stage succeeding on empty input.
    if command -v sha256sum >/dev/null 2>&1; then
        output="$(sha256sum "$file")" || return 1
    elif command -v shasum >/dev/null 2>&1; then
        output="$(shasum -a 256 "$file")" || return 1
    else
        return 1
    fi
    printf '%s' "${output%% *}"
}

verify_checksum() {
    file="$1"
    sums_file="$2"
    asset_name="$3"
    # A checksum file is available, so verification is not optional: fail
    # closed rather than installing an unverified archive.
    if ! command -v sha256sum >/dev/null 2>&1 && ! command -v shasum >/dev/null 2>&1; then
        echo "A checksum is available for ${asset_name}, but neither sha256sum nor shasum is installed, so it cannot be verified. Install sha256sum (coreutils) or shasum and re-run; refusing to install an unverified archive." >&2
        exit 1
    fi
    expected="$(awk -v name="$asset_name" '{
        f=$2; sub(/^\*/, "", f);
        n=split(f, parts, "/");
        if (parts[n] == name) { print tolower($1); exit }
    }' "$sums_file")"
    if [ -z "$expected" ]; then
        echo "Checksum file did not contain an entry for ${asset_name}." >&2
        exit 1
    fi
    case "$expected" in
        *[!0-9a-f]*)
            echo "Checksum entry for ${asset_name} is malformed (expected a 64-character hex SHA-256 digest, got '${expected}')." >&2
            exit 1
            ;;
    esac
    if [ "${#expected}" -ne 64 ]; then
        echo "Checksum entry for ${asset_name} is malformed (expected a 64-character hex SHA-256 digest, got '${expected}')." >&2
        exit 1
    fi
    if ! actual="$(sha256_of "$file")"; then
        echo "SHA-256 tool failed while verifying ${asset_name}; refusing to install an unverified archive." >&2
        exit 1
    fi
    actual="$(printf '%s' "$actual" | tr '[:upper:]' '[:lower:]')"
    if [ "$actual" != "$expected" ]; then
        echo "SHA-256 mismatch for ${asset_name} (expected ${expected}, got ${actual})." >&2
        exit 1
    fi
    echo "Verified SHA-256 for ${asset_name}"
}

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/krino-install.XXXXXX")"
cleanup() { rm -rf "$TMP_DIR"; }
trap cleanup EXIT INT TERM

if [ "$COMPONENT" = krino-relay ] && ! command -v sha256sum >/dev/null && ! command -v shasum >/dev/null; then
    echo "Relay installation requires sha256sum or shasum." >&2
    exit 1
fi

if [ -n "$ARCHIVE" ]; then
    if [ ! -f "$ARCHIVE" ]; then
        echo "Archive not found: $ARCHIVE" >&2
        exit 1
    fi
    TAR_PATH="$ARCHIVE"
    ASSET_NAME="$(basename "$ARCHIVE")"
    if [ "$COMPONENT" = krino-relay ] && [ ! -f "${ARCHIVE}.sha256" ]; then
        echo "Supply the matching ${ARCHIVE}.sha256 from the release checksums." >&2
        exit 1
    fi
    if [ -f "${ARCHIVE}.sha256" ]; then
        verify_checksum "$TAR_PATH" "${ARCHIVE}.sha256" "$ASSET_NAME"
    fi
else
    ASSET_NAME="$(detect_asset)"
    if [ "$VERSION" = "latest" ]; then
        BASE_URL="https://github.com/${REPO}/releases/latest/download"
    else
        BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
    fi
    TAR_PATH="${TMP_DIR}/${ASSET_NAME}"
    echo "Downloading ${BASE_URL}/${ASSET_NAME} ..."
    download_file "${BASE_URL}/${ASSET_NAME}" "$TAR_PATH"

    SUMS_PATH="${TMP_DIR}/SHA256SUMS.txt"
    if download_file "${BASE_URL}/SHA256SUMS.txt" "$SUMS_PATH" 2>/dev/null; then
        verify_checksum "$TAR_PATH" "$SUMS_PATH" "$ASSET_NAME"
    else
        if [ "$COMPONENT" = krino-relay ]; then
            echo "Relay installation requires SHA256SUMS.txt." >&2
            exit 1
        fi
        echo "Warning: SHA256SUMS.txt not available for this release; skipping checksum verification." >&2
    fi
fi

EXTRACT_DIR="${TMP_DIR}/extract"
mkdir -p "$EXTRACT_DIR"
tar -xzf "$TAR_PATH" -C "$EXTRACT_DIR"

BIN_SRC="$(find "$EXTRACT_DIR" -type f -name "$COMPONENT" | head -n 1)"
if [ -z "$BIN_SRC" ]; then
    echo "Archive did not contain a '$COMPONENT' binary." >&2
    exit 1
fi

mkdir -p "$INSTALL_DIR"
# Replace the old inode only after copying a complete executable.
NEW_BIN="$(mktemp "$INSTALL_DIR/.$COMPONENT.XXXXXX")"
trap 'rm -rf "$TMP_DIR"; rm -f "$NEW_BIN"' EXIT
cp "$BIN_SRC" "$NEW_BIN"
chmod 755 "$NEW_BIN"
"$NEW_BIN" --version >/dev/null
mv -f "$NEW_BIN" "$INSTALL_DIR/$COMPONENT"
echo "Installed $COMPONENT to $INSTALL_DIR/$COMPONENT"
if [ "$COMPONENT" = krino-relay ]; then
    echo "Set up the relay service and pair this worker using docs/relay.md."
    exit 0
fi
case ":${PATH}:" in
    *":${INSTALL_DIR}:"*) ;;
    *)
        echo "Add ${INSTALL_DIR} to your PATH, for example:"
        echo "  export PATH=\"${INSTALL_DIR}:\$PATH\""
        ;;
esac

if "${INSTALL_DIR}/krino" --version >/dev/null 2>&1; then
    echo "Ready: $("${INSTALL_DIR}/krino" --version)"
fi
echo "Next steps:"
echo "  1. Set your operator access code:  krino setup"
echo "  2. Run now:                        krino serve --open"
echo "  3. Or run always-on service:       krino service install"
