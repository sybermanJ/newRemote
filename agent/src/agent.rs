//! Agent（被控端）：会话循环、能力探测、JPEG 兜底采集、键鼠输入线程。
//! 只在 feature = "agent" 时编译；仅服务端的瘦构建不包含采集/编码/输入相关依赖。

use crate::stats::{self, Local, StreamStats};
use crate::notify::{self, Access};
use crate::{capture, cert, clipboard, cursor, lan, loginwindow, desktop, files, input, pwauth, service, shell, status, webrtc};
use futures_util::{SinkExt, StreamExt};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

#[derive(Clone)]
struct Config {
    server: String,
    /// 命令行或环境变量明确给了服务器地址（--join 只写加入码时用它，否则用内置默认服务器）
    server_set: bool,
    token: String,
    /// --join：加入码或加入链接，启动时换成域设备注册令牌
    join: String,
    id: String, // 机器 ID（默认主机名）：旧版协议的设备 ID，现在只用于兼容与显示
    id_explicit: bool,
    name: String,
    fps: u32,
    quality: u8,
    bitrate_kbps: u32,
    background: bool,
    /// 桌面模式：本机页面启动后用浏览器打开
    open: bool,
    no_open: bool,
    desktop: bool,
    status_port: u16,
    os_version: String,
    access: Access,
    /// 局域网发现（mDNS + 设备证书互验），默认开启；--lan off 或 RDESK_LAN=off 关闭
    lan: bool,
    /// macOS 登录窗口助手（--login-window）：只在屏幕处于登录窗口时连服务器；没给 --token 时跟随用户的桌面版设置
    login_window: bool,
    /// install --login-window 由本机页面经管理员授权调用时指定为哪个用户安装（sudo 时取 SUDO_USER）
    for_user: String,
}

/// 本机机器名（默认设备 ID 与名称）
pub fn host_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .or_else(|| {
            std::process::Command::new("hostname").output().ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "agent".into())
}

fn parse_args(raw: &[String]) -> Config {
    let mut args = raw.iter().cloned();
    let host = host_name();
    let mut c = Config {
        server: std::env::var("RDESK_SERVER").unwrap_or_else(|_| "ws://127.0.0.1:8080".into()),
        server_set: std::env::var_os("RDESK_SERVER").is_some(),
        token: std::env::var("RDESK_AGENT_TOKEN").unwrap_or_default(),
        join: String::new(),
        id: host.clone(),
        id_explicit: false,
        name: host,
        fps: 30,
        quality: 60,
        bitrate_kbps: 2500,
        background: false,
        open: false,
        no_open: false,
        desktop: false,
        status_port: status::DEFAULT_PORT,
        os_version: String::new(),
        access: std::env::var("RDESK_ACCESS").ok().and_then(|v| Access::parse(&v)).unwrap_or(Access::Auto),
        lan: !matches!(std::env::var("RDESK_LAN").as_deref(), Ok("off" | "0" | "false")),
        login_window: false,
        for_user: String::new(),
    };
    while let Some(a) = args.next() {
        if a == "--background" {
            c.background = true;
            continue;
        }
        if a == "--open" {
            c.open = true;
            continue;
        }
        // 桌面 App 启动后台服务时用：不打开浏览器（界面在 App 窗口里）
        if a == "--no-open" {
            c.no_open = true;
            continue;
        }
        if a == "--login-window" {
            c.login_window = true;
            continue;
        }
        let v = args.next().unwrap_or_default();
        match a.as_str() {
            "--server" => {
                c.server = v;
                c.server_set = true;
            }
            "--token" => c.token = v,
            "--join" => c.join = v,
            "--for-user" => c.for_user = v,
            "--id" => {
                c.id = v;
                c.id_explicit = true;
            }
            "--name" => c.name = v,
            "--fps" => c.fps = v.parse().unwrap_or(30).clamp(1, 60),
            "--bitrate" => c.bitrate_kbps = v.parse().unwrap_or(2500).clamp(200, 20000),
            "--quality" => c.quality = v.parse().unwrap_or(60).clamp(10, 95),
            "--lan" => c.lan = !matches!(v.as_str(), "off" | "0" | "false"),
            "--status-port" => c.status_port = v.parse().unwrap_or(status::DEFAULT_PORT),
            "--access" => {
                c.access = Access::parse(&v).unwrap_or_else(|| {
                    eprintln!("--access 只能是 auto（自动允许）、ask（本机确认）或 deny（禁止远程）");
                    std::process::exit(2);
                })
            }
            _ => eprintln!("未知参数 {a}"),
        }
    }
    c
}

/// 本机设备身份：设备密钥 uid（首次运行随机生成，用来向服务器认领自己的数字 ID）
/// 与各服务器分配的数字 ID（服务器数据丢失时提示服务器沿用原 ID）。
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct DeviceState {
    uid: String,
    #[serde(default)]
    ids: std::collections::BTreeMap<String, String>,
    /// 多服务器：服务器下发的其他节点地址，按配置的 --server 分开保存（换了服务器不会用到旧集群的节点）
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    nodes: std::collections::BTreeMap<String, Vec<String>>,
    /// 设备私钥种子（Ed25519，base64url）：公钥随连接上报，服务器为它签发设备证书，设备直连时用来证明身份
    #[serde(default, skip_serializing_if = "String::is_empty")]
    key: String,
    /// 服务器签发的最新设备证书（旧版服务器不发）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cert: Option<CertState>,
}

/// 设备证书与本域的信任信息（签发者公钥、吊销列表）。
#[derive(serde::Serialize, serde::Deserialize, Clone, Default)]
struct CertState {
    cert: cert::Cert,
    #[serde(default)]
    trust: Vec<String>,
    #[serde(default)]
    revoked: Vec<String>,
}

impl CertState {
    /// 局域网发现用的身份（证书无效或过期时为 None）。
    fn identity(&self, key: &str, name: &str, info: serde_json::Value) -> Option<lan::Identity> {
        let c = cert::verify(&self.cert, &self.trust, cert::now()).ok()?;
        let key = cert::signing_key(key).filter(|k| cert::public_of(k) == c.pk)?;
        Some(lan::Identity { key, cert: self.cert.clone(), trust: self.trust.clone(), revoked: self.revoked.clone(), name: name.to_string(), info })
    }

    /// 本机状态页显示的证书信息。
    fn view(&self) -> Option<serde_json::Value> {
        let c = cert::claims(&self.cert)?;
        Some(serde_json::json!({
            "fp": cert::fingerprint(&c.pk), "issuer": cert::fingerprint(&c.iss),
            "domain": c.dom, "exp": c.exp, "revoked": self.revoked.len(),
        }))
    }
}

