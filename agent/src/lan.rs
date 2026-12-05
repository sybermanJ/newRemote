//! 局域网发现：同一局域网里的本域设备互相发现、用设备证书互相确认身份，不经过服务器。
//!
//! - 广播：mDNS 服务 `_rdesk._tcp.local.`（实例名取自设备公钥指纹，TXT 只有 `v=1`，不暴露域名和设备 ID）。
//! - 握手：发现对方后连它的局域网端口（默认 TCP 47801，被占用时用随机端口），一行一条 JSON：
//!   1. A → B `hello{cert, nonce, name}`
//!   2. B 校验 A 的证书（本域签发、未过期、未吊销），不通过回 `err` 并断开（不透露自己的证书）；
//!      通过回 `hello{cert, nonce, name, sig}`，sig 是 B 对“A 的随机数 + A 的公钥”的签名
//!   3. A 校验 B 的证书和签名，回 `ok{sig}`（对 B 的随机数签名）；B 校验后双方都把对方记为“已验证的本域设备”。
//! - 设备还没拿到证书（服务器是旧版）时不广播、不应答。
//!
//! - 直连控制：主动方在 hello 里带 `want:"control"`，被动方按被控策略回 `go`（或 `err`），之后同一条 TCP 连接
//!   升级为 WebSocket，走与服务器转发时完全相同的查看端协议（主动方的本机页面充当“服务器”，见 direct.rs）。

use crate::cert::{self, Cert};
use ed25519_dalek::SigningKey;
use serde::Serialize;
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Notify};

pub const PORT: u16 = 47801;
const SERVICE: &str = "_rdesk._tcp.local.";
const TIMEOUT: Duration = Duration::from_secs(5);
/// 已发现的设备多久重新验证一次（证书可能被吊销、设备可能离开）
const RECHECK: Duration = Duration::from_secs(120);
const MAX_LINE: usize = 8192;

/// 本机在局域网里的身份：设备私钥 + 服务器签发的证书 + 本域信任信息。
#[derive(Clone)]
pub struct Identity {
    pub key: SigningKey,
    pub cert: Cert,
    pub trust: Vec<String>,
    pub revoked: Vec<String>,
    pub name: String,
    /// 握手时告诉对方的本机信息：os、arch、ver、desktop、shell
    pub info: serde_json::Value,
}

/// 直连控制的 WebSocket（与连服务器时同一类型，会话代码可以直接复用）。
pub type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

/// 对方发起的直连控制：已验证身份，等本机开会话。
pub struct Direct {
    pub ws: Ws,
    pub name: String,
    pub id: String,
    pub addr: IpAddr,
}

impl Identity {
    fn pk(&self) -> String {
        cert::public_of(&self.key)
    }

    /// 校验对方证书：本域签发、有效期内、没被吊销、不是自己。
    fn check_peer(&self, c: &Cert) -> Result<cert::Claims, String> {
        let cl = cert::verify(c, &self.trust, cert::now()).map_err(str::to_string)?;
        if self.revoked.contains(&cl.pk) {
            return Err("对方设备已被吊销".into());
        }
        if cl.pk == self.pk() {
            return Err("是本机".into());
        }
        Ok(cl)
    }
}

/// 已验证的局域网设备。
#[derive(Clone, Serialize, Debug)]
pub struct Peer {
    pub id: String,
    pub name: String,
    pub domain: String,
    pub fp: String,
    pub addr: String,
    /// 对方的局域网端口（直连时连它）
    pub port: u16,
    pub os: String,
    pub arch: String,
    pub version: String,
    pub desktop: bool,
    pub shell: bool,
    /// 经哪种网络发现：局域网 / Tailscale
    pub via: &'static str,
    #[serde(skip)]
    seen: Option<Instant>,
}

/// 按对方地址判断经哪种网络连上：Tailscale 的地址段 100.64.0.0/10、fd7a:115c:a1e0::/48。
fn via_of(ip: IpAddr) -> &'static str {
    match ip {
        IpAddr::V4(v) if v.octets()[0] == 100 && (v.octets()[1] & 0xc0) == 64 => "Tailscale",
        IpAddr::V6(v) if v.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0] => "Tailscale",
        _ => "局域网",
    }
}

#[derive(Default)]
pub struct Lan {
    ident: Mutex<Option<Identity>>,
    /// 设备公钥 → 已验证的设备
    peers: Mutex<BTreeMap<String, Peer>>,
    /// mDNS 发现的对端地址（fullname → 地址）
    endpoints: Mutex<BTreeMap<String, SocketAddr>>,
    port: Mutex<u16>,
    ready: Notify,
    error: Mutex<String>,
    /// Tailscale 探测状态（本机状态页显示，便于排查“为什么没发现”）
    ts: Mutex<TsState>,
    /// 接受直连控制时把连接交给谁（None = 不接受，例如被控策略为禁止）
    direct: Mutex<Option<mpsc::UnboundedSender<Direct>>>,
}

