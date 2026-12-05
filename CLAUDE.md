# CLAUDE.md — rdesk（newRemote）项目上下文

面向企业客户 + 自用的**跨平台远程管理工具**：管理分散在全球的终端（远程桌面、远程终端），单文件部署、服务化运行。
与用户沟通使用**中文**；代码注释、界面文案也用中文。

## 关键决策（已确认，勿推翻）

| 决策 | 原因 |
|---|---|
| 自研，不 fork RustDesk / MeshCentral | RustDesk 为 AGPL，对企业客户交付需开源；MeshCentral 难单文件化、Mac 体验弱。开源项目**只参考思路，不复制代码** |
| ~~服务端 Go，零第三方依赖~~ → **服务端改写为 Rust，与客户端合为一个二进制**（2026-12-02 Micky 拍板，见 `docs/rust-server/`） | 一个产品一种语言；客户端可兼任自建服务端/超级节点。Go 版在功能对齐前保留作对照；STUN/TURN 仍自研 |
| 客户端 Rust，单二进制 | 屏幕采集/编码/输入贴近系统 API，无 GC 停顿 |
| 传输 WebRTC（str0m）+ H.264（OpenH264 软编），JPEG over WebSocket 兜底 | 浏览器原生支持、P2P、省流量；屏幕内容编码静止时接近 0 kbps |
| Linux 采集用 x11rb（纯 Rust X11），**不用 xcap 的 Linux 后端** | xcap 依赖 PipeWire 系统库，会破坏“单文件可运行” |
| 一个客户端两种角色 | 既能被远程（Agent），也能远程别人（`console` 打开控制台，后续内置本机控制台） |
| 去中心化：“弱中心化” | 多个可自建轻量碰头节点 + 客户端可兼任超级节点；信任靠密码学（账号根密钥 + 设备证书），服务器只做介绍人 |
| 账号丢失 | 提供可选“账号托管”（由管理节点备份） |
| 企业集中管控 | 可选的“管理节点”组件；个人用户无服务器也能用 |
| 发现层顺序 | 局域网 mDNS → Tailscale/Headscale/ZeroTier 等虚拟内网（作为网络载体，发现后仍须校验我方设备证书）→ 自有碰头节点 → DHT 兜底。Syncthing 不适合作载体，仅借鉴其全局发现思路 |

## 目录