impl DeviceState {
    fn load(path: &std::path::Path) -> Self {
        let mut st: DeviceState = std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        if st.uid.len() < 16 {
            let mut b = [0u8; 16];
            getrandom::getrandom(&mut b).expect("系统随机数不可用");
            st.uid = b.iter().map(|x| format!("{x:02x}")).collect();
            st.save(path);
        }
        if cert::signing_key(&st.key).is_none() {
            st.key = cert::new_seed();
            st.cert = None;
            st.save(path);
        }
        st
    }

    /// 设备公钥（base64url）。
    fn public(&self) -> String {
        cert::signing_key(&self.key).map(|k| cert::public_of(&k)).unwrap_or_default()
    }

    fn save(&self, path: &std::path::Path) {
        let write = || -> std::io::Result<()> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let mut o = std::fs::OpenOptions::new();
            o.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                o.mode(0o600);
            }
            use std::io::Write;
            o.open(path)?.write_all(&serde_json::to_vec_pretty(self).unwrap_or_default())?;
            // 登录窗口助手（root）写用户的设备身份文件：保持属主为用户
            crate::loginwindow::inherit_owner(path);
            Ok(())
        };
        if let Err(e) = write() {
            eprintln!("保存设备身份 {} 失败：{e}（每次启动会被当作新设备）", path.display());
        }
    }
}

/// 局域网握手时告诉对方的本机信息（直连控制台据此显示设备与可用功能）。
fn lan_info(cfg: &Config) -> serde_json::Value {
    serde_json::json!({"os": std::env::consts::OS, "arch": std::env::consts::ARCH, "ver": env!("CARGO_PKG_VERSION"), "desktop": cfg.desktop, "shell": true})
}

/// 同域设备直连控制时用的被控策略：与经服务器时相同（2026-12-03 Micky 确认）；禁止远程的设备不接受直连。
fn direct_access(a: Access) -> Option<Access> {
    match a {
        Access::Deny => None,
        a => Some(a),
    }
}

/// 处理同域设备发来的直连控制：每条连接开一个独立会话（与服务器会话并存）。
fn spawn_direct(
    mut rx: mpsc::UnboundedReceiver<lan::Direct>,
    cfg: Arc<std::sync::Mutex<Config>>,
    input_tx: std::sync::mpsc::Sender<input::InputEvent>,
    clip: Clip,
    local: Arc<std::sync::Mutex<Local>>,
) {
    tokio::spawn(async move {
        while let Some(d) = rx.recv().await {
            let mut c = cfg.lock().unwrap().clone();
            let Some(access) = direct_access(c.access) else { continue };
            c.access = access;
            let (input_tx, clip, local) = (input_tx.clone(), clip.clone(), local.clone());
            tokio::spawn(async move {
                let label = d.name.clone();
                println!("同域设备直连：{label}（{}，设备 ID {}）", d.addr, fmt_id(&d.id));
                let (_ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
                let mut dev = DeviceState::default();
                let r = session(&c, &label, d.ws, &input_tx, &clip, &mut ctl_rx, &local, &mut dev, std::path::Path::new(""), Some(&label)).await;
                println!("直连结束：{label}{}", r.err().map(|e| format!("（{e:#}）")).unwrap_or_default());
            });
        }
    });
}

fn str_list(v: &serde_json::Value) -> Vec<String> {
    v.as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str()).filter(|x| x.len() <= 64).take(4096).map(str::to_string).collect())
        .unwrap_or_default()
}

/// 可连接的服务器：--server 写的（逗号分隔，按顺序）+ 服务器下发的其他节点。
fn candidates(server: &str, dev: &DeviceState) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    let learned = dev.nodes.get(server).map(|n| n.as_slice()).unwrap_or(&[]);
    for s in server.split(',').map(str::trim).chain(learned.iter().map(String::as_str)) {
        if !s.is_empty() && !v.iter().any(|x| x.trim_end_matches('/') == s.trim_end_matches('/')) {
            v.push(s.to_string());
        }
    }
    v
}

/// 本机记住的数字 ID：优先这台服务器分配的，其次同一组服务器里任一台分配的（换节点不变号）。
fn id_hint(dev: &DeviceState, srv: &str, cands: &[String]) -> String {
    dev.ids
        .get(srv)
        .or_else(|| cands.iter().find_map(|c| dev.ids.get(c)))
        .cloned()
        .unwrap_or_default()
}

/// 只有一台服务器时原样返回；多台时并发测 TCP 连接耗时，连得上的按快慢排在前面，连不上的按原顺序排在后面。
async fn order_by_latency(cands: Vec<String>) -> Vec<String> {
    if cands.len() < 2 {
        return cands;
    }
    let probes = cands.iter().map(|c| {
        let c = c.clone();
        async move {
            let rest = c.split("://").nth(1).unwrap_or(&c);
            let authority = rest.split('/').next().unwrap_or("").to_string();
            let tls = c.starts_with("wss://");
            let target = if authority.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok()) && !authority.ends_with(']') {
                authority
            } else {
                format!("{authority}:{}", if tls { 443 } else { 80 })
            };
            let t = Instant::now();
            match tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(target)).await {
                Ok(Ok(_)) => Some(t.elapsed()),
                _ => None,
            }
        }
    });
    let rtts = futures_util::future::join_all(probes).await;
    let mut v: Vec<(usize, Option<Duration>, String)> =
        cands.into_iter().zip(rtts).enumerate().map(|(i, (c, r))| (i, r, c)).collect();
    v.sort_by_key(|(i, r, _)| (r.is_none(), r.unwrap_or_default(), *i));
    v.into_iter().map(|(_, _, c)| c).collect()
}

#[cfg(test)]
mod cluster_tests {
    use super::*;

    #[test]
    fn server_candidates() {
        let mut dev = DeviceState::default();
        assert_eq!(candidates("ws://a:8080", &dev), vec!["ws://a:8080"]);
        assert_eq!(candidates("ws://a:8080, ws://b:8080/,ws://a:8080/", &dev), vec!["ws://a:8080", "ws://b:8080/"]);
        dev.nodes.insert("ws://a:8080".into(), vec!["ws://a:8080".into(), "ws://c:8080".into()]);
        assert_eq!(candidates("ws://a:8080", &dev), vec!["ws://a:8080", "ws://c:8080"]);
        // 换了服务器配置，不用旧集群的节点
        assert_eq!(candidates("ws://x:8080", &dev), vec!["ws://x:8080"]);
        dev.ids.insert("ws://c:8080".into(), "123456789".into());
        let c = candidates("ws://a:8080", &dev);
        assert_eq!(id_hint(&dev, "ws://a:8080", &c), "123456789");
        assert_eq!(id_hint(&dev, "ws://x:8080", &["ws://x:8080".into()]), "");
    }

    #[tokio::test]
    async fn latency_order_puts_unreachable_last() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ok = format!("ws://{}", l.local_addr().unwrap());
        let dead = "ws://127.0.0.1:1".to_string();
        let v = order_by_latency(vec![dead.clone(), ok.clone()]).await;
        assert_eq!(v, vec![ok, dead]);
    }
}

