#!/usr/bin/env bash
# 为打包后的 macOS .app 注入 ATS 例外。
# 根因：macOS 10.14+ 的 WKWebView 受 App Transport Security 限制，http://localhost
# 在请求发出前即被拒绝（DMG 白屏、服务端零连接）；cargo run 裸二进制无 bundle
# Info.plist 不触发 ATS，故仅打包产物复现。tauri v1.5 的 bundle.macOS 配置无
# infoPlist 字段（tauri-utils-1.5.2 config.rs MacConfig deny_unknown_fields），
# 只能在 bundling 完成后改写 Info.plist，再 ad-hoc 重签保持签名与内容一致。
set -euo pipefail

app="${1:?用法: patch-macos-ats.sh <path/to/App.app>}"
plist="$app/Contents/Info.plist"
test -f "$plist" || { echo "Info.plist 不存在: $plist" >&2; exit 1; }

plutil -remove NSAppTransportSecurity "$plist" >/dev/null 2>&1 || true
plutil -insert NSAppTransportSecurity -json '{
  "NSExceptionDomains": {
    "localhost": {
      "NSExceptionAllowsInsecureHTTPLoads": true,
      "NSIncludesSubdomains": false
    }
  }
}' "$plist"

# 产物完全未签名且 bundle 内含多个嵌套 Mach-O（rust-aut / rust-aut-cli），
# 逐个签会因 codesign 解析外层 bundle 报 "In subcomponent ... not signed at all"，
# 用 --deep 一次性 ad-hoc 签齐（10.15 runner 仍支持）。
codesign --force --deep --sign - "$app"
codesign --verify --verbose=2 "$app"

echo "ATS 例外已注入并重签: $app"
