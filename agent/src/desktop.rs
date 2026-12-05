//! 桌面版：双击程序（或从安装包的开始菜单/启动台/应用菜单打开）即进入桌面模式。
//!   rdesk-agent desktop [--background] [--open]
//!
//! - 不带参数直接运行 rdesk-agent（且没有设置 RDESK_AGENT_TOKEN）时等同于 `desktop`。
//! - 已有实例在运行：只用浏览器打开本机页面 http://127.0.0.1:47800/ 然后退出（再次点图标 = 打开界面）。
//! - 否则把自己以 `desktop --background --open` 放到后台运行，前台进程立即退出；
//!   后台进程启动本机页面后打开浏览器。
//! - 服务器地址、设备注册令牌、设备名、被控策略、开机自启在本机页面里设置，
//!   保存到系统配置目录的 desktop.json（与设备身份 device.json 同目录），改完立即重连。
//!
//! 开机自启（只在用户登录后运行，才能截屏和注入键鼠）：
//! - Linux：~/.config/autostart/rdesk.desktop（XDG 自启动）
//! - macOS：~/Library/LaunchAgents/com.rdesk.desktop.plist
//! - Windows：HKCU\Software\Microsoft\Windows\CurrentVersion\Run 的 rdesk 值

use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// 桌面版设置（desktop.json）
#[derive(serde::Serialize, serde::Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Settings {
    #[serde(default)]
    pub server: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub access: String,
    #[serde(default)]
    pub autostart: bool,
    /// 已提交、还在等管理员批准（或已被拒绝）的加入申请
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apply: Option<Apply>,
    /// 用加入码加入的域（只用于显示）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub domain_name: String,
    /// 界面色境（八套配色）：固定一套，或跟随系统浅色、深色各选一套。本机页、App 侧边栏、管理后台共用
    #[serde(default)]
    pub theme: Theme,
    /// 本机作为服务器（桌面版拉起内置服务端子进程，见 hostsrv.rs）
    #[serde(default)]
    pub host: Host,
}

/// “本机作为服务器”设置。管理员账号与集群配置不在这里，存在服务端数据目录（admin.json、cluster.json）。
#[derive(serde::Serialize, serde::Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Host {
    #[serde(default)]
    pub enabled: bool,
    /// 管理后台与设备接入的 TCP 端口，0 表示默认 8080
    #[serde(default)]
    pub port: u16,
    /// STUN/TURN 的 UDP 端口：None 表示默认 3478，Some(0) 关闭
    #[serde(default)]
    pub turn_port: Option<u16>,
    /// TURN 中继对外公网 IP（在 NAT 后面、要给外网设备中继时填写）
    #[serde(default)]
    pub public_ip: String,
    /// 全局设备注册令牌（首次开启时随机生成）：本机连自己的服务器用
    #[serde(default)]
    pub agent_token: String,
    /// 本机也连到这台服务器（不改动上面填写的服务器设置，关掉服务器即恢复）
    #[serde(default)]
    pub use_self: bool,
}

impl Host {
    pub fn port(&self) -> u16 {
        if self.port == 0 { 8080 } else { self.port }
    }
    pub fn turn_port(&self) -> u16 {
        self.turn_port.unwrap_or(3478)
    }
    /// 本机连自己时用的地址与令牌
    pub fn self_conn(&self) -> Option<(String, String)> {
        (self.enabled && self.use_self && !self.agent_token.is_empty())
            .then(|| (format!("ws://127.0.0.1:{}", self.port()), self.agent_token.clone()))
    }
}

/// 浅色色境（与 server/web/theme/realm.js 一致）
pub const REALMS_LIGHT: [&str; 5] = ["xuanzhi", "tianqing", "qiuxiang", "zhuyue", "ouhe"];
/// 深色色境
pub const REALMS_DARK: [&str; 3] = ["daiye", "mozhu", "jiangye"];

