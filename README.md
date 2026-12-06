# rust-aut

基于 Rust 的跨平台 UI 自动化录制与回放工具，支持 macOS、Windows 和 Linux。当前版本覆盖 Phase 1–3，并增加运行时浏览器 Cookie/会话配置能力。

阶段定义：Phase 1 为 AX/Enigo 基础操作，Phase 2 为全局事件录制，Phase 3 为 JSON 脚本、智能回放与 AX 断言；浏览器会话为后续扩展能力。

## 核心能力

- `CGEventTap` 全局监听鼠标左右键、中键与键盘事件。
- `AXUIElement` 抓取 Role、Title、Identifier、Description、窗口标题、祖先路径和坐标。
- 连续文本合并、特殊键映射、组合键原始 keycode、双击聚合、点击修饰键记录。
- JSON 脚本版本管理、输入校验、原子写入与 Unix `0600` 权限。
- AX 树评分定位，Identifier/窗口标题硬过滤，歧义失败，系统错误与“未找到”分离。
- 录制窗口范围，回放按窗口比例还原坐标并容忍重排新增的匿名包裹层，窗口放大和分辨率缩放后仍可定位。
- 普通左键 AXPress 优先，不要求目标应用前台；坐标输入前必须激活，坐标回退默认关闭，必须显式 `--allow-coordinate-fallback`。
- 存在性、属性值断言，逐步报告、失败退出码、可取消等待。
- Chromium CDP 与 Safari/Chrome JXA 双 Provider 运行时会话配置。

## 文档导航

- [架构设计](docs/ARCHITECTURE.md)：模块边界、数据流、错误模型、并发与安全。
- [脚本格式](docs/SCRIPT_FORMAT.md)：v1 Schema、动作、定位规则、限制与迁移。
- [浏览器会话](docs/BROWSER_SESSIONS.md)：Cookie、localStorage、sessionStorage、双 Provider 与清理语义。
- [测试策略](docs/TESTING.md)：单测、静态检查、手动 E2E、CI 与权限矩阵。
- [兼容性](docs/COMPATIBILITY.md)：macOS 10.15、Rust、Intel/Apple Silicon、签名。
- [代码评审记录](docs/CODE_REVIEW.md)：多轮专家审计发现与修复状态。
- [架构决策索引](docs/DECISIONS.md)：跨版本有效的 ADR。

## 环境要求

- macOS 10.15 Catalina 或更高版本（Intel）；Apple Silicon 最低 macOS 11.0。
- Windows 10/11 x64。
- Linux X11 桌面（Ubuntu 22.04 已验证构建）；Wayland/无 DISPLAY 暂不支持回放与全局录制。
- Rust 1.89 或更高版本。
- macOS 需要 Xcode Command Line Tools；Linux 需要 WebKitGTK、AT-SPI 和 X11 开发包。

关键依赖：

- `axuielement 0.5.0`：纯 C FFI；0.6 起引入 Swift 5.9 桥，因此固定 0.5。
- `core-graphics 0.25`：`CGEventTap` 与窗口枚举，不依赖 ScreenCaptureKit。
- `enigo 0.6`：Quartz/Core Graphics 输入模拟。
- `tungstenite 0.30`：仅连接本机 CDP WebSocket，不启用 TLS。
- `objc2-app-kit`：前台应用查询与应用激活。
- `windows` / `atspi` / `x11rb`：Windows UIA、Linux AT-SPI 与 X11 后端。

`.cargo/config.toml` 设置 `MACOSX_DEPLOYMENT_TARGET=10.15`，并分别将 Intel 链接目标固定为 10.15、Apple Silicon 固定为 11.0。GitHub Actions 在 macOS Intel、Apple Silicon、Windows x64 和 Linux x64 上分别执行格式、Clippy、测试和原生 Release 构建，再构建 macOS Universal Binary。

## 权限

给**实际运行二进制的终端或应用**授予：

1. 辅助功能（Accessibility）：读取 AX 树、激活应用、模拟输入。
2. 输入监控（Input Monitoring）：监听全局键盘事件。

授权后完全退出并重启终端或应用。桌面端和 CLI 只检测当前权限，不再自动弹出系统授权框；未授权时会打开对应系统设置并返回明确错误。macOS 权限按实际 App Bundle/可执行文件身份记录，替换或重新签名后可能需要重新授权。

```bash
cargo build --release
./target/release/rust-aut-cli doctor
```

## 桌面应用

项目现在同时提供 CLI 和 Tauri 桌面应用。桌面端复用同一个 `rust_aut` library，提供脚本列表、步骤查看、录制/停止、回放、权限诊断和运行时会话校验。

### 安装包

