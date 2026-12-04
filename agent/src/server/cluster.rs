//! 多服务器（节点互联）：多台 rdesk 服务端组成一个集群，互相同步在线设备表，
//! 查看端连到任一节点都能看到、控制在其他节点上线的设备（信令经节点间连接转发，画面仍走 WebRTC P2P/TURN）。
//!
//! - 只有设置了集群密钥才启用；不设置时服务端行为与单机版完全相同（已上线的客户端不受影响）。
//! - 配置（密钥、节点名、对外地址、种子节点）存在数据目录的 cluster.json，可在管理后台“集群”页修改，立即生效；
//!   启动参数 -cluster-key/-node-name/-node-url/-peers 给出时覆盖文件里的对应项。
//! - 节点间连接：`/ws/node?key=集群密钥`，由 `-peers` 列出的种子节点主动拨出，双向对等；
//!   同一对节点可能有两条连接（互相拨），在线表按连接分别保存，查找时取任一条，不影响正确性。
//! - 持有集群密钥即完全互信（可声明任意设备在线），所以密钥只给自己的节点，跨公网请用 wss://。
//! - 设备的数字 ID 仍由设备首次接入的节点分配；Agent 换节点时带上原 ID（num），新节点沿用，所以跨节点不变号。
//! - 域与账号数据不在节点间复制：在其他节点上线的域设备，其域设备注册令牌向对端节点核验（结果缓存）；
//!   域成员在自己账号所在的节点登录，就能看到并控制所有节点上本域的在线设备。
//!
//! 节点间消息（文本为 JSON，字段 t 区分）：
//! - `hello{node,name,url}`：连接建立后双方各发一次
//! - `presence{devices:[DeviceView]}`：本节点在线设备全量，变化时发送
//! - `open{bid,dev,user,ip}` / `msg{bid,m}` / `close{bid}`：跨节点查看会话（bid 由查看端所在节点分配）
//! - 二进制帧：8 字节大端 bid + JPEG（被控端所在节点 → 查看端所在节点）
//! - `tok{q,token}` → `tokr{q,domain}`：核验 Agent 注册令牌

use super::hub::{DeviceView, ViewerLink};
use super::{util, App};
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch, Notify};

/// 节点间连接上传递的帧（统一 axum 与 tokio-tungstenite 两种 WebSocket 的消息类型）。
#[derive(Debug)]
pub enum Frame {
    Text(String),
    Bin(Vec<u8>),
}

struct Link {
    node: String, // 对端节点 ID（收到 hello 前为空）
    name: String,
    url: String,
    tx: mpsc::UnboundedSender<Frame>,
    devices: Vec<DeviceView>,
    kick: Arc<Notify>,
    /// 对端节点支持“设备 ID + 访问密码”转发（hello 里带 pw）；旧节点不支持，不往那里转
    pw: bool,
}

/// 访问密码认证阶段：经节点间连接与对端节点的查看者收发。
struct LinkIo {
    c: Arc<Cluster>,
    link: u64,
    bid: u64,
    rx: mpsc::UnboundedReceiver<String>,
}

impl super::hub::PwIo for LinkIo {
    async fn send(&mut self, t: String) -> bool {
        self.c.send(self.link, text(serde_json::json!({"t": "msg", "bid": self.bid, "m": t})));
        true
    }
    async fn recv(&mut self) -> Option<String> {
        self.rx.recv().await
    }
}

/// 本节点上的跨节点查看者（浏览器连在本节点，设备在对端节点）。
struct Bridge {
    link: u64,
    ctrl: mpsc::Sender<axum::extract::ws::Message>,
    frames: watch::Sender<Option<axum::body::Bytes>>,
    kick: Arc<Notify>,
}

/// 对端节点转来的查看者（设备在本节点）。
struct Served {
    dev: String,
    vid: u64,
    kick: Arc<Notify>,
    /// 访问密码认证中：查看端消息先交给认证流程（认证通过后为 None）
    pre: Option<mpsc::UnboundedSender<String>>,
}

/// 集群配置（cluster.json）。
#[derive(serde::Serialize, serde::Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Conf {
    /// 节点间共享密钥；为空表示不启用集群
    pub key: String,
    /// 节点名（后台显示）
    pub name: String,
    /// 本节点给 Agent 与其他节点用的地址，例如 ws://1.2.3.4:8080
    pub url: String,
    /// 手动配置的种子节点
    pub peers: Vec<String>,
}

/// 一个主动拨号的节点地址。
struct Dialer {
    /// 手动配置的种子节点（否则是从其他节点得知的）
    configured: std::sync::atomic::AtomicBool,
    stop: std::sync::atomic::AtomicBool,
    wake: Notify,
    /// 当前连接的断开信号
    cur: Mutex<Option<Arc<Notify>>>,
    last_err: Mutex<String>,
}

impl Dialer {
    fn cancel(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.wake.notify_one();
        if let Some(k) = self.cur.lock().unwrap().as_ref() {
            k.notify_one();
        }
    }
}

