//! 内置服务端：`rdesk-agent server ...`
//! 设备中心（Agent 注册与在线表）、管理后台（内嵌网页）、信令转发、STUN/TURN、登录。
//! 命令行参数、环境变量、HTTP/WS 路径与消息协议与原 Go 版 rdesk-server 保持一致。

mod auth;
mod certs;
mod cluster;
mod domain;
mod domain_api;
#[cfg(test)]
mod http_tests;
mod hub;
mod tls;
mod ts;
mod turn;
mod util;
pub(crate) mod web;

use axum::{
    extract::{ConnectInfo, Query, State, WebSocketUpgrade},
    http::{header, HeaderMap, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{any, get, post},
    Extension, Json, Router,
};
use std::collections::HashMap;
use std::sync::Arc;

pub struct Config {
    pub addr: String,
    pub agent_token: String,
    pub admin_user: String,
    pub admin_pass: String,
    pub no_auth: bool,
    pub turn_port: u16,
    pub public_ip: String,
    pub relay_ports: String,
    pub public_host: String,
    pub tls_cert: String,
    pub tls_key: String,
    pub data: String,
    pub allow_register: bool,
    /// 多服务器：节点间共享密钥（为空则不启用，与单机版行为一致）
    pub cluster_key: String,
    /// 多服务器：种子节点地址（逗号分隔）
    pub peers: Vec<String>,
    /// 多服务器：本节点给 Agent 与其他节点用的地址，例如 ws://1.2.3.4:8080
    pub node_url: String,
    /// 多服务器：节点名（后台显示），默认主机名
    pub node_name: String,
}

fn env(k: &str, def: &str) -> String {
    std::env::var(k)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| def.to_string())
}

const USAGE: &str = "用法：rdesk-agent server [参数]
  -addr :8080            HTTP 监听地址（RDESK_ADDR）
  -agent-token 令牌      全局 Agent 注册令牌（RDESK_AGENT_TOKEN，可空：只接受域设备注册令牌 d.<域>.<密钥>）
  -admin-user admin      后台用户名（RDESK_ADMIN_USER）
  -admin-pass 密码       后台密码（RDESK_ADMIN_PASS，必填，除非 -no-auth）
  -no-auth               关闭后台登录（仅限测试！RDESK_NO_AUTH=1）
  -turn-port 3478        内置 STUN/TURN 的 UDP 端口，0 表示关闭（RDESK_TURN_PORT）
  -public-ip IP          TURN 中继对外公网 IP（云主机 NAT 后面时必填，RDESK_PUBLIC_IP）
  -relay-ports 49160-49200  TURN 中继 UDP 端口范围（RDESK_RELAY_PORTS）
  -public-host 主机名    浏览器访问 TURN 用的主机名，默认取请求的 Host（RDESK_PUBLIC_HOST）
  -tls-cert / -tls-key   TLS 证书与私钥（可选，RDESK_TLS_CERT / RDESK_TLS_KEY）
  -data rdesk-data/domains.json  域与成员数据文件（RDESK_DATA）
  -allow-register        允许任何人自助注册域，默认开启；-allow-register=false 关闭（RDESK_ALLOW_REGISTER=0）
多服务器（可选，不设集群密钥时与单机版完全相同；也可在管理后台“集群”页设置，保存在数据目录的 cluster.json）：
  -cluster-key 密钥      节点间共享密钥，所有节点相同（RDESK_CLUSTER_KEY）
  -peers ws://a:8080,…   种子节点，至少写一个其他节点；其余节点会自动互相得知（RDESK_PEERS）
  -node-url ws://本机:8080  本节点对外地址，下发给 Agent 作备用服务器、告诉其他节点（RDESK_NODE_URL）
  -node-name 名称        节点名，后台显示用，默认主机名（RDESK_NODE_NAME）";