- macOS：Tauri 标准 `.app` 与 `.dmg`，DMG 内含 `/Applications` 快捷方式。
- Windows：MSI 与 NSIS 安装程序。
- Linux：Debian `.deb` 与 AppImage。
- 便携资产仍保留 Universal tar.gz、Windows zip、Linux tar.gz，便于 CI/无安装器环境使用。

本机构建示例：

```bash
npx @tauri-apps/cli@1.5.1 build --ci --bundles app,dmg
```

```bash
# 开发模式（内嵌前端资源）
cargo run --bin rust-aut

# 发布二进制
cargo build --release --locked --bin rust-aut
```

桌面端默认脚本目录为 `~/rust-aut/scripts`。录制和回放仍在后台线程执行，UI 不会阻塞。前端由 Rust 启动的回环静态服务器提供，不依赖外部 Node 服务。

> 非英文系统请使用 `inspect` 或 `doctor` 确认应用的本地化名称，例如 Calculator 可能显示为“计算器”；脚本中的 `app.name` 需与 `NSRunningApplication.localizedName` 一致。计算器示例先点击 Identifier `_NS:407` 清空历史输入，避免 `C`/`AC` 标题随状态变化导致定位失败。

Tauri 固定为 1.5.1，Wry 0.24.12，并锁定配套 `tauri-macros 1.4.3`、`tauri-codegen 1.4.2`、`tauri-utils 1.5.2`、`tauri-runtime 0.14.1`，避免 semver 漂移导致 macOS 10.15 构建回归。

## 快速开始

### 检查元素

```bash
./target/release/rust-aut-cli inspect
./target/release/rust-aut-cli inspect --x 400 --y 300
```

### 录制

```bash
./target/release/rust-aut-cli record -o examples/my-flow.json --name "登录流程"
./target/release/rust-aut-cli record -o examples/my-flow.json --max-seconds 30
```

开始后切换到目标应用执行操作，按 `Ctrl+C` 或 `ESC` 停止；桌面端还可以点击"停止录制"，即使焦点已离开主目标，`ESC` 也能可靠退出录制。`ESC` 作为停止快捷键不会写入脚本。录制器会在首次录制某个应用的点击时自动补充 `launch` 步骤，避免回放时应用已退出。脚本以 `0600` 权限原子保存；录制器会跳过已识别的安全输入字段明文，改为写入 `typeSecret` 占位，回放时再提供运行时密码。

### 回放

```bash
# 快速定位与断言检查，不发送输入事件，不等待 delay
./target/release/rust-aut-cli replay examples/my-flow.json --dry-run

# 正常回放
./target/release/rust-aut-cli replay examples/my-flow.json

# 2 倍速、失败立即停止、禁止坐标回退
./target/release/rust-aut-cli replay examples/my-flow.json --speed 2 --strict

# 仅在应用、窗口和布局均未变化，且坐标命中预期元素时显式允许回退
./target/release/rust-aut-cli replay examples/my-flow.json --allow-coordinate-fallback
```

脚本包含 `typeSecret` 时，CLI 需要在回放前设置对应环境变量，例如 `RUST_AUT_SECRET_LOGINNEW_PASSWORD`；桌面端则会弹出运行时密码输入框。

## 浏览器运行时会话

会话配置只从环境变量读取，不写入脚本或配置文件。`session run` 的生命周期为：

1. 读取并校验 Cookie/存储配置。
2. 启动或连接浏览器并应用配置。
3. 执行子命令，并从子进程环境移除敏感会话变量。
4. 无论成功失败都执行清理。

### Chromium（Chrome/Edge/Brave/Chromium）

```bash
export RUST_IE_COOKIES_JSON='[{"name":"session","value":"runtime-secret","domain":"example.com","path":"/","httpOnly":true,"secure":true,"sameSite":"lax"}]'
export RUST_IE_LOCAL_STORAGE_JSON='{"theme":"dark"}'

./target/release/rust-aut-cli session run \
  --engine chromium \
  --app "Google Chrome" \
  --url "https://example.com" \
  -- ./target/release/rust-aut-cli replay examples/my-flow.json
```

默认创建临时浏览器配置目录，命令结束后终止整个浏览器进程组并删除目录。CDP 使用端口 0，并从私有 Profile 的 `DevToolsActivePort` 发现端点；也可通过 `RUST_IE_CDP_ENDPOINT` 连接已有本机 CDP 端点，但只允许回环地址。运行时会话逐项写入并登记，拒绝覆盖已有 Cookie/存储键，只清理实际写入项；存储写入前严格校验页面 origin。临时 Profile 下可提供较强隔离；连接已有 CDP 时检查与写入并非原子，属于 best-effort，清理失败会保留连接与 applied 状态重试。JXA Cookie/存储配置必须提供 `--url`，仅支持当前页面路径可见的 Cookie，写入和删除都会回读确认；切页后清理失败并保留重试状态。环境变量是运行时配置，不是强保密边界。