/// Tailscale 探测状态。
#[derive(Default)]
struct TsState {
    /// 找到了 tailscale 客户端
    found: bool,
    /// 上次读取节点列表失败的原因（空 = 正常）
    error: String,
    /// 在线节点地址 → (节点名, 探测结果)
    nodes: BTreeMap<IpAddr, (String, String)>,
}

/// 握手完成：对方证书内容、对方的 hello、连接本身。
pub struct Met {
    pub cl: cert::Claims,
    pub hello: serde_json::Value,
    conn: Conn,
}

impl Lan {
    pub fn new() -> Arc<Self> {
        Arc::new(Lan::default())
    }

    /// 拿到（或更新）设备证书后调用。换了域时清空已发现的设备。
    pub fn set_identity(&self, id: Identity) {
        let mut cur = self.ident.lock().unwrap();
        if cur
            .as_ref()
            .is_some_and(|c| c.trust != id.trust || c.pk() != id.pk())
        {
            self.peers.lock().unwrap().clear();
        }
        let first = cur.is_none();
        *cur = Some(id);
        drop(cur);
        // 吊销列表更新：去掉已吊销的设备
        let revoked = self.identity().map(|i| i.revoked).unwrap_or_default();
        self.peers
            .lock()
            .unwrap()
            .retain(|pk, _| !revoked.contains(pk));
        if first {
            self.ready.notify_one();
        }
    }

    fn identity(&self) -> Option<Identity> {
        self.ident.lock().unwrap().clone()
    }

    pub fn peers(&self) -> Vec<Peer> {
        self.peers.lock().unwrap().values().cloned().collect()
    }