/// 解析参数：兼容 Go flag 风格（-name value、-name=value、--name value，布尔量可单独出现）。
pub fn parse_args(raw: &[String]) -> Result<Config, String> {
    let mut c = Config {
        addr: env("RDESK_ADDR", ":8080"),
        agent_token: env("RDESK_AGENT_TOKEN", ""),
        admin_user: env("RDESK_ADMIN_USER", "admin"),
        admin_pass: env("RDESK_ADMIN_PASS", ""),
        no_auth: std::env::var("RDESK_NO_AUTH").as_deref() == Ok("1"),
        turn_port: env("RDESK_TURN_PORT", "3478").parse().unwrap_or(3478),
        public_ip: env("RDESK_PUBLIC_IP", ""),
        relay_ports: env("RDESK_RELAY_PORTS", "49160-49200"),
        public_host: env("RDESK_PUBLIC_HOST", ""),
        tls_cert: env("RDESK_TLS_CERT", ""),
        tls_key: env("RDESK_TLS_KEY", ""),
        data: env("RDESK_DATA", "rdesk-data/domains.json"),
        allow_register: env("RDESK_ALLOW_REGISTER", "1") != "0",
        cluster_key: env("RDESK_CLUSTER_KEY", ""),
        peers: split_list(&env("RDESK_PEERS", "")),
        node_url: env("RDESK_NODE_URL", ""),
        node_name: env("RDESK_NODE_NAME", ""),
    };
    let mut it = raw.iter();
    while let Some(a) = it.next() {
        let name = a.trim_start_matches('-');
        if name.len() == a.len() {
            return Err(format!("无法识别的参数 {a}"));
        }
        let (name, inline) = match name.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (name, None),
        };
        if name == "h" || name == "help" {
            return Err(String::new());
        }
        // 布尔参数：与 Go flag 一致，只能用 -x 或 -x=false 形式
        let as_bool = |v: Option<String>| v.map(|v| v != "false" && v != "0").unwrap_or(true);
        if name == "no-auth" {
            c.no_auth = as_bool(inline);
            continue;
        }
        if name == "allow-register" {
            c.allow_register = as_bool(inline);
            continue;
        }
        let v = match inline {
            Some(v) => v,
            None => it
                .next()
                .cloned()
                .ok_or_else(|| format!("参数 -{name} 缺少取值"))?,
        };
        match name {
            "addr" => c.addr = v,
            "agent-token" => c.agent_token = v,
            "admin-user" => c.admin_user = v,
            "admin-pass" => c.admin_pass = v,
            "turn-port" => {
                c.turn_port = v.parse().map_err(|_| format!("无效的 -turn-port：{v}"))?
            }
            "public-ip" => c.public_ip = v,
            "relay-ports" => c.relay_ports = v,
            "public-host" => c.public_host = v,
            "tls-cert" => c.tls_cert = v,
            "tls-key" => c.tls_key = v,
            "data" => c.data = v,
            "cluster-key" => c.cluster_key = v,
            "peers" => c.peers = split_list(&v),
            "node-url" => c.node_url = v,
            "node-name" => c.node_name = v,
            _ => return Err(format!("未知参数 -{name}")),
        }
    }

    if c.admin_pass.is_empty() && !c.no_auth {
        return Err("必须设置 -admin-pass（或环境变量 RDESK_ADMIN_PASS）".into());
    }
    Ok(c)
}

/// 逗号分隔的列表，去掉空项。
fn split_list(s: &str) -> Vec<String> {
    s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()
}

/// Go 的 ":8080" 写法表示监听所有地址。
fn listen_addr(addr: &str) -> String {
    if addr.starts_with(':') {
        format!("0.0.0.0{addr}")
    } else {
        addr.to_string()
    }
}

pub struct App {
    pub cfg: Config,
    pub auth: auth::Auth,
    pub hub: hub::Hub,
    pub turn: Option<Arc<turn::TurnServer>>,
    /// 多服务器（未设置 -cluster-key 时为 None）
    pub cluster: Option<Arc<cluster::Cluster>>,
}

type Shared = State<Arc<App>>;

/// 服务端启动时间（管理后台“服务器信息”用）。
static STARTED: std::sync::LazyLock<std::time::SystemTime> =
    std::sync::LazyLock::new(std::time::SystemTime::now);

pub fn router(app: Arc<App>) -> Router {
    std::sync::LazyLock::force(&STARTED);
    // 需要登录的部分：网页、设备列表、ICE、登出、查看端 WebSocket
    let admin = Router::new()
        .route("/api/devices", get(api_devices))
        .route("/api/devices/remove", post(api_device_remove))
        .route("/api/server", get(api_server))
        .route("/api/ice", get(api_ice))
        .route("/api/sessions", get(api_sessions))
        .route("/api/cluster", get(api_cluster).post(api_cluster_set))
        .route("/api/cluster/peers", post(api_cluster_peer_add))
        .route("/api/cluster/peers/remove", post(api_cluster_peer_remove))
        .route("/api/logout", any(auth::handle_logout))
        .route("/ws/view", get(ws_view))
        .merge(domain_api::admin_routes())
        .fallback(web::serve)
        .layer(middleware::from_fn_with_state(app.clone(), auth::require));

    Router::new()
        .route("/ws/agent", get(ws_agent))
        .route("/ws/node", get(ws_node))
        // 设备加入码：客户端用它换取域设备注册令牌；/join/<码> 是发给用户的加入链接
        .route("/ws/join", get(ws_join))
        .route("/join/{code}", get(join_page))
        // 设备加入申请：没有加入码时客户端提交申请，等管理员在后台批准
        .route("/ws/apply", get(ws_apply))
        // 设备 ID + 访问密码：不需要登录，密码由双方客户端用 SPAKE2 校验，服务端只转发（按来源 IP 限速）
        .route("/ws/pview", get(ws_pview))
        .route(
            "/api/login",
            post(auth::handle_login).fallback(method_not_allowed),
        )
        .route("/login.html", get(web::serve))
        // 色境样式与脚本：登录页也要用（App 内按色境着色），不含任何数据
        .route("/theme/realms.css", get(web::serve))
        .route("/theme/realm.js", get(web::serve))
        .merge(domain_api::public_routes())
        .merge(admin)
        .with_state(app)
}