/// 数字设备 ID 显示为 123 456 789。
pub fn fmt_id(id: &str) -> String {
    if id.len() == 9 && id.bytes().all(|b| b.is_ascii_digit()) {
        format!("{} {} {}", &id[..3], &id[3..6], &id[6..])
    } else {
        id.to_string()
    }
}

/// 从 ws(s)://host:port 中取主机名，解析出 STUN 地址（优先 IPv4）。
fn resolve_stun(server: &str, port: u16) -> Option<std::net::SocketAddr> {
    use std::net::ToSocketAddrs;
    let rest = server.split("://").nth(1).unwrap_or(server);
    let authority = rest.split('/').next()?;
    let host = if authority.starts_with('[') {
        authority.split(']').next()?.trim_start_matches('[')
    } else {
        authority.split(':').next()?
    };
    let addrs: Vec<_> = (host, port).to_socket_addrs().ok()?.collect();
    addrs.iter().find(|a| a.is_ipv4()).or(addrs.first()).copied()
}

pub(crate) fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// 采集线程：running 为真时按 fps 采集并编码 JPEG，满了就丢帧（保证低延迟）。
fn spawn_capture(running: Arc<AtomicBool>, tx: mpsc::Sender<Vec<u8>>, fps: u32, quality: u8, stats: Arc<StreamStats>) {
    std::thread::spawn(move || {
        let mut cap = match capture::open() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("无法采集屏幕：{e:#}");
                return;
            }
        };
        // JPEG 每帧都是完整图片，帧率上限 15，避免占满带宽
        let interval = Duration::from_millis(1000 / fps.clamp(1, 15) as u64);
        let mut cur = capture::selected();
        // 静止时不发；每 3 秒发一帧兜底，新控制端加入时立即发
        let mut still = capture::Still::new(Duration::from_secs(3));
        while running.load(Ordering::Relaxed) {
            let t0 = Instant::now();
            // 控制端切换了显示器：重新打开采集器
            if capture::selected() != cur {
                cur = capture::selected();
                match capture::open() {
                    Ok(c) => cap = c,
                    Err(e) => eprintln!("切换显示器失败：{e:#}"),
                }
            }
            match cap.capture() {
                Ok(img) if still.skip(&img, capture::take_refresh()) => {}
                Ok(img) => {
                    let t_enc = Instant::now();
                    let (w, h) = img.dimensions();
                    let rgb = image::DynamicImage::ImageRgba8(img).to_rgb8();
                    let mut buf = Vec::with_capacity(256 * 1024);
                    let mut e = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
                    if e.encode_image(&rgb).is_ok() {
                        stats.frame(buf.len(), t_enc - t0, t_enc.elapsed(), w, h);
                        if let Err(mpsc::error::TrySendError::Closed(_)) = tx.try_send(buf) {
                            break;
                        }
                    }
                }
                Err(e) => {
                    eprintln!("采集失败：{e:#}");
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
            if let Some(rest) = still.interval(interval).checked_sub(t0.elapsed()) {
                std::thread::sleep(rest);
            }
        }
    });
}

/// 输入线程：enigo 不是 async 的，放独立线程。
fn spawn_input() -> std::sync::mpsc::Sender<input::InputEvent> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut sink = input::open();
        for ev in rx {
            sink.handle(ev);
        }
    });
    tx
}

/// 一路正在推送的画面：WebRTC 会话（sid 为浏览器生成）或 JPEG 兜底（sid 固定为 "jpeg"）。
struct Stream {
    sid: String,
    stop: Arc<AtomicBool>,
    stats: Arc<StreamStats>,
}

/// 浏览器回报的 view_stats 只保留数字和短字符串，防止异常数据撑大内存或注入本机状态页。
fn sanitize_view(v: &serde_json::Value) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    if let Some(m) = v.as_object() {
        for (k, x) in m.iter().take(32) {
            if k == "type" || k.len() > 32 {
                continue;
            }
            match x {
                serde_json::Value::Number(_) | serde_json::Value::Bool(_) | serde_json::Value::Null => { out.insert(k.clone(), x.clone()); }
                serde_json::Value::String(s) => { out.insert(k.clone(), serde_json::Value::String(s.chars().take(80).collect())); }
                _ => {}
            }
        }
    }
    serde_json::Value::Object(out)
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// 连接一台服务器的 /ws/agent。
async fn connect(cfg: &Config, srv: &str, hint: &str, dev: &DeviceState) -> anyhow::Result<Ws> {
    // pk：设备公钥，新版服务器据此签发设备证书（旧版服务器忽略）；pw=1：支持设备 ID + 访问密码连接
    let url = format!(
        "{}/ws/agent?token={}&id={}&name={}&os={}&arch={}&desktop={}&shell=1&ver={}&osver={}&uid={}&num={}&pk={}&pw=1",
        srv.trim_end_matches('/'),
        enc(&cfg.token),
        enc(&cfg.id),
        enc(&cfg.name),
        std::env::consts::OS,
        std::env::consts::ARCH,
        cfg.desktop as u8,
        env!("CARGO_PKG_VERSION"),
        enc(&cfg.os_version),
        enc(&dev.uid),
        enc(hint),
        enc(&dev.public())
    );
    Ok(tokio_tungstenite::connect_async(url).await?.0)
}

