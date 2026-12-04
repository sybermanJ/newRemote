# macOS 登录窗口远程（登录界面黑屏）

## 现象

Mac 处于登录界面（开机后未登录、注销后、快速切换用户）时，远程画面全黑、键鼠无效。

## 原因

rdesk 在 macOS 上作为当前用户的 LaunchAgent（`~/Library/LaunchAgents/com.rdesk.agent.plist`）或桌面版进程运行，
属于该用户的图形会话（Aqua）。屏幕切到登录窗口后，屏幕前是另一个会话（LoginWindow，由 root / `_securityagent` 进程组成），
用户会话里的进程截不到它的画面（只有黑屏），也注入不了键鼠。另外锁屏后显示器常会睡眠，此时截屏同样全黑。

## 做法

按 Apple DTS 推荐的“登录窗口代理”方式（`LimitLoadToSessionType = LoginWindow` 的系统级 LaunchAgent）：

| 部件 | 说明 |
|---|---|
| `/Library/LaunchAgents/com.rdesk.loginwindow.plist` | `LimitLoadToSessionType=LoginWindow`：launchd 只在登录窗口会话出现时以 root 启动，用户登录后随会话结束 |
| `/Library/Application Support/rdesk/rdesk-agent` | 助手程序副本（root 所有，普通用户不能替换；它以 root 运行） |
| 参数 `run --login-window --lan off --status-port 47802` | 局域网发现端口与用户 Agent 冲突，助手不开；状态页用 47802 |
| 环境变量 `RDESK_STATE` / `RDESK_DESKTOP_CONFIG` | 指向该用户的 `device.json` / `desktop.json`：同一设备身份、同一数字 ID、同一访问密码；没给 `--token` 时跟随用户桌面版的服务器设置 |
| `/Library/Logs/rdesk-loginwindow.log` | 助手日志 |

**屏幕前的会话才连服务器**（`/dev/console` 的属主 = 本进程用户）：登录窗口时 root 助手在线；用户登录后助手退出、用户的 Agent 接管；
快速切换用户时，后台用户的 Agent 暂停连接（避免同一设备两个会话同时在线互相顶替）。装了助手后用户侧 Agent 自动启用此检查。

**锁屏**（未切换用户）仍是用户自己的会话：开始采集和每次键鼠操作时用 `caffeinate -u` 唤醒显示器（10 秒节流）。

**截屏兜底**：xcap（CGWindowListCreateImage）失败或全黑时，每 2 秒试一次 `CGDisplayCreateImage` 直接取显示器画面，取到非黑画面后一直用它。

## 安装

- 桌面版：本机页面“权限与能力 → 登录界面远程 → 开启”，系统弹出管理员密码框（`osascript … with administrator privileges`）。
- 命令行：`sudo rdesk-agent install --login-window`（跟随桌面版设置）或 `sudo rdesk-agent install --login-window --server ws://… --token …`。
- 卸载：`sudo rdesk-agent uninstall --login-window` 或本机页面“关闭”。

已在登录窗口时安装会立即 `launchctl load -S LoginWindow`；否则下次出现登录窗口时由 launchd 自动启动。

## 未验证（需要 Mac 真机）

- root 助手在登录窗口里的截屏权限：macOS 15 起“屏幕录制”权限管理有变化，Apple 论坛有登录窗口截屏在 Sequoia 上失败的报告；
  若仍黑屏，需在“隐私与安全性 → 屏幕录制 / 辅助功能”里添加 `/Library/Application Support/rdesk/rdesk-agent`，
  企业设备可用 MDM 的 PPPC 描述文件授权。后续可换 ScreenCaptureKit（Apple 称 14.4 起修复了登录窗口下的问题）。
- enigo 在登录窗口以 root 注入键鼠（CGEventPost HID）是否被接受、`AXIsProcessTrusted` 对 root 是否为真。
- 锁屏界面下用户会话进程的截屏内容（CGDisplayCreateImage 兜底是否能拿到锁屏画面）。
- 助手程序不会随 App 升级自动更新：本机页面检测到助手与当前程序不同时显示“更新”按钮（输入管理员密码后替换）。