pub async fn run(raw: &[String]) -> i32 {
    let cfg = match parse_args(raw) {
        Ok(c) => c,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("{e}");
            }
            eprintln!("{USAGE}");
            return 2;
        }
    };
    let tls = if cfg.tls_cert.is_empty() {
        None
    } else {
        match tls::load_acceptor(&cfg.tls_cert, &cfg.tls_key) {
            Ok(a) => Some(a),
            Err(e) => {
                eprintln!("{e}");
                return 1;
            }
        }
    };
    if cfg.agent_token.is_empty() {
        println!("未设置 -agent-token：仅接受域设备注册令牌（d.<域>.<密钥>）");
    }
    let store = match domain::DomainStore::open(Some(cfg.data.clone().into())) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("读取域数据 {} 失败：{e}", cfg.data);
            return 1;
        }
    };
    println!("域数据：{}（自助注册：{}）", cfg.data, cfg.allow_register);
    // 设备登记表（数字设备 ID）与域数据放在同一目录
    let dev_path = std::path::Path::new(&cfg.data).with_file_name("devices.json");
    let hub = match hub::Hub::open(cfg.turn_port, Some(dev_path.clone())) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("读取设备数据 {} 失败：{e}", dev_path.display());
            return 1;
        }
    };
    println!("设备数据：{}", dev_path.display());
    let mut secret = [0u8; 32];
    getrandom::getrandom(&mut secret).expect("系统随机数不可用");

    let mut turn = None;
    if cfg.turn_port > 0 {
        let ip = if cfg.public_ip.is_empty() {
            None
        } else {
            match cfg.public_ip.parse() {
                Ok(ip) => Some(ip),
                Err(_) => {
                    eprintln!("无效的 -public-ip：{}", cfg.public_ip);
                    return 2;
                }
            }
        };
        // 与 Go 版一致：不含 "-" 表示中继使用随机端口
        let ports = if cfg.relay_ports.contains('-') {
            match turn::parse_port_range(&cfg.relay_ports) {
                Some(r) => r,
                None => {
                    eprintln!("无效的 -relay-ports：{}", cfg.relay_ports);
                    return 2;
                }
            }
        } else {
            (0, 0)
        };
        match turn::TurnServer::start(cfg.turn_port, ip, secret.to_vec(), ports).await {
            Ok(t) => {
                println!(
                    "STUN/TURN 监听 udp :{}，中继地址 {}，中继端口 {}",
                    cfg.turn_port, t.public_ip, cfg.relay_ports
                );
                turn = Some(t);
            }
            Err(e) => {
                eprintln!("启动 TURN 失败：{e}");
                return 1;
            }
        }
    }

    if cfg.no_auth {
        eprintln!(
            "⚠️  已关闭后台登录（-no-auth）：同一网络内任何人都能查看和控制设备，仅限测试使用"
        );
    }
    let addr = listen_addr(&cfg.addr);
    // 集群配置与域数据放在同一目录；启动参数给出的项覆盖文件
    let cl_path = std::path::Path::new(&cfg.data).with_file_name("cluster.json");
    let over = cluster::Conf { key: cfg.cluster_key.clone(), name: cfg.node_name.clone(), url: cfg.node_url.clone(), peers: cfg.peers.clone() };
    let cluster = match cluster::Cluster::open(cl_path.clone(), over) {
        Ok(c) => Some(Arc::new(c)),
        Err(e) => {
            eprintln!("读取集群配置 {} 失败：{e}", cl_path.display());
            return 1;
        }
    };
    // 后台改过的管理员账号存在同一目录的 admin.json，优先于 -admin-user/-admin-pass
    let auth = match auth::Auth::new(
        &cfg.admin_user,
        &cfg.admin_pass,
        secret.to_vec(),
        cfg.no_auth,
        tls.is_some(),
        store,
        cfg.allow_register,
    )
    .with_admin_file(std::path::Path::new(&cfg.data).with_file_name("admin.json"))
    {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let app = Arc::new(App {
        auth,
        hub,
        turn,
        cluster,
        cfg,
    });
    install_cert_hook(&app);
    if let Some(c) = &app.cluster {
        let conf = c.conf();
        if c.enabled() {
            println!("多服务器：节点 {}（{}），种子节点 {:?}", conf.name, if conf.url.is_empty() { "未设置 -node-url" } else { &conf.url }, conf.peers);
        } else if !conf.peers.is_empty() || !conf.url.is_empty() {
            println!("多服务器未启用：未设置集群密钥（-cluster-key 或管理后台“集群”页）");
        }
        c.start(&app);
    }
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("监听 {addr} 失败：{e}");
            return 1;
        }
    };
    println!(
        "rdesk-server listening on {addr}{}",
        if tls.is_some() { "（HTTPS）" } else { "" }
    );
    let r = router(app);
    let res = match tls {
        Some(acc) => match tls::TlsListener::new(listener, acc) {
            Ok(l) => axum::serve(l, r.into_make_service_with_connect_info::<tls::Peer>()).await,
            Err(e) => Err(e),
        },
        None => {
            axum::serve(
                listener,
                r.into_make_service_with_connect_info::<tls::Peer>(),
            )
            .await
        }
    };
    if let Err(e) = res {
        eprintln!("服务退出：{e}");
        return 1;
    }
    0
}

/// 取浏览器访问用的主机名：去掉端口，保留 IPv6 方括号外的地址。
fn host_only(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    match host.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') && p.chars().all(|c| c.is_ascii_digit()) => h,
        _ => host,
    }
}

async fn method_not_allowed() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, "method not allowed").into_response()
}