#[allow(clippy::too_many_arguments)]
async fn session(
    cfg: &Config,
    srv: &str,
    ws: Ws,
    input_tx: &std::sync::mpsc::Sender<input::InputEvent>,
    clip: &Clip,
    ctl_rx: &mut mpsc::UnboundedReceiver<status::Ctl>,
    local: &Arc<std::sync::Mutex<Local>>,
    dev: &mut DeviceState,
    state_path: &std::path::Path,
    // 同域设备直连时为对方的名字（已用设备证书验证）；None 为经服务器的正常会话
    direct: Option<&str>,
) -> anyhow::Result<()> {
    if direct.is_none() {
        println!("已连接服务器 {srv}（机器 ID：{}）", cfg.id);
        let mut l = local.lock().unwrap();
        l.server = srv.to_string();
        l.connected_since = Some(Instant::now());
        l.last_error.clear();
    }
    // 本会话登记的控制端（直连会话结束时只清掉自己的）
    let mut my_viewers: Vec<String> = Vec::new();
    let (mut sink, mut stream) = ws.split();

    let (frame_tx, mut frame_rx) = mpsc::channel::<Vec<u8>>(2);
    let mut streams: Vec<Stream> = Vec::new();
    let mut stun: Option<std::net::SocketAddr> = None;
    let mut shells = shell::Shells::default();
    let mut files = files::Files::default();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let prev_clip = clip.out.lock().unwrap().replace(out_tx.clone());
    let mut ping = tokio::time::interval(Duration::from_secs(20));
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut last_tick = Instant::now();
    // 被控策略：auto 直接放行；ask 第一次收到控制类消息时弹窗确认（结果经 ask_rx 回来，ask_gen 防止过期结果）；deny 一律拒绝
    let mut approved = cfg.access == Access::Auto;
    let mut pending = false;
    let mut ask_gen = 0u64;
    let mut input_notice: Option<Instant> = None;
    let (ask_tx, mut ask_rx) = mpsc::unbounded_channel::<(u64, Option<bool>)>();
    let kick = |msg: &str| Message::Text(serde_json::json!({"type": "kick_viewers", "msg": msg}).to_string());
    // 设备 ID + 访问密码（只在经服务器的会话里）：认证中的请求，与认证通过的控制端（vid → 密码种类）
    let pw = if direct.is_none() { local.lock().unwrap().pw.clone() } else { None };
    let mut pw_resp = pwauth::Responder::default();
    let mut pw_granted: std::collections::HashMap<String, pwauth::Kind> = Default::default();

    let result = 'main: loop {
        tokio::select! {
            msg = stream.next() => {
                let msg = match msg {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => break Err(e.into()),
                    None => break Ok(()),
                };
                let Message::Text(txt) = msg else { continue };
                let v: serde_json::Value = match serde_json::from_str(&txt) { Ok(v) => v, Err(_) => continue };
                // 控制类消息（画面、键鼠、终端、剪贴板）先过被控策略
                let t = v["type"].as_str().unwrap_or("");
                // 直连会话里的身份类消息只认服务器发的，对方设备发来的忽略
                if direct.is_some() && matches!(t, "hello" | "cert") { continue; }
                // 访问密码认证（服务器转来）：不属于控制类消息，不过被控策略的确认；禁止远程的设备一律拒绝
                if matches!(t, "pw_hello" | "pw_a" | "pw_confirm") {
                    let Some(pw) = &pw else { continue };
                    let (reply, granted) = if cfg.access == Access::Deny {
                        (Some(serde_json::json!({"type": "pw_fail", "aid": v["aid"], "msg": "该设备已禁止远程控制"})), None)
                    } else {
                        pw_resp.handle(pw, &v)
                    };
                    if let Some((aid, kind)) = granted {
                        pw_granted.insert(aid.to_string(), kind);
                    }
                    if let Some(r) = reply {
                        if let Err(e) = sink.send(Message::Text(r.to_string())).await { break Err(e.into()); }
                    }
                    continue;
                }
                if !approved && !matches!(t, "" | "hello" | "cert" | "stop" | "latency_probe" | "view_stats" | "viewer_join" | "viewer_leave") {
                    if cfg.access == Access::Deny {
                        if let Err(e) = sink.send(kick("该设备已禁止远程控制")).await { break Err(e.into()); }
                    } else if !pending {
                        pending = true;
                        let who = local.lock().unwrap().viewers.last().map(|x| format!("{}（{}）", x.1, x.2)).unwrap_or_else(|| "有人".into());
                        println!("等待本机确认远程控制请求：{who}");
                        let (tx, gen) = (ask_tx.clone(), ask_gen);
                        tokio::task::spawn_blocking(move || {
                            let r = notify::ask("rdesk 远程控制请求", &format!("{who} 请求远程控制这台电脑，是否允许？\n{} 秒内不处理将自动拒绝。", notify::ASK_TIMEOUT.as_secs()));
                            let _ = tx.send((gen, r));
                        });
                        let msg = serde_json::json!({"type": "access_pending", "msg": "等待对方在被控电脑上确认…"});
                        if let Err(e) = sink.send(Message::Text(msg.to_string())).await { break Err(e.into()); }
                    }
                    continue;
                }
                match v["type"].as_str() {
                    Some("start") if cfg.desktop && !streams.iter().any(|s| s.sid == "jpeg") => {
                        println!("开始推送画面");
                        // JPEG 线程用 running=true 表示继续；停止时置 false（与 WebRTC 的 stop 语义相反）
                        let flag = Arc::new(AtomicBool::new(true));
                        let st = Arc::new(StreamStats::default());
                        st.set_connected(true);
                        spawn_capture(flag.clone(), frame_tx.clone(), cfg.fps, cfg.quality, st.clone());
                        streams.push(Stream { sid: "jpeg".into(), stop: flag, stats: st });
                        let _ = out_tx.send(sync_display(input_tx));
                    }
                    Some("start") if cfg.desktop => { capture::request_refresh(); let _ = out_tx.send(sync_display(input_tx)); }
                    // 多显示器：控制端选择要看的显示器（所有控制端共用同一选择）
                    Some("select_display") if cfg.desktop => {
                        let i = v["index"].as_u64().unwrap_or(0) as usize;
                        if let Some(d) = capture::select(i) {
                            println!("切换到显示器 {}：{}（{}×{}）", i + 1, d.name, d.w, d.h);
                        }
                        let _ = out_tx.send(sync_display(input_tx));
                    }
                    Some("stop") => {
                        println!("停止推送画面");
                        stop_streams(&mut streams);
                        shells.close_all();
                        files.close_all();
                        let _ = input_tx.send(input::InputEvent::ReleaseAll); // 最后一个控制端离开，松开所有按键
                        // 下一次连接重新按策略确认；进行中的确认结果作废
                        approved = cfg.access == Access::Auto;
                        pending = false;
                        ask_gen += 1;
                        let mut l = local.lock().unwrap();
                        l.streams.clear();
                        l.views.clear();
                    }
                    // 延时探测：原样回显，浏览器据此算出经服务器转发的往返时间（JPEG/终端模式下的网络延时）
                    Some("latency_probe") => {
                        let msg = serde_json::json!({"type": "latency_echo", "t": v["t"], "pid": v["pid"]});
                        if let Err(e) = sink.send(Message::Text(msg.to_string())).await { break Err(e.into()); }
                    }
                    // 浏览器每 2 秒回报一次它测到的连接质量，显示在本机状态页
                    Some("view_stats") => {
                        let sid = v["sid"].as_str().unwrap_or("").chars().take(40).collect::<String>();
                        let mut l = local.lock().unwrap();
                        l.views.retain(|(s, _, _)| *s != sid);
                        if l.views.len() < 16 {
                            l.views.push((sid, sanitize_view(&v), Instant::now()));
                        }
                    }
                    // 服务端通知控制端进出（带用户名与 IP）
                    Some("viewer_join") => {
                        let g = |k: &str| v[k].as_str().unwrap_or("").chars().take(64).collect::<String>();
                        // 直连：控制端名字用证书验证过的对方设备名，不信对方自报
                        let (mut user, ip) = match direct { Some(d) => (d.to_string(), "直连".to_string()), None => (g("user"), g("ip")) };
                        let vid = viewer_key(direct, &v["vid"]);
                        // 用访问密码连进来的控制端：名字是对方自报的，标明用的哪种密码
                        if let Some(k) = pw_granted.get(&vid) {
                            user = format!("{}（{}）", user.split('（').next().unwrap_or("").trim(), k.label());
                        }
                        my_viewers.push(vid.clone());
                        let mut l = local.lock().unwrap();
                        l.viewers.retain(|x| x.0 != vid);
                        println!("控制端接入：{user} {ip}");
                        if cfg.access == Access::Auto {
                            notify::notify("rdesk 远程控制", &format!("{user}（{ip}）已连接到这台电脑，可在本机状态页断开"));
                        }
                        l.viewers.push((vid, user, ip, Instant::now()));
                    }
                    Some("viewer_leave") => {
                        let vid = viewer_key(direct, &v["vid"]);
                        // 临时密码用过一次就换新（会话结束即失效）
                        if pw_granted.remove(&vid) == Some(pwauth::Kind::Temp) {
                            if let Some(pw) = &pw {
                                pw.refresh_temp();
                                println!("临时密码会话结束，已换新临时密码");
                            }
                        }
                        let mut l = local.lock().unwrap();
                        let had = !l.viewers.is_empty();
                        l.viewers.retain(|x| x.0 != vid);
                        if had && l.viewers.is_empty() {
                            notify::notify("rdesk", "远程控制已结束");
                        }
                    }
                    Some(t) if t.starts_with("shell_") => { shells.handle(&v, &out_tx); }
                    // 文件浏览与传输（有无桌面都可用）
                    Some(t) if t.starts_with("file_") || t == "fs_list" => { files.handle(&v, &out_tx); }
                    // 控制端剪贴板 → 本机剪贴板（paste=true 时随后按一次粘贴键）
                    Some("clipboard_set") if cfg.desktop => {
                        if let Some(text) = v["text"].as_str() {
                            let _ = clip.h.tx.send(clipboard::Cmd::Set { text: text.to_string(), paste: v["paste"].as_bool().unwrap_or(false) });
                        }
                    }
                    Some("start" | "webrtc_offer") if !cfg.desktop => {
                        let msg = serde_json::json!({"type": "webrtc_error", "sid": v["sid"], "msg": "该设备没有可用桌面（仅支持远程 Shell）"});
                        if let Err(e) = sink.send(Message::Text(msg.to_string())).await { break Err(e.into()); }
                    }
                    // 设备证书（新版服务器，连上后与每天各一次）：确认是给本机公钥签的、签发者可信，再保存
                    Some("cert") => {
                        let st = CertState {
                            cert: serde_json::from_value(v["cert"].clone()).unwrap_or_default(),
                            trust: str_list(&v["trust"]),
                            revoked: str_list(&v["revoked"]),
                        };
                        match cert::verify(&st.cert, &st.trust, cert::now()) {
                            Ok(c) if c.pk == dev.public() => {
                                if dev.cert.is_none() { println!("已获得设备证书（指纹 {}）", cert::fingerprint(&c.pk)); }
                                local.lock().unwrap().cert = st.view();
                                if let Some((l, i)) = local.lock().unwrap().lan.clone().zip(st.identity(&dev.key, &cfg.name, lan_info(cfg))) { l.set_identity(i); }
                                dev.cert = Some(st);
                                dev.save(state_path);
                            }
                            Ok(_) => eprintln!("服务器下发的设备证书不是本机公钥的，已忽略"),
                            Err(e) => eprintln!("服务器下发的设备证书无效：{e}"),
                        }
                    }
                    Some("hello") => {
                        // 服务端告知 STUN 端口；主机名取自 --server
                        let port = v["stun_port"].as_u64().unwrap_or(0) as u16;
                        stun = if port == 0 { None } else { resolve_stun(srv, port) };
                        if let Some(s) = stun { println!("STUN 服务器 {s}"); }
                        // 服务器分配的数字设备 ID（旧版服务器不发，仍用机器 ID）
                        if let Some(num) = v["device_id"].as_str().filter(|n| !n.is_empty() && n.len() <= 32) {
                            println!("设备 ID：{}", fmt_id(num));
                            local.lock().unwrap().id = num.to_string();
                            if dev.ids.get(srv).map(String::as_str) != Some(num) {
                                dev.ids.insert(srv.to_string(), num.to_string());
                                dev.save(state_path);
                            }
                        }
                        // 多服务器：记下服务器下发的其他节点，本台连不上时改连它们（旧版服务器不发）
                        if let Some(list) = v["nodes"].as_array() {
                            let mut nodes: Vec<String> = list.iter().filter_map(|x| x.as_str())
                                .filter(|x| x.len() <= 256 && (x.starts_with("ws://") || x.starts_with("wss://")))
                                .take(32).map(|x| x.trim_end_matches('/').to_string()).collect();
                            nodes.sort();
                            if dev.nodes.get(&cfg.server) != Some(&nodes) {
                                if nodes.len() > 1 { println!("可用服务器节点：{}", nodes.join("、")); }
                                dev.nodes.insert(cfg.server.clone(), nodes);
                                dev.save(state_path);
                            }
                        }
                    }
                    Some("webrtc_offer") => {
                        streams.retain(|s| s.sid == "jpeg" || !s.stop.load(Ordering::Relaxed));
                        let stop = Arc::new(AtomicBool::new(false));
                        let st = Arc::new(StreamStats::default());
                        let params = webrtc::Params { fps: cfg.fps, bitrate_kbps: cfg.bitrate_kbps, stun, stats: st.clone() };
                        let reply = match webrtc::start(&v["offer"], params, stop.clone()) {
                            Ok(answer) => {
                                let sid = v["sid"].as_str().unwrap_or("").chars().take(40).collect();
                                streams.push(Stream { sid, stop, stats: st });
                                let _ = out_tx.send(sync_display(input_tx));
                                serde_json::json!({"type": "webrtc_answer", "sid": v["sid"], "answer": answer})
                            }
                            Err(e) => {
                                eprintln!("WebRTC 启动失败：{e:#}");
                                serde_json::json!({"type": "webrtc_error", "sid": v["sid"], "msg": format!("{e:#}")})
                            }
                        };
                        if let Err(e) = sink.send(Message::Text(reply.to_string())).await { break Err(e.into()); }
                    }
                    Some(t) => {
                        // 键鼠注入不可用（典型：macOS 未授予“辅助功能”权限）时提示控制端，每 10 秒最多一次
                        if matches!(t, "mouse_down" | "key_down" | "wheel" | "type_text")
                            && !input::AVAILABLE.load(Ordering::Relaxed)
                            && input_notice.map(|x: Instant| x.elapsed() > Duration::from_secs(10)).unwrap_or(true)
                        {
                            input_notice = Some(Instant::now());
                            let why = input::UNAVAILABLE_REASON.lock().unwrap().clone();
                            let msg = serde_json::json!({"type": "input_unavailable", "msg": format!("被控端无法执行键鼠操作：{why}")});
                            if let Err(e) = sink.send(Message::Text(msg.to_string())).await { break Err(e.into()); }
                        }
                        if let Ok(ev) = serde_json::from_value::<input::InputEvent>(v) {
                            let _ = input_tx.send(ev);
                        }
                    }
                    None => {}
                }
            }
            // 本机确认结果
            Some((gen, r)) = ask_rx.recv() => {
                if gen != ask_gen { continue; }
                pending = false;
                let reply = match r {
                    Some(true) => {
                        println!("本机已允许远程控制");
                        approved = true;
                        Message::Text(serde_json::json!({"type": "access_granted"}).to_string())
                    }
                    Some(false) => { println!("本机拒绝了远程控制"); kick("对方拒绝了远程控制请求") }
                    None => { println!("无法弹出确认窗口，已拒绝远程控制"); kick("被控电脑无法弹出确认窗口，已拒绝（可改用 --access auto）") }
                };
                if let Err(e) = sink.send(reply).await { break Err(e.into()); }
            }
            // 本机状态页“断开所有控制”
            Some(c) = ctl_rx.recv() => {
                match c {
                    status::Ctl::Kick => {
                        println!("本机断开了所有远程控制");
                        stop_streams(&mut streams);
                        shells.close_all();
                        files.close_all();
                        let _ = input_tx.send(input::InputEvent::ReleaseAll);
                        approved = cfg.access == Access::Auto;
                        pending = false;
                        ask_gen += 1;
                        if let Err(e) = sink.send(kick("被控端已断开远程控制")).await { break Err(e.into()); }
                    }
                    // macOS：屏幕切到了登录窗口或其他用户，交给屏幕前的会话
                    status::Ctl::Yield => {
                        println!("本会话已不在屏幕前，断开连接");
                        if !streams.is_empty() || local.lock().unwrap().viewers.len() > 0 {
                            let _ = sink.send(kick("被控电脑切换了登录会话，请稍候重新连接")).await;
                        }
                        let _ = input_tx.send(input::InputEvent::ReleaseAll);
                        let _ = sink.close().await;
                        break Ok(());
                    }
                    // 桌面版修改了服务器设置：结束本次连接，按新设置重连
                    status::Ctl::Reload => {
                        println!("设置已修改，重新连接");
                        if !streams.is_empty() || local.lock().unwrap().viewers.len() > 0 {
                            let _ = sink.send(kick("被控端修改了设置，连接已断开")).await;
                        }
                        let _ = input_tx.send(input::InputEvent::ReleaseAll);
                        let _ = sink.close().await;
                        break Ok(());
                    }
                }
            }
            Some(text) = out_rx.recv() => {
                if let Err(e) = sink.send(Message::Text(text)).await { break Err(e.into()); }
            }
            Some(frame) = frame_rx.recv() => {
                if let Err(e) = sink.send(Message::Binary(frame)).await { break Err(e.into()); }
            }
            _ = ping.tick() => {
                if let Err(e) = sink.send(Message::Ping(Vec::new())).await { break Err(e.into()); }
            }
            // 每秒汇总各路画面的统计，发给查看端（agent_stats）并更新本机状态页
            _ = tick.tick() => {
                let dt = last_tick.elapsed();
                last_tick = Instant::now();
                streams.retain(|s| if s.sid == "jpeg" { s.stop.load(Ordering::Relaxed) } else { !s.stop.load(Ordering::Relaxed) });
                let info = stats::agent_info(&cfg.os_version);
                let mut snaps = Vec::new();
                for s in &streams {
                    let snap = s.stats.take(dt);
                    snaps.push((s.sid.clone(), snap.clone()));
                    let msg = serde_json::json!({"type": "agent_stats", "sid": s.sid, "stats": snap, "info": info});
                    if let Err(e) = sink.send(Message::Text(msg.to_string())).await { break 'main Err(e.into()); }
                }
                clip.h.watch.store(!streams.is_empty(), Ordering::Relaxed);
                clip.cursor.store(cfg.desktop && !streams.is_empty(), Ordering::Relaxed);
                if direct.is_some() { continue; } // 本机状态页的画面统计只显示经服务器的会话
                let mut l = local.lock().unwrap();
                l.streams = snaps;
                l.views.retain(|(_, _, t)| t.elapsed() < Duration::from_secs(30));
            }
        }
    };
    if direct.is_some() {
        // 直连会话结束：只清理自己的东西，把剪贴板通道还给服务器会话
        stop_streams(&mut streams);
        shells.close_all();
        files.close_all();
        let _ = input_tx.send(input::InputEvent::ReleaseAll);
        local.lock().unwrap().viewers.retain(|x| !my_viewers.contains(&x.0));
        let mut out = clip.out.lock().unwrap();
        if out.as_ref().is_some_and(|o| o.same_channel(&out_tx)) {
            *out = prev_clip;
        }
        return result;
    }
    let _ = prev_clip;
    finish(result, &mut streams, &mut shells, local)
}