```
server/            Go 服务端（旧版，功能对齐期间保留作对照，阶段 6 删除；web/ 仍是网页源文件，Rust 服务端编译期内嵌它）
  main.go          Hub、/ws/agent、/ws/view、/api/*、命令行参数
  ws.go            标准库 WebSocket（RFC 6455）
  turn.go          STUN/TURN（RFC 5389/5766）：临时凭证、中继端口范围
  auth.go          登录页会话（HMAC 签名 HttpOnly Cookie，载荷 域|用户|过期）、失败限速
  domain.go        域（公司/团队）：注册、邀请码加入、角色、设备注册令牌，JSON 文件持久化（-data）
  domain_api.go    域相关 /api/*（register/join/domain/domains…）
  web/             内嵌管理后台：index.html（桌面/终端/触控/键盘）、login.html、vendor/xterm.js
agent/             Rust：一体化二进制 rdesk-agent（feature agent = 被控端，feature server = 服务端，默认两者都开）
  src/main.rs      入口与分派：server 子命令或以 rdesk-server 命名 → 服务端；其余 → Agent；version
  src/agent.rs     Agent 子命令 run/install/uninstall/console、会话循环、能力探测
  src/server/      Rust 服务端（与 Go 版参数、接口、数据文件兼容）：mod.rs 参数与路由、hub.rs 转发、auth.rs 会话、
                   domain.rs/domain_api.rs 域、turn.rs STUN/TURN、tls.rs HTTPS、web.rs 内嵌网页、http_tests.rs 接口测试、
                   cluster.rs 多服务器（节点互联、在线表同步、跨节点转发查看会话，见 docs/cluster.md）、certs.rs 设备证书签发与吊销
  src/cert.rs      设备证书（Ed25519 签发/校验/挑战签名，客户端与服务端共用，见 docs/device-certs.md）
  src/pwauth.rs    设备 ID + 访问密码：临时/永久密码、SPAKE2 认证（被控端 Responder、控制端 dial）、锁定（见 docs/id-password.md）
  src/lan.rs       局域网/虚拟内网发现：mDNS `_rdesk._tcp`（ZeroTier 也走它）+ `tailscale status --json` 探测 tailnet 节点，TCP 47801 证书互验握手，结果显示在本机状态页（见 docs/lan-discovery.md；--lan off 关闭）
  src/webproxy.rs  App“远程管理”页的本机入口 127.0.0.1:47802（状态页端口+2，桌面模式）：管理后台网页用客户端内置的（与客户端同版本），其余请求转发到当前服务器；
                   服务器的 Set-Cookie 改名为 名字__<服务器标记> 并去掉 Secure，转发时只带当前服务器的 Cookie；网页里 window.rdeskServer 为服务器地址；/status.json 带 console_port
  src/direct.rs    直连控制台：本机页面 /remote/ 复用管理后台网页，/api/* 与 /ws/view 由本机模拟，经 lan.rs 证书互验后的 WebSocket 直接控制附近设备
  src/webrtc.rs    str0m 会话、多网卡 host 候选、STUN srflx、OpenH264 编码线程
  src/capture/     采集：Win/Mac=xcap，Linux=x11rb；无桌面→仅 Shell；RDESK_TEST_PATTERN=1 测试图案
  src/input/       键鼠：enigo（Linux 走 x11rb+XTest）
  src/shell.rs     portable-pty 远程终端
  src/stats.rs     远程状态统计（采集/编码耗时、帧率、码率、RTT、丢包）、系统版本、本机状态数据
  src/perm.rs      macOS 辅助功能/屏幕录制权限检测与“打开设置”（POST /permission）
  src/status.rs    本机状态页 127.0.0.1:47800（status.html）与 `rdesk-agent status`；桌面模式另有 /config.json、POST /config、POST /quit（须带 X-Rdesk: 1）、POST /theme（色境设置）；/theme/realms.css、/theme/realm.js 与管理后台共用 server/web/theme/（app/ui/theme/ 是同内容副本，测试检查一致）
  src/desktop.rs   桌面版：不带参数双击或 `desktop` 子命令 → 后台运行 + 浏览器打开本机页面（服务器设置存 desktop.json、开机自启、退出）
  src/hostsrv.rs   本机作为服务器：桌面版本机页“设置 → 本机服务器”开关，拉起 `rdesk-agent server` 子进程（数据在 desktop.json 同目录 server/，
                   管理员账号写 admin.json、可填集群密钥+种子节点加入已有集群；可选“本机也接入”= 连 ws://127.0.0.1:端口，不改原服务器设置）；
                   子进程标准输入接管道，桌面版退出即随之退出（RDESK_EXIT_WITH_PARENT=1）
  src/bin/rdesk-desktop.rs  Windows 无控制台窗口启动器（安装包快捷方式与开机启动项指向它）
  src/loginwindow.rs  macOS 登录窗口远程：/Library/LaunchAgents 的 LoginWindow 会话助手（root，共用用户的 device.json/desktop.json）、只有屏幕前的会话连服务器、唤醒显示器（见 docs/macos-login-window.md）
  src/service.rs   开机自启：Linux systemd（root=系统服务/普通用户=用户服务）、macOS LaunchAgent、Windows 登录计划任务
.github/workflows/build.yml   CI：Rust 瘦服务端 rdesk-server-* 与一体化客户端 rdesk-agent-* 各 5 平台，旧 Go 服务端 rdesk-server-go-*；main 上版本号无对应 v* 标签时自动打标签发 Release（发版只需改版本号，见 docs/release.md）；仓库变量 MACOS_RUNNER 可让 Mac 任务跑在自托管 Mac 上
app/              桌面 App（Tauri 2，独立 Cargo 项目，主程序 rdesk）：单窗口：左侧导航 rail.html + 子 WebView“本机”(127.0.0.1:47800)/“远程管理”(127.0.0.1:47802 内置网页，旧版 Agent 时直接开服务器后台)，切换时不在前台的移出窗口外以保留状态（Tauri unstable 多 WebView），托盘；
                  rdesk-agent 作为 sidecar（binaries/rdesk-agent-<target>，CI 复制）。打包：cd app && npx @tauri-apps/cli@2.13.0 build --bundles deb|dmg|nsis
packaging/icons/  图标源文件（app/src-tauri/icons 由 tauri icon 生成）
scripts/e2e/       Playwright 端到端对照测试：run.sh rust|go（RELAY=1 中继、TLS=1 HTTPS、SERVER_BIN 指定瘦服务端）
docs/rust-server/  服务端 Rust 化的计划、决策、进度
*.command          macOS 双击脚本：run（本地全套）、run-cloud（本机 Agent 连云端）、build、deploy（SSH 部署）
```