async fn api_devices(
    State(app): Shared,
    Extension(who): Extension<auth::Identity>,
) -> impl IntoResponse {
    let mut list = app.hub.list(&who);
    // 多服务器：合并其他节点上的在线设备（本节点在线的优先；本节点只有离线记录的换成对端的在线资料）
    if let Some(c) = &app.cluster {
        for d in c.remote_devices().into_iter().filter(|d| who.can_see(&d.domain)) {
            match list.iter_mut().find(|x| x.id == d.id) {
                Some(x) if x.online => {}
                Some(x) => *x = d,
                None => list.push(d),
            }
        }
        list.sort_by(|a, b| a.name.cmp(&b.name));
    }
    Json(list)
}

/// 活动会话（远程状态）：仅系统管理员与域所有者/管理员可看，成员看不到其他人的 IP。
async fn api_sessions(
    State(app): Shared,
    Extension(who): Extension<auth::Identity>,
) -> Response {
    if !matches!(who.role.as_str(), "system" | "owner" | "admin") {
        return (StatusCode::FORBIDDEN, Json(serde_json::json!({"error": "需要管理员权限"}))).into_response();
    }
    Json(app.hub.sessions(&who)).into_response()
}

/// 连接方 IP：直连时取 TCP 对端地址；对端是本机（前面有反向代理）时取 X-Forwarded-For / X-Real-IP。
fn client_ip(peer: Option<Extension<ConnectInfo<tls::Peer>>>, headers: &HeaderMap) -> String {
    let peer = peer.map(|Extension(ConnectInfo(p))| p.0);
    let behind_proxy = peer.map_or(true, |a| a.ip().is_loopback());
    if behind_proxy {
        let h = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).map(str::to_string);
        if let Some(ip) = h("x-forwarded-for")
            .and_then(|v| v.split(',').next().map(|s| s.trim().to_string()))
            .or_else(|| h("x-real-ip"))
            .filter(|s| !s.is_empty() && s.len() <= 64)
        {
            return ip;
        }
    }
    peer.map(|a| a.ip().to_canonical().to_string()).unwrap_or_default()
}

#[derive(serde::Deserialize)]
struct RemoveReq {
    id: String,
    #[serde(default)]
    domain: String,
}

/// 是否可管理（移除）某个域的设备：系统管理员，或该域的所有者/管理员。
fn can_manage(who: &auth::Identity, domain: &str) -> bool {
    who.is_system() || (who.domain == domain && matches!(who.role.as_str(), "owner" | "admin"))
}

/// 从列表移除离线设备（id 为数字设备 ID；兼容旧写法：域 + 机器 ID）。域成员只能操作本域设备。
async fn api_device_remove(
    State(app): Shared,
    Extension(who): Extension<auth::Identity>,
    Json(req): Json<RemoveReq>,
) -> Response {
    let hint = if who.is_system() {
        req.domain
    } else {
        who.domain.clone()
    };
    let Some(id) = app.hub.resolve(&who, &hint, &req.id) else {
        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": "设备不存在"}))).into_response();
    };
    let domain = app.hub.domain_of(&id).unwrap_or_default();
    if !can_manage(&who, &domain) {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": "只有管理员可以移除设备"})),
        )
            .into_response();
    }
    match app.hub.remove(&id) {
        Ok(()) => Json(serde_json::json!({"ok": true})).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": e})),
        )
            .into_response(),
    }
}

/// 服务器信息：版本、启动时间、TURN 是否开启；系统管理员额外拿到全局 Agent 令牌（用于生成安装命令）。
async fn api_server(
    State(app): Shared,
    Extension(who): Extension<auth::Identity>,
) -> impl IntoResponse {
    let mut out = serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "started": util::rfc3339(*STARTED),
        "turn": app.turn.is_some(),
        "allow_register": app.cfg.allow_register,
    });
    if who.is_system() {
        out["agent_token"] = serde_json::json!(app.cfg.agent_token);
        if let Some(c) = app.cluster.as_ref().filter(|c| c.enabled()) {
            let peers: Vec<_> = c.peer_list().into_iter()
                .map(|(name, url, devices)| serde_json::json!({"name": name, "url": url, "devices": devices}))
                .collect();
            out["node"] = serde_json::json!({"name": c.name(), "url": c.url(), "peers": peers});
        }
    }
    Json(out)
}

/// 浏览器的 ICE 服务器配置：每次签发 1 小时有效的临时 TURN 凭证。
async fn api_ice(State(app): Shared, headers: HeaderMap) -> impl IntoResponse {
    Json(serde_json::json!({ "iceServers": ice_servers(&app, &headers) }))
}

/// 本服务器的 STUN/TURN（TURN 为一小时有效的临时凭证）。
fn ice_servers(app: &App, headers: &HeaderMap) -> serde_json::Value {
    let mut servers = vec![];
    if let Some(t) = &app.turn {
        let host = if app.cfg.public_host.is_empty() {
            let h = headers
                .get(header::HOST)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            host_only(h).to_string()
        } else {
            app.cfg.public_host.clone()
        };
        let hp = if host.contains(':') {
            format!("[{host}]:{}", app.cfg.turn_port)
        } else {
            format!("{host}:{}", app.cfg.turn_port)
        };
        let (user, pass) = t.credentials("viewer", std::time::Duration::from_secs(3600));
        servers.push(serde_json::json!({"urls": [format!("stun:{hp}")]}));
        servers.push(serde_json::json!({"urls": [format!("turn:{hp}?transport=udp")], "username": user, "credential": pass}));
    }
    serde_json::Value::Array(servers)
}

