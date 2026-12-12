# AGENTS.md

Airhand 是一套跨平台低延迟远程桌面系统（QUIC 传输、硬件编解码、端到端加密、打洞直连），同一个客户端既是**被控端**也是**控制端**。当前处于 0.4.5+（0.4.6-beta）/ 协议 v10 开发阶段。

深入阅读：架构见 `docs/architecture.zh-CN.md`，测试与调试工具见 `docs/development.zh-CN.md`，各平台构建依赖见 `docs/building.zh-CN.md`。

---

## 目录与工作区结构

仓库包含 **6 个独立的 Cargo 工作区**，在根目录运行 `cargo test` **不会**测试另外 5 个工作区：

| 路径 | 角色 | 技术栈 / 说明 |
|---|---|---|
| `/`（根工作区） | 协议、链路、手机核心、中转服务器 | `crates/airhand-proto`、`crates/airhand-link`、`crates/airhand-mobile`、`server/`（Rust 2024） |
| `client/src-tauri/` | 桌面客户端 Rust 端（独立工作区） | Tauri 2、采集/编码/输入/音频/剪贴板/托盘/Windows 系统服务 |
| `client/setup/` | Windows 安装/卸载外壳（独立工作区） | `wry` + `tao`；先编卸载器，再以 `embed-installer` 内嵌 NSIS 包 |
| `client/` | 桌面与网页共用的控制台前端 | React 19 + TypeScript 7 + Vite 8（无第三方 UI 库）；区别只在 `src/lib/backend/` |
| `web/` | 网页控制台服务（独立工作区） | Axum，提供静态前端 + WebSocket，复用 `airhand-link` 的 `console` feature |
| `android/native/` | Android Rust 核心（独立工作区） | `airhand-mobile` 的 JNI 包装（`cdylib` + `rlib`） |
| `android/app/` | Android 手机 / 平板 / TV 应用 | Kotlin + Jetpack Compose + MediaCodec + 无障碍服务 |
| `ios/native/` | iOS Rust 核心（独立工作区） | `airhand-mobile` 的 C ABI 包装（`include/airhand.h`，`staticlib` + `rlib`） |
| `ios/` | iOS / iPadOS 应用与屏幕广播扩展 | SwiftUI + UIKit + VideoToolbox（`project.yml` 由 XcodeGen 生成工程） |
| `docs/` | 中英双语文档 | 每篇文档均有 `*.md` 和 `*.zh-CN.md` 两个版本 |

---

## 常用检查与测试命令

修改对应模块后，按以下路径运行验证：

```bash
# 1. 根目录：协议 + 链路库 + 手机核心 + 中转服务器
cargo test
# 必须单独验证 server 依赖的无 client feature 编译（只保留 wire 和 udp）
cargo test -p airhand-link --no-default-features

# 2. 桌面客户端 Rust 端
cd client/src-tauri && cargo test --lib

# 3. 控制台前端（先跑 tsc --noEmit，再跑 node --test）
cd client && npm test

# 4. 网页控制台服务
cd web && cargo test

# 5. Android 单元测试（在 android/ 目录）
./gradlew testDebugUnitTest -Pairhand.abis=x86_64

# 6. iOS 单元测试（macOS，在 ios/ 目录）
xcodebuild -project Airhand.xcodeproj -scheme Airhand -sdk iphonesimulator -destination 'platform=iOS Simulator,name=iPhone 17' test

# 7. Linux / WSL 一次性跑完所有可自动运行的测试
bash client/scripts/linux-test.sh
```

补充说明：
- 依赖真实硬件/权限/服务器的测试（如 `e2e_*`、`ltr_probe`、`loopback_captures_tone`、`clipfiles`）默认标记 `#[ignore]`，运行方式见 `docs/development.zh-CN.md`。
- 测画面流畅度、编码性能或音画同步必须用 `--release` 构建（debug 下 CPU 缩放可能耗时约 0.5 秒/帧）。
- Windows 下注意：`airhand.exe --stop` 需先停掉运行中的服务和托盘，否则无法覆盖正在使用的 exe；PowerShell 5.1 不支持 `&&`，且若 `cargo` 不在默认 `PATH`，需先加上 `$env:USERPROFILE\.cargo\bin`。
- **打包桌面安装包必须设置默认服务器环境变量**：在 `client/` 执行 `npm run tauri build` 时，如果不设置 `AIRHAND_SERVER`，`client/src-tauri/src/config.rs` 会默认编译进 `127.0.0.1:4433`。打包本机/自用安装包需先设置作者默认服务器（不要把私有地址硬编码提交到源码）：
  - `AIRHAND_SERVER=39.105.40.56:4433`
  - `AIRHAND_SERVER_FP=5c1e5ad85089bfa938b8b7f5008076c42ad6dfe3aee5e623300ef93d0efa8fbe`
