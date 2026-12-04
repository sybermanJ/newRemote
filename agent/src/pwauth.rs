//! 设备 ID + 访问密码：不同域、不同令牌、不同城市的设备之间，凭对方的数字 ID 和访问密码连接。
//!
//! 三种模式（2026-12-03 Micky 确认）：超管模式（域内成员直连本域设备，免密，即原有方式）、
//! 临时协作（临时密码，默认开启，每次密码会话结束后自动换新）、长期协作（永久密码，本机用户自己设置）。
//!
//! 密码不出本机：查看端客户端与被控端 Agent 用 SPAKE2（口令认证密钥交换）互相证明知道密码，
//! 服务器只转发交换的公开值，既拿不到密码，也无法据此离线穷举。被控端只保存加盐派生值（pw.json）。
//!
//! 消息（经服务器 /ws/pview 转发，aid 由服务器分配）：
//!   服务器 → Agent  pw_hello{aid, ip}
//!   Agent → 查看端  pw_salt{aid, salt}
//!   查看端 → Agent  pw_a{a1, a2}          两路 SPAKE2：1 = 临时密码，2 = 永久密码
//!   Agent → 查看端  pw_b{aid, b1, b2}
//!   查看端 → Agent  pw_confirm{c1, c2}    c = HMAC(K, "viewer"|aid)
//!   Agent → 查看端  pw_ok{aid, kind, c}  c = HMAC(K, "agent"|aid)，查看端据此确认对方也知道密码
//!                  或 pw_fail{aid, msg}
//! 未开启的临时密码、未设置的永久密码用随机值代替（对方无法分辨是否设置）。
//!
//! 防暴力破解（被控端）：同一来源 IP 连错 5 次锁 1 分钟，之后每错一次锁定时间翻倍（最长 1 小时）；
//! 1 小时内累计错 20 次 → 换新临时密码并暂停密码连接 10 分钟。服务器另按来源 IP 限速。

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const ID_VIEWER: &[u8] = b"rdesk-pw-viewer";
const ID_AGENT: &[u8] = b"rdesk-pw-agent";
/// 临时密码字符：去掉容易看错的 0/O、1/I/L
const TEMP_CHARS: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
pub const TEMP_LEN: usize = 6;
pub const PERM_MIN: usize = 8;

const IP_FREE_FAILS: u32 = 5;
const IP_LOCK: Duration = Duration::from_secs(60);
const IP_LOCK_MAX: Duration = Duration::from_secs(3600);
const GLOBAL_WINDOW: Duration = Duration::from_secs(3600);
const GLOBAL_FAILS: usize = 20;
const GLOBAL_PAUSE: Duration = Duration::from_secs(600);

/// 哪种密码认证通过的。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Temp,
    Perm,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Temp => "temp",
            Kind::Perm => "perm",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Kind::Temp => "临时密码",
            Kind::Perm => "永久密码",
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PwFile {
    /// 本机随机盐（派生密码密钥用）
    salt: String,
    /// 是否允许用临时密码连接（默认开启）
    #[serde(default = "yes")]
    temp_on: bool,
    /// 永久密码的派生值（base64url）；为空表示未设置
    #[serde(default)]
    perm: String,
}

fn yes() -> bool {
    true
}

struct Inner {
    file: PwFile,
    temp: String,
    /// 来源 IP → (连续失败次数, 锁定到)
    ips: HashMap<String, (u32, Option<Instant>)>,
    recent: Vec<Instant>,
    paused: Option<Instant>,
}

/// 本机的访问密码设置与防暴力破解状态（本机页面与会话循环共用）。
pub struct Pw {
    inner: Mutex<Inner>,
    path: Option<PathBuf>,
}

fn rand_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::getrandom(&mut b).expect("系统随机数不可用");
    b
}

fn new_temp() -> String {
    rand_bytes::<TEMP_LEN>()
        .iter()
        .map(|b| TEMP_CHARS[*b as usize % TEMP_CHARS.len()] as char)
        .collect()
}