/// 色境设置；空值表示默认（跟随系统，浅色天青、深色黛夜）
#[derive(serde::Serialize, serde::Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Theme {
    /// follow（跟随系统）或 fixed（固定一套）
    #[serde(default)]
    pub mode: String,
    /// 固定时用哪一套
    #[serde(default)]
    pub fixed: String,
    /// 跟随系统时浅色用哪一套
    #[serde(default)]
    pub light: String,
    /// 跟随系统时深色用哪一套
    #[serde(default)]
    pub dark: String,
}

impl Theme {
    /// 补全默认值、丢掉不认识的取值
    pub fn normalized(&self) -> Theme {
        let known = |k: &str| REALMS_LIGHT.contains(&k) || REALMS_DARK.contains(&k);
        Theme {
            mode: if self.mode == "fixed" { "fixed" } else { "follow" }.into(),
            fixed: if known(&self.fixed) { self.fixed.clone() } else { "tianqing".into() },
            light: if REALMS_LIGHT.contains(&self.light.as_str()) { self.light.clone() } else { "tianqing".into() },
            dark: if REALMS_DARK.contains(&self.dark.as_str()) { self.dark.clone() } else { "daiye".into() },
        }
    }

    /// 从页面提交的 JSON 解析；取值不认识时报错
    pub fn parse(v: &serde_json::Value) -> Result<Theme, String> {
        let get = |k: &str| v[k].as_str().unwrap_or("").to_string();
        let t = Theme { mode: get("mode"), fixed: get("fixed"), light: get("light"), dark: get("dark") };
        if t.normalized() != t {
            return Err("色境设置不正确".into());
        }
        Ok(t)
    }
}

impl Settings {
    pub fn configured(&self) -> bool {
        let (server, token) = self.effective();
        !server.is_empty() && !token.is_empty()
    }

    /// 实际连接的服务器与令牌：开了“本机作为服务器”并选择连自己时用本机服务器，否则用填写的设置
    pub fn effective(&self) -> (String, String) {
        self.host.self_conn().unwrap_or_else(|| (self.server.clone(), self.token.clone()))
    }
}

pub fn settings_path() -> PathBuf {
    if let Some(p) = std::env::var_os("RDESK_DESKTOP_CONFIG").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    crate::service::state_path(None).with_file_name("desktop.json")
}