/// 本机状态页里控制端的键：直连会话加前缀，避免与服务器分配的编号撞上。
fn viewer_key(direct: Option<&str>, vid: &serde_json::Value) -> String {
    match direct {
        Some(_) => format!("d:{vid}"),
        None => vid.to_string(),
    }
}

/// 让键鼠坐标对准当前显示器，并返回发给控制端的显示器列表（多于一块时网页显示切换按钮）
fn sync_display(input_tx: &std::sync::mpsc::Sender<input::InputEvent>) -> String {
    let list = capture::displays();
    let cur = capture::selected().min(list.len().saturating_sub(1));
    let area = list.get(cur).filter(|_| list.len() > 1).map(|d| input::Rect { x: d.x, y: d.y, w: d.w as i32, h: d.h as i32 });
    let _ = input_tx.send(input::InputEvent::SetArea(area));
    serde_json::json!({"type": "displays", "list": list, "cur": cur}).to_string()
}

/// 停止所有画面推送。JPEG 线程以 false 表示停止，WebRTC 以 true 表示停止。
fn stop_streams(streams: &mut Vec<Stream>) {
    for s in streams.drain(..) {
        s.stop.store(s.sid != "jpeg", Ordering::Relaxed);
    }
}

/// 剪贴板线程句柄，以及它向当前会话发消息的通道（每次重连更新）
#[derive(Clone)]
struct Clip {
    h: clipboard::Handle,
    /// 有画面会话时轮询并下发远端指针位置
    cursor: Arc<AtomicBool>,
    out: Arc<std::sync::Mutex<Option<mpsc::UnboundedSender<String>>>>,
}

