# AGENTS.md

Airhand 是跨平台低延迟远程桌面系统。同一个客户端可以作为控制端和被控端。按需查阅[架构](docs/architecture.zh-CN.md)、[开发与测试](docs/development.zh-CN.md)和[构建](docs/building.zh-CN.md)。

## 工作方式

- 正确优先。先从代码、测试和构建脚本确认事实，仍有影响方案的歧义时再问。
- 改动前明确完成标准，只修改本次任务所需的内容。优先运行已有测试，新增测试或上机实测前先征得同意。
- 维护本文时，把版本、分支状态、环境配置和实现细节留在其维护位置，本文只记录入口和长期约定。

## 目录与验证

根目录的 `cargo test` 只覆盖根工作区。修改其他工作区时，从该工作区运行对应检查。

| 位置 | 职责与验证入口 |
| --- | --- |
| 根目录 | `crates/airhand-proto` 定义协议，`crates/airhand-link` 提供共享链路，`crates/airhand-mobile` 提供共享移动端核心，`server/` 实现中转。运行 `cargo test`。 |
| `crates/airhand-proto/fuzz/` | 独立的协议模糊测试工作区，运行方式见[开发与测试](docs/development.zh-CN.md#测试)。 |
| `client/` | 桌面和网页共用的控制台前端，后端适配在 `src/lib/backend/`。运行 `npm test`。 |
| `client/src-tauri/` | 桌面客户端 Rust 端，负责采集、编解码、输入和系统集成。运行 `cargo test --lib`。 |
| `client/setup/` | 独立的 Windows 安装器工作区，构建入口见[Windows 说明](docs/building.zh-CN.md#windows-说明)。 |
| `host-cli/` | 独立的无图形界面 Linux 被控端（只提供远程终端）。运行 `cargo test`。 |
| `web/` | 网页控制台服务，提供静态前端和 WebSocket。运行 `cargo test`。 |
| `android/`、`ios/` | Android 和 iOS 应用。各自的 `native/` 是独立 Cargo 工作区，分别通过 JNI 和 C ABI 封装 `airhand-mobile`。平台测试见[开发与测试](docs/development.zh-CN.md#测试)。 |

修改 `airhand-link` 时，从根目录额外运行 `cargo test -p airhand-link --no-default-features`，验证中转使用的最小构建。

依赖硬件、系统权限或中转的测试按[开发与测试](docs/development.zh-CN.md#测试)运行。Linux / WSL 的 [linux-test.sh](client/scripts/linux-test.sh) 也会运行部分这类测试。测画面流畅度、编码性能或音画同步时使用 release 构建。Windows 上覆盖正在运行的客户端前，先运行 `airhand.exe --stop` 停止服务和托盘。

## 协议与跨端契约

- 信令和会话分别精确校验版本，常量 `SIGNAL_VERSION` 和 `SESSION_VERSION` 定义在 [airhand-proto/src/lib.rs](crates/airhand-proto/src/lib.rs)。变更协议时同步更新中转、桌面、网页和移动端，具体规则见[协议版本](docs/development.zh-CN.md#协议版本)。
- `airhand-proto` 保持纯编解码，解析字节，不依赖 I/O 或异步运行时。
- Rust 与界面之间的 JSON 字段名和枚举值使用 `camelCase`。带字段的联合类型按消息类别用固定标签，命令用 `cmd`，事件和输入用 `type`，问题和提示用 `kind`。
- 修改线格式时，同步更新 [airhand-proto 的线格式测试](crates/airhand-proto/tests/)。修改协议或 JSON 契约后，在根目录设置 `AIRHAND_UPDATE_FIXTURES=1` 并运行 `cargo test -p airhand-link --test protocol`，重新生成 Rust 的 JSON 夹具和 TypeScript 契约夹具，再验证 TypeScript、Kotlin 和 Swift 的协议测试。TypeScript 夹具保留字面量和 `satisfies` 检查。生成与测试入口见[一份协议，四份实现](docs/development.zh-CN.md#一份协议四份实现)。
- 跨网络或从 Rust 传给界面的用户可见状态和错误使用类型化枚举，由界面按用户语言生成文案。新增或修改枚举变体时，同步更新控制台的 [中文](client/src/locales/zh.ts)和 [英文](client/src/locales/en.ts)、[桌面托盘](client/src-tauri/src/tray.rs)、[Android 资源](android/app/src/main/res/)和 [iOS 文案](ios/Shared/L10n.swift)中的相关实现。
- 日志与内部错误用英文，代码注释与提交说明用简洁中文。

## 架构约束

- 连接、端到端加密、打洞、帧流、码率控制、参考帧恢复、剪贴板文件协议和会话主循环由 `airhand-link` 管理。移动端共享逻辑放在 `airhand-mobile`，各平台复用共享状态机。
- 桌面和网页控制台共用 [WebSocket 协议](crates/airhand-link/src/console.rs)，视频和输入也走 WebSocket。解码与渲染在 [Web Worker](client/src/lib/console-worker.ts) 中完成。
- 同时持有多把中转 broker 锁时，按 [lock.rs](server/src/broker/lock.rs) 定义的等级从低到高获取。禁止持锁跨 `.await`。
- 合并上游时，保留本仓库的[打洞实现](crates/airhand-link/src/direct/)、[按需下载 usbip-win2 的安装方式](client/src-tauri/windows/usbip/README.md)和 [Intel 核显编码回退](client/src-tauri/src/host/encoder/mf.rs)。Intel 核显通过内存 NV12 保留硬件编码，避开零拷贝路径的首帧发紫和初始化超时。

## 构建与提交

- 桌面安装包从构建环境读取 `AIRHAND_SERVER` 和 `AIRHAND_SERVER_FP`。打包时使用目标部署的地址和证书指纹，通过环境变量传入。配置入口见[构建文档](docs/building.zh-CN.md#服务器地址和证书指纹)。
- Windows 完整安装包在 `client/` 运行 `npm run build:windows` 生成。正式发版以 Git 标签为准，由[发布工作流](.github/workflows/release.yml)调用版本同步和更新签名脚本。
- 本地桌面测试包的版本使用下一次发布版本加 `-beta.N`，同一发布版本的测试包序号从 1 起递增。若清单版本已经发布，先递增补丁号。临时修改 `client/package.json`、`client/src-tauri/tauri.conf.json`、`client/src-tauri/Cargo.toml`（程序里显示的版本来自它）和 `client/setup/Cargo.toml`（外层安装器界面显示的版本来自它），构建后恢复这四处以及被 cargo 改写的 `client/src-tauri/Cargo.lock` 和 `client/setup/Cargo.lock`，提交时排除临时版本改动。
- 图标源文件为 [assets/icon.svg](assets/icon.svg)，生成客户端与托盘图标的命令见[图标](docs/development.zh-CN.md#图标)。
- 改动对外行为或开发约定时，对照更新相关中英文文档。
- Agent 创建 Git 提交时，在提交说明末尾空一行，为每位实际参与的 Agent 单独写一行 `Co-authored-by: Agent 名称 <邮箱>`，使用实际署名和邮箱。提交后用 `git log -1 --format=%B` 核对。