pub fn load() -> Settings {
    std::fs::read(settings_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// 原子写入（同目录临时文件 + 改名），仅本用户可读（含令牌）
pub fn save(s: &Settings) -> Result<()> {
    let path = settings_path();
    let dir = path.parent().context("配置路径无效")?;
    std::fs::create_dir_all(dir)?;
    let tmp = path.with_extension("json.tmp");
    {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        use std::io::Write;
        let mut f = o
            .open(&tmp)
            .with_context(|| format!("写入 {} 失败", tmp.display()))?;
        f.write_all(&serde_json::to_vec_pretty(s)?)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, &path).with_context(|| format!("保存 {} 失败", path.display()))?;
    Ok(())
}

/// 内置的默认服务器：首次打开时预先填好，用户只需输入加入码。
/// 构建时可用环境变量 RDESK_DEFAULT_SERVER 改成自己的服务器（多台用逗号分隔）。
pub const DEFAULT_SERVER: &str = match option_env!("RDESK_DEFAULT_SERVER") {
    Some(s) => s,
    None => "ws://r.xtox.net:8080",
};

/// 解析用户输入的加入码或加入链接（http(s)://主机[:端口]/join/K7QM-48TZ）。
/// 返回（链接里的服务器地址，规范化后的 8 位加入码）。
pub fn parse_join(input: &str) -> Result<(Option<String>, String)> {
    let s = input.trim();
    let (server, code) = match s.find("/join/") {
        Some(i) if s.contains("://") => {
            let code = s[i + 6..].split(['?', '#', '/']).next().unwrap_or("");
            (Some(normalize_server(&s[..i])?), code)
        }
        _ => (None, s),
    };
    let c: String = code
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    const ALPHA: &str = "23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
    if c.len() != 8 || !c.chars().all(|ch| ALPHA.contains(ch)) {
        bail!("加入码是 8 位字母和数字（例如 K7QM-48TZ），或粘贴整条加入链接");
    }
    Ok((server, c))
}

/// 加入申请（desktop.json 里保存，重启后继续等结果）
#[derive(serde::Serialize, serde::Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Apply {
    pub server: String,
    pub domain: String,
    pub rid: String,
    pub secret: String,
    /// pending（等待批准）或 rejected（被拒绝）
    pub status: String,
}

/// 唤醒申请等待任务（提交或取消申请后）
pub static APPLY_WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// 把 /ws/apply 握手失败翻译成中文
fn apply_http_err(base: &str, code: u16) -> anyhow::Error {
    match code {
        404 => anyhow::anyhow!("找不到这个团队，请核对团队标识（管理员登录后台时填写的“域”）"),
        429 => anyhow::anyhow!("申请太频繁，或这个团队待处理的申请太多，请稍后再试"),
        401 => anyhow::anyhow!("服务器 {base} 版本过旧，不支持申请加入，请改用加入码"),
        c => anyhow::anyhow!("服务器 {base} 返回 {c}"),
    }
}

/// 提交加入申请：连 /ws/apply 拿到申请 ID 和密钥后断开，之后由 apply_worker 续等结果。
pub async fn submit_apply(server: &str, domain: &str, name: &str) -> Result<Apply> {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::{Error as WsErr, Message};
    let base = server.split(',').map(str::trim).find(|s| !s.is_empty()).context("请填写服务器地址")?;
    let enc = crate::agent::enc;
    let url = format!(
        "{}/ws/apply?domain={}&name={}&host={}&os={}",
        base.trim_end_matches('/'),
        enc(domain),
        enc(name),
        enc(&crate::agent::host_name()),
        std::env::consts::OS
    );
    let mut ws = match tokio::time::timeout(std::time::Duration::from_secs(10), tokio_tungstenite::connect_async(url)).await {
        Err(_) => bail!("连接服务器 {base} 超时"),
        Ok(Err(WsErr::Http(r))) => return Err(apply_http_err(base, r.status().as_u16())),
        Ok(Err(e)) => bail!("无法连接服务器 {base}：{e}"),
        Ok(Ok((ws, _))) => ws,
    };
    if let Ok(Some(Ok(Message::Text(t)))) = tokio::time::timeout(std::time::Duration::from_secs(10), ws.next()).await {
        let v: serde_json::Value = serde_json::from_str(&t).unwrap_or_default();
        if v["type"] == "pending" {
            return Ok(Apply {
                server: base.to_string(),
                domain: domain.to_string(),
                rid: v["rid"].as_str().unwrap_or("").to_string(),
                secret: v["secret"].as_str().unwrap_or("").to_string(),
                status: "pending".into(),
            });
        }
    }
    bail!("服务器 {base} 没有受理申请")
}

/// 等待申请结果的一次连接：Some(Ok) 批准，Some(Err) 拒绝，None 连接断开/超时（稍后重连）
async fn wait_apply(a: &Apply) -> Option<std::result::Result<Joined, ()>> {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;
    let enc = crate::agent::enc;
    let url = format!(
        "{}/ws/apply?domain={}&rid={}&secret={}",
        a.server.trim_end_matches('/'),
        enc(&a.domain),
        enc(&a.rid),
        enc(&a.secret)
    );
    let (mut ws, _) = tokio::time::timeout(std::time::Duration::from_secs(10), tokio_tungstenite::connect_async(url))
        .await
        .ok()?
        .ok()?;
    while let Some(Ok(m)) = ws.next().await {
        if let Message::Text(t) = m {
            let v: serde_json::Value = serde_json::from_str(&t).unwrap_or_default();
            let token = v["token"].as_str().unwrap_or("");
            if v["type"] == "joined" && !token.is_empty() {
                return Some(Ok(Joined {
                    token: token.to_string(),
                    domain: v["domain"].as_str().unwrap_or("").to_string(),
                    name: v["name"].as_str().unwrap_or("").to_string(),
                }));
            }
            if v["type"] == "rejected" {
                return Some(Err(()));
            }
        }
    }
    None
}

/// 保存加入结果（加入码或申请批准）：服务器 + 令牌，首次加入默认开机自启
pub fn save_joined(s: &mut Settings, server: String, j: &Joined) -> std::result::Result<(), String> {
    let first = !s.configured();
    s.server = server;
    s.token = j.token.clone();
    s.domain_name = if j.name.is_empty() { j.domain.clone() } else { j.name.clone() };
    s.apply = None;
    if s.access.is_empty() {
        s.access = "auto".into();
    }
    if first {
        s.autostart = true;
    }
    save(s).map_err(|e| format!("{e:#}"))?;
    if first {
        if let Err(e) = set_autostart(true) {
            eprintln!("开机自启设置失败：{e:#}");
        }
    }
    Ok(())
}

/// 后台任务：有待批准的申请时一直等结果；批准后保存令牌并通知重连（reload）
pub async fn apply_worker(reload: impl Fn()) {
    loop {
        let a = match load().apply {
            Some(a) if a.status == "pending" => a,
            _ => {
                APPLY_WAKE.notified().await;
                continue;
            }
        };
        let r = tokio::select! {
            r = wait_apply(&a) => r,
            _ = APPLY_WAKE.notified() => continue, // 申请被取消或换了新的
        };
        // 等待期间用户可能取消了申请或换了新的
        let mut s = load();
        if s.apply.as_ref().map(|x| &x.rid) != Some(&a.rid) {
            continue;
        }
        match r {
            Some(Ok(j)) => {
                println!("加入申请已被批准：{}", j.domain);
                if let Err(e) = save_joined(&mut s, a.server.clone(), &j) {
                    eprintln!("保存设置失败：{e}");
                }
                reload();
            }
            Some(Err(())) => {
                println!("加入申请被拒绝或已过期");
                if let Some(x) = s.apply.as_mut() {
                    x.status = "rejected".into();
                }
                let _ = save(&s);
            }
            None => {
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(10)) => {}
                    _ = APPLY_WAKE.notified() => {}
                }
            }
        }
    }
}