fn finish(
    result: anyhow::Result<()>,
    streams: &mut Vec<Stream>,
    shells: &mut shell::Shells,
    local: &Arc<std::sync::Mutex<Local>>,
) -> anyhow::Result<()> {
    stop_streams(streams);
    shells.close_all();
    let mut l = local.lock().unwrap();
    l.connected_since = None;
    l.viewers.clear();
    l.streams.clear();
    l.views.clear();
    if let Err(e) = &result {
        l.last_error = format!("{e:#}");
    }
    result
}

pub fn usage() -> ! {
    eprintln!(
        "用法：\n  rdesk-agent [run] --server ws://host:8080 --token 令牌 [--name 名称] [--fps 15] [--bitrate 2500] [--access auto|ask|deny]\n  \
         rdesk-agent install --server ... --token ... [--name 名称]   安装为开机自启服务\n  \
         rdesk-agent install --join 加入码或加入链接 [--name 名称]   用管理员给的加入码安装（自动换成令牌）\n  \
         rdesk-agent uninstall                                     卸载服务\n  \
         sudo rdesk-agent install --login-window [--server ... --token ...]  macOS：登录窗口（未登录/锁定切换用户）也能远程\n  \
         sudo rdesk-agent uninstall --login-window                 macOS：卸载登录窗口助手\n  \
         rdesk-agent console [--server ...]                        打开管理控制台\n  \
         rdesk-agent desktop                                       桌面版：后台运行并在浏览器打开本机界面（不带参数双击运行同此）\n  \
         rdesk-agent status [--status-port 47800]                  查看本机实时远程状态（也可浏览器打开 http://127.0.0.1:47800/）\n  \
         rdesk-agent server -agent-token 令牌 -admin-pass 密码 ...  运行服务端（-h 查看参数）\n  \
         rdesk-agent version"
    );
    std::process::exit(2);
}

