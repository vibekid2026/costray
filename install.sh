#!/bin/sh
# costray installer — downloads prebuilt binary from GitHub Releases and verifies SHA-256 checksum.
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/vibekid2026/costray/main/install.sh | sh
# Optional env vars:
#   COSTRAY_VERSION=v0.1.0             (pin a specific release tag)
#   COSTRAY_INSTALL_DIR=$HOME/.local/bin

set -eu

REPO="vibekid2026/costray"
INSTALL_DIR="${COSTRAY_INSTALL_DIR:-$HOME/.local/bin}"

need_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "costray install error: required command '$1' not found" >&2
    exit 1
  fi
}

need_cmd curl
need_cmd tar

OS="$(uname -s)"
ARCH="$(uname -m)"

case "${OS}" in
  Linux)
    case "${ARCH}" in
      x86_64|amd64) TARGET="x86_64-unknown-linux-gnu" ;;
      *)
        echo "Unsupported Linux architecture: ${ARCH}. Install from source with: cargo install --git https://github.com/${REPO}" >&2
        exit 1
        ;;
    esac
    ;;
  Darwin)
    case "${ARCH}" in
      arm64|aarch64) TARGET="aarch64-apple-darwin" ;;
      x86_64)        TARGET="x86_64-apple-darwin" ;;
      *)
        echo "Unsupported macOS architecture: ${ARCH}." >&2
        exit 1
        ;;
    esac
    ;;
  *)
    echo "Unsupported OS: ${OS}. Download Windows builds from https://github.com/${REPO}/releases" >&2
    exit 1
    ;;
esac

if [ -n "${COSTRAY_VERSION:-}" ]; then
  TAG="${COSTRAY_VERSION}"
else
  LATEST_URL="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/${REPO}/releases/latest" || true)"
  TAG="$(printf '%s\n' "${LATEST_URL}" | sed -n 's|.*/releases/tag/\([^/?#]*\).*|\1|p' | head -n 1)"
  if [ -z "${TAG}" ]; then
    TAG="$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" 2>/dev/null \
      | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' \
      | head -n 1 || true)"
  fi
  if [ -z "${TAG}" ]; then
    echo "Could not determine latest release tag. Set COSTRAY_VERSION=v0.1.0 or build with cargo." >&2
    exit 1
  fi
fi

ARCHIVE="costray-${TAG}-${TARGET}.tar.gz"
BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT

echo "Downloading ${ARCHIVE} (${TAG})..."
curl -fsSL "${BASE_URL}/${ARCHIVE}" -o "${TMP_DIR}/${ARCHIVE}"
curl -fsSL "${BASE_URL}/SHA256SUMS.txt" -o "${TMP_DIR}/SHA256SUMS.txt"

EXPECTED="$(grep " ${ARCHIVE}\$" "${TMP_DIR}/SHA256SUMS.txt" | awk '{print $1}' | head -n 1)"
if [ -z "${EXPECTED}" ]; then
  echo "Checksum entry for ${ARCHIVE} not found in SHA256SUMS.txt" >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL="$(sha256sum "${TMP_DIR}/${ARCHIVE}" | awk '{print $1}')"
elif command -v shasum >/dev/null 2>&1; then
  ACTUAL="$(shasum -a 256 "${TMP_DIR}/${ARCHIVE}" | awk '{print $1}')"
else
  echo "Warning: neither sha256sum nor shasum found; skipping checksum verification." >&2
  ACTUAL="${EXPECTED}"
fi

if [ "${ACTUAL}" != "${EXPECTED}" ]; then
  echo "SHA-256 checksum mismatch for ${ARCHIVE}!" >&2
  echo "  expected: ${EXPECTED}" >&2
  echo "  actual:   ${ACTUAL}" >&2
  exit 1
fi

echo "SHA-256 verified (${ACTUAL})."
tar -xzf "${TMP_DIR}/${ARCHIVE}" -C "${TMP_DIR}"
mkdir -p "${INSTALL_DIR}"
cp "${TMP_DIR}/costray-${TAG}-${TARGET}/costray" "${INSTALL_DIR}/costray"
chmod +x "${INSTALL_DIR}/costray"

echo "Installed costray ${TAG} to ${INSTALL_DIR}/costray"
case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    echo ""
    echo "Add ${INSTALL_DIR} to your PATH:"
    echo "  export PATH=\"${INSTALL_DIR}:\$PATH\""
    ;;
esac
echo ""
echo "Try it in 2 seconds:"
echo "  costray demo && costray"