/// 兑换加入码得到的结果
#[derive(Debug)]
pub struct Joined {
    pub token: String,
    pub domain: String,
    pub name: String,
}

/// 到服务器兑换加入码（/ws/join），得到域设备注册令牌。多台服务器依次尝试，加入码只在其中一台上有效。
pub async fn redeem_join(servers: &str, code: &str) -> Result<Joined> {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::{Error as WsErr, Message};
    let mut last = anyhow::anyhow!("请填写服务器地址");
    for base in servers.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let url = format!("{}/ws/join?code={code}", base.trim_end_matches('/'));
        let fut = tokio_tungstenite::connect_async(url);
        let mut ws = match tokio::time::timeout(std::time::Duration::from_secs(10), fut).await {
            Err(_) => {
                last = anyhow::anyhow!("连接服务器 {base} 超时");
                continue;
            }
            Ok(Err(WsErr::Http(r))) => {
                last = match r.status().as_u16() {
                    401 | 404 => anyhow::anyhow!("加入码无效或已过期（也可能是服务器版本过旧，不支持加入码）"),
                    429 => anyhow::anyhow!("尝试次数过多，请 10 分钟后再试"),
                    c => anyhow::anyhow!("服务器 {base} 返回 {c}"),
                };
                continue;
            }
            Ok(Err(e)) => {
                last = anyhow::anyhow!("无法连接服务器 {base}：{e}");
                continue;
            }
            Ok(Ok((ws, _))) => ws,
        };
        let msg = tokio::time::timeout(std::time::Duration::from_secs(10), ws.next()).await;
        if let Ok(Some(Ok(Message::Text(t)))) = msg {
            let v: serde_json::Value = serde_json::from_str(&t).unwrap_or_default();
            let token = v["token"].as_str().unwrap_or("");
            if v["type"] == "joined" && !token.is_empty() {
                return Ok(Joined {
                    token: token.to_string(),
                    domain: v["domain"].as_str().unwrap_or("").to_string(),
                    name: v["name"].as_str().unwrap_or("").to_string(),
                });
            }
        }
        last = anyhow::anyhow!("服务器 {base} 没有返回令牌");
    }
    Err(last)
}