/// 临时密码不分大小写，忽略空格和短横；永久密码只去掉首尾空白。
fn norm_temp(pw: &str) -> String {
    pw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_uppercase()
}

fn norm_perm(pw: &str) -> String {
    pw.trim().to_string()
}

/// 密码 → SPAKE2 用的口令（加盐 SHA-256；服务器看不到，只用于本机保存不留明文）。
fn derive(salt: &str, pw: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"rdesk-pw-v1\0");
    h.update(salt.as_bytes());
    h.update(b"\0");
    h.update(pw.as_bytes());
    h.finalize().into()
}

fn mac(key: &[u8], role: &str, aid: u64) -> String {
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC 接受任意长度密钥");
    m.update(role.as_bytes());
    m.update(b"|");
    m.update(aid.to_string().as_bytes());
    B64.encode(m.finalize().into_bytes())
}

fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

impl Pw {
    /// 读取（或新建）pw.json；path 为 None 时只在内存中（测试用）。临时密码每次启动重新生成。
    pub fn load(path: Option<PathBuf>) -> Self {
        let file = path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice::<PwFile>(&b).ok())
            .filter(|f| f.salt.len() >= 16);
        let fresh = file.is_none();
        let file = file.unwrap_or_else(|| PwFile {
            salt: B64.encode(rand_bytes::<16>()),
            temp_on: true,
            perm: String::new(),
        });
        let pw = Pw {
            inner: Mutex::new(Inner {
                file,
                temp: new_temp(),
                ips: HashMap::new(),
                recent: Vec::new(),
                paused: None,
            }),
            path,
        };
        if fresh {
            pw.save(&pw.inner.lock().unwrap().file);
        }
        pw
    }

    fn save(&self, f: &PwFile) {
        let Some(path) = &self.path else { return };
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
            o.open(path)?
                .write_all(&serde_json::to_vec_pretty(f).unwrap_or_default())?;
            crate::loginwindow::inherit_owner(path);
            Ok(())
        };
        if let Err(e) = write() {
            eprintln!("保存访问密码设置 {} 失败：{e}", path.display());
        }
    }

    /// 本机页面显示用。
    pub fn view(&self) -> serde_json::Value {
        let i = self.inner.lock().unwrap();
        let paused = i
            .paused
            .and_then(|t| t.checked_duration_since(Instant::now()))
            .map(|d| d.as_secs() + 1);
        serde_json::json!({
            "temp": i.temp, "temp_on": i.file.temp_on, "perm_set": !i.file.perm.is_empty(), "paused_secs": paused,
        })
    }

    #[cfg(test)]
    pub fn temp(&self) -> String {
        self.inner.lock().unwrap().temp.clone()
    }

    pub fn refresh_temp(&self) {
        self.inner.lock().unwrap().temp = new_temp();
    }

    pub fn set_temp_on(&self, on: bool) {
        let mut i = self.inner.lock().unwrap();
        i.file.temp_on = on;
        self.save(&i.file);
    }

    /// 设置永久密码；None 或空串为清除。
    pub fn set_perm(&self, pw: Option<&str>) -> Result<(), String> {
        let mut i = self.inner.lock().unwrap();
        match pw.map(norm_perm).filter(|p| !p.is_empty()) {
            None => i.file.perm.clear(),
            Some(p) => {
                if p.chars().count() < PERM_MIN {
                    return Err(format!("永久密码至少 {PERM_MIN} 位"));
                }
                if p.len() > 128 || p.chars().any(|c| c.is_control()) {
                    return Err("永久密码太长或含有不可见字符".into());
                }
                i.file.perm = B64.encode(derive(&i.file.salt, &p));
            }
        }
        self.save(&i.file);
        Ok(())
    }

    /// 来源 IP 现在能不能试密码；不能时返回提示。
    fn check(&self, ip: &str) -> Result<(), String> {
        let mut i = self.inner.lock().unwrap();
        let now = Instant::now();
        if let Some(t) = i.paused {
            if t > now {
                return Err(format!(
                    "密码错误次数过多，对方已暂停密码连接，请 {} 分钟后再试",
                    (t - now).as_secs() / 60 + 1
                ));
            }
            i.paused = None;
        }
        if let Some((_, Some(t))) = i.ips.get(ip) {
            if *t > now {
                return Err(format!(
                    "密码错误次数过多，请 {} 秒后再试",
                    (*t - now).as_secs() + 1
                ));
            }
        }
        Ok(())
    }

    fn fail(&self, ip: &str) {
        let mut i = self.inner.lock().unwrap();
        let now = Instant::now();
        if i.ips.len() > 4096 {
            i.ips.retain(|_, (_, t)| t.is_some_and(|t| t > now));
        }
        let e = i.ips.entry(ip.to_string()).or_insert((0, None));
        e.0 += 1;
        if e.0 >= IP_FREE_FAILS {
            let lock = IP_LOCK
                .saturating_mul(1 << (e.0 - IP_FREE_FAILS).min(10))
                .min(IP_LOCK_MAX);
            e.1 = Some(now + lock);
        }
        i.recent.retain(|t| now.duration_since(*t) < GLOBAL_WINDOW);
        i.recent.push(now);
        if i.recent.len() >= GLOBAL_FAILS {
            println!(
                "访问密码 1 小时内错误 {} 次：已换新临时密码，暂停密码连接 {} 分钟",
                i.recent.len(),
                GLOBAL_PAUSE.as_secs() / 60
            );
            i.recent.clear();
            i.temp = new_temp();
            i.paused = Some(now + GLOBAL_PAUSE);
        }
    }

    fn ok(&self, ip: &str) {
        self.inner.lock().unwrap().ips.remove(ip);
    }

    /// 两路 SPAKE2 用的口令：(临时, 永久)；未开启/未设置的用随机值。
    fn keys(&self) -> (String, [u8; 32], [u8; 32]) {
        let i = self.inner.lock().unwrap();
        let temp = if i.file.temp_on {
            derive(&i.file.salt, &norm_temp(&i.temp))
        } else {
            rand_bytes()
        };
        let perm = B64
            .decode(&i.file.perm)
            .ok()
            .and_then(|b| <[u8; 32]>::try_from(b).ok())
            .unwrap_or_else(rand_bytes);
        (i.file.salt.clone(), temp, perm)
    }
}

