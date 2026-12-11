#!/bin/sh
set -eu

REPO="AkaraChen/nshvm"
BIN_NAME="nshvm"

say() {
    printf '%s\n' "$*"
}

err() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

need_cmd() {
    if ! command -v "$1" >/dev/null 2>&1; then
        err "required command not found: $1"
    fi
}

detect_os() {
    os="$(uname -s)"
    case "$os" in
        Darwin) printf '%s\n' "macos" ;;
        Linux) printf '%s\n' "linux" ;;
        *) err "unsupported operating system: $os (supported: macOS, Linux)" ;;
    esac
}

detect_arch() {
    arch="$(uname -m)"
    case "$arch" in
        x86_64|amd64) printf '%s\n' "x86_64" ;;
        arm64|aarch64) printf '%s\n' "arm64" ;;
        *) err "unsupported architecture: $arch (supported: x86_64, arm64)" ;;
    esac
}

download_to_file() {
    src="$1"
    dst="$2"
    use_auth="${3:-0}"

    case "$src" in
        http://*|https://*)
            if command -v curl >/dev/null 2>&1; then
                if [ "$use_auth" = "1" ] && [ -n "${AUTH_TOKEN:-}" ]; then
                    curl -fsSL \
                        -H "Accept: application/vnd.github+json" \
                        -H "Authorization: Bearer ${AUTH_TOKEN}" \
                        -o "$dst" "$src"
                elif [ "$use_auth" = "1" ]; then
                    curl -fsSL \
                        -H "Accept: application/vnd.github+json" \
                        -o "$dst" "$src"
                else
                    curl -fsSL -o "$dst" "$src"
                fi
            elif command -v wget >/dev/null 2>&1; then
                if [ "$use_auth" = "1" ] && [ -n "${AUTH_TOKEN:-}" ]; then
                    wget -q \
                        --header="Accept: application/vnd.github+json" \
                        --header="Authorization: Bearer ${AUTH_TOKEN}" \
                        -O "$dst" "$src"
                elif [ "$use_auth" = "1" ]; then
                    wget -q \
                        --header="Accept: application/vnd.github+json" \
                        -O "$dst" "$src"
                else
                    wget -q -O "$dst" "$src"
                fi
            else
                err "either curl or wget is required to download files"
            fi
            ;;
        file://*)
            local_path="${src#file://}"
            [ -f "$local_path" ] || err "file not found: $local_path"
            cp "$local_path" "$dst"
            ;;
        *)
            [ -f "$src" ] || err "file not found: $src"
            cp "$src" "$dst"
            ;;
    esac
}

compute_sha256() {
    file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$file" | awk '{print tolower($1)}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$file" | awk '{print tolower($1)}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$file" | awk '{print tolower($NF)}'
    else
        err "no SHA-256 tool found (expected sha256sum, shasum, or openssl)"
    fi
}

parse_sha256_file() {
    file="$1"
    hash="$(awk 'NF {print tolower($1); exit}' "$file")"
    case "$hash" in
        *[!0-9a-f]*|"")
            err "invalid SHA-256 checksum in $file"
            ;;
    esac
    if [ "${#hash}" -ne 64 ]; then
        err "invalid SHA-256 checksum length in $file"
    fi
    printf '%s\n' "$hash"
}

resolve_tag() {
    if [ -n "${NSHVM_VERSION:-}" ]; then
        case "$NSHVM_VERSION" in
            v*) printf '%s\n' "$NSHVM_VERSION" ;;
            *) printf 'v%s\n' "$NSHVM_VERSION" ;;
        esac
        return 0
    fi

    latest_file="$TMP_DIR/latest.json"
    download_to_file "$LATEST_URL" "$latest_file" "$IS_GITHUB_API" \
        || err "failed to fetch latest release metadata from $LATEST_URL"

    tag="$(tr -d '\r\n' < "$latest_file" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p')"
    if [ -z "$tag" ]; then
        err "failed to parse tag_name from $LATEST_URL"
    fi
    printf '%s\n' "$tag"
}