/// 规范化服务器地址：接受 ws(s)://、http(s)://（换成对应的 ws）或只写主机:端口（按 ws:// 处理）。
/// 多台服务器（多服务器节点）用逗号分隔，逐个规范化。
pub fn normalize_server(s: &str) -> Result<String> {
    if s.contains(',') {
        let list: Vec<String> = s.split(',').filter(|x| !x.trim().is_empty()).map(normalize_one).collect::<Result<_>>()?;
        if list.is_empty() {
            bail!("请填写服务器地址");
        }
        if list.len() > 16 {
            bail!("服务器地址最多 16 个");
        }
        return Ok(list.join(","));
    }
    normalize_one(s)
}

fn normalize_one(s: &str) -> Result<String> {
    let s = s.trim();
    if s.is_empty() {
        bail!("请填写服务器地址");
    }
    if s.len() > 256 || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("服务器地址格式不正确");
    }
    let url = if let Some(r) = s.strip_prefix("https://") {
        format!("wss://{r}")
    } else if let Some(r) = s.strip_prefix("http://") {
        format!("ws://{r}")
    } else if s.starts_with("ws://") || s.starts_with("wss://") {
        s.to_string()
    } else if s.contains("://") {
        bail!("服务器地址只支持 ws://、wss://、http://、https://");
    } else {
        format!("ws://{s}")
    };
    let url = url.trim_end_matches('/').to_string();
    let host = url.split("://").nth(1).unwrap_or("");
    if host.is_empty() || host.starts_with('/') {
        bail!("服务器地址缺少主机名");
    }
    Ok(url)
}

/// 用默认浏览器打开网址
pub fn open_url(url: &str) {
    let mut cmd;
    #[cfg(target_os = "macos")]
    {
        cmd = Command::new("open");
        cmd.arg(url);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd = Command::new("cmd");
        cmd.args(["/C", "start", "", url])
            .creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        cmd = Command::new("xdg-open");
        cmd.arg(url);
    }
    match cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(_) => println!("已在浏览器打开 {url}"),
        Err(e) => eprintln!("无法打开浏览器（{e}），请手动访问 {url}"),
    }
}