struct Pending {
    ip: String,
    at: Instant,
    keys: Option<[Vec<u8>; 2]>,
}

/// 被控端一侧：处理服务器转来的 pw_* 消息（每个服务器会话一个）。
#[derive(Default)]
pub struct Responder {
    pend: HashMap<u64, Pending>,
}

impl Responder {
    /// 处理一条 pw_* 消息，返回要发回服务器的应答，以及认证通过时的 (aid, 密码种类)。
    pub fn handle(
        &mut self,
        pw: &Pw,
        v: &serde_json::Value,
    ) -> (Option<serde_json::Value>, Option<(u64, Kind)>) {
        let Some(aid) = v["aid"].as_u64() else {
            return (None, None);
        };
        self.pend
            .retain(|_, p| p.at.elapsed() < Duration::from_secs(60));
        let s = |k: &str| v[k].as_str().unwrap_or("");
        let fail = |msg: &str| serde_json::json!({"type": "pw_fail", "aid": aid, "msg": msg});
        match s("type") {
            "pw_hello" => {
                let ip: String = s("ip").chars().take(64).collect();
                if let Err(e) = pw.check(&ip) {
                    return (Some(fail(&e)), None);
                }
                if self.pend.len() >= 16 {
                    return (Some(fail("对方设备正忙，请稍后再试")), None);
                }
                self.pend.insert(
                    aid,
                    Pending {
                        ip,
                        at: Instant::now(),
                        keys: None,
                    },
                );
                let (salt, _, _) = pw.keys();
                (
                    Some(serde_json::json!({"type": "pw_salt", "aid": aid, "salt": salt})),
                    None,
                )
            }
            "pw_a" => {
                let Some(p) = self.pend.get_mut(&aid).filter(|p| p.keys.is_none()) else {
                    return (None, None);
                };
                let (_, kt, kp) = pw.keys();
                let mut out = Vec::new();
                let mut keys = Vec::new();
                for (k, a) in [(kt, s("a1")), (kp, s("a2"))] {
                    let (st, b) = Spake2::<Ed25519Group>::start_b(
                        &Password::new(k),
                        &Identity::new(ID_VIEWER),
                        &Identity::new(ID_AGENT),
                    );
                    match B64.decode(a).ok().and_then(|a| st.finish(&a).ok()) {
                        Some(key) => keys.push(key),
                        None => {
                            self.pend.remove(&aid);
                            return (Some(fail("认证消息格式错误")), None);
                        }
                    }
                    out.push(B64.encode(b));
                }
                p.keys = Some([keys.remove(0), keys.remove(0)]);
                (
                    Some(
                        serde_json::json!({"type": "pw_b", "aid": aid, "b1": out[0], "b2": out[1]}),
                    ),
                    None,
                )
            }
            "pw_confirm" => {
                let Some(p) = self.pend.remove(&aid) else {
                    return (None, None);
                };
                let Some([k1, k2]) = p.keys else {
                    return (Some(fail("认证顺序错误")), None);
                };
                let kind = if ct_eq(s("c1"), &mac(&k1, "viewer", aid)) {
                    Some((Kind::Temp, k1))
                } else if ct_eq(s("c2"), &mac(&k2, "viewer", aid)) {
                    Some((Kind::Perm, k2))
                } else {
                    None
                };
                match kind {
                    Some((kind, k)) => {
                        pw.ok(&p.ip);
                        println!("访问密码认证通过（{}，来自 {}）", kind.label(), p.ip);
                        let ok = serde_json::json!({"type": "pw_ok", "aid": aid, "kind": kind.as_str(), "c": mac(&k, "agent", aid)});
                        (Some(ok), Some((aid, kind)))
                    }
                    None => {
                        pw.fail(&p.ip);
                        println!("访问密码错误（来自 {}）", p.ip);
                        (Some(fail("ID 或密码错误")), None)
                    }
                }
            }
            _ => (None, None),
        }
    }
}