/// 去掉带值参数（如 --join 码）
fn without_args(args: &[String], drop: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if drop.contains(&a.as_str()) {
            it.next();
        } else {
            out.push(a.clone());
        }
    }
    out
}

/// Agent 子命令入口（run/install/uninstall/console）。
pub async fn run(cmd: &str, rest: Vec<String>) {
    let mut cfg = parse_args(&rest);
    let mut desktop_mode = false;
    let mut rest = rest;
    // --join：用加入码换取域设备注册令牌；安装时把服务参数改写成 --server/--token（服务重启不会重复消耗加入码）
    if !cfg.join.is_empty() && matches!(cmd, "run" | "install") {
        let (link, code) = desktop::parse_join(&cfg.join).unwrap_or_else(|e| {
            eprintln!("{e:#}");
            std::process::exit(2);
        });
        let server = match link {
            Some(s) => s,
            None if cfg.server_set => desktop::normalize_server(&cfg.server).unwrap_or_else(|e| {
                eprintln!("{e:#}");
                std::process::exit(2);
            }),
            None => desktop::DEFAULT_SERVER.to_string(),
        };
        match desktop::redeem_join(&server, &code).await {
            Ok(j) => {
                println!("已加入「{}」（服务器 {server}）", if j.name.is_empty() { &j.domain } else { &j.name });
                cfg.server = server.clone();
                cfg.token = j.token.clone();
                rest = without_args(&rest, &["--join", "--server", "--token"]);
                rest.extend(["--server".to_string(), server, "--token".to_string(), j.token]);
            }
            Err(e) => {
                eprintln!("加入失败：{e:#}");
                std::process::exit(1);
            }
        }
    }

    match cmd {
        "run" => {}
        // macOS 登录窗口助手：sudo rdesk-agent install --login-window [--server ... --token ...]
        "install" if cfg.login_window => {
            if let Err(e) = service::install_login_window(&rest, &cfg.for_user) {
                eprintln!("安装失败：{e:#}");
                std::process::exit(1);
            }
            return;
        }
        "uninstall" if cfg.login_window => {
            if let Err(e) = service::uninstall_login_window() {
                eprintln!("卸载失败：{e:#}");
                std::process::exit(1);
            }
            return;
        }
        "install" => {
            if cfg.token.is_empty() {
                eprintln!("安装需要 --server 和 --token（或 --join 加入码）");
                std::process::exit(2);
            }
            if let Err(e) = service::install(&rest) {
                eprintln!("安装失败：{e:#}");
                std::process::exit(1);
            }
            return;
        }
        "uninstall" => {
            if let Err(e) = service::uninstall() {
                eprintln!("卸载失败：{e:#}");
                std::process::exit(1);
            }
            return;
        }
        "console" => {
            if let Err(e) = service::open_console(cfg.server.split(',').next().unwrap_or("").trim()) {
                eprintln!("{e:#}");
                std::process::exit(1);
            }
            return;
        }
        "status" => {
            if let Err(e) = status::print(cfg.status_port).await {
                eprintln!("{e}");
                std::process::exit(1);
            }
            return;
        }
        "desktop" => {
            // 已在运行：再次点图标 = 打开界面
            if desktop::already_running(cfg.status_port).await {
                if !cfg.background && !cfg.no_open {
                    desktop::open_url(&format!("http://127.0.0.1:{}/", cfg.status_port));
                }
                return;
            }
            if !cfg.background {
                let extra: Vec<String> = if cfg.status_port != status::DEFAULT_PORT {
                    vec!["--status-port".into(), cfg.status_port.to_string()]
                } else {
                    vec![]
                };
                match desktop::spawn_background(&extra, !cfg.no_open) {
                    Ok(()) => {
                        println!("rdesk 已在后台运行，界面：http://127.0.0.1:{}/（日志：{}）", cfg.status_port, service::log_file().display());
                        return;
                    }
                    // 放不到后台就留在前台运行
                    Err(e) => {
                        eprintln!("{e:#}，改为前台运行");
                        cfg.open = !cfg.no_open;
                    }
                }
            }
            desktop_mode = true;
        }
        _ => usage(),
    }

    // 登录窗口助手没给 --token 时跟随用户桌面版的设置（desktop.json，由 RDESK_DESKTOP_CONFIG 指定）
    let follow_desktop = cfg.login_window && cfg.token.is_empty();
    if !desktop_mode && !follow_desktop && cfg.token.is_empty() {
        eprintln!("缺少 --token（或环境变量 RDESK_AGENT_TOKEN）");
        usage();
    }
    #[cfg(windows)]
    if cfg.background {
        service::detach_console();
    }

    // Windows：设为按显示器 DPI 感知，采集与鼠标坐标都用物理像素（多显示器、缩放不同时也一致）
    #[cfg(windows)]
    let _ = enigo::set_dpi_awareness();
    // 探测桌面：有桌面才提供远程桌面，否则只提供远程 Shell
    match capture::probe() {
        Ok(()) => {
            cfg.desktop = true;
            println!("能力：远程桌面 + 远程 Shell");
        }
        Err(e) => println!("能力：仅远程 Shell（无可用桌面：{e}）"),
    }

    cfg.os_version = stats::os_version();
    let state_path = service::state_path(cfg.id_explicit.then_some(cfg.id.as_str()));
    let mut dev = DeviceState::load(&state_path);
    println!("设备身份文件：{}", state_path.display());
    let local = Arc::new(std::sync::Mutex::new(Local {
        server: cfg.server.clone(),
        // 连上服务器前先显示上次分配的数字 ID
        id: id_hint(&dev, "", &candidates(&cfg.server, &dev)),
        cert: dev.cert.as_ref().and_then(CertState::view),
        lan: cfg.lan.then(lan::Lan::new),
        pw: Some(Arc::new(pwauth::Pw::load(Some(state_path.with_file_name("pw.json"))))),
        host: cfg.id.clone(),
        name: cfg.name.clone(),
        desktop: cfg.desktop,
        os_version: cfg.os_version.clone(),
        access: cfg.access.as_str(),
        ..Default::default()
    }));
    let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
    // macOS：装了登录窗口助手后，只有屏幕前的会话（登录窗口里的助手，或已登录的用户）连服务器，
    // 同一台设备不会有两个会话同时在线、互相顶替
    let console_guard = cfg!(target_os = "macos") && (cfg.login_window || loginwindow::installed());
    if console_guard {
        println!("登录窗口切换：只在本会话位于屏幕前时连接服务器");
        let tx = ctl_tx.clone();
        tokio::spawn(async move {
            let mut was = loginwindow::on_console();
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let now = loginwindow::on_console();
                if was && !now && tx.send(status::Ctl::Yield).is_err() {
                    return;
                }
                was = now;
            }
        });
    }
    status::spawn(cfg.status_port, local.clone(), ctl_tx, desktop_mode, cfg.open);
    // 局域网发现：用上次保存的设备证书先开始，连上服务器拿到新证书后更新
    if let Some(l) = local.lock().unwrap().lan.clone() {
        if let Some(i) = dev.cert.as_ref().and_then(|c| c.identity(&dev.key, &cfg.name, lan_info(&cfg))) {
            l.set_identity(i);
        }
        lan::spawn(l);
    }
    println!("被控策略：{}", match cfg.access { Access::Auto => "自动允许（有人连接时通知）", Access::Ask => "每次需本机确认", Access::Deny => "禁止远程控制" });

    let input_tx = spawn_input();
    let clip_out = Arc::new(std::sync::Mutex::new(None));
    let clip = Clip { h: clipboard::spawn(clip_out.clone(), input_tx.clone()), cursor: cursor::spawn(clip_out.clone()), out: clip_out };
    // 同域设备直连控制：被控策略可能在桌面版里改，所以每次连服务器前同步一次
    let direct_cfg = Arc::new(std::sync::Mutex::new(cfg.clone()));
    let direct_tx = local.lock().unwrap().lan.clone().map(|l| {
        let (tx, rx) = mpsc::unbounded_channel();
        spawn_direct(rx, direct_cfg.clone(), input_tx.clone(), clip.clone(), local.clone());
        (l, tx)
    });
    let mut backoff = 1u64;
    let host_name = cfg.name.clone();
    loop {
        if console_guard && !loginwindow::on_console() {
            local.lock().unwrap().last_error = if cfg.login_window {
                "已有用户登录，由该用户的 rdesk 负责远程".into()
            } else {
                "屏幕已切到登录窗口或其他用户，暂由登录窗口助手负责远程".into()
            };
            println!("本会话不在屏幕前，暂停连接");
            while !loginwindow::on_console() {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    c = ctl_rx.recv() => if c.is_none() { return },
                }
            }
            local.lock().unwrap().last_error.clear();
            println!("本会话回到屏幕前，重新连接");
            continue;
        }
        // 桌面版：每次连接前读一次本机页面保存的设置；还没设置时等用户在本机页面填写
        if desktop_mode || follow_desktop {
            let s = desktop::load();
            cfg.server = s.server.clone();
            cfg.token = s.token.clone();
            cfg.name = if s.name.trim().is_empty() { host_name.clone() } else { s.name.trim().to_string() };
            cfg.access = Access::parse(&s.access).unwrap_or(Access::Auto);
            {
                let mut l = local.lock().unwrap();
                l.server = cfg.server.clone();
                l.name = cfg.name.clone();
                l.access = cfg.access.as_str();
                l.id = id_hint(&dev, "", &candidates(&cfg.server, &dev));
                if !s.configured() {
                    l.last_error = "尚未设置服务器地址和设备注册令牌".into();
                }
            }
            if !s.configured() && follow_desktop {
                eprintln!("用户的 rdesk 还没有设置服务器（{}），30 秒后再看", desktop::settings_path().display());
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
            if !s.configured() {
                println!("等待在本机页面 http://127.0.0.1:{}/ 填写服务器设置…", cfg.status_port);
                loop {
                    match ctl_rx.recv().await {
                        Some(status::Ctl::Reload) => break,
                        Some(_) => {}
                        None => return,
                    }
                }
                continue;
            }
        }
        *direct_cfg.lock().unwrap() = cfg.clone();
        if let Some((l, tx)) = &direct_tx {
            l.set_direct(direct_access(cfg.access).map(|_| tx.clone()));
        }
        // 依次尝试各台服务器（多台时最快的在前），连上一台就用它；断开后重新选
        let cands = order_by_latency(candidates(&cfg.server, &dev)).await;
        let mut conn = None;
        for srv in &cands {
            let hint = id_hint(&dev, srv, &cands);
            match connect(&cfg, srv, &hint, &dev).await {
                Ok(ws) => {
                    conn = Some((srv.clone(), ws));
                    break;
                }
                Err(e) => {
                    eprintln!("连接 {srv} 失败：{e:#}");
                    local.lock().unwrap().last_error = format!("{e}");
                }
            }
        }
        match conn {
            Some((srv, ws)) => match session(&cfg, &srv, ws, &input_tx, &clip, &mut ctl_rx, &local, &mut dev, &state_path, None).await {
                Ok(()) => { eprintln!("连接关闭"); backoff = 1; }
                Err(e) => eprintln!("连接错误：{e:#}"),
            },
            None if cands.len() > 1 => eprintln!("{} 台服务器都连不上", cands.len()),
            None => {}
        }
        clip.h.watch.store(false, Ordering::Relaxed);
        clip.cursor.store(false, Ordering::Relaxed);
        eprintln!("{backoff}s 后重连…");
        // 等待重连期间修改了设置：立即按新设置重连
        let sleep = tokio::time::sleep(Duration::from_secs(backoff));
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                c = ctl_rx.recv() => match c {
                    Some(status::Ctl::Reload) => { backoff = 0; break; }
                    Some(_) => {}
                    None => return,
                },
            }
        }
        backoff = (backoff * 2).clamp(1, 60);
    }
}

#[cfg(test)]
mod join_args_tests {
    #[test]
    fn join_args_are_rewritten() {
        let a: Vec<String> = ["--join", "K7QM-48TZ", "--name", "pc", "--server", "ws://x"].iter().map(|s| s.to_string()).collect();
        assert_eq!(super::without_args(&a, &["--join", "--server", "--token"]), vec!["--name", "pc"]);
    }
}