## 消息协议（经服务端 WebSocket 转发，服务端不解析业务内容）

- Agent 连接：`/ws/agent?token&id&name&os&arch&desktop=0|1&shell=1&ver&osver&uid&num`；服务端回 `hello{stun_port,device_id}`。token 为全局 `-agent-token`（不属于任何域）或域设备注册令牌 `d.<域>.<密钥>`（归入该域）
- 设备加入码（域管理员在后台“域”页生成，8 位如 K7QM-48TZ，有效期/次数/作废，只存 SHA-256，存于 domains.json 的 `join_codes`）：客户端连 `/ws/join?code=`，
  有效则升级并发一条 `joined{domain,name,token}`（token 即域设备注册令牌）后关闭，无效 401、失败过多 429；加入链接 `http(s)://服务器/join/<码>`（浏览器打开是说明页，客户端解析出服务器+码）。
  桌面版本机页 `POST /join{code,server}` 兑换并保存；命令行 `rdesk-agent install|run --join 码或链接`（install 把服务参数改写成 --server/--token，重启不重复消耗）；客户端内置默认服务器（编译期 `RDESK_DEFAULT_SERVER`，现为 ws://r.xtox.net:8080，云端 3.237.198.41）
- 设备加入申请（没有加入码时）：`/ws/apply?domain&name&host&os` → `pending{rid,secret}`（域不存在 404，同 IP 新申请过多 429）；`/ws/apply?domain&rid&secret` 续等，
  管理员 `POST /api/domain/requests/approve|reject{id}` 后发 `joined{domain,name,token}` 或 `rejected`；存于 domains.json 的 `join_requests`（7 天过期，结果取走即删）。
  桌面版本机页 `POST /apply{domain,server}` / `{cancel:true}`，desktop.json 的 `apply` 记着申请，后台任务（desktop::apply_worker）断线重连续等，批准后自动保存令牌并重连
- 设备 ID：服务端首次接入时分配 **9 位数字 ID**（全局唯一，持久化在 `-data` 同目录的 `devices.json`，重启/改名不变）。`id` 参数现为机器 ID（默认主机名，只作兼容与显示）；`uid` 是 Agent 本机随机生成的设备密钥（存于 `RDESK_STATE` 或系统配置目录的 `device.json`，服务端只存其 SHA-256），用来认领数字 ID；`num` 是 Agent 记住的上次 ID，服务端数据丢失时尽量沿用。旧版 Agent 无 uid，按（域, 机器 ID）认领
- 查看端连接：`/ws/view?id&domain`；id 为数字设备 ID（可带空格），按设备所在域做权限检查（无权限与不存在同样回 `device offline`）；兼容旧写法“域 + 机器 ID”，域成员的 domain 由服务端强制为本域
- 查看端 → Agent：`webrtc_offer{sid,offer}`、`start`（JPEG 兜底）、`mouse_move{x,y 归一化}`、`mouse_down/up{button}`、`wheel{dx,dy}`、`key_down/up{key}`、`shell_open/input/resize/close{sid}`
- Agent → 查看端：`webrtc_answer|webrtc_error{sid}`、`shell_data{sid,data(base64)}`、`shell_exit`；二进制帧 = JPEG
- 服务端 → 查看端：`agent_reconnected`、`session_info{agent_ip,viewer_ip}`；最后一个查看者离开 → 向 Agent 发 `stop`
- 多服务器（`-cluster-key` 启用，不设则与单机版相同）：hello 可选追加 `nodes:[ws地址]`，新版 Agent 记下作备用；`--server` 可写逗号分隔多台，
  按 TCP 连接耗时选最快、断线换下一台，带上原数字 ID（num）所以跨节点不变号。节点间 `/ws/node?key=`：`hello/presence/peers/open/msg/close/tok/tokr/sign/signr`，
  二进制帧 = 8 字节 bid + JPEG；`/api/devices` 合并其他节点的在线设备（带 `node` 字段）。兼容：旧 Agent、旧网页、devices.json/domains.json 都不变
