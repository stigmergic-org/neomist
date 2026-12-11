#!/usr/bin/env bash

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PACKAGE_NAME=neomist
OUTPUT_DIR="${NEOMIST_OUTPUT_DIR:-${ROOT_DIR}/dist}"
WORK_DIR="${NEOMIST_ARCH_WORK_DIR:-${ROOT_DIR}/dist/arch}"
PKGBUILD_SOURCE="${ROOT_DIR}/packaging/arch/PKGBUILD"
SOURCE_MODE=release
RELEASE_SHA256=''
SYNC_DEPS=1
LINT=0

usage() {
    cat <<'EOF'
Build NeoMist Arch Linux package.

Usage:
  scripts/build-arch.sh (--local | --tag | --release-sha256 SHA256) [--skip-syncdeps] [--lint]

Options:
  --local                  Build from the current working tree
  --tag                    Build from the checked-out v<version> tag using git archive
  --release-sha256 SHA256   Build from the upstream tag archive using its known SHA-256
  --skip-syncdeps           Do not pass --syncdeps to makepkg
  --lint                    Run namcap on the generated PKGBUILD and package
  -h, --help                Show help

Environment:
  NEOMIST_OUTPUT_DIR         Output directory (default: dist)
  NEOMIST_ARCH_WORK_DIR      Parent directory for temporary builds (default: dist/arch)
EOF
}

die() {
    printf '%s\n' "$1" >&2
    exit 1
}

set_source_mode() {
    [[ "$SOURCE_MODE" == release && -z "$RELEASE_SHA256" ]] || die 'Select only one source mode.'
    SOURCE_MODE=$1
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --local)
            set_source_mode local
            ;;
        --tag)
            set_source_mode tag
            ;;
        --release-sha256)
            set_source_mode release
            [[ $# -ge 2 && "$2" =~ ^[0-9a-f]{64}$ ]] || die 'Expected a lowercase SHA-256 digest.'
            RELEASE_SHA256=$2
            shift
            ;;
        --skip-syncdeps)
            SYNC_DEPS=0
            ;;
        --lint)
            LINT=1
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            printf 'Unknown option: %s\n' "$1" >&2
            usage >&2
            exit 1
            ;;
    esac
    shift
done

if [[ "$SOURCE_MODE" == release && -z "$RELEASE_SHA256" ]]; then
    die 'Choose --local, --tag, or --release-sha256 SHA256. Unverified release downloads are not supported.'
fi

required_commands=(awk makepkg sed sha256sum tar)
if [[ "$SOURCE_MODE" != release ]]; then
    required_commands+=(git)
fi
if [[ "$LINT" -eq 1 ]]; then
    required_commands+=(namcap)
fi
for command_name in "${required_commands[@]}"; do
    if ! command -v "$command_name" >/dev/null 2>&1; then
        printf 'Missing required command: %s\n' "$command_name" >&2
        exit 1
    fi
done

if [[ ! -f "$PKGBUILD_SOURCE" ]]; then
    printf 'Missing PKGBUILD: %s\n' "$PKGBUILD_SOURCE" >&2
    exit 1
fi

version="$(awk -F '"' '/^version = "/ { print $2; exit }' "${ROOT_DIR}/Cargo.toml")"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die 'Expected a MAJOR.MINOR.PATCH version in Cargo.toml.'

detect_arch() {
    case "$(uname -m)" in
        x86_64|amd64)
            printf 'x86_64'
            ;;
        *)
            printf 'Unsupported architecture for Arch package build: %s\n' "$(uname -m)" >&2
            exit 1
            ;;
    esac
}

archive_current_checkout() {
    local output_path=$1
    local prefix="${PACKAGE_NAME}-${version}/"

    (
        cd "$ROOT_DIR"
        git ls-files -z --cached --others --exclude-standard |
            tar --null --files-from - --transform "s#^#${prefix}#" -czf "$output_path"
    )
}

archive_release_tag() {
    local ref="refs/tags/v${version}"
    local tag_commit

    tag_commit="$(git -C "$ROOT_DIR" rev-parse --verify "${ref}^{commit}")" \
        || die "Missing local tag v${version}. Fetch the tag and check it out first."
    [[ "$tag_commit" == "$(git -C "$ROOT_DIR" rev-parse HEAD)" ]] \
        || die "HEAD is not the commit tagged v${version}."

    git -C "$ROOT_DIR" archive --format=tar.gz --prefix="${PACKAGE_NAME}-${version}/" \
        --output="$1" "$tag_commit"
}

prepare_pkgbuild() {
    local pkgbuild_path="${BUILD_DIR}/PKGBUILD"
    local checksum="$RELEASE_SHA256"

    cp "$PKGBUILD_SOURCE" "$pkgbuild_path"
    sed -i -e "s/^pkgver=.*/pkgver=${version}/" "$pkgbuild_path"

    if [[ "$SOURCE_MODE" != release ]]; then
        local source_name="${PACKAGE_NAME}-${version}.tar.gz"
        local source_path="${BUILD_DIR}/${source_name}"
        if [[ "$SOURCE_MODE" == tag ]]; then
            archive_release_tag "$source_path"
        else
            archive_current_checkout "$source_path"
        fi
        checksum="$(sha256sum "$source_path" | awk '{ print $1 }')"

        sed -i -e "s#^source=.*#source=('${source_name}')#" "$pkgbuild_path"
    fi
    sed -i -e "s/^sha256sums=.*/sha256sums=('${checksum}')/" "$pkgbuild_path"
}

arch="$(detect_arch)"
mkdir -p "$WORK_DIR" "$OUTPUT_DIR"
BUILD_DIR="$(mktemp -d "$(cd "$WORK_DIR" && pwd)/makepkg.XXXXXX")"
trap 'rm -rf -- "$BUILD_DIR"' EXIT
release_pkg="${OUTPUT_DIR}/${PACKAGE_NAME}-${version}-linux-${arch}.pkg.tar.zst"

prepare_pkgbuild

makepkg_args=(--clean --cleanbuild --force --noconfirm)
if [[ "$SYNC_DEPS" -eq 1 ]]; then
    makepkg_args+=(--syncdeps)
fi

(
    cd "$BUILD_DIR"
    if [[ "$LINT" -eq 1 ]]; then
        namcap PKGBUILD
    fi
    PKGDEST="$BUILD_DIR" SRCDEST="$BUILD_DIR" BUILDDIR="$BUILD_DIR" PKGEXT='.pkg.tar.zst' \
        makepkg "${makepkg_args[@]}"
)

shopt -s nullglob
built_packages=("${BUILD_DIR}/${PACKAGE_NAME}-${version}-"*-"${arch}.pkg.tar.zst")
shopt -u nullglob

[[ "${#built_packages[@]}" -eq 1 ]] || die 'Expected exactly one NeoMist package artifact.'
if [[ "$LINT" -eq 1 ]]; then
    namcap "${built_packages[0]}"
fi

cp "${built_packages[0]}" "$release_pkg"
printf 'Built Arch package: %s\n' "$release_pkg"