    /// 本机状态页显示的局域网信息。
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "ready": self.ident.lock().unwrap().is_some(),
            "port": *self.port.lock().unwrap(),
            "error": *self.error.lock().unwrap(),
            "peers": self.peers(),
            "tailscale": self.ts_json(),
        })
    }

    fn ts_json(&self) -> serde_json::Value {
        let t = self.ts.lock().unwrap();
        serde_json::json!({
            "found": t.found,
            "error": t.error,
            "nodes": t.nodes.iter().map(|(ip, (host, r))| serde_json::json!({"ip": ip.to_string(), "host": host, "result": r})).collect::<Vec<_>>(),
        })
    }

    /// 记下对某个 tailnet 节点的探测结果（不是 tailnet 节点则忽略）。
    fn ts_result(&self, ip: IpAddr, r: &str) {
        if let Some(n) = self.ts.lock().unwrap().nodes.get_mut(&ip) {
            n.1 = r.to_string();
        }
    }

    /// 更新 tailscale 节点列表，返回要探测的地址。
    fn ts_update(&self, r: Result<Option<Vec<(IpAddr, String)>>, String>) -> Vec<SocketAddr> {
        let mut t = self.ts.lock().unwrap();
        let nodes = match r {
            Ok(None) => {
                *t = TsState::default();
                Vec::new()
            }
            Err(e) => {
                if t.error != e {
                    eprintln!("Tailscale 探测：{e}");
                }
                t.found = true;
                t.error = e;
                t.nodes.clear();
                Vec::new()
            }
            Ok(Some(n)) => {
                if !t.error.is_empty() || !t.found {
                    println!("Tailscale 探测：{} 个在线节点", n.len());
                }
                t.found = true;
                t.error.clear();
                let old = std::mem::take(&mut t.nodes);
                for (ip, host) in &n {
                    let r = old
                        .get(ip)
                        .map(|o| o.1.clone())
                        .unwrap_or_else(|| "探测中".into());
                    t.nodes.insert(*ip, (host.clone(), r));
                }
                n
            }
        };
        drop(t);
        let mut eps = self.endpoints.lock().unwrap();
        eps.retain(|k, _| !k.starts_with("ts:"));
        let mut new = Vec::new();
        for (ip, _) in nodes {
            let a = SocketAddr::new(ip, PORT);
            eps.insert(format!("ts:{ip}"), a);
            new.push(a);
        }
        new
    }

    fn add_peer(&self, cl: &cert::Claims, h: &serde_json::Value, addr: IpAddr) {
        let g = |k: &str| {
            h[k].as_str()
                .unwrap_or("")
                .chars()
                .take(64)
                .collect::<String>()
        };
        let p = Peer {
            id: cl.id.clone(),
            name: crate::notify::clean(&g("name"), 64),
            domain: cl.dom.clone(),
            fp: cert::fingerprint(&cl.pk),
            addr: addr.to_string(),
            port: h["port"]
                .as_u64()
                .filter(|p| *p > 0 && *p < 65536)
                .unwrap_or(PORT as u64) as u16,
            os: g("os"),
            arch: g("arch"),
            version: g("ver"),
            // 早期版本不发能力：按有桌面、有终端处理
            desktop: h["desktop"].as_bool().unwrap_or(true),
            shell: h["shell"].as_bool().unwrap_or(true),
            via: via_of(addr),
            seen: Some(Instant::now()),
        };
        let mut peers = self.peers.lock().unwrap();
        if !peers.contains_key(&cl.pk) {
            println!("{}发现本域设备：{}（{}，{}）", p.via, p.name, p.id, p.addr);
        }
        peers.insert(cl.pk.clone(), p);
    }

    /// 设置是否接受直连控制（被控策略为禁止时传 None）。
    pub fn set_direct(&self, tx: Option<mpsc::UnboundedSender<Direct>>) {
        *self.direct.lock().unwrap() = tx;
    }

    /// 本机名（直连时显示给对方）。
    pub fn my_name(&self) -> String {
        self.identity().map(|i| i.name).unwrap_or_default()
    }

    /// 按数字设备 ID 直连一台已验证的附近设备，返回控制用的 WebSocket。
    pub async fn open_control(&self, id: &str) -> Result<(Ws, Peer), String> {
        let me = self.identity().ok_or("本机还没有设备证书")?;
        let p = self
            .peers()
            .into_iter()
            .find(|p| p.id == id)
            .ok_or("附近没有这台设备")?;
        let ip: IpAddr = p.addr.parse().map_err(|_| "设备地址不正确".to_string())?;
        let addr = SocketAddr::new(ip, p.port);
        let port = *self.port.lock().unwrap();
        let mut m = handshake_client(addr, &me, "control", port).await?;
        let go = tokio::time::timeout(Duration::from_secs(70), m.conn.recv())
            .await
            .map_err(|_| "对方没有响应".to_string())??;
        if go["t"] != "go" {
            return Err("对方拒绝直连".into());
        }
        let tcp = m.conn.into_stream()?;
        let (ws, _) = tokio_tungstenite::client_async(
            format!("ws://{addr}/direct"),
            tokio_tungstenite::MaybeTlsStream::Plain(tcp),
        )
        .await
        .map_err(|e| format!("建立直连失败：{e}"))?;
        Ok((ws, p))
    }

    /// 对方请求直连控制：按设置决定接受与否，接受则升级为 WebSocket 交给会话。
    async fn accept_control(&self, mut m: Met, from: IpAddr) {
        let tx = self.direct.lock().unwrap().clone();
        let Some(tx) = tx else {
            let _ = m
                .conn
                .send(serde_json::json!({"t": "err", "msg": "该设备已禁止远程控制"}))
                .await;
            return;
        };
        if m.conn.send(serde_json::json!({"t": "go"})).await.is_err() {
            return;
        }
        let Ok(tcp) = m.conn.into_stream() else {
            return;
        };
        let Ok(ws) = tokio::time::timeout(
            TIMEOUT,
            tokio_tungstenite::accept_async(tokio_tungstenite::MaybeTlsStream::Plain(tcp)),
        )
        .await
        else {
            return;
        };
        let Ok(ws) = ws else { return };
        let name = crate::notify::clean(m.hello["name"].as_str().unwrap_or(""), 64);
        let _ = tx.send(Direct {
            ws,
            name,
            id: m.cl.id,
            addr: from,
        });
    }
}

fn nonce() -> String {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).expect("系统随机数不可用");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// 握手签名的内容：角色 + 对方给的随机数 + 对方公钥（防止把签名转给别人用）。
fn challenge(role: &str, nonce: &str, peer_pk: &str) -> Vec<u8> {
    format!("rdesk-lan-v1|{role}|{nonce}|{peer_pk}").into_bytes()
}

struct Conn {
    r: BufReader<tokio::net::tcp::OwnedReadHalf>,
    w: tokio::net::tcp::OwnedWriteHalf,
}

impl Conn {
    fn new(s: TcpStream) -> Self {
        let (r, w) = s.into_split();
        Conn {
            r: BufReader::new(r),
            w,
        }
    }
    /// 握手结束、改用 WebSocket：取回原始连接（握手期间双方都是一问一答，缓冲区里不会有多余数据）。
    fn into_stream(self) -> Result<TcpStream, String> {
        if !self.r.buffer().is_empty() {
            return Err("握手后收到多余数据".into());
        }
        self.r
            .into_inner()
            .reunite(self.w)
            .map_err(|e| e.to_string())
    }
    async fn send(&mut self, v: serde_json::Value) -> Result<(), String> {
        let mut s = v.to_string();
        s.push('\n');
        self.w
            .write_all(s.as_bytes())
            .await
            .map_err(|e| e.to_string())
    }
    async fn recv(&mut self) -> Result<serde_json::Value, String> {
        let mut line = String::new();
        let mut lim = (&mut self.r).take(MAX_LINE as u64);
        lim.read_line(&mut line).await.map_err(|e| e.to_string())?;
        if !line.ends_with('\n') {
            return Err("对方断开或消息过长".into());
        }
        let v: serde_json::Value =
            serde_json::from_str(&line).map_err(|_| "消息格式不正确".to_string())?;
        if v["t"] == "err" {
            return Err(format!("对方拒绝：{}", v["msg"].as_str().unwrap_or("")));
        }
        Ok(v)
    }
}

