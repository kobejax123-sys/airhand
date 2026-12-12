# Direct Deployment Guide for NAT / Mainland China Servers

[← Back to Deployment](deploy.md) · [简体中文](deploy-nat.zh-CN.md)

If your server falls into any of the following cases, you can skip Docker and GitHub and build and run `airhand-server` directly on the server:

- **Shared-IP (NAT port-forwarding) VPS**: no dedicated public IP; SSH and service ports are exposed through the provider's port-mapping panel.
- **Restricted international connectivity**: cannot reach GitHub, `archive.ubuntu.com`, `docker.io`, or `gcr.io` reliably.
- **Low-RAM machine** (e.g. 2 GB RAM): avoids the memory overhead of the Docker daemon and container image builds.

> The steps below use **Ubuntu 22.04 LTS** as an example (older end-of-life distros such as CentOS 7 are not recommended, and web panels such as Baota are unnecessary for running an Airhand relay).

---

## 1. Verify and configure NAT UDP port forwarding

The Airhand relay runs over QUIC (**UDP** only) and listens on internal port `4433` by default. **Opening a security-group rule alone is not enough** on a shared-IP server—you must add a NAT port-forwarding rule first:

1. In your cloud provider's **NAT Forwarding / Port Mapping** panel, create a rule:
   - **Protocol**: must support and use **`udp`** (if the panel only allows `tcp` or HTTP/HTTPS domain forwarding without `udp`, the server cannot be used as an Airhand relay).
   - **Internal port**: **`4433`**.
   - **External port**: leave blank to auto-assign (or pick an unused high port), and record the assigned **`<EXTERNAL_UDP_PORT>`**.
2. Check the **Security Group** tab: if inbound traffic is not allowed by default, add an **Inbound** rule allowing **UDP `4433`** from `0.0.0.0/0`.
3. Note the SSH address `<SERVER_IP>:<SSH_PORT>` shown in the panel (on NAT servers, the external SSH port is usually not `22`).

---

## 2. Log in and prepare the system

### 2.1 Connect via SSH

Use the built-in terminal (PowerShell / CMD on Windows, Terminal on macOS) or the provider's browser **VNC** console:

```bash
ssh -p <SSH_PORT> root@<SERVER_IP>
```

> Security note: if the provider gave you an initial password, run `passwd` after logging in to change it.

### 2.2 Add 2 GB swap and raise UDP socket buffers

