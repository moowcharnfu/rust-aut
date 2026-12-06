#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

for target in x86_64-apple-darwin aarch64-apple-darwin; do
  if ! rustup target list --installed | grep -qx "$target"; then
    echo "缺少 Rust 目标: $target" >&2
    echo "请先执行: rustup target add $target" >&2
    exit 1
  fi
done

cargo build --release --locked --target x86_64-apple-darwin
cargo build --release --locked --target aarch64-apple-darwin

mkdir -p dist
for binary in rust-aut-cli rust-aut; do
  lipo -create \
    "target/x86_64-apple-darwin/release/${binary}" \
    "target/aarch64-apple-darwin/release/${binary}" \
    -output "dist/${binary}"
  chmod +x "dist/${binary}"
  codesign --force --sign - "dist/${binary}"
  lipo -info "dist/${binary}"
done