/// Agent 令牌：全局令牌 → 不属于任何域；域设备注册令牌 → 归入该域。
fn agent_domain(app: &App, tok: &str) -> Option<String> {
    let global = &app.cfg.agent_token;
    if !global.is_empty() && util::ct_eq(tok.as_bytes(), global.as_bytes()) {
        return Some(String::new());
    }
    app.auth.domains.domain_for_enroll_token(tok)
}

// WebSocketUpgrade 用 Result 接收：先做鉴权（与 Go 版顺序一致：未授权 401，再检查升级头）
type Upgrade = Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>;

/// 设备证书的签发方式：全局设备（域为空）在集群里用集群密钥派生的公共密钥；
/// 本节点上的域用本节点的域密钥；本节点不认识的域（在其他节点上）请域所在节点代签。
pub(crate) fn install_cert_hook(app: &Arc<App>) {
    let weak = Arc::downgrade(app);
    app.hub.set_cert_hook(Arc::new(move |dom: String, id: String, pk: String| {
        let weak = weak.clone();
        Box::pin(async move {
            let app = weak.upgrade()?;
            let cl = app.cluster.as_ref().filter(|c| c.enabled());
            if dom.is_empty() {
                let g = cl.map(|c| certs::cluster_global_key(&c.conf().key));
                return app.hub.certs.issue("", &id, &pk, g.as_ref());
            }
            match cl {
                Some(c) if !app.auth.domains.exists(&dom) => c.remote_cert(&dom, &id, &pk).await,
                _ => app.hub.certs.issue(&dom, &id, &pk, None),
            }
        })
    }));
}

async fn ws_agent(
    State(app): Shared,
    Query(q): Query<HashMap<String, String>>,
    peer: Option<Extension<ConnectInfo<tls::Peer>>>,
    headers: HeaderMap,
    ws: Upgrade,
) -> Response {
    let ip = client_ip(peer, &headers);
    let token = q.get("token").map(String::as_str).unwrap_or("");
    let mut domain = agent_domain(&app, token);
    // 多服务器：本节点不认识的令牌（别的节点上的域）向其他节点核验
    if domain.is_none() {
        if let Some(c) = &app.cluster {
            domain = c.check_token(token).await;
        }
    }
    let Some(domain) = domain else {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    };
    let Some(mut info) = hub::AgentInfo::from_query(&q) else {
        return (StatusCode::BAD_REQUEST, "id required").into_response();
    };
    info.addr = ip;
    match ws {
        Ok(ws) => {
            ws.on_upgrade(move |sock| async move { app.hub.handle_agent(sock, domain, info).await })
        }
        Err(e) => e.into_response(),
    }
}

/// 兑换设备加入码：成功则升级为 WebSocket，发一条 joined{domain,name,token} 后关闭；
/// 加入码无效 → 401（同一 IP 失败过多 → 429）。用 WebSocket 是为了让客户端复用已有的 ws/wss 连接代码（含 TLS）。
async fn ws_join(
    State(app): Shared,
    Query(q): Query<HashMap<String, String>>,
    peer: Option<Extension<ConnectInfo<tls::Peer>>>,
    headers: HeaderMap,
    ws: Upgrade,
) -> Response {
    let ip = client_ip(peer, &headers);
    let key = format!("join:{ip}");
    if app.auth.too_many(&key) {
        return (StatusCode::TOO_MANY_REQUESTS, "too many attempts").into_response();
    }
    // 不是 WebSocket 升级请求时不消耗加入码
    let ws = match ws {
        Ok(ws) => ws,
        Err(e) => return e.into_response(),
    };
    let code = q.get("code").cloned().unwrap_or_default();
    let store = app.auth.domains.clone();
    let res = tokio::task::spawn_blocking(move || store.redeem_join_code(&code)).await;
    let joined = match res {
        Ok(Ok(j)) => j,
        _ => {
            app.auth.fail(&key);
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            return (StatusCode::UNAUTHORIZED, "bad join code").into_response();
        }
    };
    println!("设备加入码兑换成功：域 {}（来自 {ip}）", joined.domain);
    ws.on_upgrade(move |mut sock| async move {
        use axum::extract::ws::Message;
        let v = serde_json::json!({"type": "joined", "domain": joined.domain, "name": joined.name, "token": joined.token});
        let _ = sock.send(Message::Text(v.to_string().into())).await;
        let _ = sock.send(Message::Close(None)).await;
    })
}