/// 查看端一侧的认证状态机（与传输无关，便于测试）。
pub struct Initiator {
    pw: String,
    aid: u64,
    st: Option<[Spake2<Ed25519Group>; 2]>,
    keys: Option<[Vec<u8>; 2]>,
}

/// 查看端收到一条消息后的下一步。
pub enum Step {
    Send(serde_json::Value),
    Done(Kind),
    Wait,
}

impl Initiator {
    pub fn new(pw: &str) -> Self {
        Initiator {
            pw: pw.to_string(),
            aid: 0,
            st: None,
            keys: None,
        }
    }

    pub fn on(&mut self, v: &serde_json::Value) -> Result<Step, String> {
        let s = |k: &str| v[k].as_str().unwrap_or("");
        match s("type") {
            "pw_salt" => {
                self.aid = v["aid"].as_u64().unwrap_or(0);
                let salt = s("salt");
                let (s1, a1) = Spake2::<Ed25519Group>::start_a(
                    &Password::new(derive(salt, &norm_temp(&self.pw))),
                    &Identity::new(ID_VIEWER),
                    &Identity::new(ID_AGENT),
                );
                let (s2, a2) = Spake2::<Ed25519Group>::start_a(
                    &Password::new(derive(salt, &norm_perm(&self.pw))),
                    &Identity::new(ID_VIEWER),
                    &Identity::new(ID_AGENT),
                );
                self.st = Some([s1, s2]);
                Ok(Step::Send(
                    serde_json::json!({"type": "pw_a", "a1": B64.encode(a1), "a2": B64.encode(a2)}),
                ))
            }
            "pw_b" => {
                let [s1, s2] = self.st.take().ok_or("认证顺序错误")?;
                let dec = |k: &str| B64.decode(s(k)).map_err(|_| "认证消息格式错误".to_string());
                let k1 = s1.finish(&dec("b1")?).map_err(|_| "认证消息格式错误")?;
                let k2 = s2.finish(&dec("b2")?).map_err(|_| "认证消息格式错误")?;
                let msg = serde_json::json!({"type": "pw_confirm", "c1": mac(&k1, "viewer", self.aid), "c2": mac(&k2, "viewer", self.aid)});
                self.keys = Some([k1, k2]);
                Ok(Step::Send(msg))
            }
            "pw_ok" => {
                let [k1, k2] = self.keys.as_ref().ok_or("认证顺序错误")?;
                let (kind, k) = if s("kind") == "perm" {
                    (Kind::Perm, k2)
                } else {
                    (Kind::Temp, k1)
                };
                // 对方也要证明知道密码：防止服务器冒充被控端
                if !ct_eq(s("c"), &mac(k, "agent", self.aid)) {
                    return Err("对方设备身份校验失败".into());
                }
                Ok(Step::Done(kind))
            }
            "pw_fail" => Err(non_empty(s("msg"), "ID 或密码错误")),
            "error" => Err(match s("msg") {
                "device offline" => "对方不在线，或设备 ID 不存在".to_string(),
                m => non_empty(m, "连接失败"),
            }),
            _ => Ok(Step::Wait),
        }
    }
}