/// 本机是否已有 rdesk 在该端口提供本机页面
pub async fn already_running(port: u16) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let fut = async {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .ok()?;
        s.write_all(
            format!(
                "GET /status.json HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .ok()?;
        let mut out = Vec::new();
        s.read_to_end(&mut out).await.ok()?;
        let text = String::from_utf8_lossy(&out);
        Some(text.starts_with("HTTP/1.1 200") && text.contains("\"server\""))
    };
    matches!(
        tokio::time::timeout(std::time::Duration::from_secs(2), fut).await,
        Ok(Some(true))
    )
}

/// 把自己放到后台运行（desktop --background [--open]），前台进程随后退出
pub fn spawn_background(extra: &[String], open: bool) -> Result<()> {
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.args(["desktop", "--background"])
        .args(open.then_some("--open"))
        .args(extra)
        .stdin(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // 独立进程组：关掉启动它的终端也不会被一起结束
        cmd.process_group(0);
        let log = crate::service::log_file();
        let open = || {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log)
        };
        match (open(), open()) {
            (Ok(o), Ok(e)) => {
                cmd.stdout(o).stderr(e);
            }
            _ => {
                cmd.stdout(Stdio::null()).stderr(Stdio::null());
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP；输出由后台进程自己写入日志文件
        cmd.creation_flags(0x0800_0000 | 0x0000_0200)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
    }
    cmd.spawn().context("启动后台进程失败")?;
    Ok(())
}

/// 开机自启所用的启动程序：
/// - 作为桌面 App 的随包程序时（同目录有 App 主程序 rdesk），启动 App 本身（--hidden：只在托盘运行），AppImage 用 AppImage 文件；
/// - 单文件运行时启动自己（desktop --background），Windows 优先用无控制台窗口的 rdesk-desktop.exe。
fn launcher() -> Result<(PathBuf, Vec<&'static str>)> {
    let exe = std::env::current_exe()?;
    let app = exe.with_file_name(if cfg!(windows) { "rdesk.exe" } else { "rdesk" });
    if app.is_file() && app != exe {
        if let Some(p) = std::env::var_os("APPIMAGE").filter(|p| !p.is_empty()) {
            return Ok((PathBuf::from(p), vec!["--hidden"]));
        }
        return Ok((app, vec!["--hidden"]));
    }
    if let Some(p) = std::env::var_os("APPIMAGE").filter(|p| !p.is_empty()) {
        return Ok((PathBuf::from(p), vec!["desktop", "--background"]));
    }
    #[cfg(windows)]
    {
        let l = exe.with_file_name("rdesk-desktop.exe");
        if l.is_file() {
            return Ok((l, vec!["--background"]));
        }
    }
    Ok((exe, vec!["desktop", "--background"]))
}

#[cfg(target_os = "macos")]
fn plist_path() -> PathBuf {
    home().join("Library/LaunchAgents/com.rdesk.desktop.plist")
}

#[cfg(all(unix, not(target_os = "macos")))]
fn xdg_autostart_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"));
    base.join("autostart").join("rdesk.desktop")
}

#[allow(dead_code)]
fn home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 打开/关闭登录后自动启动
pub fn set_autostart(on: bool) -> Result<()> {
    let (exe, args) = launcher()?;
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let path = xdg_autostart_path();
        if on {
            std::fs::create_dir_all(path.parent().unwrap())?;
            // Exec 字段里的引号与反斜杠按 Desktop Entry 规范转义
            let q = exe
                .to_string_lossy()
                .replace('\\', "\\\\\\\\")
                .replace('"', "\\\"")
                .replace('`', "\\`")
                .replace('$', "\\$");
            let body = format!(
                "[Desktop Entry]\nType=Application\nName=rdesk\nComment=rdesk 远程管理客户端\nExec=\"{q}\" {}\nIcon=rdesk\nTerminal=false\nNoDisplay=true\nX-GNOME-Autostart-enabled=true\n",
                args.join(" ")
            );
            std::fs::write(&path, body)?;
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
    #[cfg(target_os = "macos")]
    {
        let path = plist_path();
        if on {
            let esc = |s: &str| {
                s.replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
            };
            let mut prog = format!("<string>{}</string>", esc(&exe.to_string_lossy()));
            for a in &args {
                prog.push_str(&format!("<string>{a}</string>"));
            }
            let log = esc(&crate::service::log_file().to_string_lossy());
            let plist = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>com.rdesk.desktop</string>
<key>ProgramArguments</key><array>{prog}</array>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
<key>ProcessType</key><string>Interactive</string>
<key>StandardOutPath</key><string>{log}</string>
<key>StandardErrorPath</key><string>{log}</string>
</dict></plist>
"#
            );
            std::fs::create_dir_all(path.parent().unwrap())?;
            // 只写文件，下次登录生效；当前已在运行，不在这里 launchctl load 以免启动第二个实例
            std::fs::write(&path, plist)?;
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
        let mut cmd = Command::new("reg");
        if on {
            let value = format!("\"{}\" {}", exe.display(), args.join(" "));
            cmd.args(["add", KEY, "/v", "rdesk", "/t", "REG_SZ", "/d"])
                .arg(value)
                .arg("/f");
        } else {
            cmd.args(["delete", KEY, "/v", "rdesk", "/f"]);
        }
        let out = cmd
            .creation_flags(0x0800_0000)
            .output()
            .context("执行 reg 失败")?;
        if on && !out.status.success() {
            bail!(
                "写入开机启动项失败：{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
    let _ = (exe, args);
    Ok(())
}

/// 测试里改 RDESK_DESKTOP_CONFIG 环境变量的用例互斥
#[cfg(test)]
pub static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_input_is_parsed() {
        assert_eq!(parse_join(" k7qm-48tz ").unwrap(), (None, "K7QM48TZ".into()));
        assert_eq!(
            parse_join("https://r.example.com/join/K7QM-48TZ").unwrap(),
            (Some("wss://r.example.com".into()), "K7QM48TZ".into())
        );
        assert_eq!(
            parse_join("http://1.2.3.4:8080/join/K7QM48TZ?x=1").unwrap(),
            (Some("ws://1.2.3.4:8080".into()), "K7QM48TZ".into())
        );
        assert!(parse_join("K7QM-48T").is_err());
        assert!(parse_join("K7QM-48T0").is_err()); // 0 不在字母表里
        assert!(parse_join("d.acme.xxxx").is_err());
        assert!(DEFAULT_SERVER.starts_with("ws"));
        assert_eq!(normalize_server(DEFAULT_SERVER).unwrap(), DEFAULT_SERVER);
    }

    #[test]
    fn server_address_is_normalized() {
        assert_eq!(
            normalize_server("https://r.example.com/").unwrap(),
            "wss://r.example.com"
        );
        assert_eq!(
            normalize_server("http://1.2.3.4:8080").unwrap(),
            "ws://1.2.3.4:8080"
        );
        assert_eq!(normalize_server(" wss://a:443 ").unwrap(), "wss://a:443");
        assert_eq!(
            normalize_server("10.0.0.2:8080").unwrap(),
            "ws://10.0.0.2:8080"
        );
        assert!(normalize_server("").is_err());
        assert!(normalize_server("ftp://x").is_err());
        assert!(normalize_server("ws://").is_err());
        assert!(normalize_server("a b").is_err());
        assert_eq!(normalize_server("http://a:8080/, b:8080").unwrap(), "ws://a:8080,ws://b:8080");
        assert!(normalize_server("ws://a:8080,ftp://b").is_err());
    }

    #[test]
    fn settings_round_trip() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("rdesk-desktop-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("desktop.json");
        std::env::set_var("RDESK_DESKTOP_CONFIG", &path);
        assert!(!load().configured());
        let s = Settings {
            server: "ws://h:8080".into(),
            token: "t".into(),
            name: "n".into(),
            access: "ask".into(),
            autostart: true,
            domain_name: "acme".into(),
            apply: None,
            theme: Theme::default(),
            host: Host::default(),
        };
        save(&s).unwrap();
        assert_eq!(load(), s);
        assert!(load().configured());
        std::env::remove_var("RDESK_DESKTOP_CONFIG");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn theme_defaults_and_validation() {
        let d = Theme::default().normalized();
        assert_eq!((d.mode.as_str(), d.fixed.as_str(), d.light.as_str(), d.dark.as_str()), ("follow", "tianqing", "tianqing", "daiye"));
        let ok = serde_json::json!({"mode": "fixed", "fixed": "jiangye", "light": "qiuxiang", "dark": "mozhu"});
        assert_eq!(Theme::parse(&ok).unwrap().fixed, "jiangye");
        // 浅色位置填深色色境、未知名字都拒绝
        assert!(Theme::parse(&serde_json::json!({"mode": "follow", "fixed": "tianqing", "light": "daiye", "dark": "daiye"})).is_err());
        assert!(Theme::parse(&serde_json::json!({"mode": "fixed", "fixed": "x", "light": "tianqing", "dark": "daiye"})).is_err());
        // 旧版 desktop.json 没有 theme 字段也能读
        let s: Settings = serde_json::from_str(r#"{"server":"ws://h","token":"t"}"#).unwrap();
        assert_eq!(s.theme.normalized(), d);
    }
}