fn cert_of(v: &serde_json::Value) -> Cert {
    serde_json::from_value(v["cert"].clone()).unwrap_or_default()
}

/// 主动方：连上对方并完成互验，返回对方的证书内容和名字。
/// 握手里的 hello：证书、随机数、本机名与本机信息。
fn hello_msg(me: &Identity, nonce: &str, port: u16) -> serde_json::Value {
    let mut v = serde_json::json!({"t": "hello", "v": 1, "cert": me.cert, "nonce": nonce, "name": me.name, "port": port});
    if let Some(o) = me.info.as_object() {
        for (k, x) in o {
            v[k] = x.clone();
        }
    }
    v
}

pub async fn handshake_client(
    addr: SocketAddr,
    me: &Identity,
    want: &str,
    port: u16,
) -> Result<Met, String> {
    let s = tokio::time::timeout(TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| "连接失败：超时".to_string())?;
    let mut c = Conn::new(s.map_err(|e| format!("连接失败：{e}"))?);
    let run = async {
        let na = nonce();
        let mut h = hello_msg(me, &na, port);
        if !want.is_empty() {
            h["want"] = want.into();
        }
        c.send(h).await?;
        let v = c.recv().await?;
        let cl = me.check_peer(&cert_of(&v))?;
        let sig = v["sig"].as_str().unwrap_or("");
        if !cert::verify_challenge(&cl.pk, &challenge("B", &na, &me.pk()), sig) {
            return Err("对方签名不正确".to_string());
        }
        let nb = v["nonce"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(64)
            .collect::<String>();
        let sig = cert::sign_challenge(&me.key, &challenge("A", &nb, &cl.pk));
        c.send(serde_json::json!({"t": "ok", "sig": sig})).await?;
        Ok((cl, v))
    };
    let (cl, hello) = tokio::time::timeout(TIMEOUT, run)
        .await
        .map_err(|_| "握手超时".to_string())??;
    Ok(Met { cl, hello, conn: c })
}

/// 被动方：校验来访者，通过后返回对方的证书内容和 hello。
pub async fn handshake_server(s: TcpStream, me: &Identity, port: u16) -> Result<Met, String> {
    let mut c = Conn::new(s);
    let run = async {
        let v = c.recv().await?;
        if v["t"] != "hello" {
            return Err("不是握手消息".to_string());
        }
        let cl = match me.check_peer(&cert_of(&v)) {
            Ok(cl) => cl,
            Err(e) => {
                let _ = c
                    .send(serde_json::json!({"t": "err", "msg": "不是本域设备"}))
                    .await;
                return Err(e);
            }
        };
        let na = v["nonce"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(64)
            .collect::<String>();
        let nb = nonce();
        let sig = cert::sign_challenge(&me.key, &challenge("B", &na, &cl.pk));
        let mut h = hello_msg(me, &nb, port);
        h["sig"] = sig.into();
        c.send(h).await?;
        let r = c.recv().await?;
        if !cert::verify_challenge(
            &cl.pk,
            &challenge("A", &nb, &me.pk()),
            r["sig"].as_str().unwrap_or(""),
        ) {
            return Err("对方签名不正确".to_string());
        }
        Ok((cl, v))
    };
    let (cl, hello) = tokio::time::timeout(TIMEOUT, run)
        .await
        .map_err(|_| "握手超时".to_string())??;
    Ok(Met { cl, hello, conn: c })
}

/// 启动局域网发现：等拿到设备证书后开始监听、广播、浏览。
pub fn spawn(lan: Arc<Lan>) {
    tokio::spawn(async move {
        while lan.identity().is_none() {
            lan.ready.notified().await;
        }
        let l = match TcpListener::bind(("0.0.0.0", PORT)).await {
            Ok(l) => l,
            Err(_) => match TcpListener::bind(("0.0.0.0", 0)).await {
                Ok(l) => l,
                Err(e) => {
                    *lan.error.lock().unwrap() = format!("无法监听局域网端口：{e}");
                    eprintln!("局域网发现未启动：无法监听端口：{e}");
                    return;
                }
            },
        };
        let port = l.local_addr().map(|a| a.port()).unwrap_or(0);
        *lan.port.lock().unwrap() = port;
        println!("局域网发现：监听 TCP {port}");
        // 来访者握手
        let srv = lan.clone();
        tokio::spawn(async move {
            while let Ok((s, from)) = l.accept().await {
                let lan = srv.clone();
                tokio::spawn(async move {
                    let Some(me) = lan.identity() else { return };
                    let port = *lan.port.lock().unwrap();
                    if let Ok(m) = handshake_server(s, &me, port).await {
                        lan.add_peer(&m.cl, &m.hello, from.ip());
                        if m.hello["want"] == "control" {
                            lan.accept_control(m, from.ip()).await;
                        }
                    }
                });
            }
        });
        // mDNS 在独立线程里跑（库自带线程、同步接收），发现的地址送回这里验证
        let (tx, mut rx) = mpsc::unbounded_channel::<Found>();
        let inst = lan
            .identity()
            .map(|i| cert::fingerprint(&i.pk()).replace('-', ""))
            .unwrap_or_default();
        let err = lan.clone();
        std::thread::spawn(move || {
            if let Err(e) = run_mdns(&inst, port, tx) {
                eprintln!("局域网发现（mDNS）未启动：{e}");
                *err.error.lock().unwrap() = format!("mDNS 不可用：{e}");
            }
        });
        let mut recheck = tokio::time::interval(RECHECK);
        let mut ts_tick = tokio::time::interval(TS_POLL);
        loop {
            tokio::select! {
                _ = ts_tick.tick() => {
                    // Tailscale/Headscale 的虚拟内网不传组播（mDNS 收不到）：向本机 tailscale 要在线节点，逐个握手探测
                    let new = lan.ts_update(tailscale_peers().await);
                    for a in new {
                        check(&lan, a);
                    }
                }
                f = rx.recv() => match f {
                    Some(Found::Up(name, addr)) => {
                        lan.endpoints.lock().unwrap().insert(name, addr);
                        check(&lan, addr);
                    }
                    Some(Found::Down(name)) => {
                        if let Some(a) = lan.endpoints.lock().unwrap().remove(&name) {
                            let ip = a.ip().to_string();
                            lan.peers.lock().unwrap().retain(|_, p| p.addr != ip);
                        }
                    }
                    None => break,
                },
                _ = recheck.tick() => {
                    // 定期重验：去掉很久没验证通过的设备
                    let stale = RECHECK * 3;
                    lan.peers.lock().unwrap().retain(|_, p| p.seen.is_some_and(|t| t.elapsed() < stale));
                    let eps: Vec<SocketAddr> = lan.endpoints.lock().unwrap().values().copied().collect();
                    for a in eps {
                        check(&lan, a);
                    }
                }
            }
        }
    });
}

fn check(lan: &Arc<Lan>, addr: SocketAddr) {
    let lan = lan.clone();
    tokio::spawn(async move {
        let Some(me) = lan.identity() else { return };
        let port = *lan.port.lock().unwrap();
        let r = handshake_client(addr, &me, "", port).await;
        lan.ts_result(
            addr.ip(),
            match &r {
                Ok(_) => "已验证",
                Err(e) if e == "是本机" => "是本机",
                Err(e) if e.starts_with("连接失败") => "没有运行新版 rdesk（47801 端口连不上）",
                Err(_) => "有 rdesk，但不是本域设备（或证书无效）",
            },
        );
        match r {
            Ok(m) => lan.add_peer(&m.cl, &m.hello, addr.ip()),
            Err(e) if e != "是本机" => {
                // 验证不通过（别的域、被吊销、不是 rdesk）：不显示；之前验证过的这次去掉
                let ip = addr.ip().to_string();
                lan.peers.lock().unwrap().retain(|_, p| p.addr != ip);
            }
            Err(_) => {}
        }
    });
}

/// 多久向 tailscale 要一次节点列表
const TS_POLL: Duration = Duration::from_secs(60);

/// 本机 tailscale 客户端看到的在线节点（地址, 节点名）。
/// Ok(None)：没装 tailscale；Err：装了但读不到节点列表（未登录、未连接、命令输出不对）。
async fn tailscale_peers() -> Result<Option<Vec<(IpAddr, String)>>, String> {
    let run = tokio::task::spawn_blocking(|| {
        let mut err = None;
        for bin in TS_BINS {
            let mut cmd = std::process::Command::new(bin);
            cmd.args(["status", "--json"])
                // macOS 的 Tailscale.app 同一个程序既是界面也是命令行：从 LaunchAgent 等精简环境里调用时
                // 它会当成要启动界面，退出码 0 却只输出“The Tailscale GUI failed to start…”。这个变量强制命令行模式。
                .env("TAILSCALE_BE_CLI", "1")
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW：不闪控制台窗口
            }
            let Ok(o) = cmd.output() else { continue };
            match parse_tailscale(&o.stdout) {
                Ok(n) => return Ok(Some(n)),
                Err(e) => {
                    let msg = String::from_utf8_lossy(if o.stdout.trim_ascii().is_empty() {
                        &o.stderr
                    } else {
                        &o.stdout
                    });
                    let msg: String = msg.trim().chars().take(160).collect();
                    err.get_or_insert(if e.is_empty() {
                        format!("tailscale 命令输出无法识别：{msg}")
                    } else {
                        e
                    });
                }
            }
        }
        err.map_or(Ok(None), Err)
    });
    match tokio::time::timeout(Duration::from_secs(10), run).await {
        Ok(Ok(r)) => r,
        Ok(Err(_)) => Err("tailscale 命令异常退出".into()),
        Err(_) => Err("tailscale 命令超时".into()),
    }
}

#[cfg(target_os = "macos")]
const TS_BINS: &[&str] = &[
    "tailscale",
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    "/usr/local/bin/tailscale",
    "/opt/homebrew/bin/tailscale",
];
#[cfg(windows)]
const TS_BINS: &[&str] = &["tailscale", r"C:\Program Files\Tailscale\tailscale.exe"];
#[cfg(not(any(target_os = "macos", windows)))]
const TS_BINS: &[&str] = &["tailscale", "/usr/bin/tailscale", "/usr/sbin/tailscale"];

/// 解析 `tailscale status --json`：在线节点的 IPv4 地址（优先）或第一个地址，及节点名。
/// 不是 JSON 时返回空错误串（由调用方附上命令输出）。
fn parse_tailscale(b: &[u8]) -> Result<Vec<(IpAddr, String)>, String> {
    let v: serde_json::Value = serde_json::from_slice(b).map_err(|_| String::new())?;
    if let Some(st) = v["BackendState"].as_str().filter(|s| *s != "Running") {
        return Err(format!("Tailscale 未连接（状态 {st}）"));
    }
    let mut out = Vec::new();
    let Some(peers) = v["Peer"].as_object() else {
        return Ok(out);
    };
    for p in peers.values().take(1024) {
        if p["Online"] == false {
            continue;
        }
        let ips: Vec<IpAddr> = p["TailscaleIPs"]
            .as_array()
            .map(|a| a.iter().filter_map(|x| x.as_str()?.parse().ok()).collect())
            .unwrap_or_default();
        if let Some(ip) = ips.iter().find(|i| i.is_ipv4()).or(ips.first()) {
            let host = p["HostName"]
                .as_str()
                .or(p["DNSName"].as_str())
                .unwrap_or("");
            out.push((*ip, host.chars().take(64).collect()));
        }
    }
    Ok(out)
}

enum Found {
    Up(String, SocketAddr),
    Down(String),
}

fn run_mdns(inst: &str, port: u16, tx: mpsc::UnboundedSender<Found>) -> Result<(), String> {
    use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
    let d = ServiceDaemon::new().map_err(|e| e.to_string())?;
    let me = ServiceInfo::new(
        SERVICE,
        inst,
        &format!("rdesk-{inst}.local."),
        "",
        port,
        &[("v", "1")][..],
    )
    .map_err(|e| e.to_string())?
    .enable_addr_auto();
    let my_name = me.get_fullname().to_string();
    d.register(me).map_err(|e| e.to_string())?;
    let rx = d.browse(SERVICE).map_err(|e| e.to_string())?;
    while let Ok(ev) = rx.recv() {
        match ev {
            ServiceEvent::ServiceResolved(s) if s.fullname != my_name => {
                // 优先 IPv4（IPv6 链路本地地址需要带网卡编号，跨平台不好连）
                let mut ips: Vec<IpAddr> = s.addresses.iter().map(|a| a.to_ip_addr()).collect();
                ips.sort_by_key(|ip| !ip.is_ipv4());
                if let Some(ip) = ips.into_iter().find(|ip| !ip.is_loopback() || cfg!(test)) {
                    if tx
                        .send(Found::Up(s.fullname.clone(), SocketAddr::new(ip, s.port)))
                        .is_err()
                    {
                        break;
                    }
                }
            }
            ServiceEvent::ServiceRemoved(_, name) => {
                if tx.send(Found::Down(name)).is_err() {
                    break;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ident(ca: &SigningKey, id: &str, name: &str) -> Identity {
        let key = cert::signing_key(&cert::new_seed()).unwrap();
        let c = cert::issue(ca, id, "acme", &cert::public_of(&key), cert::now());
        Identity {
            key,
            cert: c,
            trust: vec![cert::public_of(ca)],
            revoked: vec![],
            name: name.into(),
            info: serde_json::json!({"os": "linux", "desktop": false, "shell": true, "ver": "9.9.9"}),
        }
    }

    type R = Result<(cert::Claims, String), String>;

    async fn pair(a: &Identity, b: &Identity) -> (R, R) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let b = b.clone();
        let name = |m: Met| (m.cl, m.hello["name"].as_str().unwrap_or("").to_string());
        let srv = tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            handshake_server(s, &b, 1234).await.map(name)
        });
        let r = handshake_client(addr, a, "", 4321).await.map(name);
        (r, srv.await.unwrap())
    }

    #[tokio::test]
    async fn mutual_verify() {
        let ca = cert::signing_key(&cert::new_seed()).unwrap();
        let a = ident(&ca, "111111111", "pc-a");
        let b = ident(&ca, "222222222", "pc-b");
        let (ra, rb) = pair(&a, &b).await;
        let (cb, nb) = ra.unwrap();
        let (ca_, na) = rb.unwrap();
        assert_eq!((cb.id.as_str(), nb.as_str()), ("222222222", "pc-b"));
        assert_eq!((ca_.id.as_str(), na.as_str()), ("111111111", "pc-a"));

        // 别的域的设备：双方都不通过，对方也拿不到本机证书
        let other = cert::signing_key(&cert::new_seed()).unwrap();
        let x = ident(&other, "333333333", "outsider");
        let (ra, rb) = pair(&x, &b).await;
        assert!(ra.unwrap_err().contains("对方拒绝"));
        assert!(rb.is_err());

        // 被吊销的设备
        let mut b2 = b.clone();
        b2.revoked = vec![a.pk()];
        let (ra, rb) = pair(&a, &b2).await;
        assert!(ra.is_err());
        assert_eq!(rb.unwrap_err(), "对方设备已被吊销");

        // 拿别人的证书冒充（没有对应私钥）：签名不通过
        let mut fake = x.clone();
        fake.cert = a.cert.clone();
        fake.trust = a.trust.clone();
        let (ra, rb) = pair(&fake, &b).await;
        assert!(ra.is_err());
        assert!(rb.is_err());
    }

    /// 被控方：监听一个端口，握手后按 want 处理（与 spawn 里的来访者处理相同）。
    async fn serve_one(lan: Arc<Lan>) -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        *lan.port.lock().unwrap() = port;
        tokio::spawn(async move {
            while let Ok((s, from)) = l.accept().await {
                let me = lan.identity().unwrap();
                if let Ok(m) = handshake_server(s, &me, port).await {
                    lan.add_peer(&m.cl, &m.hello, from.ip());
                    if m.hello["want"] == "control" {
                        lan.accept_control(m, from.ip()).await;
                    }
                }
            }
        });
        port
    }

    #[tokio::test]
    async fn direct_control() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as M;
        let ca = cert::signing_key(&cert::new_seed()).unwrap();
        let (a, b) = (Lan::new(), Lan::new());
        a.set_identity(ident(&ca, "111111111", "pc-a"));
        b.set_identity(ident(&ca, "222222222", "pc-b"));
        let port = serve_one(b.clone()).await;
        // A 先发现 B（普通握手），记下 B 的端口与能力
        let me = a.identity().unwrap();
        let m = handshake_client(SocketAddr::from(([127, 0, 0, 1], port)), &me, "", 0)
            .await
            .unwrap();
        a.add_peer(&m.cl, &m.hello, "127.0.0.1".parse().unwrap());
        let p = &a.peers()[0];
        assert_eq!(
            (
                p.id.as_str(),
                p.port,
                p.os.as_str(),
                p.desktop,
                p.version.as_str()
            ),
            ("222222222", port, "linux", false, "9.9.9")
        );

        // B 禁止远程：拒绝
        assert!(a
            .open_control("222222222")
            .await
            .unwrap_err()
            .contains("禁止"));
        assert!(a.open_control("999999999").await.is_err());

        // B 接受直连：同一条连接升级为 WebSocket，双向收发
        let (tx, mut rx) = mpsc::unbounded_channel();
        b.set_direct(Some(tx));
        let (mut ws_a, peer) = a.open_control("222222222").await.unwrap();
        assert_eq!(peer.name, "pc-b");
        let d = rx.recv().await.unwrap();
        assert_eq!((d.name.as_str(), d.id.as_str()), ("pc-a", "111111111"));
        let mut ws_b = d.ws;
        ws_a.send(M::Text(r#"{"type":"shell_open","sid":"s1"}"#.into()))
            .await
            .unwrap();
        assert_eq!(
            ws_b.next().await.unwrap().unwrap().to_text().unwrap(),
            r#"{"type":"shell_open","sid":"s1"}"#
        );
        ws_b.send(M::Binary(vec![0xff, 0xd8, 1])).await.unwrap();
        assert_eq!(
            ws_a.next().await.unwrap().unwrap().into_data(),
            vec![0xff, 0xd8, 1]
        );
    }

    #[test]
    fn tailscale_status() {
        let j = br#"{"BackendState":"Running","Self":{"TailscaleIPs":["100.64.0.1"]},
          "Peer":{"k1":{"HostName":"mac","Online":true,"TailscaleIPs":["100.101.102.103","fd7a:115c:a1e0::1"]},
                  "k2":{"HostName":"off","Online":false,"TailscaleIPs":["100.64.0.9"]},
                  "k3":{"HostName":"v6","Online":true,"TailscaleIPs":["fd7a:115c:a1e0::5"]}}}"#;
        let mut ips = parse_tailscale(j).unwrap();
        ips.sort();
        assert_eq!(
            ips,
            vec![
                (
                    "100.101.102.103".parse::<IpAddr>().unwrap(),
                    "mac".to_string()
                ),
                ("fd7a:115c:a1e0::5".parse().unwrap(), "v6".to_string())
            ]
        );
        assert!(
            parse_tailscale(br#"{"BackendState":"NeedsLogin","Peer":{}}"#)
                .unwrap_err()
                .contains("NeedsLogin")
        );
        // macOS 精简环境下 Tailscale.app 退出码 0 但输出的是文字
        assert_eq!(
            parse_tailscale(b"The Tailscale GUI failed to start: ...").unwrap_err(),
            ""
        );
        assert!(parse_tailscale(br#"{"BackendState":"Running"}"#)
            .unwrap()
            .is_empty());
        assert_eq!(via_of("100.101.102.103".parse().unwrap()), "Tailscale");
        assert_eq!(via_of("fd7a:115c:a1e0::5".parse().unwrap()), "Tailscale");
        assert_eq!(via_of("100.128.0.1".parse().unwrap()), "局域网");
        assert_eq!(via_of("192.168.1.9".parse().unwrap()), "局域网");
    }

    #[test]
    fn tailscale_state() {
        let lan = Lan::new();
        let ip: IpAddr = "100.109.159.37".parse().unwrap();
        assert!(lan.ts_update(Ok(None)).is_empty());
        assert_eq!(lan.ts_json()["found"], false);
        // 读取失败：状态页显示原因，不探测
        assert!(lan
            .ts_update(Err("tailscale 命令输出无法识别：x".into()))
            .is_empty());
        assert_eq!(lan.ts_json()["error"], "tailscale 命令输出无法识别：x");
        // 恢复后探测在线节点，结果按地址记下，下次刷新列表时保留
        let eps = lan.ts_update(Ok(Some(vec![(ip, "mac".into())])));
        assert_eq!(eps, vec![SocketAddr::new(ip, PORT)]);
        assert_eq!(lan.ts_json()["nodes"][0]["result"], "探测中");
        lan.ts_result(ip, "已验证");
        lan.ts_update(Ok(Some(vec![(ip, "mac".into())])));
        let j = lan.ts_json();
        assert_eq!(j["error"], "");
        assert_eq!(j["nodes"][0]["result"], "已验证");
        assert_eq!(j["nodes"][0]["host"], "mac");
        assert_eq!(lan.endpoints.lock().unwrap().len(), 1);
    }

    #[test]
    fn lan_state() {
        let ca = cert::signing_key(&cert::new_seed()).unwrap();
        let lan = Lan::new();
        let a = ident(&ca, "111111111", "pc-a");
        let b = ident(&ca, "222222222", "pc-b");
        let cb = cert::claims(&b.cert).unwrap();
        let hb = serde_json::json!({"name": "pc-b", "port": 5555});
        lan.set_identity(a.clone());
        lan.add_peer(&cb, &hb, "192.168.1.9".parse().unwrap());
        assert_eq!(lan.peers().len(), 1);
        let j = lan.to_json();
        assert_eq!(
            (
                j["peers"][0]["addr"].as_str(),
                j["peers"][0]["port"].as_u64(),
                j["peers"][0]["desktop"].as_bool()
            ),
            (Some("192.168.1.9"), Some(5555), Some(true))
        );
        // 吊销列表更新后去掉
        let mut a2 = a.clone();
        a2.revoked = vec![b.pk()];
        lan.set_identity(a2);
        assert!(lan.peers().is_empty());
        // 换域清空
        lan.add_peer(&cb, &hb, "192.168.1.9".parse().unwrap());
        let other = cert::signing_key(&cert::new_seed()).unwrap();
        let mut a3 = a.clone();
        a3.trust = vec![cert::public_of(&other)];
        lan.set_identity(a3);
        assert!(lan.peers().is_empty());
    }
}