fn non_empty(s: &str, d: &str) -> String {
    if s.is_empty() {
        d.to_string()
    } else {
        s.to_string()
    }
}

pub type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// 认证通过的连接。
pub struct Dialed {
    pub ws: Ws,
    pub kind: Kind,
    /// 服务器给的 STUN/TURN（WebRTC 用）
    pub ice: serde_json::Value,
}

/// 查看端：经服务器 server 用设备 ID + 访问密码连接对方设备。认证通过后返回的连接与普通查看会话相同
/// （服务器随后发 session_info，之后照常转发画面、键鼠、终端消息）。name 为本机名，显示给对方。
pub async fn dial(server: &str, id: &str, pw: &str, name: &str) -> Result<Dialed, String> {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let url = format!(
        "{}/ws/pview?id={}&name={}",
        server.trim_end_matches('/'),
        crate::agent::enc(id),
        crate::agent::enc(name)
    );
    let (mut ws, _) = tokio::time::timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async(url),
    )
    .await
    .map_err(|_| "连接服务器超时".to_string())?
    .map_err(|e| match e {
        tokio_tungstenite::tungstenite::Error::Http(r) if r.status() == 429 => {
            "尝试次数过多，请稍后再试".to_string()
        }
        tokio_tungstenite::tungstenite::Error::Http(r) if r.status() == 404 => {
            "服务器版本较旧，不支持设备 ID + 密码连接".to_string()
        }
        e => format!("连接服务器失败：{e}"),
    })?;
    let mut ini = Initiator::new(pw);
    let mut ice = serde_json::json!([]);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let m = tokio::time::timeout_at(deadline, ws.next())
            .await
            .map_err(|_| "认证超时".to_string())?;
        let t = match m {
            Some(Ok(Message::Text(t))) => t,
            Some(Ok(Message::Close(_))) | None => return Err("连接被关闭".into()),
            Some(Err(e)) => return Err(format!("连接错误：{e}")),
            _ => continue,
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) else {
            continue;
        };
        if v["type"] == "ice" {
            ice = v["iceServers"].clone();
            continue;
        }
        match ini.on(&v)? {
            Step::Send(m) => ws
                .send(Message::Text(m.to_string()))
                .await
                .map_err(|e| format!("连接错误：{e}"))?,
            Step::Done(kind) => return Ok(Dialed { ws, kind, ice }),
            Step::Wait => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 模拟服务器转发：查看端与被控端走完一次认证。
    fn run(pw: &Pw, typed: &str, ip: &str) -> Result<Kind, String> {
        let mut r = Responder::default();
        let mut ini = Initiator::new(typed);
        let aid = 7;
        let (m, _) = r.handle(
            pw,
            &serde_json::json!({"type": "pw_hello", "aid": aid, "ip": ip}),
        );
        let mut to_viewer = m.unwrap();
        loop {
            match ini.on(&to_viewer)? {
                Step::Done(k) => return Ok(k),
                Step::Wait => panic!("unexpected wait"),
                Step::Send(mut m) => {
                    m["aid"] = aid.into(); // 服务器填 aid
                    let (reply, granted) = r.handle(pw, &m);
                    if let Some((a, _)) = granted {
                        assert_eq!(a, aid);
                    }
                    to_viewer = reply.unwrap();
                }
            }
        }
    }

    #[test]
    fn temp_and_perm_passwords() {
        let pw = Pw::load(None);
        let t = pw.temp();
        assert_eq!(t.len(), TEMP_LEN);
        // 临时密码不分大小写、可带空格
        let typed = format!("{} {}", &t[..3].to_lowercase(), &t[3..]);
        assert_eq!(run(&pw, &typed, "1.1.1.1"), Ok(Kind::Temp));
        assert!(run(&pw, "WRONG1", "1.1.1.1").is_err());
        // 永久密码未设置：任何输入都不通过
        assert!(run(&pw, "", "1.1.1.2").is_err());
        assert!(pw.set_perm(Some("short")).is_err());
        pw.set_perm(Some("correct horse")).unwrap();
        assert_eq!(run(&pw, "correct horse", "1.1.1.3"), Ok(Kind::Perm));
        assert!(
            run(&pw, "Correct horse", "1.1.1.3").is_err(),
            "永久密码区分大小写"
        );
        // 关闭临时密码
        pw.set_temp_on(false);
        assert!(run(&pw, &t, "1.1.1.4").is_err());
        pw.set_temp_on(true);
        // 换新后旧临时密码失效
        pw.refresh_temp();
        assert!(pw.temp() == t || run(&pw, &t, "1.1.1.5").is_err());
        pw.set_perm(None).unwrap();
        assert!(run(&pw, "correct horse", "1.1.1.6").is_err());
    }

    #[test]
    fn lockout() {
        let pw = Pw::load(None);
        let t = pw.temp();
        for _ in 0..IP_FREE_FAILS {
            assert_eq!(
                run(&pw, "nope-nope", "9.9.9.9"),
                Err("ID 或密码错误".into())
            );
        }
        // 锁定期间正确密码也不行，别的来源不受影响
        assert!(run(&pw, &t, "9.9.9.9").unwrap_err().contains("次数过多"));
        assert_eq!(run(&pw, &t, "8.8.8.8"), Ok(Kind::Temp));
        // 全局：1 小时累计 20 次 → 换临时密码并暂停
        for n in 0..GLOBAL_FAILS {
            let _ = run(&pw, "nope-nope", &format!("10.0.0.{n}"));
        }
        assert_ne!(pw.temp(), t);
        assert!(pw.view()["paused_secs"].as_u64().is_some());
        assert!(run(&pw, &pw.temp(), "7.7.7.7")
            .unwrap_err()
            .contains("暂停"));
    }

    #[test]
    fn server_cannot_fake_agent() {
        // 冒充被控端的一方不知道密码：pw_ok 的校验值对不上
        let mut ini = Initiator::new("ABCDEF");
        let Step::Send(_) = ini
            .on(&serde_json::json!({"type": "pw_salt", "aid": 1, "salt": "s"}))
            .unwrap()
        else {
            panic!()
        };
        let (s1, b1) = Spake2::<Ed25519Group>::start_b(
            &Password::new(derive("s", "GUESS1")),
            &Identity::new(ID_VIEWER),
            &Identity::new(ID_AGENT),
        );
        let (_s2, b2) = Spake2::<Ed25519Group>::start_b(
            &Password::new(derive("s", "GUESS1")),
            &Identity::new(ID_VIEWER),
            &Identity::new(ID_AGENT),
        );
        let _ = s1;
        let Step::Send(_) = ini
            .on(&serde_json::json!({"type": "pw_b", "b1": B64.encode(b1), "b2": B64.encode(b2)}))
            .unwrap()
        else {
            panic!()
        };
        let r = ini.on(&serde_json::json!({"type": "pw_ok", "kind": "temp", "c": "x"}));
        assert!(r.is_err());
    }
}