/// 管理后台看到的一个节点。
#[derive(serde::Serialize, Debug)]
pub struct PeerView {
    pub url: String,
    pub name: String,
    pub connected: bool,
    /// 手动配置的种子节点（可移除）；否则为自动得知或对方连进来的
    pub configured: bool,
    pub devices: usize,
    pub error: String,
}

pub struct Cluster {
    conf: Mutex<Conf>,
    path: Option<std::path::PathBuf>,
    pub node_id: String,
    seq: AtomicU64,
    links: Mutex<HashMap<u64, Link>>,
    bridges: Mutex<HashMap<u64, Bridge>>,
    served: Mutex<HashMap<(u64, u64), Served>>,
    tokens: Mutex<HashMap<String, String>>,
    pending: Mutex<HashMap<u64, oneshot::Sender<serde_json::Value>>>,
    /// 正在主动拨的节点地址（种子节点 + 从其他节点得知的节点），避免重复拨
    dialing: Mutex<HashMap<String, Arc<Dialer>>>,
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// 规范化节点地址：http(s):// 换成 ws(s)://，没写协议按 ws://，去掉结尾斜杠。
pub fn normalize_url(s: &str) -> String {
    let s = s.trim().trim_end_matches('/');
    if let Some(r) = s.strip_prefix("https://") {
        format!("wss://{r}")
    } else if let Some(r) = s.strip_prefix("http://") {
        format!("ws://{r}")
    } else if s.starts_with("ws://") || s.starts_with("wss://") || s.is_empty() {
        s.to_string()
    } else {
        format!("ws://{s}")
    }
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "node".into())
}

/// 节点地址须为 ws:// 或 wss:// 加主机名。
fn check_url(url: &str) -> Result<(), String> {
    let host = url.strip_prefix("ws://").or_else(|| url.strip_prefix("wss://")).unwrap_or("");
    if host.is_empty() || host.starts_with('/') || url.len() > 256 || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("节点地址格式不正确，例如 ws://1.2.3.4:8080 或 https://rdesk.example.com".into());
    }
    Ok(())
}

fn text(v: serde_json::Value) -> Frame {
    Frame::Text(v.to_string())
}

impl Cluster {
    #[cfg(test)]
    pub fn new(key: &str, name: &str, url: &str, peers: &[String]) -> Self {
        let conf = Conf {
            key: key.to_string(),
            name: name.to_string(),
            url: normalize_url(url),
            peers: peers
                .iter()
                .map(|p| normalize_url(p))
                .filter(|p| !p.is_empty())
                .collect(),
        };
        Self::with_conf(conf, None)
    }

    fn with_conf(conf: Conf, path: Option<std::path::PathBuf>) -> Self {
        Cluster {
            conf: Mutex::new(conf),
            path,
            node_id: super::domain::rand_token(8),
            seq: AtomicU64::new(1),
            links: Mutex::new(HashMap::new()),
            bridges: Mutex::new(HashMap::new()),
            served: Mutex::new(HashMap::new()),
            tokens: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            dialing: Mutex::new(Default::default()),
        }
    }