- 设备证书（见 docs/device-certs.md）：新版 Agent 在 /ws/agent 上带 `pk`（Ed25519 设备公钥），服务端用域签名密钥（`keys.json`）签发，
  发 `cert{cert:{body,sig},trust,revoked}`（只发给带 pk 的 Agent，在线时每天换新）；集群里域在别的节点时经 `sign/signr` 代签
- 键盘按物理键位：`key_down/up{key,code}`（code 为 KeyboardEvent.code，Agent 优先按 code 映射，旧控制端只发 key 时按 key 兜底）；Mac 控制非 Mac 时网页把 ⌘ 换成 Ctrl；
  `type_text{text}` 直接输入文字（中文）；`release_all` 松开所有按键（失焦/断开时）
- 剪贴板（clipboard.rs，文字/富文本/图片/文件）：查看端 → Agent `clipboard_set{text,html?,paste}` / `{image(base64 PNG),paste}` / `{files:[被控端路径],paste}`（paste=true 写入后按一次粘贴键）；
  本机粘贴的文件先 `file_put{clip:true}` 传到被控端临时目录 rdesk-clip/<fid>/（一天后清理），传完再 `clipboard_set{files}`；
  Agent → 查看端 `clipboard{text,html?}` / `{image,w,h}`（PNG ≤8MB）/ `{files:[{path,name,size,dir}],text}`（文件由网页按路径 file_get 下载）；有画面会话时每秒检查，变化才发，开始查看前的内容不发；
  优先级 文件 > 文字 > 图片。面板“自动同步到本机剪贴板”开关（默认开，localStorage rdesk.clipAuto）；桌面 App 的远程管理页是 http、用不了 Clipboard API，
  App 的 UA 带 `rdesk-clip/1`，网页导航到 `https://rdesk.app/clip#<encodeURIComponent 文字>`（≤3MB），App 拦截后写本机剪贴板（只写纯文字）。e2e：`scripts/e2e/clip.sh`
- 被控策略 `--access auto|ask|deny`（默认 auto，2026-12-02 Micky 确认，仅通知不确认）：ask/deny 下控制类消息先被拦截，Agent 发 `access_pending` / `access_granted`；
  Agent → 服务端 `kick_viewers{msg}`（本机状态页“断开所有控制”、拒绝、禁止）→ 服务端向查看端发 `kicked{msg}` 后 1.5 秒断开
- 设备 ID + 访问密码（见 docs/id-password.md）：`/ws/pview?id=&name=` 无需登录，Agent 带 `pw=1` 才支持；SPAKE2 在两端客户端之间校验，服务器只转发 `pw_*`；
  临时密码默认开、会话结束换新，永久密码本机设置（pw.json 只存加盐派生值）；本机页 `POST /pw`、`POST /pw/ticket`，`/remote/?pid=&t=` 打开会话
- 远端指针：各平台截屏不含指针，新版 Agent 在有画面会话时发 `cursor{x,y,v}`（当前显示器内归一化坐标，变化时发、每秒保活；v=false 不在本显示器），网页叠加绘制（cursor.rs）
- 多显示器：Agent 在画面开始/切换后发 `displays{list:[{name,x,y,w,h,primary}],cur}`；查看端 `select_display{index}`（所有控制端共用一个选择）；测试用 `RDESK_TEST_DISPLAYS=1280x720+0+0,1280x720+1280+0`
- 文件（files.rs，有无桌面都可用）：`fs_list{rid,path}`；上传 `file_put{fid,name,size,dir}` → `file_chunk{fid,off,data}`（Agent 回 `file_ack{fid,off}`，最多 4 块未确认）→ `file_end` → `file_done{path}`；
  下载 `file_get{fid,path}` → `file_meta` + `file_data{fid,off,data,eof}`，查看端回 `file_ack`；`file_cancel`、`file_error{msg}`
