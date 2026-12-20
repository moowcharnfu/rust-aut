# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## 项目概述

rust-aut：跨平台（macOS / Windows / Linux X11）UI 自动化录制与回放工具。一个 library（`rust_aut`）+ 两个二进制：

- `rust-aut-cli`（`src/main.rs`）：CLI，子命令 `doctor` / `inspect` / `record` / `replay` / `session run`。
- `rust-aut`（`src/desktop.rs`）：Tauri 1.5.1 桌面应用，复用同一 library，通过自起回环静态服务器提供 `ui/` 前端（无 Node 依赖，前端校验用 `node --check ui/app.js`）。

## 常用命令

```bash
cargo build --release --locked          # 发布构建
cargo run --bin rust-aut                # 桌面端开发模式
cargo test --locked                     # 全部单测（真机 AX/输入/浏览器 E2E 需授权后的 macOS，不在单测内）
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings

# 运行单个测试
cargo test --locked <test_name_substring>

./target/release/rust-aut-cli doctor     # 权限诊断（macOS 需辅助功能 + 输入监控权限）

# Tauri 打包（本机）
npx @tauri-apps/cli@1.5.1 build --ci --bundles app,dmg
```

MSRV 为 Rust 1.89（CI 有门禁）。`.cargo/config.toml` 固定 macOS 部署目标：Intel 10.15、Apple Silicon 11.0，改动链接参数时不得破坏该设置。

## 架构

### 平台抽象模式（本仓库的核心结构）

所有平台差异通过「薄分发文件 + `#[cfg]` + `#[path]` 子模块」实现，新增跨平台功能必须沿用它：

- `src/ax_element.rs`：声明 `pub use axuielement::{...}`（macOS）或 `#[path] mod windows/linux`，统一 `AXElement / AXError / AXPoint / AXSize` 接口。实现在 `src/ax_element/{windows,linux}.rs`（UIA / AT-SPI）。
- `src/app.rs`：应用查找/激活/等待 AX 就绪，分发到 `app_{macos,windows,linux}.rs`；含跨平台公共逻辑（`check_progress`、`wait_for_ax_ready`、一小时总时限）。
- `src/input.rs`：光标读取/移动；`src/input_macos.rs` 是 macOS 专用 ReplayInput（enigo 只用于非 macOS）。
- `src/permissions.rs` → `permissions_{macos,other}.rs`。
- 每个分发文件对不支持平台写 `compile_error!("rust-aut 仅支持 macOS、Windows 和 Linux")`。

### 核心数据流

`recorder.rs`（CGEventTap / 非 macOS 后端）→ 事件聚合并生成 `script.rs` 的 `Script` JSON → `replayer.rs` 按 Target 定位元素并回放。

- `src/script.rs`：脚本 Schema v1（serde camelCase），含硬上限常量（8 MiB / 10,000 步 / 单文本 1 MiB / 单延迟 120s / 总等待 1h）、`typeSecret` 占位、跨平台回放拒绝（记录 `platform`）。文件以 `0600` 权限原子写入。
- `src/ax.rs`：AX 树评分定位。Identifier/窗口标题硬过滤，歧义即失败；区分系统错误与"未找到"；按窗口比例还原坐标，容忍匿名包裹层。
- `src/replayer.rs`：普通左键优先 AXPress，坐标输入前必须激活应用；坐标回退默认关闭（`--allow-coordinate-fallback`）；`typeSecret` 从 `RUST_AUT_SECRET_<KEY>` 环境变量读取并用 zeroize 保护。
- `src/session/`：浏览器运行时会话。配置只从 `RUST_IE_*` 环境变量读取，不落盘。Chromium 走 CDP（tungstenite，仅回环，端口 0 + `DevToolsActivePort` 发现）；macOS 另有 JXA Provider（`applescript.rs`）。逐项登记写入项，只清理实际写入的键；子进程环境剥离 `RUST_IE_*` / `RUST_AUT_SECRET_*`（`sanitize_command`）。
- `src/desktop.rs`：Tauri 前端服务 + AppState（Mutex<Runtime> + generation 计数管理录制/回放后台线程）。

### 版本锁定（防止 semver 漂移，勿随意升级）

README 记录了原因：为避免 macOS 10.15 构建回归。锁定项包括 `tauri =1.5.1` 全家（tauri-build/tauri-codegen 1.4.2/tauri-utils 1.5.2/tauri-runtime 0.14.1）、`axuielement 0.5`（0.6 起引入 Swift 5.9 桥）、`url =2.5.2`、`windows =0.61.3`。升级前先跑四平台构建。

## 代码约定

- 用户可见文案（错误、日志、CLI help）使用中文；新增错误信息保持同风格。
- serde 结构体统一 `#[serde(rename_all = "camelCase")]`，兼容旧字段用 `alias`（如 `recorded_at`、`delay_ms`），改动 Schema 需考虑旧脚本加载。
- 安全输入/密钥相关：不落盘明文、`Zeroizing` 包裹敏感缓冲、原子写 + `0600`（unix `OpenOptionsExt`）。
- macOS 全局钩子（HIToolbox/CGEventTap 回调）不得在后台线程初始化；菜单栏/菜单/状态栏目标在录制时跳过、加载时直接拒绝。
- Linux 全局录制/坐标回放仅支持 X11（`input::ensure_supported` 检查 Wayland）。

## CI / 发布

单工作流 `.github/workflows/release.yml`（`CI & Release`）：每次 push main / PR 跑四平台 fmt+Clippy+test+Release 构建；推 `v<版本>` 标签触发 publish（标签必须指向本次构建提交且与 `Cargo.toml` 版本一致）。版本号以 `Cargo.toml` 为准，CHANGELOG 手工维护，提交信息用 Conventional Commits。`-dev` 结尾的 Tag 才允许未签名资产。