/// 设备加入申请（WebSocket，连接保持到有结果或 10 分钟，客户端断开后凭 rid+secret 重连续等）：
///   新申请：/ws/apply?domain=&name=&host=&os=  → 先发 pending{rid,secret}
///   续等：  /ws/apply?domain=&rid=&secret=      → pending 时不发消息，继续等
/// 批准 → joined{domain,name,token}；拒绝/过期/不存在 → rejected；域不存在 → 404（升级前），同一 IP 新申请过多 → 429。
async fn ws_apply(
    State(app): Shared,
    Query(q): Query<HashMap<String, String>>,
    peer: Option<Extension<ConnectInfo<tls::Peer>>>,
    headers: HeaderMap,
    ws: Upgrade,
) -> Response {
    use axum::extract::ws::Message;
    let ip = client_ip(peer, &headers);
    let ws = match ws {
        Ok(ws) => ws,
        Err(e) => return e.into_response(),
    };
    let arg = |k: &str| q.get(k).cloned().unwrap_or_default();
    let domain = domain::normalize_domain_id(&arg("domain"));
    let (rid, secret, fresh) = if q.contains_key("rid") {
        (arg("rid"), arg("secret"), false)
    } else {
        let key = format!("apply:{ip}");
        if app.auth.too_many(&key) {
            return (StatusCode::TOO_MANY_REQUESTS, "too many requests").into_response();
        }
        app.auth.fail(&key); // 新申请都计数：同一 IP 10 分钟内有上限
        let store = app.auth.domains.clone();
        let (d, n, h, o, i) = (domain.clone(), arg("name"), arg("host"), arg("os"), ip.clone());
        match tokio::task::spawn_blocking(move || store.create_request(&d, &n, &h, &o, &i)).await {
            Ok(Ok((rid, secret))) => {
                println!("收到设备加入申请：域 {domain}，设备 {}（来自 {ip}）", arg("host"));
                (rid, secret, true)
            }
            Ok(Err(domain::DomainError::NoDomain)) => return (StatusCode::NOT_FOUND, "no such domain").into_response(),
            Ok(Err(domain::DomainError::TooManyRequests)) => {
                return (StatusCode::TOO_MANY_REQUESTS, "too many pending requests").into_response()
            }
            _ => return (StatusCode::INTERNAL_SERVER_ERROR, "error").into_response(),
        }
    };
    ws.on_upgrade(move |mut sock| async move {
        if fresh {
            let v = serde_json::json!({"type": "pending", "rid": rid, "secret": secret});
            if sock.send(Message::Text(v.to_string().into())).await.is_err() {
                return;
            }
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
        let mut n = 0u32;
        loop {
            let (store, d, r, s) = (app.auth.domains.clone(), domain.clone(), rid.clone(), secret.clone());
            let st = tokio::task::spawn_blocking(move || store.request_state(&d, &r, &s)).await;
            let out = match st {
                Ok(domain::RequestState::Pending) => None,
                Ok(domain::RequestState::Approved(j)) => {
                    println!("设备加入申请已批准，令牌已发给客户端：域 {}", j.domain);
                    Some(serde_json::json!({"type": "joined", "domain": j.domain, "name": j.name, "token": j.token}))
                }
                _ => Some(serde_json::json!({"type": "rejected"})),
            };
            if let Some(v) = out {
                let _ = sock.send(Message::Text(v.to_string().into())).await;
                let _ = sock.send(Message::Close(None)).await;
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                let _ = sock.send(Message::Close(None)).await;
                return;
            }
            n += 1;
            if n % 15 == 0 && sock.send(Message::Ping(Vec::new().into())).await.is_err() {
                return;
            }
            // 等 2 秒；期间客户端断开就结束
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
                m = sock.recv() => match m {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                    _ => {}
                },
            }
        }
    })
}