### Safari / Chrome（JXA）

```bash
export RUST_IE_LOCAL_STORAGE_JSON='{"theme":"dark"}'

./target/release/rust-aut-cli session run \
  --engine applescript \
  --app "Safari" \
  --url "https://example.com" \
  -- ./target/release/rust-aut-cli replay examples/my-flow.json
```

Safari 需在“开发”菜单允许来自 Apple Events 的 JavaScript。该 Provider 只能写当前页同源 Cookie，不支持 HttpOnly；清理仅删除本次写入的键，不恢复被覆盖的原值。

完整环境变量、Provider 矩阵和风险说明见 [浏览器会话文档](docs/BROWSER_SESSIONS.md)。

## 脚本格式

完整示例见 [examples/sample.json](examples/sample.json)，Schema 见 [脚本格式](docs/SCRIPT_FORMAT.md)。

支持的 `action.type`：

- `launch`：启动或激活应用，并在超时内等待 AX 窗口就绪；建议使用 `bundleId` 固定应用身份。
- `click`：鼠标点击，可带修饰键。
- `typeText`：Unicode 文本。
- `typeSecret`：安全输入框运行时密码占位，不记录明文；桌面端回放时输入，CLI 从 `RUST_AUT_SECRET_<KEY>` 读取。
- `key`：命名按键。
- `rawKey`：平台专属键码（macOS 虚拟键码、Windows 扫描码、Linux X11 键码）与修饰键。
- `wait`：显式等待。
- `assert`：存在性、属性值断言。

安全上限：脚本最大 8 MiB、最多 10,000 步、单条文本最大 1 MiB、单次延迟/等待最大 120 秒、总等待最大一小时。

## 构建 Universal Binary

```bash
rustup target add x86_64-apple-darwin aarch64-apple-darwin
./scripts/build-universal.sh
```

产物为 `dist/rust-aut-cli`（CLI）和 `dist/rust-aut`（桌面应用）。Intel 切片以 10.15 为部署目标，Apple Silicon 切片以 11.0 为部署目标，随后通过 `lipo` 合并。本地开发可使用 ad-hoc 或稳定的本机自签名证书；正式分发必须使用 Developer ID 签名并公证。

## 验证

```bash
cargo fmt --all -- --check
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
node --check ui/app.js
cargo build --release --locked
```

当前 96 项库单测与 3 项桌面服务单测覆盖脚本版本/alias/数值/Target 上限、原子私有写入与失败清理、定位硬过滤与根节点、断言系统错误失败关闭、输入应用锚点、运行时密码身份/几何/逐字符焦点、点击预算、录制焦点不稳定拒绝保存、密码 key 去重、浏览器环境脱敏、会话 pending/CDP 地址与 target 身份、桌面回环双地址族可达与慢请求保活。真实 AX/输入/浏览器 E2E 需要授权后的 macOS 环境，见 [测试策略](docs/TESTING.md)。

## 发布

<<<<<<< HEAD
GitHub Actions 使用 release-please 管理版本、CHANGELOG 和 Release。请先在仓库 Secrets 中配置 `RELEASE_PLEASE_TOKEN`，然后使用 Conventional Commits 提交到 `main`。

发布工作流会：

1. 由 release-please 创建或更新 Release PR。
2. 合并发布 PR 后创建新版本 Release。
3. CI 在 Intel 与 Apple Silicon runner 上分别执行格式、Clippy、测试和原生 Release 构建；上传资产前再执行双架构、minos 和签名 preflight。
4. 完整 CI（含四平台 fmt/Clippy/test/Release、MSRV 与 Universal）通过后，各平台仅上传已验证的 Actions artifact；最终任务单独下载三类 artifact、校验必需文件与 SHA256，全部成功后才统一上传 Release。正式 Release 不上传未单独公证的 macOS 通用便携 tar，该包仅用于 `-dev` 开发资产。
=======
仓库只保留一条 GitHub Actions 工作流 `.github/workflows/release.yml`（名称 `CI & Release`）。版本号由 `Cargo.toml` 决定，推送 `v<版本号>` 标签即发布；使用 Conventional Commits 提交到 `main`，CHANGELOG 手工维护。

发布工作流会：