The root `Cargo.toml` enables `lto = "fat"` and `codegen-units = 1` for `release` builds, which can hit memory limits on a 2 GB RAM host. Add a 2 GB swap file first, and raise the Linux UDP buffer ceiling to 8 MiB as documented in [Deployment](deploy.md#relay-server):

```bash
fallocate -l 2G /swapfile && chmod 600 /swapfile && mkswap /swapfile && swapon /swapfile
echo '/swapfile none swap sw 0 0' >> /etc/fstab

sysctl -w net.core.rmem_max=8388608 net.core.wmem_max=8388608
echo -e 'net.core.rmem_max=8388608\nnet.core.wmem_max=8388608' > /etc/sysctl.d/90-airhand.conf
```

### 2.3 Switch Ubuntu APT mirror and install build tools

If `archive.ubuntu.com` times out, switch `/etc/apt/sources.list` to the Aliyun mirror and install `build-essential` (`gcc` is needed to compile C components in `ring` and `rusqlite`):

```bash
sed -i 's|http://archive.ubuntu.com|http://mirrors.aliyun.com|g; s|http://security.ubuntu.com|http://mirrors.aliyun.com|g' /etc/apt/sources.list
apt update && apt install -y build-essential
```

---

## 3. Install Rust using a domestic mirror

Install the minimal toolchain via `rsproxy.cn` (`--profile minimal` avoids downloading the large `rust-docs` tarball):

```bash
export RUSTUP_DIST_SERVER=https://rsproxy.cn
export RUSTUP_UPDATE_ROOT=https://rsproxy.cn/rustup
curl --proto '=https' --tlsv1.2 -sSf https://rsproxy.cn/rustup-init.sh | sh -s -- -y --profile minimal
source "$HOME/.cargo/env"
```

Configure Cargo to use `rsproxy-sparse` (which also mirrors `.crate` tarballs), disable HTTP/2 multiplexing, and increase timeout/retries so individual crate downloads do not stall (note that some sparse mirrors still redirect `.crate` downloads back to `static.crates.io`, which will time out when overseas access is blocked):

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

## 4. Upload source code and build `airhand-server`

### 4.1 Upload only what the relay workspace needs

If the server cannot clone from GitHub, run `scp` from the repository root on your **local machine** to upload only the server workspace files (skipping `client/`, `android/`, `ios/`, and `web/`):

```bash
scp -P <SSH_PORT> -r Cargo.toml Cargo.lock crates server root@<SERVER_IP>:/opt/airhand/
```

### 4.2 Build and install on the server

```bash
cd /opt/airhand
cargo build --release --locked -p airhand-server
cp target/release/airhand-server /usr/local/bin/airhand-server
chmod +x /usr/local/bin/airhand-server
ls -lh /usr/local/bin/airhand-server
```

---

## 5. Run as a `systemd` service and get the fingerprint

### 5.1 Create the unit file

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

> Keep `/opt/airhand/data/`: the auto-generated self-signed certificate (`cert.pem`, `key.pem`) and fixed control-code SQLite database (`airhand.db`) live here.

### 5.2 Start the service and read the certificate fingerprint

If `ufw` is active on the server, allow `4433/udp` first (`ufw allow 4433/udp`):

```bash
systemctl daemon-reload
systemctl enable --now airhand-server
systemctl status airhand-server --no-pager
ss -lunp | grep 4433
journalctl -u airhand-server -n 30 --no-pager
```

Copy the 64-hex-digit fingerprint from the log:

```text
INFO airhand_server: Certificate SHA-256 fingerprint: <64_HEX_FINGERPRINT>
INFO airhand_server: Airhand server started on udp://0.0.0.0:4433, up to 4 sessions per host
```

Also verify there is no kernel buffer truncation warning for `net.core.rmem_max` / `wmem_max`.

---

## 6. Configure clients and verify

### 6.1 Client setup

- **Installed desktop client**: open the console → click the server status on the right of the tab bar → click **Edit** (see [Usage](usage.md#controller)):
  - **Server address**: `<SERVER_IP>:<EXTERNAL_UDP_PORT>`
  - **Certificate fingerprint**: `<64_HEX_FINGERPRINT>`
- **Building installers** (Windows PowerShell example; see [README](../README.md#2-build-the-client)):
  ```powershell
  cd client
  $env:AIRHAND_SERVER    = "<SERVER_IP>:<EXTERNAL_UDP_PORT>"
  $env:AIRHAND_SERVER_FP = "<64_HEX_FINGERPRINT>"
  npm run tauri build
  ```

### 6.2 Verify relay and hole punching

1. **Relay connection**: the tray icon turns colored and displays a 6-digit control code.
2. **Local client logs** (when file logging is enabled in settings or the tray menu; stored in `%ProgramData%\Airhand\logs\client.log` on Windows and `logs/client.log` inside the config directory on macOS/Linux):
   - `relay_hop_ms=...` shows the round-trip latency to your relay.
   - `direct path established ...` and `first video frame arrived ... direct=true` confirm that the relay helped both ends punch through NAT so video traffic flows peer-to-peer without consuming your relay server's monthly traffic quota.

---

## 7. Troubleshooting & security checklist

- **Client cannot connect**:
  1. Verify the **NAT Forwarding** rule uses **`udp`** to internal port `4433`, and the client uses **`<EXTERNAL_UDP_PORT>`** (not `4433`).
  2. Verify the cloud **Security Group** and local firewall (`ufw` / `iptables`) allow inbound UDP `4433`.
  3. Watch server logs live with `journalctl -u airhand-server -f`.
- **If SSH public-key login fails with `Permission denied (password)`**:
  Some cloud images disable key auth by default; set `PubkeyAuthentication yes` in `/etc/ssh/sshd_config` (and `/etc/ssh/sshd_config.d/*.conf`) and restart `ssh`. Once deployment is done, remove temporary keys from `~/.ssh/authorized_keys` if no longer needed.
- **Secrets**: never commit real server passwords, private keys, or private relay addresses into the repository.
