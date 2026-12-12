# NAT 共享 IP / 国内服务器直接部署中转指南

[← 返回部署说明](deploy.zh-CN.md) · [English](deploy-nat.md)

如果你的服务器属于以下情况，可以跳过 Docker 和 GitHub，直接在服务器上编译并运行 `airhand-server`：

- **共享 IP（NAT 端口转发）云服务器**：没有独立公网 IP，SSH 和业务端口需要通过后台映射出去。
- **国内网络环境**：无法直连 GitHub、`archive.ubuntu.com`、`docker.io` 或 `gcr.io`。
- **小内存机器**（如 2 GB 内存）：不想额外承担 Docker 守护进程和容器构建的内存开销。

> 以下步骤以 **Ubuntu 22.04 LTS** 为例（不建议再选用已停止维护的 CentOS 7；只跑 Airhand 中转也不需要安装宝塔面板）。

---

## 1. 确认并配置 NAT UDP 端口转发

Airhand 中转服务基于 QUIC（纯 **UDP** 协议），默认监听内部端口 `4433`。**仅在安全组放行端口是不够的**，共享 IP 机器必须先配置 NAT 端口映射：

1. 打开云服务商控制台的 **NAT 转发 / 端口映射** 页面，点击创建规则：
   - **协议**：必须支持并选择 **`udp`**（如果后台只支持 `tcp` / HTTP 建站、没有 `udp` 选项，则无法用于 Airhand 中转）。
   - **内部端口**：填 **`4433`**。
   - **外部端口**：留空让系统自动分配（或填一个未被占用的高位端口），创建后记下列表里的 **`<外部UDP端口>`**。
2. 检查 **安全组** 标签页：如果默认策略不是全放行，新增一条**入方向**规则，放行 **UDP `4433`**（授权 IP `0.0.0.0/0`）。
3. 记下后台提供的远程 SSH 地址 `<服务器IP>:<SSH端口>`（NAT 机器的外部 SSH 端口通常不是 `22`）。

---

## 2. 登录服务器并准备系统环境

### 2.1 通过 SSH 登录

无需安装第三方工具，在 Windows PowerShell / CMD 或 macOS 终端直接执行（也可使用云后台网页里的 **VNC** 登录）：

```bash
ssh -p <SSH端口> root@<服务器IP>
```

> 安全提醒：如果使用服务商提供的初始密码，登录后建议先运行 `passwd` 修改密码。

### 2.2 加 2 GB 虚拟内存（Swap）与调大 UDP 缓冲区