1. 每次 `push main` 与每个 PR 跑四平台 fmt/Clippy/test/原生 Release 构建，外加 Rust 1.89 MSRV 门禁。
2. 同一次运行用 Tauri Bundler 产出 macOS Universal `.app`/`.dmg`、Windows MSI/NSIS、Linux DEB/AppImage，作为 Actions artifact 常驻可下载。
3. 标签推送（或手动填写 `release_tag`）时增加 `publish` 作业：先校验标签指向本次构建的提交、正式标签版本与 `Cargo.toml` 一致，再下载三类 artifact 复核文件数量、非空与 SHA256/GPG。
4. 上传在 Draft 状态下完成，确认 `.dmg`/`.msi`/`.exe`/`.deb`/`.AppImage` 全部就位后才解除草稿；任一步失败则 Release 保持 Draft 或不创建，不会出现"Release 存在但资产为空"。正式 Release 不上传未单独公证的 macOS 通用便携 tar，该包仅用于 `-dev` 开发资产。
>>>>>>> b3b4c5c (关联仓库：合并 CI 工作流、补充文档与部署目标配置)

### 签名与多机分发

- 普通 Release 默认要求三平台正式签名；任一平台构建、签名、公证或 artifact 校验失败时全局不上传。
- macOS：正式发布使用 Developer ID Application 证书，并通过 `APPLE_ID`、`APPLE_PASSWORD`、`APPLE_TEAM_ID` 完成公证；CI 构建后重新导入临时 keychain 校验实际签名者。
- Windows：正式发布使用 Authenticode 代码签名证书；CI 从 `WINDOWS_SIGNING_PFX`、`WINDOWS_SIGNING_PASSWORD`、`WINDOWS_SIGNING_THUMBPRINT` 导入并签名，`WINDOWS_TIMESTAMP_URL` 可选。
- Linux：正式 Release 强制 `GPG_PRIVATE_KEY` 与 `GPG_PASSPHRASE`，DEB/AppImage/便携包生成并验证 `.asc`；所有安装包与便携包均提供 SHA256。
<<<<<<< HEAD
- 上传前 Release 临时转为 Draft，全部资产上传成功后才重新发布；失败时不会出现“已公开的部分资产”。
- 仅名称严格以 `-dev` 结尾的 Tag 可手动设置 `allow_unsigned=true` 上传未签名/ad-hoc 开发资产，且不覆盖已有同名资产。
=======
- 上传全程在 Draft 状态下进行，确认资产齐全后才解除草稿；失败时不会出现“已公开的部分资产”。
- 仅名称严格以 `-dev` 结尾的 Tag 允许未签名/ad-hoc 开发资产（流水线由标签名推导签名模式，无独立开关）；正式 `v*` 标签缺少任一平台签名 Secrets 会在构建阶段直接失败。同名资产重跑时覆盖，因此同一标签的产物始终来自同一提交。
>>>>>>> b3b4c5c (关联仓库：合并 CI 工作流、补充文档与部署目标配置)
- 本机自签名证书只用于稳定本机 TCC 授权，不写入仓库，也不应分发给其他用户。

## 当前限制

- 尚未录制滚轮和拖拽。
- 菜单栏、菜单和状态栏目标不兼容；录制时跳过并警告，脚本加载阶段直接拒绝，以避免 macOS HIToolbox 在后台线程崩溃。
- Linux X11 文本录制依赖原始键码，输入法/布局迁移可能导致回放差异；Wayland 暂不支持透明全局录制。
- 脚本记录 `platform`，跨平台回放会被拒绝，避免误用平台专属 Bundle ID、路径和键码。
- 桌面 GUI 已提供基础脚本管理与录制/回放控制，高级步骤编辑和报告持久化尚未实现。
- 纯菜单栏应用、安全输入框、输入法和受保护应用可能存在限制。
- `typeText`、`key`、`rawKey` 必须有前置 `launch`、`click` 或 `typeSecret` 应用锚点；无锚脚本拒绝回放。
- AppleScript Provider 拒绝所有 Cookie 写入（无法枚举既有 HttpOnly Cookie）、用户 `sessionStorage` 和同名多 path/domain Cookie；它在页面主世界执行，仅适用于可信页面，不承诺对抗恶意页面的清理完整性。
- AppleScript Provider 不保证进程崩溃后的 Cookie 清理；它拒绝覆盖已有 Cookie/存储键，敏感会话优先使用 Chromium 临时配置。
- 正式分发必须完成 macOS Developer ID 签名与公证、Windows Authenticode 签名、Linux GPG 签名。本机自签名证书不能替代这些平台信任链。

## 路线图

1. Core Graphics 截图与图像断言。
2. 滚轮、拖拽、鼠标移动录制。
3. 断言轮询、超时和条件等待。
4. 桌面脚本编辑器与测试报告增强。
5. 更多浏览器 Provider 与远程 CDP 安全连接。
6. CI 真机权限冒烟与安装器 E2E。