/// 加入链接 /join/<码> 在浏览器里打开时的说明页（链接本身由客户端解析，不在网页里兑换）
async fn join_page(axum::extract::Path(code): axum::extract::Path<String>) -> Response {
    let code = domain::normalize_join_code(&code)
        .map(|c| format!("{}-{}", &c[..4], &c[4..]))
        .unwrap_or_default();
    let body = format!(
        r#"<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>加入 rdesk</title>
<style>body{{margin:0;font:15px/1.6 -apple-system,"PingFang SC","Microsoft YaHei",sans-serif;background:#eef2f5;color:#1f2a33;display:flex;min-height:100vh;align-items:center;justify-content:center}}
main{{background:#fff;border-radius:12px;padding:28px 32px;max-width:440px;margin:16px;box-shadow:0 6px 24px rgba(0,0,0,.08)}}h1{{font-size:20px;margin:0 0 8px}}
.code{{font:600 26px ui-monospace,Menlo,monospace;letter-spacing:3px;background:#f3f6f8;border-radius:8px;padding:10px 14px;text-align:center;margin:16px 0}}ol{{padding-left:20px}}a{{color:#2a8f7c}}
@media (prefers-color-scheme:dark){{body{{background:#14181c;color:#e3e8ec}}main{{background:#1d2328}}.code{{background:#262d33}}}}</style></head>
<body><main><h1>加入 rdesk</h1>{}
<ol><li>安装并打开 rdesk 客户端（<a href="https://github.com/luckySpro/newRemote/releases/latest">下载</a>）</li>
<li>在“开始使用”里粘贴这条链接（或只输入上面的加入码），点“加入”</li></ol>
<p style="color:#7d8992;font-size:13px">加入后这台电脑会出现在团队的设备列表里，可以被团队成员远程管理。</p></main></body></html>"#,
        if code.is_empty() {
            "<p>这条加入链接不完整，请向管理员重新索取。</p>".to_string()
        } else {
            format!(r#"<p>你收到了一个设备加入码：</p><div class="code">{code}</div>"#)
        }
    );
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-store")], body).into_response()
}

/// 设备 ID + 访问密码连接（/ws/pview?id=&name=）：跨域、跨令牌也能连，不需要后台账号。
/// 认证在查看端客户端与被控端 Agent 之间进行（SPAKE2），服务端只转发；同一来源 IP 失败过多 → 429。
/// 设备不在本节点、在其他节点在线时，经节点间连接转发（对端节点须支持密码连接）。
async fn ws_pview(
    State(app): Shared,
    Query(q): Query<HashMap<String, String>>,
    peer: Option<Extension<ConnectInfo<tls::Peer>>>,
    headers: HeaderMap,
    ws: Upgrade,
) -> Response {
    let ip = client_ip(peer, &headers);
    let key = format!("pw:{ip}");
    if app.auth.too_many(&key) {
        return (StatusCode::TOO_MANY_REQUESTS, "too many attempts").into_response();
    }
    let ws = match ws {
        Ok(ws) => ws,
        Err(e) => return e.into_response(),
    };
    let id = hub::normalize_id(q.get("id").map(String::as_str).unwrap_or(""));
    let name: String = q
        .get("name")
        .map(String::as_str)
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect();
    let user = format!("{}（访问密码）", if name.trim().is_empty() { "访客" } else { name.trim() });
    if !hub::is_device_id(&id) {
        return (StatusCode::BAD_REQUEST, "bad device id").into_response();
    }
    use axum::extract::ws::Message;
    // 先告诉查看端本服务器的 STUN/TURN（客户端没有后台账号，取不到 /api/ice），用于之后的 WebRTC
    let ice = Message::Text(serde_json::json!({"type": "ice", "iceServers": ice_servers(&app, &headers)}).to_string().into());
    if !app.hub.is_online(&id) {
        if let Some((link, _)) = app.cluster.as_ref().and_then(|c| c.find(&id)).filter(|(_, d)| d.pw) {
            if let Some(c) = app.cluster.clone().filter(|c| c.link_pw(link)) {
                return ws.on_upgrade(move |mut sock| async move {
                    if sock.send(ice).await.is_ok() {
                        c.bridge_viewer_pw(sock, link, id, user, ip).await
                    }
                });
            }
        }
        // 不存在或不在线的 ID 也计数，防止扫号
        app.auth.fail(&key);
    }
    ws.on_upgrade(move |mut sock| async move {
        if sock.send(ice).await.is_err() {
            return;
        }
        let a = app.clone();
        app.hub.handle_pw_viewer(sock, id, user, ip, move || a.auth.fail(&key)).await
    })
}

async fn ws_view(
    State(app): Shared,
    Extension(who): Extension<auth::Identity>,
    Query(q): Query<HashMap<String, String>>,
    peer: Option<Extension<ConnectInfo<tls::Peer>>>,
    headers: HeaderMap,
    ws: Upgrade,
) -> Response {
    let ip = client_ip(peer, &headers);
    let id = q.get("id").cloned().unwrap_or_default();
    let mut domain = q.get("domain").cloned().unwrap_or_default();
    if !who.is_system() {
        domain = who.domain.clone(); // 域成员只能连本域设备，忽略客户端传入的 domain
    }
    if !who.can_see(&domain) {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }
    // 多服务器：设备不在本节点在线、而在其他节点在线 → 经节点间连接转发
    if let Some(c) = &app.cluster {
        let local = app.hub.resolve(&who, &domain, &id);
        if !local.as_ref().is_some_and(|i| app.hub.is_online(i)) {
            let n = local.unwrap_or_else(|| hub::normalize_id(&id));
            if let Some((link, d)) = c.find(&n).filter(|(_, d)| who.can_see(&d.domain)) {
                let c = c.clone();
                return match ws {
                    Ok(ws) => ws.on_upgrade(move |sock| async move {
                        c.bridge_viewer(sock, link, d.id, who.user.clone(), ip).await
                    }),
                    Err(e) => e.into_response(),
                };
            }
        }
    }
    // 数字设备 ID 全局唯一，按设备所在域做权限检查；找不到或无权限 → 空 ID → device offline（不泄露设备是否存在）
    let id = app.hub.resolve(&who, &domain, &id).unwrap_or_default();
    match ws {
        Ok(ws) => {
            ws.on_upgrade(move |sock| async move { app.hub.handle_viewer(sock, id, who.user.clone(), ip).await })
        }
        Err(e) => e.into_response(),
    }
}

// ---------- 集群管理（仅系统管理员） ----------

fn err(code: StatusCode, msg: &str) -> Response {
    (code, Json(serde_json::json!({"error": msg}))).into_response()
}

fn cluster_admin<'a>(app: &'a App, who: &auth::Identity) -> Result<&'a Arc<cluster::Cluster>, Response> {
    if !who.is_system() {
        return Err(err(StatusCode::FORBIDDEN, "只有系统管理员可以管理集群"));
    }
    app.cluster.as_ref().ok_or_else(|| err(StatusCode::NOT_FOUND, "本服务端不支持集群"))
}

/// 集群状态：本节点设置（含密钥，供在新节点上填写）与各节点连接状态。
async fn api_cluster(State(app): Shared, Extension(who): Extension<auth::Identity>) -> Response {
    let c = match cluster_admin(&app, &who) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let conf = c.conf();
    Json(serde_json::json!({
        "enabled": c.enabled(),
        "key": conf.key,
        "name": conf.name,
        "url": conf.url,
        "peers": c.peers_view(),
    }))
    .into_response()
}

#[derive(serde::Deserialize)]
struct ClusterSet {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    key: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    url: String,
}

/// 修改本节点集群设置：enabled=false 停用（清空密钥）；启用时密钥留空则随机生成。
async fn api_cluster_set(State(app): Shared, Extension(who): Extension<auth::Identity>, Json(req): Json<ClusterSet>) -> Response {
    let c = match cluster_admin(&app, &who) {
        Ok(c) => c.clone(),
        Err(r) => return r,
    };
    let key = if !req.enabled {
        String::new()
    } else if req.key.trim().is_empty() {
        let old = c.conf().key;
        if old.is_empty() { domain::rand_token(24) } else { old }
    } else {
        req.key
    };
    match c.set_conf(&app, key, req.name, req.url) {
        Ok(()) => api_cluster(State(app), Extension(who)).await,
        Err(e) => err(StatusCode::BAD_REQUEST, &e),
    }
}

#[derive(serde::Deserialize)]
struct PeerReq {
    url: String,
}

async fn api_cluster_peer_add(State(app): Shared, Extension(who): Extension<auth::Identity>, Json(req): Json<PeerReq>) -> Response {
    let c = match cluster_admin(&app, &who) {
        Ok(c) => c.clone(),
        Err(r) => return r,
    };
    match c.add_peer(&app, &req.url) {
        Ok(_) => api_cluster(State(app), Extension(who)).await,
        Err(e) => err(StatusCode::BAD_REQUEST, &e),
    }
}

async fn api_cluster_peer_remove(State(app): Shared, Extension(who): Extension<auth::Identity>, Json(req): Json<PeerReq>) -> Response {
    let c = match cluster_admin(&app, &who) {
        Ok(c) => c.clone(),
        Err(r) => return r,
    };
    c.remove_peer(&app, &req.url);
    api_cluster(State(app), Extension(who)).await
}

/// 节点间连接（多服务器）：凭集群密钥接入。
async fn ws_node(State(app): Shared, Query(q): Query<HashMap<String, String>>, ws: Upgrade) -> Response {
    let Some(c) = app.cluster.clone() else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    if !c.check_key(q.get("key").map(String::as_str).unwrap_or("")) {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    match ws {
        Ok(ws) => ws.on_upgrade(move |sock| c.accept(app, sock)),
        Err(e) => e.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parse_go_style_flags() {
        let c = parse_args(&s(&[
            "-agent-token",
            "t",
            "--admin-pass=p",
            "-addr",
            ":9000",
            "-turn-port=0",
        ]))
        .unwrap();
        assert_eq!(
            (
                c.agent_token.as_str(),
                c.admin_pass.as_str(),
                c.addr.as_str(),
                c.turn_port
            ),
            ("t", "p", ":9000", 0)
        );
        assert!(!c.no_auth);
        let c = parse_args(&s(&["-agent-token", "t", "-no-auth"])).unwrap();
        assert!(c.no_auth);
        assert!(
            parse_args(&s(&["-agent-token", "t"])).is_err(),
            "缺少后台密码应报错"
        );
        assert!(parse_args(&s(&[
            "-agent-token",
            "t",
            "-admin-pass",
            "p",
            "-bogus",
            "1"
        ]))
        .is_err());
        assert_eq!(listen_addr(":8080"), "0.0.0.0:8080");
        assert_eq!(host_only("example.com:8080"), "example.com");
        assert_eq!(host_only("[::1]:8080"), "::1");
        assert_eq!(host_only("10.0.0.1"), "10.0.0.1");
    }
}

/// 桌面版“本机作为服务器”用：不启动服务端，直接读写数据目录里的管理员账号与集群配置。
pub mod local {
    use std::path::Path;

    /// 设置后台管理员账号（写 admin.json，PBKDF2 哈希）
    pub fn set_admin(dir: &Path, user: &str, pass: &str) -> Result<(), String> {
        super::auth::write_admin_file(&dir.join("admin.json"), user, pass)
    }

    /// 已设置的后台管理员用户名
    pub fn admin_user(dir: &Path) -> Option<String> {
        super::auth::admin_file_user(&dir.join("admin.json"))
    }

    /// 集群配置（cluster.json）：密钥、节点名、本节点地址、种子节点
    #[derive(Default, Clone, Debug, PartialEq)]
    pub struct Cluster {
        pub key: String,
        pub url: String,
        pub peers: Vec<String>,
    }

    pub fn read_cluster(dir: &Path) -> Cluster {
        let c: super::cluster::Conf = std::fs::read(dir.join("cluster.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Cluster { key: c.key, url: c.url, peers: c.peers }
    }

    /// 写入集群配置，保留节点名等其他项
    pub fn write_cluster(dir: &Path, c: &Cluster) -> Result<(), String> {
        let path = dir.join("cluster.json");
        let mut conf: super::cluster::Conf = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        conf.key = c.key.clone();
        conf.url = super::cluster::normalize_url(&c.url);
        conf.peers = c.peers.iter().map(|p| super::cluster::normalize_url(p)).filter(|p| !p.is_empty()).collect();
        let b = serde_json::to_vec_pretty(&conf).map_err(|e| e.to_string())?;
        super::util::write_private(&path, &b).map_err(|e| format!("保存 {} 失败：{e}", path.display()))
    }
}
