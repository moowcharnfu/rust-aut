#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

for binary in rust-aut-cli rust-aut; do
  path="dist/${binary}"
  test -x "$path"
  archs="$(lipo -archs "$path")"
  case " $archs " in
    *" x86_64 "*) ;;
    *) echo "缺少 x86_64 slice: $path" >&2; exit 1 ;;
  esac
  case " $archs " in
    *" arm64 "*) ;;
    *) echo "缺少 arm64 slice: $path" >&2; exit 1 ;;
  esac
  codesign --verify --strict "$path"

  otool -l "target/x86_64-apple-darwin/release/${binary}" \
    | grep -A6 -E 'LC_BUILD_VERSION|LC_VERSION_MIN_MACOSX' \
    | grep -Eq 'minos 10\.15|version 10\.15'
  otool -l "target/aarch64-apple-darwin/release/${binary}" \
    | grep -A6 -E 'LC_BUILD_VERSION|LC_VERSION_MIN_MACOSX' \
    | grep -Eq 'minos 11\.0|version 11\.0'
done

app_version="$(cargo metadata --no-deps --format-version 1 |
  jq -r '.packages[] | select(.name == "rust-aut") | .version')"
test -n "$app_version"
universal_archive="dist/rust-aut-universal-${app_version}.tar.gz"
tar -czf "$universal_archive" -C dist rust-aut-cli rust-aut
(
  cd dist
  shasum -a 256 "$(basename "$universal_archive")" > SHA256SUMS
)

echo "Universal preflight passed"
