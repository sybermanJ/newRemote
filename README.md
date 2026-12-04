# rdesk — 跨平台远程管理

全球分散终端的远程管理：**Go 单文件服务端**（零第三方依赖，内置管理后台 + STUN/TURN）+ **Rust 单文件客户端**（被控端 Agent，同时可打开控制台管理其它设备）。

## 能力

| 能力 | macOS | Windows 10/11 | Linux 桌面 | Linux 服务器 |
|---|---|---|---|---|
| 远程桌面（WebRTC + H.264，JPEG 兜底） | ✅ 已真机验证 | 🟡 待 CI/真机验证 | ✅ X11（Wayland 需 XWayland） | — |
| 键鼠控制（含手机触控手势） | ✅ | 🟡 | ✅ XTest | — |
| 键盘物理键位、中文输入、剪贴板双向同步 | 🟡 待真机 | 🟡 | ✅ Xvfb 验证 | — |
| 被控提示与“断开所有控制”、可选需确认/禁止 | 🟡 | 🟡 | ✅ | ✅ |
| 远程终端（PTY） | ✅ | 🟡 ConPTY | ✅ | ✅ |
| 开机自启 | LaunchAgent | 登录计划任务 | systemd 用户服务 | systemd 系统服务 |

网络：P2P 直连优先 → 内置 TURN 中继兜底；已验证 5G ↔ 美国服务器中继。

## 桌面 App

普通电脑直接下载 [Release](../../releases) 里的桌面安装包，装好后打开 **rdesk** App：

| 系统 | 文件 | 安装方式 |
|---|---|---|
| Windows 10/11 x64 | `rdesk-desktop-windows-x64-setup.exe` | 双击安装（按当前用户安装，不需要管理员权限） |
| macOS Apple 芯片 / Intel | `rdesk-desktop-macos-arm64.dmg` / `rdesk-desktop-macos-x64.dmg` | 拖到“应用程序”。暂未做 Apple 公证：首次打开若被拦截，到「系统设置 → 隐私与安全性」点“仍要打开”；远程控制本机需允许“屏幕录制”和“辅助功能” |
| Linux x64 / arm64 | `rdesk-desktop-linux-amd64.deb` / `-arm64.deb` | `sudo apt install ./rdesk-desktop-linux-amd64.deb` |
| Linux（免安装） | `rdesk-desktop-linux-x86_64.AppImage` / `-aarch64.AppImage` | `chmod +x` 后双击运行 |

App 只有一个窗口（外加托盘 / 菜单栏图标），左侧导航栏在两种角色之间切换，切换时两边页面状态都保留：

- **本机**：填写服务器地址和设备注册令牌后，本机即可被远程；显示 9 位设备 ID、谁在控制、断开所有控制、被控策略、开机自启。
- **远程管理**：在同一窗口里登录服务器管理后台，查看全部终端，直接远程桌面、远程终端、传文件。

关闭窗口后 rdesk 仍在后台运行（本机仍可被远程），从托盘 / 菜单栏图标再次打开；托盘菜单“退出 rdesk”才完全退出。
App 用 Tauri（系统 WebView）实现，源码在 `app/`；后台服务就是随包安装的 `rdesk-agent`。
Linux 上 App 依赖系统 WebKitGTK（.deb 会自动安装依赖）；无图形界面的服务器仍用单文件 `rdesk-agent`。

界面配色由八套“色境”（中国传统色）驱动：在 App 左下角“设置 › 外观”里固定一套，或跟随系统浅色、深色各选一套（默认天青 / 黛夜）。

| 本机（天青） | 远程管理（黛夜） | 设置 › 外观 |
|---|---|---|
| ![本机](docs/screenshots/app-local-light.png) | ![远程管理](docs/screenshots/app-devices-dark.png) | ![设置](docs/screenshots/app-settings-light.png) |

## 快速开始（命令行 / 服务器）

```bash
# 服务端（云主机）
./rdesk-server -agent-token <令牌> -admin-pass <密码> -public-ip <公网IP>
# 防火墙放行：TCP 8080，UDP 3478，UDP 49160-49200

# 客户端：前台运行
rdesk-agent --server ws://服务器:8080 --token <令牌> --name 前台电脑
# 客户端：安装为开机自启（Linux 用 root 安装 = 系统服务，适合无桌面服务器）
rdesk-agent install --server ws://服务器:8080 --token <令牌> --name 前台电脑
rdesk-agent uninstall
# 被控策略：auto 自动允许（默认，有人连接时系统通知）、ask 每次本机弹窗确认、deny 禁止远程
rdesk-agent --server ws://服务器:8080 --token <令牌> --access ask
# 打开管理控制台（远程管理其它设备）
rdesk-agent console --server ws://服务器:8080
```

### 域（公司 / 团队）

在登录页「注册新域」即可自助创建自己的域（如 `acme`），注册者成为**所有者**：

1. 「域管理」里复制**设备注册令牌**（形如 `d.acme.xxxx`），在设备上 `rdesk-agent install --server ... --token d.acme.xxxx`，设备即归入该域（Agent 无需升级）。
2. 生成**邀请码 / 邀请链接**发给同事；对方在登录页「加入域」设置用户名密码后即可登录。
3. 域成员登录时填写 域标识 + 用户名 + 密码，只能看到并远程使用本域设备；不同域互相隔离（设备 ID 可重名）。

角色：所有者（唯一，可调整成员角色、邀请管理员）、管理员（邀请成员、移除成员、查看/轮换设备注册令牌）、成员（使用设备）。
系统管理员（`-admin-user/-admin-pass` 登录，域留空）可查看全部域和设备、创建/删除域。
服务端参数：`-data rdesk-data/domains.json`（域数据文件，含密码哈希，权限 0600，请备份）、`-allow-register=false`（关闭自助注册，仅系统管理员可建域）。
使用域后 `-agent-token` 可留空（只接受域令牌）。

macOS 首次运行需在「系统设置 → 隐私与安全性」授予 **屏幕录制** 和 **辅助功能**（安装后授权给 `~/Library/Application Support/rdesk/rdesk-agent`）。

## 构建

- 推送到 GitHub 后，Actions 自动编译：服务端 5 个平台、客户端 Windows x64 / Linux x64·arm64 / macOS arm64·x64
- 改版本号（`agent/Cargo.toml` 与 `app/src-tauri/Cargo.toml`）并合并到 main：全部平台编译通过后自动打 `v*` 标签并发布 Release（见 [docs/release.md](docs/release.md)，含自托管 Mac 编译机设置）
- 本地：`cd server && go build`；`cd agent && cargo build --release`

## 目录
- `server/`：`main.go` 设备中心与 API、`ws.go` WebSocket、`turn.go` STUN/TURN、`auth.go` 登录会话、`web/` 管理后台（含 xterm.js）
- `agent/src/`：`capture/` 屏幕采集、`input/` 键鼠、`webrtc.rs` 推流、`shell.rs` 远程终端、`service.rs` 安装/控制台

## 路线图
1. ✅ 远程桌面 / 中继 / 登录 / 手机触控 / 多平台 Agent / 远程终端
2. ⏳ 账号与设备身份（根密钥 + 设备证书，设备间互验）
3. ⏳ 客户端一体化：本机控制台 + 局域网 mDNS 发现
4. ⏳ 网络提供者：Tailscale / Headscale / ZeroTier 内网发现与直连
5. ⏳ 多碰头节点 + 客户端兼任超级节点（中继迁入 Rust）+ DHT 兜底
6. ⏳ HTTPS、硬件编码（✅ 已完成：30fps 与静止降帧、中文输入、剪贴板、文件传输、多显示器）
