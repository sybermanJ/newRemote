//! 远程会话的实时统计：编码线程、网络线程写入，会话循环每秒汇总一次，
//! 以 `agent_stats` 发给查看端，同时更新本机状态页（见 status.rs）。
//! 只上报真实测到的数据；测不到的字段留空（null），由界面显示“—”。

use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 编码器信息：当前只有 OpenH264 软件编码（硬件编码在路线图第 6 项）。
pub const ENCODER: &str = "OpenH264";
pub const CODEC: &str = "H.264";
pub const PROFILE: &str = "Constrained Baseline";

#[derive(Default)]
struct Inner {
    frames: u64,
    bytes: u64,
    capture: Duration,
    encode: Duration,
    width: u32,
    height: u32,
    rtt: Option<Duration>,
    loss: Option<f32>,
    local: Option<SocketAddr>,
    remote: Option<SocketAddr>,
    connected: bool,
}

/// 一路画面推流（WebRTC 或 JPEG）的统计。
#[derive(Default)]
pub struct StreamStats {
    inner: Mutex<Inner>,
}

impl StreamStats {
    /// 编码线程每出一帧调用一次。
    pub fn frame(
        &self,
        bytes: usize,
        capture: Duration,
        encode: Duration,
        width: u32,
        height: u32,
    ) {
        let mut s = self.inner.lock().unwrap();
        s.frames += 1;
        s.bytes += bytes as u64;
        s.capture += capture;
        s.encode += encode;
        (s.width, s.height) = (width, height);
    }

    /// 网络线程（str0m PeerStats，约每秒一次）调用。
    pub fn net(
        &self,
        rtt: Option<Duration>,
        loss: Option<f32>,
        local: Option<SocketAddr>,
        remote: Option<SocketAddr>,
    ) {
        let mut s = self.inner.lock().unwrap();
        if rtt.is_some() {
            s.rtt = rtt;
        }
        if loss.is_some() {
            s.loss = loss;
        }
        if local.is_some() {
            (s.local, s.remote) = (local, remote);
        }
    }

    pub fn set_connected(&self, v: bool) {
        self.inner.lock().unwrap().connected = v;
    }