find_binary() {
    stage="$1"
    if [ -f "$stage/$BIN_NAME" ]; then
        printf '%s\n' "$stage/$BIN_NAME"
        return 0
    fi
    if [ -f "$stage/bin/$BIN_NAME" ]; then
        printf '%s\n' "$stage/bin/$BIN_NAME"
        return 0
    fi
    for entry in "$stage"/*; do
        if [ -d "$entry" ]; then
            if [ -f "$entry/$BIN_NAME" ]; then
                printf '%s\n' "$entry/$BIN_NAME"
                return 0
            fi
            if [ -f "$entry/bin/$BIN_NAME" ]; then
                printf '%s\n' "$entry/bin/$BIN_NAME"
                return 0
            fi
        fi
    done
    return 1
}

main() {
    need_cmd tar
    need_cmd awk
    need_cmd sed
    need_cmd tr
    need_cmd mktemp

    OS="$(detect_os)"
    ARCH="$(detect_arch)"
    ASSET="${BIN_NAME}-${OS}-${ARCH}.tar.gz"
    SHA_ASSET="${ASSET}.sha256"

    INSTALL_DIR="${NSHVM_INSTALL_DIR:-${HOME}/.local/bin}"
    AUTH_TOKEN="${GITHUB_TOKEN:-${GH_TOKEN:-}}"

    if [ -n "${NSHVM_RELEASE_BASE:-}" ]; then
        RELEASE_BASE="${NSHVM_RELEASE_BASE%/}"
        LATEST_URL="${RELEASE_BASE}/releases/latest"
        DL_BASE="${RELEASE_BASE}/releases/download"
        IS_GITHUB_API=0
    else
        LATEST_URL="https://api.github.com/repos/${REPO}/releases/latest"
        DL_BASE="https://github.com/${REPO}/releases/download"
        IS_GITHUB_API=1
    fi

    TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/nshvm-install.XXXXXX")"
    trap 'rm -rf "$TMP_DIR"' EXIT INT TERM

    TAG="$(resolve_tag)"
    ARCHIVE_URL="${DL_BASE}/${TAG}/${ASSET}"
    SHA_URL="${DL_BASE}/${TAG}/${SHA_ASSET}"

    ARCHIVE_PATH="${TMP_DIR}/${ASSET}"
    SHA_PATH="${TMP_DIR}/${SHA_ASSET}"

    say "Downloading ${BIN_NAME} ${TAG} (${OS}/${ARCH})..."
    download_to_file "$SHA_URL" "$SHA_PATH" 0 \
        || err "failed to download checksum from ${SHA_URL}"
    download_to_file "$ARCHIVE_URL" "$ARCHIVE_PATH" 0 \
        || err "failed to download archive from ${ARCHIVE_URL}"

    EXPECTED_SHA="$(parse_sha256_file "$SHA_PATH")"
    ACTUAL_SHA="$(compute_sha256 "$ARCHIVE_PATH")"

    if [ "$ACTUAL_SHA" != "$EXPECTED_SHA" ]; then
        err "SHA-256 mismatch for ${ASSET}: expected ${EXPECTED_SHA}, got ${ACTUAL_SHA}"
    fi
    say "Verified SHA-256 checksum."

    STAGE_DIR="${TMP_DIR}/stage"
    mkdir -p "$STAGE_DIR"
    tar -xzf "$ARCHIVE_PATH" -C "$STAGE_DIR" \
        || err "failed to extract ${ASSET}"

    EXTRACTED_BIN="$(find_binary "$STAGE_DIR")" \
        || err "archive ${ASSET} does not contain '${BIN_NAME}' executable"

    mkdir -p "$INSTALL_DIR"
    TMP_TARGET="${INSTALL_DIR}/.${BIN_NAME}.tmp.$$"
    TARGET_PATH="${INSTALL_DIR}/${BIN_NAME}"

    cp "$EXTRACTED_BIN" "$TMP_TARGET"
    chmod 755 "$TMP_TARGET"
    mv -f "$TMP_TARGET" "$TARGET_PATH"

    say "Installed ${BIN_NAME} ${TAG} to ${TARGET_PATH}"

    case ":${PATH:-}:" in
        *":${INSTALL_DIR}:"*)
            ;;
        *)
            say ""
            say "NOTE: ${INSTALL_DIR} is not currently in your PATH."
            say "Add it to your shell profile, for example:"
            say "  export PATH=\"${INSTALL_DIR}:\$PATH\""
            ;;
    esac

    say ""
    say "To enable shell integration (automatic version switching on cd), run:"
    say "  nshvm init --use-on-cd"
}

main "$@"