- 远程状态面板：查看端每 2 秒发 `view_stats{sid,mode,channel,rtt_ms,fps,kbps,loss,...}`（服务端旁路记下供 `/api/sessions`，并转给 Agent 显示在本机状态页）；
  `latency_probe{t,pid}` → Agent 回 `latency_echo`（JPEG/终端模式测延时）；Agent 每秒发 `agent_stats{sid,stats,info}`；
  服务端 → Agent：`viewer_join{vid,user,ip}`、`viewer_leave{vid}`

## 当前状态（2026-12-02）

已在真实环境验证：
- macOS 本机 Agent：抓屏、键鼠、WebRTC 局域网 15fps
- 云端（AWS 美东 Debian x86_64）部署服务端；手机 5G 经 TURN 中继访问 Mac，15fps
- Linux（Xvfb）桌面采集 + WebRTC；无桌面 Linux 远程终端；手机触控手势（无头浏览器模拟）

CI 全平台编译通过（服务端 5 平台 + 客户端 win-x64/linux-x64,arm64/mac-arm64,x64），Windows Agent 冒烟测试 `version` 通过。

**未验证**：Windows Agent 真机运行（采集/键鼠/WebRTC）、`install` 子命令（需真实 systemd/launchd/Windows）、Safari/Firefox 与复杂 NAT 下的自研 TURN。

## 路线图（按顺序）

1. ✅ CI 全平台编译通过，修 Windows 编译问题（下一步：Windows 真机验证）
2. 账号与设备身份：✅ 设备证书签发与吊销（docs/device-certs.md）；待做：设备间互验（随直连一起）、账号根密钥（助记词/Passkey 备份）
3. 客户端一体化：✅ 局域网 mDNS 发现 + 证书互验（docs/lan-discovery.md）；✅ 本机直连控制台 + 局域网/Tailscale 直连控制（被控策略与经服务器时相同，禁止远程的拒绝）
4. 网络提供者：✅ Tailscale/Headscale（tailscale status 列节点 → 47801 握手互验）、ZeroTier（mDNS 直接可用），经这些网络直连控制 ✅
5. 多碰头节点（节点间同步在线表）+ 中继迁入 Rust 使客户端可当超级节点 + DHT 兜底
6. 体验：HTTPS/自动证书、VideoToolbox/Media Foundation 硬件编码、30fps 与静止降帧、AV1/VP9 协商、中文输入（剪贴板粘贴）、文件传输、审计录屏

## 开发约定

- Rust 服务端依赖原则：单文件、无系统库依赖，只用少量成熟 crate；STUN/TURN 等协议仍自研。服务端新功能写在 `agent/src/server/`，不再改 Go 版
- 改动后：`cd agent && cargo build && cargo test`；瘦服务端：`cargo build --release --no-default-features --features server --target-dir target/server`
- 不要对整个 agent crate 跑 `cargo fmt`（会改动大量既有文件）；只格式化自己改的文件
- 端到端测试：`scripts/e2e/run.sh rust`（同一套用例可对 `go` 跑做对照）；手工测试可用 `RDESK_TEST_PATTERN=1` 或 Xvfb，`?relay` 强制中继、`?jpeg` 强制兜底
- 管理后台网页（`server/web/`）编译期内嵌进 Rust 二进制：改了网页必须重新编译
- **不要提交**：`logs/`（含云端凭证）、`deploy/`、`*.pem`、构建产物（见 `.gitignore`）
- 服务端启动：`rdesk-agent server [参数]`（或把瘦服务端命名为 rdesk-server 直接运行），参数：`-agent-token(可空) -admin-pass -public-ip -turn-port(3478) -relay-ports(49160-49200) -data(域数据) -allow-register -no-auth(仅测试)`；云防火墙放行 TCP 8080、UDP 3478、UDP 49160-49200
- 后台账号：`POST /api/account{old,username,password}` 改自己的用户名/密码（系统管理员与域成员通用，旧会话失效）；系统管理员改过后存于 `-data` 同目录 `admin.json`（PBKDF2），优先于 `-admin-user/-admin-pass`，删除该文件即恢复启动参数账号
- 服务端测试：`cd agent && cargo test server::`（含从 Go 版 domain_test.go 移植的 HTTP 端到端用例）；Go 版 `cd server && go test ./...` 仍保留到阶段 6