    /// 取出最近 dt 内的统计（帧率、码率、平均采集/编码耗时）并清零计数。
    pub fn take(&self, dt: Duration) -> Value {
        let mut s = self.inner.lock().unwrap();
        let secs = dt.as_secs_f64().max(0.001);
        let n = s.frames;
        let avg = |d: Duration| (n > 0).then(|| round1(d.as_secs_f64() * 1000.0 / n as f64));
        let v = json!({
            "fps": round1(n as f64 / secs),
            "kbps": (s.bytes as f64 * 8.0 / 1000.0 / secs).round(),
            "capture_ms": avg(s.capture),
            "encode_ms": avg(s.encode),
            "width": (s.width > 0).then_some(s.width),
            "height": (s.height > 0).then_some(s.height),
            "rtt_ms": s.rtt.map(|d| round1(d.as_secs_f64() * 1000.0)),
            "loss": s.loss.map(|l| round1(l as f64 * 100.0)),
            "local": s.local.map(|a| a.to_string()),
            "remote": s.remote.map(|a| a.to_string()),
            "connected": s.connected,
        });
        s.frames = 0;
        s.bytes = 0;
        s.capture = Duration::ZERO;
        s.encode = Duration::ZERO;
        v
    }
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// 本机系统版本，例如 “macOS 15.2”“Debian GNU/Linux 13 (trixie)”“Windows 10.0.26100”。
/// 只读系统自带文件/命令，不引入依赖；取不到时退回 OS 名称。
pub fn os_version() -> String {
    let fallback = std::env::consts::OS.to_string();
    #[cfg(target_os = "linux")]
    {
        if let Ok(s) = std::fs::read_to_string("/etc/os-release") {
            for line in s.lines() {
                if let Some(v) = line.strip_prefix("PRETTY_NAME=") {
                    return v.trim_matches('"').to_string();
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(o) = std::process::Command::new("sw_vers")
            .arg("-productVersion")
            .output()
        {
            let v = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if !v.is_empty() {
                return format!("macOS {v}");
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // ver 输出形如 “Microsoft Windows [版本 10.0.26100.2605]”；不弹出窗口
        if let Ok(o) = std::process::Command::new("cmd")
            .args(["/C", "ver"])
            .creation_flags(0x0800_0000)
            .output()
        {
            let s = String::from_utf8_lossy(&o.stdout);
            if let Some(v) = s.split(|c| c == '[' || c == ']').nth(1) {
                if let Some(num) = v.split_whitespace().last() {
                    return format!("Windows {num}");
                }
            }
        }
    }
    fallback
}

/// 会话静态信息：版本、系统、编码与采集方式。每次上报都附带，查看端无需另外请求。
pub fn agent_info(os_version: &str) -> Value {
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "os_version": os_version,
        "encoder": ENCODER,
        "hw_encode": false,
        "codec": CODEC,
        "profile": PROFILE,
        "capture": crate::capture::method(),
    })
}

/// 本机状态页的数据：服务器连接、当前控制端、各路画面的最新统计。
#[derive(Default)]
pub struct Local {
    pub server: String,
    pub id: String,   // 服务器分配的数字设备 ID（未分配时为空）
    pub host: String, // 机器 ID（默认主机名）
    pub name: String,
    pub desktop: bool,
    pub os_version: String,
    pub connected_since: Option<Instant>,
    pub last_error: String,
    /// 被控策略（auto/ask/deny），显示在本机状态页
    pub access: &'static str,
    /// 设备证书（指纹、域、到期时间）；旧版服务器不签发时为 None
    pub cert: Option<Value>,
    /// 局域网发现（--lan off 时为 None）
    pub lan: Option<std::sync::Arc<crate::lan::Lan>>,
    /// 设备 ID + 访问密码（临时/永久密码与锁定状态）
    pub pw: Option<std::sync::Arc<crate::pwauth::Pw>>,
    /// 服务端通知的控制端：vid → (用户, IP, 连接时间)
    pub viewers: Vec<(String, String, String, Instant)>,
    /// sid → 本端统计（agent_stats）
    pub streams: Vec<(String, Value)>,
    /// sid → 查看端回报的统计（view_stats：浏览器测得的延时、帧率、丢包、解码）
    pub views: Vec<(String, Value, Instant)>,
}

impl Local {
    pub fn to_json(&self) -> Value {
        let now = Instant::now();
        let fresh = Duration::from_secs(6);
        json!({
            "server": self.server,
            "id": self.id,
            "host": self.host,
            "name": self.name,
            "desktop": self.desktop,
            "online": self.connected_since.is_some(),
            "online_secs": self.connected_since.map(|t| (now - t).as_secs()),
            "last_error": self.last_error,
            "access": self.access,
            "cert": self.cert,
            "lan": self.lan.as_ref().map(|l| l.to_json()),
            "pw": self.pw.as_ref().map(|p| p.view()),
            // macOS 刚授权“辅助功能”时也立即显示可用（下一次控制操作时会真正初始化）
            "input_ok": crate::input::AVAILABLE.load(std::sync::atomic::Ordering::Relaxed)
                || crate::perm::status().map(|(a, _)| a).unwrap_or(false),
            "perm": crate::perm::status().map(|(a, s)| json!({"accessibility": a, "screen": s})),
            // macOS：登录窗口助手（登录界面也能远程）是否已安装
            "login_window": cfg!(target_os = "macos").then(|| json!({"installed": crate::loginwindow::installed(), "stale": crate::loginwindow::stale()})),
            "input_error": crate::input::UNAVAILABLE_REASON.lock().unwrap().clone(),
            "info": agent_info(&self.os_version),
            "viewers": self.viewers.iter().map(|(vid, user, ip, since)| json!({
                "vid": vid, "user": user, "ip": ip, "secs": (now - *since).as_secs(),
            })).collect::<Vec<_>>(),
            "streams": self.streams.iter().map(|(sid, v)| {
                let view = self.views.iter().find(|(s, _, t)| s == sid && now - *t < fresh).map(|(_, v, _)| v.clone());
                json!({"sid": sid, "agent": v, "view": view})
            }).collect::<Vec<_>>(),
        })
    }
}