工作区根目录的 `Cargo.toml` 在 `release` 构建中开启了 `lto = "fat"` 与 `codegen-units = 1`。2 GB 内存的机器直接编译可能会触发内存不足，先加 2 GB 虚拟内存；同时按 [部署说明](deploy.zh-CN.md#中转服务器) 把 Linux UDP 缓冲区上限调大到 8 MiB，避免高码率画面突发丢包：

```bash
fallocate -l 2G /swapfile && chmod 600 /swapfile && mkswap /swapfile && swapon /swapfile
echo '/swapfile none swap sw 0 0' >> /etc/fstab

sysctl -w net.core.rmem_max=8388608 net.core.wmem_max=8388608
echo -e 'net.core.rmem_max=8388608\nnet.core.wmem_max=8388608' > /etc/sysctl.d/90-airhand.conf
```

### 2.3 切换阿里云系统源并安装编译工具

如果默认 `archive.ubuntu.com` 连接超时，将 `/etc/apt/sources.list` 替换为阿里云镜像并安装 `build-essential`（`ring` 与 `rusqlite` 编译 C 代码需要 `gcc`）：

```bash
sed -i 's|http://archive.ubuntu.com|http://mirrors.aliyun.com|g; s|http://security.ubuntu.com|http://mirrors.aliyun.com|g' /etc/apt/sources.list
apt update && apt install -y build-essential
```

---

## 3. 使用国内镜像安装 Rust

使用字节跳动 `rsproxy.cn` 镜像安装最小化工具链（`--profile minimal` 可避免下载体积较大的文档包时卡住）：

```bash
export RUSTUP_DIST_SERVER=https://rsproxy.cn
export RUSTUP_UPDATE_ROOT=https://rsproxy.cn/rustup
curl --proto '=https' --tlsv1.2 -sSf https://rsproxy.cn/rustup-init.sh | sh -s -- -y --profile minimal
source "$HOME/.cargo/env"
```

配置 Cargo 源（使用同时代理 `.crate` 包文件的 `rsproxy-sparse`，并关闭 HTTP/2 多路复用、加大超时与重试次数，防止并发拉包卡死；注意部分大学镜像的稀疏索引会将包文件下载指回国外 `static.crates.io`，在国内直连不通的机器上会超时）：

```bash
mkdir -p ~/.cargo /opt/airhand/data
cat << 'EOF' > ~/.cargo/config.toml
[source.crates-io]
replace-with = "rsproxy-sparse"

[source.rsproxy-sparse]
registry = "sparse+https://rsproxy.cn/index/"

[http]
multiplexing = false
timeout = 60

[net]
retry = 5
EOF
```

---

## 4. 上传源码并编译 `airhand-server`

### 4.1 从本地电脑上传所需源码

如果服务器连不上 GitHub，直接在**本地电脑**的 Airhand 仓库根目录执行 `scp`，只上传服务端工作区所需的 4 项文件/目录（无需上传 `client/`、`android/`、`ios/`、`web/`）：

```bash
scp -P <SSH端口> -r Cargo.toml Cargo.lock crates server root@<服务器IP>:/opt/airhand/
```

### 4.2 在服务器上编译并安装

回到服务器终端执行编译（注意与中转服务器配合的 `airhand-server` 仅使用 `airhand-link` 的 `wire`/`udp` 模块，不带界面和客户端加密依赖）：

```bash
cd /opt/airhand
cargo build --release --locked -p airhand-server
cp target/release/airhand-server /usr/local/bin/airhand-server
chmod +x /usr/local/bin/airhand-server
```

编译完成后可检查产物大小（通常约 5 MB）：

```bash
ls -lh /usr/local/bin/airhand-server
```

---

## 5. 配置 `systemd` 后台运行与开机自启

### 5.1 创建服务文件

```bash
cat << 'EOF' > /etc/systemd/system/airhand-server.service
[Unit]
Description=Airhand Relay Server
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
WorkingDirectory=/opt/airhand
Environment=AIRHAND_LISTEN=0.0.0.0:4433
Environment=AIRHAND_CERT=/opt/airhand/data/cert.pem
Environment=AIRHAND_KEY=/opt/airhand/data/key.pem
Environment=AIRHAND_DB=/opt/airhand/data/airhand.db
Environment=AIRHAND_CERT_NAMES=airhand,localhost
Environment=RUST_LOG=info
ExecStart=/usr/local/bin/airhand-server
Restart=always
RestartSec=3
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
EOF
```

> 请务必保留 `/opt/airhand/data/` 目录：首次启动生成的自签名证书（`cert.pem`、`key.pem`）和固定控制码数据库（`airhand.db`）都存放在这里。

### 5.2 启动服务并记录证书指纹

如果本机启用了 `ufw` 防火墙，记得先放行 `4433/udp`：

```bash
# 若 ufw status 为 active 时执行：ufw allow 4433/udp
systemctl daemon-reload
systemctl enable --now airhand-server
```

确认运行状态、UDP 端口监听情况以及日志中打印的 64 位证书指纹：

```bash
systemctl status airhand-server --no-pager
ss -lunp | grep 4433
journalctl -u airhand-server -n 30 --no-pager
```

在日志输出中找到下面这一行，记下后面的 64 位十六进制指纹：

```text
INFO airhand_server: Certificate SHA-256 fingerprint: <64位证书指纹>
INFO airhand_server: Airhand server started on udp://0.0.0.0:4433, up to 4 sessions per host
```

同时确认日志中**没有**关于 `net.core.rmem_max` / `wmem_max` 被内核截断的警告。

---

## 6. 客户端配置与验证

### 6.1 配置客户端

- **已安装的桌面客户端**：打开控制台 → 点击标签栏右侧的**服务器状态** → 点击**修改**（见 [使用指南](usage.zh-CN.md#控制端)）：
  - **服务器地址**：`<服务器IP>:<外部UDP端口>`
  - **证书指纹**：填入第 5 步日志中的 64 位指纹
- **自行打包安装包**（Windows PowerShell 示例，见 [README](../README.zh-CN.md#2-构建客户端)）：
  ```powershell
  cd client
  $env:AIRHAND_SERVER    = "<服务器IP>:<外部UDP端口>"
  $env:AIRHAND_SERVER_FP = "<64位证书指纹>"
  npm run tauri build
  ```

### 6.2 验证连通性与直连打洞

1. **连接中转**：托盘图标由灰变彩并出现 6 位**控制码**，即表示客户端已经通过 `<服务器IP>:<外部UDP端口>` 成功连上服务器。
2. **检查本地日志**（可选，需在设置或托盘菜单开启“保存日志文件”）：Windows 下的运行日志位于 `%ProgramData%\Airhand\logs\client.log`（macOS / Linux 位于配置目录下的 `logs/client.log`）。连上另一台设备后，可在日志中看到：
   - `relay_hop_ms=...`：本机到中转服务器的往返延迟。
   - `direct path established ...` 与 `first video frame arrived ... direct=true`：表示中转服务器已协助两端完成打洞，后续音视频直接走点对点直连，不再消耗流量型服务器的月流量配额。

---

## 7. 常见排查与安全收尾

- **客户端一直连不上**：
  1. 确认云后台 **NAT 转发** 的协议是 **`udp`** 且内部端口是 `4433`，客户端填的是映射后的 **`<外部UDP端口>`**（而不是 `4433`）。
  2. 确认云后台**安全组**及服务器本机防火墙（`ufw` / `iptables`）未拦截入站 UDP `4433`。
  3. 在服务器上用 `journalctl -u airhand-server -f` 观察是否有收到连接日志。
- **如果曾配置 SSH 公钥登录遇到 `Permission denied (password)`**：
  部分云镜像默认关闭了公钥认证，可在服务器上检查 `/etc/ssh/sshd_config` 与 `/etc/ssh/sshd_config.d/*.conf`，确保 `PubkeyAuthentication yes` 并重启 `ssh` 服务。部署完成后如不再需要免密登录，可清理 `~/.ssh/authorized_keys`。
- **SSH 密钥与密码安全**：切勿将服务器密码、私钥或私有服务器地址提交到公开仓库；若不再需要进一步调试，及时更改默认密码并清理临时授权公钥。