    /// 从 cluster.json 读取配置，再用启动参数中非空的项覆盖（并写回文件）。
    pub fn open(path: std::path::PathBuf, over: Conf) -> Result<Self, String> {
        let mut conf: Conf = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| e.to_string())?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Conf::default(),
            Err(e) => return Err(e.to_string()),
        };
        let before = conf.clone();
        if !over.key.is_empty() {
            conf.key = over.key;
        }
        if !over.url.is_empty() {
            conf.url = normalize_url(&over.url);
        }
        if !over.peers.is_empty() {
            conf.peers = over.peers.iter().map(|p| normalize_url(p)).filter(|p| !p.is_empty()).collect();
        }
        if !over.name.is_empty() {
            conf.name = over.name;
        }
        if conf.name.is_empty() {
            conf.name = hostname();
        }
        let c = Self::with_conf(conf, Some(path));
        if *c.conf.lock().unwrap() != before {
            c.save();
        }
        Ok(c)
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        let b = serde_json::to_vec_pretty(&*self.conf.lock().unwrap()).unwrap_or_default();
        if let Err(e) = util::write_private(path, &b) {
            eprintln!("保存集群配置 {} 失败：{e}", path.display());
        }
    }

    pub fn conf(&self) -> Conf {
        self.conf.lock().unwrap().clone()
    }

    pub fn enabled(&self) -> bool {
        !self.conf.lock().unwrap().key.is_empty()
    }

    pub fn name(&self) -> String {
        self.conf.lock().unwrap().name.clone()
    }

    pub fn url(&self) -> String {
        self.conf.lock().unwrap().url.clone()
    }

    pub fn check_key(&self, k: &str) -> bool {
        let c = self.conf.lock().unwrap();
        !c.key.is_empty() && util::ct_eq(k.as_bytes(), c.key.as_bytes())
    }

    fn next(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::Relaxed)
    }

    fn send(&self, link: u64, f: Frame) {
        if let Some(l) = self.links.lock().unwrap().get(&link) {
            let _ = l.tx.send(f);
        }
    }

    fn hello(&self) -> Frame {
        text(
            serde_json::json!({"t": "hello", "node": self.node_id, "name": self.name(), "url": self.url(), "pw": true}),
        )
    }

    /// 已连上的节点（管理后台“服务器信息”用）：(名称, 地址, 在线设备数)
    pub fn peer_list(&self) -> Vec<(String, String, usize)> {
        let ls = self.links.lock().unwrap();
        let mut seen = std::collections::HashSet::new();
        let mut out = vec![];
        for l in ls.values().filter(|l| !l.node.is_empty()) {
            if seen.insert(l.node.clone()) {
                out.push((l.name.clone(), l.url.clone(), l.devices.len()));
            }
        }
        out.sort();
        out
    }

    /// 发给 Agent 的服务器节点地址：本节点 + 已连上的节点（各自 -node-url，没设置的不发）。
    fn agent_nodes(&self) -> Vec<String> {
        let mut v = vec![];
        if !self.enabled() {
            return v;
        }
        let me = self.url();
        if !me.is_empty() {
            v.push(me);
        }
        for l in self.links.lock().unwrap().values() {
            if !l.url.is_empty() && !v.contains(&l.url) {
                v.push(l.url.clone());
            }
        }
        v.sort();
        v
    }

    /// 在其他节点在线的设备：返回 (连接, 设备资料)。
    pub fn find(&self, id: &str) -> Option<(u64, DeviceView)> {
        let ls = self.links.lock().unwrap();
        ls.iter().find_map(|(k, l)| {
            l.devices.iter().find(|d| d.id == id).map(|d| {
                let mut d = d.clone();
                d.node = l.name.clone();
                (*k, d)
            })
        })
    }

    /// 所有其他节点上的在线设备（同一设备只出现一次）。
    pub fn remote_devices(&self) -> Vec<DeviceView> {
        let ls = self.links.lock().unwrap();
        let mut out: Vec<DeviceView> = vec![];
        for l in ls.values() {
            for d in &l.devices {
                if !out.iter().any(|o| o.id == d.id) {
                    let mut d = d.clone();
                    d.node = l.name.clone();
                    out.push(d);
                }
            }
        }
        out
    }

    /// 向其他节点核验 Agent 注册令牌（本节点不认识的域设备注册令牌）；通过的结果缓存在内存。
    pub async fn check_token(&self, token: &str) -> Option<String> {
        if token.is_empty() || token.len() > 256 {
            return None;
        }
        if let Some(d) = self.tokens.lock().unwrap().get(token) {
            return Some(d.clone());
        }
        let d = self
            .ask_all(serde_json::json!({"t": "tok", "token": token}), "domain")
            .await?
            .as_str()?
            .to_string();
        self.tokens.lock().unwrap().insert(token.to_string(), d.clone());
        Some(d)
    }

    /// 向所有相连节点发同一个请求（自动加上请求号 q），返回第一个 field 不为 null 的回复的该字段。
    async fn ask_all(&self, mut req: serde_json::Value, field: &'static str) -> Option<serde_json::Value> {
        let links: Vec<u64> = self.links.lock().unwrap().keys().copied().collect();
        if links.is_empty() {
            return None;
        }
        let (tx, mut rx) = mpsc::unbounded_channel();
        for link in links {
            let q = self.next();
            let (otx, orx) = oneshot::channel();
            self.pending.lock().unwrap().insert(q, otx);
            req["q"] = q.into();
            self.send(link, text(req.clone()));
            let tx = tx.clone();
            tokio::spawn(async move {
                let r = tokio::time::timeout(Duration::from_secs(3), orx).await;
                let _ = tx.send(r.ok().and_then(|r| r.ok()));
            });
        }
        drop(tx);
        while let Some(r) = rx.recv().await {
            if let Some(v) = r.map(|mut v| v[field].take()).filter(|v| !v.is_null()) {
                return Some(v);
            }
        }
        None
    }

    /// 为接在本节点、但所在域在其他节点上的设备签发证书：请域所在节点代签（sign/signr）。
    pub async fn remote_cert(&self, dom: &str, id: &str, pk: &str) -> Option<super::certs::Bundle> {
        let v = self
            .ask_all(serde_json::json!({"t": "sign", "dom": dom, "id": id, "pk": pk}), "bundle")
            .await?;
        serde_json::from_value(v).ok()
    }

    /// 浏览器连在本节点、设备在对端节点：经节点间连接转发信令与 JPEG 帧。
    pub async fn bridge_viewer(
        self: &Arc<Self>,
        sock: axum::extract::ws::WebSocket,
        link: u64,
        dev: String,
        user: String,
        ip: String,
    ) {
        self.bridge(sock, link, dev, user, ip, false).await
    }

    /// 对端节点是否支持访问密码连接的转发。
    pub fn link_pw(&self, link: u64) -> bool {
        self.links.lock().unwrap().get(&link).is_some_and(|l| l.pw)
    }

    /// 设备 ID + 访问密码连接，设备在对端节点：认证与之后的会话都由对端节点处理，本节点只转发。
    pub async fn bridge_viewer_pw(
        self: &Arc<Self>,
        sock: axum::extract::ws::WebSocket,
        link: u64,
        dev: String,
        user: String,
        ip: String,
    ) {
        self.bridge(sock, link, dev, user, ip, true).await
    }

    async fn bridge(
        self: &Arc<Self>,
        sock: axum::extract::ws::WebSocket,
        link: u64,
        dev: String,
        user: String,
        ip: String,
        pw: bool,
    ) {
        use axum::extract::ws::Message;
        let bid = self.next();
        let kick = Arc::new(Notify::new());
        let (frames_tx, mut frames) = watch::channel(None);
        let (ctrl_tx, mut ctrl) = mpsc::channel::<Message>(32);
        self.bridges.lock().unwrap().insert(
            bid,
            Bridge {
                link,
                ctrl: ctrl_tx,
                frames: frames_tx,
                kick: kick.clone(),
            },
        );
        self.send(
            link,
            text(serde_json::json!({"t": "open", "bid": bid, "dev": dev, "user": user, "ip": ip, "pw": pw})),
        );
        let (mut sink, mut stream) = sock.split();
        let writer = tokio::spawn(async move {
            loop {
                // 先收控制消息：对端 close 时画面与控制通道同时关闭，随机挑分支可能先看到画面通道关闭而退出，
                // 丢掉排在控制通道里的最后一条消息（如 pw_fail，查看端只看到“连接被关闭”）
                let m = tokio::select! {
                    biased;
                    m = ctrl.recv() => match m { Some(m) => m, None => break },
                    r = frames.changed() => {
                        if r.is_err() { break }
                        match frames.borrow_and_update().clone() { Some(b) => Message::Binary(b), None => continue }
                    }
                };
                if sink.send(m).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        loop {
            let msg = tokio::select! {
                m = stream.next() => m,
                _ = kick.notified() => None,
            };
            let Some(Ok(msg)) = msg else { break };
            match msg {
                Message::Text(t) => self.send(
                    link,
                    text(serde_json::json!({"t": "msg", "bid": bid, "m": t.as_str()})),
                ),
                Message::Close(_) => break,
                _ => {}
            }
        }
        if self.bridges.lock().unwrap().remove(&bid).is_some() {
            self.send(link, text(serde_json::json!({"t": "close", "bid": bid})));
        }
        // 让已排队的提示（如 kicked、device offline）先送达
        tokio::time::sleep(Duration::from_millis(200)).await;
        writer.abort();
    }

    /// 对端节点转来的查看者：挂到本节点设备上，把 Agent 发给它的消息转回对端节点。
    fn serve(
        self: &Arc<Self>,
        app: &Arc<App>,
        link: u64,
        bid: u64,
        dev: String,
        user: String,
        ip: String,
    ) {
        let Some(ViewerLink {
            vid,
            kick,
            frames,
            ctrl,
        }) = app.hub.attach_viewer(&dev, user, ip)
        else {
            let m = serde_json::json!({"type": "error", "msg": "device offline"}).to_string();
            self.send(
                link,
                text(serde_json::json!({"t": "msg", "bid": bid, "m": m})),
            );
            self.send(link, text(serde_json::json!({"t": "close", "bid": bid})));
            return;
        };
        self.served.lock().unwrap().insert(
            (link, bid),
            Served {
                dev: dev.clone(),
                vid,
                kick: kick.clone(),
                pre: None,
            },
        );
        let c = self.clone();
        let app = app.clone();
        tokio::spawn(async move {
            c.pump(&app, link, bid, dev, ViewerLink { vid, kick, frames, ctrl }).await;
        });
    }

    /// 对端节点转来的访问密码查看者：先在本节点跑认证，通过后与普通查看者一样转发。
    fn serve_pw(self: &Arc<Self>, app: &Arc<App>, link: u64, bid: u64, dev: String, user: String, ip: String) {
        let key = format!("pw:{ip}");
        let fail = |c: &Arc<Self>, m: &str| {
            let m = serde_json::json!({"type": "error", "msg": m}).to_string();
            c.send(link, text(serde_json::json!({"t": "msg", "bid": bid, "m": m})));
            c.send(link, text(serde_json::json!({"t": "close", "bid": bid})));
        };
        if app.auth.too_many(&key) {
            return fail(self, "尝试次数过多，请稍后再试");
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let kick = Arc::new(Notify::new());
        self.served.lock().unwrap().insert(
            (link, bid),
            Served { dev: dev.clone(), vid: 0, kick: kick.clone(), pre: Some(tx) },
        );
        let c = self.clone();
        let app = app.clone();
        tokio::spawn(async move {
            let mut io = LinkIo { c: c.clone(), link, bid, rx };
            match app.hub.pw_run(&mut io, &dev, &user, &ip).await {
                super::hub::PwResult::Ok(l) => {
                    let gone = match c.served.lock().unwrap().get_mut(&(link, bid)) {
                        Some(s) => {
                            s.vid = l.vid;
                            s.kick = l.kick.clone();
                            s.pre = None;
                            false
                        }
                        None => true,
                    };
                    if gone {
                        app.hub.detach_viewer(&dev, l.vid);
                        return;
                    }
                    c.pump(&app, link, bid, dev, l).await;
                }
                r => {
                    if matches!(r, super::hub::PwResult::Wrong) {
                        app.auth.fail(&key);
                    }
                    if c.served.lock().unwrap().remove(&(link, bid)).is_some() {
                        c.send(link, text(serde_json::json!({"t": "close", "bid": bid})));
                    }
                }
            }
        });
    }

    /// 把挂在本节点设备上的查看者与对端节点之间双向转发，直到任一方断开。
    async fn pump(self: &Arc<Self>, app: &Arc<App>, link: u64, bid: u64, dev: String, l: ViewerLink) {
        let ViewerLink { vid, kick, mut frames, mut ctrl } = l;
        let c = self.clone();
        {
            use axum::extract::ws::Message;
            loop {
                tokio::select! {
                    r = frames.changed() => {
                        if r.is_err() { break }
                        let Some(b) = frames.borrow_and_update().clone() else { continue };
                        let mut buf = Vec::with_capacity(8 + b.len());
                        buf.extend_from_slice(&bid.to_be_bytes());
                        buf.extend_from_slice(&b);
                        c.send(link, Frame::Bin(buf));
                    }
                    m = ctrl.recv() => match m {
                        Some(Message::Text(t)) => c.send(link, text(serde_json::json!({"t": "msg", "bid": bid, "m": t.as_str()}))),
                        Some(_) => {}
                        None => break,
                    },
                    _ = kick.notified() => break,
                }
            }
            app.hub.detach_viewer(&dev, vid);
            if c.served.lock().unwrap().remove(&(link, bid)).is_some() {
                c.send(link, text(serde_json::json!({"t": "close", "bid": bid})));
            }
        }
    }

    fn on_frame(self: &Arc<Self>, app: &Arc<App>, link: u64, f: Frame) {
        let t = match f {
            Frame::Bin(b) if b.len() >= 8 => {
                let bid = u64::from_be_bytes(b[..8].try_into().unwrap());
                if let Some(br) = self
                    .bridges
                    .lock()
                    .unwrap()
                    .get(&bid)
                    .filter(|br| br.link == link)
                {
                    br.frames
                        .send_replace(Some(axum::body::Bytes::copy_from_slice(&b[8..])));
                }
                return;
            }
            Frame::Bin(_) => return,
            Frame::Text(t) => t,
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) else {
            return;
        };
        let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
        let bid = v["bid"].as_u64().unwrap_or(0);
        match v["t"].as_str().unwrap_or("") {
            "hello" => {
                let node = s("node");
                if node == self.node_id {
                    // 种子列表里写了自己：断开，不再拨
                    if let Some(l) = self.links.lock().unwrap().get_mut(&link) {
                        l.node = node;
                        l.kick.notify_one();
                    }
                    return;
                }
                if let Some(l) = self.links.lock().unwrap().get_mut(&link) {
                    l.node = node.chars().take(64).collect();
                    l.name = s("name").chars().take(64).collect();
                    l.url = normalize_url(&s("url").chars().take(256).collect::<String>());
                    l.pw = v["pw"].as_bool() == Some(true);
                }
                println!("节点已连接：{}（{}）", s("name"), s("url"));
                app.hub.set_nodes(self.agent_nodes());
                // 对端刚连上：发一份本节点在线设备，并告诉它本节点知道的其他节点（对端会去连没连上的）
                self.send(
                    link,
                    text(
                        serde_json::json!({"t": "presence", "devices": app.hub.online_snapshot()}),
                    ),
                );
                self.send(
                    link,
                    text(serde_json::json!({"t": "peers", "urls": self.agent_nodes()})),
                );
            }
            "peers" => {
                let urls: Vec<String> =
                    serde_json::from_value(v["urls"].clone()).unwrap_or_default();
                let me = self.url();
                for u in urls.iter().take(64).map(|u| normalize_url(u)) {
                    if u.is_empty() || u == me || u.len() > 256 {
                        continue;
                    }
                    let linked = self.links.lock().unwrap().values().any(|l| l.url == u);
                    if !linked && !self.dialing.lock().unwrap().contains_key(&u) {
                        println!("从其他节点得知节点 {u}，开始连接");
                        self.spawn_dial(app, u, false);
                    }
                }
            }
            "presence" => {
                let devs: Vec<DeviceView> =
                    serde_json::from_value(v["devices"].clone()).unwrap_or_default();
                if let Some(l) = self.links.lock().unwrap().get_mut(&link) {
                    l.devices = devs
                        .into_iter()
                        .filter(|d| super::hub::is_device_id(&d.id))
                        .take(100_000)
                        .collect();
                }
            }
            "open" if v["pw"].as_bool() == Some(true) => self.serve_pw(app, link, bid, s("dev"), s("user"), s("ip")),
            "open" => self.serve(app, link, bid, s("dev"), s("user"), s("ip")),
            "msg" => {
                let m = s("m");
                if let Some(br) = self
                    .bridges
                    .lock()
                    .unwrap()
                    .get(&bid)
                    .filter(|b| b.link == link)
                {
                    let _ = br.ctrl.try_send(axum::extract::ws::Message::Text(m.into()));
                    return;
                }
                let sv = self
                    .served
                    .lock()
                    .unwrap()
                    .get(&(link, bid))
                    .map(|x| (x.dev.clone(), x.vid, x.pre.clone()));
                match sv {
                    Some((_, _, Some(pre))) => {
                        let _ = pre.send(m);
                    }
                    Some((dev, vid, None)) => app.hub.viewer_input(&dev, vid, &m),
                    None => {}
                }
            }
            "close" => {
                if let Some(br) = self
                    .bridges
                    .lock()
                    .unwrap()
                    .remove(&bid)
                    .filter(|b| b.link == link)
                {
                    br.kick.notify_one();
                }
                if let Some(sv) = self.served.lock().unwrap().remove(&(link, bid)) {
                    sv.kick.notify_one();
                }
            }
            "tok" => {
                let tok = s("token");
                let global = &app.cfg.agent_token;
                let domain = if !global.is_empty() && util::ct_eq(tok.as_bytes(), global.as_bytes())
                {
                    Some(String::new())
                } else {
                    app.auth.domains.domain_for_enroll_token(&tok)
                };
                self.send(
                    link,
                    text(serde_json::json!({"t": "tokr", "q": v["q"], "domain": domain})),
                );
            }
            // 代签设备证书：只有域在本节点上才签（域的签名密钥只在这里）
            "sign" => {
                let dom = s("dom");
                let bundle = (!dom.is_empty() && app.auth.domains.exists(&dom))
                    .then(|| app.hub.certs.issue(&dom, &s("id"), &s("pk"), None))
                    .flatten();
                self.send(
                    link,
                    text(serde_json::json!({"t": "signr", "q": v["q"], "bundle": bundle})),
                );
            }
            "tokr" | "signr" => {
                let q = v["q"].as_u64().unwrap_or(0);
                if let Some(tx) = self.pending.lock().unwrap().remove(&q) {
                    let _ = tx.send(v);
                }
            }
            _ => {}
        }
    }

    /// 一条节点间连接：登记、收发、断开清理。frames 来自对端，tx 发往对端。
    async fn run_link(
        self: &Arc<Self>,
        app: &Arc<App>,
        mut rx_in: mpsc::UnboundedReceiver<Frame>,
        tx: mpsc::UnboundedSender<Frame>,
        kick: Arc<Notify>,
    ) -> bool {
        let link = self.next();
        let _ = tx.send(self.hello());
        self.links.lock().unwrap().insert(
            link,
            Link {
                node: String::new(),
                name: String::new(),
                url: String::new(),
                tx,
                devices: vec![],
                kick: kick.clone(),
                pw: false,
            },
        );
        loop {
            tokio::select! {
                f = rx_in.recv() => match f {
                    Some(f) => self.on_frame(app, link, f),
                    None => break,
                },
                _ = kick.notified() => break,
            }
        }
        let gone = self.links.lock().unwrap().remove(&link);
        let is_self = gone.as_ref().is_some_and(|l| l.node == self.node_id);
        if let Some(l) = gone.filter(|l| !l.name.is_empty()) {
            println!("节点已断开：{}（{}）", l.name, l.url);
        }
        // 断开经这条连接的查看会话
        for (_, b) in self
            .bridges
            .lock()
            .unwrap()
            .extract_if(|_, b| b.link == link)
        {
            let _ = b.ctrl.try_send(axum::extract::ws::Message::Text(
                serde_json::json!({"type": "error", "msg": "device offline"})
                    .to_string()
                    .into(),
            ));
            b.kick.notify_one();
        }
        for (_, s) in self
            .served
            .lock()
            .unwrap()
            .extract_if(|(l, _), _| *l == link)
        {
            s.kick.notify_one();
        }
        app.hub.set_nodes(self.agent_nodes());
        is_self
    }

    /// 对端拨入（/ws/node）。
    pub async fn accept(self: Arc<Self>, app: Arc<App>, sock: axum::extract::ws::WebSocket) {
        use axum::extract::ws::Message;
        let (mut sink, mut stream) = sock.split();
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Frame>();
        let kick = Arc::new(Notify::new());
        let k2 = kick.clone();
        let reader = tokio::spawn(async move {
            while let Some(Ok(m)) = stream.next().await {
                let f = match m {
                    Message::Text(t) => Frame::Text(t.to_string()),
                    Message::Binary(b) => Frame::Bin(b.to_vec()),
                    Message::Close(_) => break,
                    _ => continue,
                };
                if in_tx.send(f).is_err() {
                    break;
                }
            }
            k2.notify_one();
        });
        let writer = tokio::spawn(async move {
            let mut ping = tokio::time::interval(Duration::from_secs(20));
            loop {
                let m = tokio::select! {
                    f = out_rx.recv() => match f {
                        Some(Frame::Text(t)) => Message::Text(t.into()),
                        Some(Frame::Bin(b)) => Message::Binary(b.into()),
                        None => break,
                    },
                    _ = ping.tick() => Message::Ping(Default::default()),
                };
                if sink.send(m).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        self.run_link(&app, in_rx, out_tx, kick).await;
        reader.abort();
        writer.abort();
    }

    /// 主动拨种子节点，断线后重连（拨到自己则停止）。
    fn spawn_dial(self: &Arc<Self>, app: &Arc<App>, peer: String, configured: bool) {
        let mut ds = self.dialing.lock().unwrap();
        if let Some(d) = ds.get(&peer) {
            if configured {
                d.configured.store(true, Ordering::Relaxed);
            }
            return;
        }
        let d = Arc::new(Dialer {
            configured: configured.into(),
            stop: false.into(),
            wake: Notify::new(),
            cur: Mutex::new(None),
            last_err: Mutex::new(String::new()),
        });
        ds.insert(peer.clone(), d.clone());
        tokio::spawn(self.clone().dial(app.clone(), peer, d));
    }

    async fn dial(self: Arc<Self>, app: Arc<App>, peer: String, d: Arc<Dialer>) {
        use tokio_tungstenite::tungstenite::Message;
        let mut backoff = 1u64;
        loop {
            if d.stop.load(Ordering::Relaxed) {
                break;
            }
            let key = self.conf.lock().unwrap().key.clone();
            let url = format!("{peer}/ws/node?key={}", enc(&key));
            let res = tokio::select! {
                r = tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::connect_async(url)) => r.unwrap_or_else(|_| Err(tokio_tungstenite::tungstenite::Error::Io(std::io::ErrorKind::TimedOut.into()))),
                _ = d.wake.notified() => continue,
            };
            match res {
                Ok((ws, _)) => {
                    backoff = 1;
                    d.last_err.lock().unwrap().clear();
                    let (mut sink, mut stream) = ws.split();
                    let (in_tx, in_rx) = mpsc::unbounded_channel();
                    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Frame>();
                    let kick = Arc::new(Notify::new());
                    *d.cur.lock().unwrap() = Some(kick.clone());
                    if d.stop.load(Ordering::Relaxed) {
                        kick.notify_one();
                    }
                    let k2 = kick.clone();
                    let reader = tokio::spawn(async move {
                        while let Some(Ok(m)) = stream.next().await {
                            let f = match m {
                                Message::Text(t) => Frame::Text(t),
                                Message::Binary(b) => Frame::Bin(b),
                                Message::Close(_) => break,
                                _ => continue,
                            };
                            if in_tx.send(f).is_err() {
                                break;
                            }
                        }
                        k2.notify_one();
                    });
                    let writer = tokio::spawn(async move {
                        let mut ping = tokio::time::interval(Duration::from_secs(20));
                        loop {
                            let m = tokio::select! {
                                f = out_rx.recv() => match f {
                                    Some(Frame::Text(t)) => Message::Text(t),
                                    Some(Frame::Bin(b)) => Message::Binary(b),
                                    None => break,
                                },
                                _ = ping.tick() => Message::Ping(vec![]),
                            };
                            if sink.send(m).await.is_err() {
                                break;
                            }
                        }
                        let _ = sink.close().await;
                    });
                    let is_self = self.run_link(&app, in_rx, out_tx, kick).await;
                    *d.cur.lock().unwrap() = None;
                    reader.abort();
                    writer.abort();
                    if is_self {
                        println!("种子节点 {peer} 是本节点自己，忽略");
                        *d.last_err.lock().unwrap() = "这是本节点自己的地址".into();
                        break;
                    }
                }
                Err(e) => {
                    let msg = match &e {
                        tokio_tungstenite::tungstenite::Error::Http(r) if r.status() == 401 => "集群密钥不一致".to_string(),
                        tokio_tungstenite::tungstenite::Error::Http(r) if r.status() == 404 => "对方不是 rdesk 服务端或版本过旧".to_string(),
                        _ => e.to_string(),
                    };
                    if !d.stop.load(Ordering::Relaxed) {
                        eprintln!("连接节点 {peer} 失败：{msg}");
                    }
                    *d.last_err.lock().unwrap() = msg;
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(backoff)) => {}
                _ = d.wake.notified() => {}
            }
            backoff = (backoff * 2).min(30);
        }
        // 只移除自己（同一地址可能已被重新加入）
        let mut ds = self.dialing.lock().unwrap();
        if ds.get(&peer).is_some_and(|x| Arc::ptr_eq(x, &d)) {
            ds.remove(&peer);
        }
    }

    /// 断开所有节点间连接、停止所有拨号（停用集群或换密钥时）。
    fn reset(&self) {
        for (_, d) in self.dialing.lock().unwrap().drain() {
            d.cancel();
        }
        for l in self.links.lock().unwrap().values() {
            l.kick.notify_one();
        }
    }

    fn dial_configured(self: &Arc<Self>, app: &Arc<App>) {
        if !self.enabled() {
            return;
        }
        for p in self.conf().peers {
            self.spawn_dial(app, p, true);
        }
    }

    /// 管理后台：节点列表（手动配置的种子节点、自动得知的节点、对方连进来的节点）。
    pub fn peers_view(&self) -> Vec<PeerView> {
        let mut out: Vec<PeerView> = vec![];
        let conf = self.conf();
        let ds: Vec<(String, Arc<Dialer>)> = self.dialing.lock().unwrap().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let links = self.links.lock().unwrap();
        let mut seen_nodes = std::collections::HashSet::new();
        let mut push_link = |out: &mut Vec<PeerView>, l: &Link| {
            if l.node.is_empty() || l.node == self.node_id || !seen_nodes.insert(l.node.clone()) {
                return;
            }
            if let Some(p) = out.iter_mut().find(|p| !l.url.is_empty() && p.url == l.url) {
                p.connected = true;
                p.name = l.name.clone();
                p.devices = l.devices.len();
                p.error.clear();
            } else {
                out.push(PeerView { url: l.url.clone(), name: l.name.clone(), connected: true, configured: false, devices: l.devices.len(), error: String::new() });
            }
        };
        for p in &conf.peers {
            let d = ds.iter().find(|(k, _)| k == p).map(|(_, d)| d);
            out.push(PeerView {
                url: p.clone(),
                name: String::new(),
                connected: false,
                configured: true,
                devices: 0,
                error: d.map(|d| d.last_err.lock().unwrap().clone()).unwrap_or_default(),
            });
        }
        for (k, d) in &ds {
            if !out.iter().any(|p| &p.url == k) {
                out.push(PeerView { url: k.clone(), name: String::new(), connected: false, configured: false, devices: 0, error: d.last_err.lock().unwrap().clone() });
            }
        }
        for l in links.values() {
            push_link(&mut out, l);
        }
        out
    }

    /// 管理后台：修改本节点设置（密钥为空 = 停用集群）。立即生效并保存。
    pub fn set_conf(self: &Arc<Self>, app: &Arc<App>, key: String, name: String, url: String) -> Result<(), String> {
        let key = key.trim().to_string();
        if !key.is_empty() && (key.len() < 8 || key.len() > 128 || key.chars().any(|c| c.is_whitespace() || c.is_control())) {
            return Err("集群密钥为 8～128 个字符，不含空格".into());
        }
        let url = normalize_url(&url);
        if !url.is_empty() {
            check_url(&url)?;
        }
        let name: String = name.trim().chars().take(64).collect();
        let changed = {
            let mut c = self.conf.lock().unwrap();
            let changed = c.key != key || c.url != url || c.name != name;
            c.key = key;
            c.url = url;
            if !name.is_empty() {
                c.name = name;
            }
            changed
        };
        if !changed {
            return Ok(());
        }
        self.save();
        // 设置变了：断开重连，让对端拿到新的名称、地址，或按新密钥重新认证
        self.reset();
        self.dial_configured(app);
        app.hub.set_nodes(self.agent_nodes());
        Ok(())
    }

    /// 管理后台：添加种子节点。
    pub fn add_peer(self: &Arc<Self>, app: &Arc<App>, url: &str) -> Result<String, String> {
        let url = normalize_url(url);
        check_url(&url)?;
        if url == self.url() {
            return Err("这是本节点自己的地址".into());
        }
        {
            let mut c = self.conf.lock().unwrap();
            if c.peers.len() >= 64 {
                return Err("种子节点最多 64 个".into());
            }
            if !c.peers.contains(&url) {
                c.peers.push(url.clone());
            }
        }
        self.save();
        if self.enabled() {
            self.spawn_dial(app, url.clone(), true);
        }
        Ok(url)
    }

    /// 管理后台：移除种子节点（不再主动连接它；对方如果也配置了本节点，仍会连进来）。
    pub fn remove_peer(self: &Arc<Self>, app: &Arc<App>, url: &str) {
        let url = normalize_url(url);
        self.conf.lock().unwrap().peers.retain(|p| p != &url);
        self.save();
        if let Some(d) = self.dialing.lock().unwrap().remove(&url) {
            d.cancel();
        }
        for l in self.links.lock().unwrap().values().filter(|l| l.url == url) {
            l.kick.notify_one();
        }
        app.hub.set_nodes(self.agent_nodes());
    }

    /// 启动：拨所有种子节点；本节点在线设备变化时（合并 300ms 内的变化）推送给所有节点。
    pub fn start(self: &Arc<Self>, app: &Arc<App>) {
        app.hub.set_nodes(self.agent_nodes());
        self.dial_configured(app);
        let c = self.clone();
        let app = app.clone();
        tokio::spawn(async move {
            let mut w = app.hub.watch_presence();
            while w.changed().await.is_ok() {
                tokio::time::sleep(Duration::from_millis(300)).await;
                w.borrow_and_update();
                let f = serde_json::json!({"t": "presence", "devices": app.hub.online_snapshot()})
                    .to_string();
                for l in c.links.lock().unwrap().values() {
                    let _ = l.tx.send(Frame::Text(f.clone()));
                }
            }
        });
    }
}