- **Windows 完整安装包封装（见 `.github/workflows/windows-beta.yml`）**：单独 `npm run tauri build` 只生成内层 NSIS 包；要产出最终分发包 `Airhand_<版本>_windows-x64-setup.exe`，需先在 `client/setup/` 执行 `cargo build --release` 并复制到 `client/src-tauri/windows/airhand-uninstall.exe`，再在 `client/` 执行 `npx tauri build`，最后在 `client/setup/` 执行 `cargo build --release --features embed-installer`（临时改版本号需同步改 `client/src-tauri/tauri.conf.json`、`client/src-tauri/Cargo.toml`、`client/setup/Cargo.toml`、`client/setup/setup.manifest`，打包后按需还原含对应 `Cargo.lock`）。

---

## 核心约定（改动前必读）

### 1. 一份协议，四份实现（Rust / TS / Kotlin / Swift）
- **版本精确校验**：`crates/airhand-proto/src/lib.rs` 中 `SIGNAL_VERSION = 10`、`SESSION_VERSION = 1`。不做版本区间协商，v10 开发期不保留旧版本兼容分支；中转、桌面、网页、移动端必须同步更新。
- **`airhand-proto` 保持纯编解码**：不碰 IO、不依赖异步运行时，解析函数只吃字节（兼容 wasm 与 `crates/airhand-proto/fuzz/`）。
- **JSON 格式统一**：界面与 Rust 之间一律 `camelCase`（含字段名与枚举值，如 `"h264"`、`"quickSettings"`）；带字段的联合类型用固定标签字段区分（命令用 `cmd`，事件与输入用 `type`，问题与提示用 `kind`）。
- **改完协议或 JSON 契约必须同步夹具**：
  1. 修改线格式时同步更新 `crates/airhand-proto/tests/v10.rs`。
  2. 运行 `AIRHAND_UPDATE_FIXTURES=1 cargo test -p airhand-link --test protocol`，重新生成 `crates/airhand-link/tests/protocol.json` 和 `client/tests/protocol-contract.ts`。
  3. 不要把 `protocol-contract.ts` 的字面量 + `satisfies` 检查改成 `JSON.parse()`（`any` 会绕过类型校验）。
  4. 同步更新并跑通 TypeScript（`client/tests/protocol.test.ts`）、Kotlin（`ProtocolTest`）、Swift（`ios/Tests/ProtocolTests.swift`）。

### 2. 跨边界消息用枚举，不用拼接好的文字
- 任何经过网络或从 Rust 传给界面、可能展示给用户的状态或错误，都必须是类型化枚举（`ConnectError`、`Notice`、`ByeReason`、`Problem` 等），由各端按用户系统语言渲染文案。
- **日志与内部错误一律用英文**；代码注释与提交说明用简洁中文。
- 新增或修改枚举变体时，同步补全各端文案，否则测试会失败：
  - 控制台：`client/src/locales/zh.ts`（词条基准）与 `client/src/locales/en.ts`
  - 桌面托盘：`client/src-tauri/src/tray.rs` 中的 `tr!`
  - Android：`android/app/src/main/res/values/strings.xml`、`values-zh/strings.xml` 与 `Messages.kt`（由 `MessagesTest` 校验）
  - iOS：`ios/Shared/L10n.swift`

### 3. 共享逻辑收口，不按平台重复写协议
- 链路连接、端到端加密（Noise + AES-256-GCM）、打洞直连（`direct/`）、帧流合并（`merge`）、在途与码率控制（`flow`）、参考帧恢复（`refs`）、剪贴板文件协议（`files`）、控制端命令队列与被控端主循环（`host::serve`）都集中在 `crates/airhand-link`；移动端共用逻辑在 `crates/airhand-mobile`。
- 各端平台代码只实现采集、编解码、输入注入、系统集成和界面，不复制协议层状态机。
- 改动 `airhand-link` 时，确保 `--no-default-features` 仍可编译通过（`server/` 仅使用 `wire` 和 `udp`）。

### 4. 中转服务器锁顺序
- `server/src/broker/lock.rs` 为每把锁定义了严格等级：`Hosts < Reserved < Sessions < Bindings < Waiters < Failures < Connects < NewCodes < Conns`。
- 同时持有多把锁只能从低到高获取；debug 构建（含 `cargo test`）会在违反顺序时直接 panic。
- 所有 broker 锁都是同步锁，禁止持锁跨 `.await`。

### 5. 其他固定流程
- **界面与桌面架构**：桌面控制台与网页控制台共用同一套 WebSocket 协议（`crates/airhand-link/src/console.rs`），不把视频流和输入走 Tauri IPC；解码与渲染在 Web Worker（`client/src/lib/console-worker.ts`）中完成。
- **版本号**：正式发版由 `.github/scripts/set-version.mjs` 统一写入各端清单（tag 格式 `vX.Y.Z` 或 `vX.Y.Z-rc.N`）；仅构建 Windows Beta 时走 `.github/workflows/windows-beta.yml`（tag 格式 `win-beta-<版本>`，如 `win-beta-0.4.6-beta.1`）。
- **图标**：源文件为 `assets/icon.svg`，修改后在 `client/` 下执行 `npx tauri icon ../assets/icon.svg -o src-tauri/icons`，并复制 `src-tauri/icons/32x32.png` 为 `src-tauri/icons/tray.png`。
- **文档同步**：改动对外行为或开发约定并更新 `docs/*.zh-CN.md` / `README.zh-CN.md` 时，留意同步对应的英文文档。
