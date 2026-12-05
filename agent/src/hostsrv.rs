//! 桌面版“本机作为服务器”：在本机页面打开开关后，桌面版把自己以 `server` 子命令拉起为子进程，
//! 这台电脑就成了一台完整的 rdesk 服务器（设备中心、管理后台、STUN/TURN 中继、多服务器集群）。
//!
//! - 数据目录：desktop.json 同目录下的 server/（domains.json、devices.json、admin.json、cluster.json、server.log）
//! - 管理员账号：首次开启时在本机页面设置，直接写 admin.json（PBKDF2），之后也可在管理后台修改
//! - 集群：本机页面填写集群密钥、种子节点、本节点地址即可加入已有的多服务器集群（写 cluster.json）
//! - 子进程标准输入接一个管道：桌面版退出或被结束时管道断开，子进程随之退出（见 main.rs exit_with_parent）
//! - 子进程意外退出时显示日志末尾并稍后重试；修改设置后重启子进程

use crate::desktop::{self, Host};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

/// 服务端数据目录
pub fn data_dir() -> PathBuf {
    desktop::settings_path().with_file_name("server")
}

fn log_path() -> PathBuf {
    data_dir().join("server.log")
}

#[derive(Default, Clone)]
struct Status {
    /// off | starting | running | failed
    state: &'static str,
    error: String,
}

static STATUS: Mutex<Status> = Mutex::new(Status {
    state: "off",
    error: String::new(),
});
static WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();

fn set(state: &'static str, error: String) {
    *STATUS.lock().unwrap() = Status { state, error };
}

/// 设置改了：按新设置重启（或停止）服务端
pub fn reload() {
    WAKE.notify_one();
}

/// 启动守护任务（桌面模式下调用一次）
pub fn spawn() {
    tokio::spawn(supervise());
}

async fn supervise() {
    let mut backoff = 5u64;
    loop {
        let h = desktop::load().host;
        if !h.enabled {
            set("off", String::new());
            WAKE.notified().await;
            continue;
        }
        let mut child = match start(&h) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("本机服务器启动失败：{e}");
                set("failed", e);
                wait_or_wake(60).await;
                continue;
            }
        };
        // wait() 会先关闭子进程的标准输入，先取出来留到子进程结束：管道一断子进程就会退出
        let _stdin = child.stdin.take();
        set("starting", String::new());
        println!(
            "本机服务器已启动：端口 {}，数据目录 {}",
            h.port(),
            data_dir().display()
        );
        let port = h.port();
        let ready = async {
            // 能连上端口即视为启动成功
            for _ in 0..60 {
                if tokio::net::TcpStream::connect(("127.0.0.1", port))
                    .await
                    .is_ok()
                {
                    set("running", String::new());
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            std::future::pending::<()>().await
        };
        tokio::select! {
            r = child.wait() => {
                let code = r.map(|s| s.to_string()).unwrap_or_else(|e| e.to_string());
                let tail = log_tail(6);
                eprintln!("本机服务器已退出（{code}）");
                set("failed", if tail.is_empty() { format!("服务端已退出（{code}）") } else { tail });
                wait_or_wake(backoff).await;
                backoff = (backoff * 2).min(120);
            }
            _ = WAKE.notified() => {
                let _ = child.kill().await;
                backoff = 5;
            }
            _ = ready => {}
        }
    }
}

async fn wait_or_wake(secs: u64) {
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_secs(secs)) => {}
        _ = WAKE.notified() => {}
    }
}

/// 拉起服务端子进程：rdesk-agent server -addr :端口 -data 数据目录/domains.json ...
fn start(h: &Host) -> Result<tokio::process::Child, String> {
    let dir = data_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建 {} 失败：{e}", dir.display()))?;
    let log = log_path();
    // 日志超过 2 MB 时从头写
    if std::fs::metadata(&log)
        .map(|m| m.len() > 2 << 20)
        .unwrap_or(false)
    {
        let _ = std::fs::remove_file(&log);
    }
    let open = || {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
    };
    let (out, err) = match (open(), open()) {
        (Ok(o), Ok(e)) => (o, e),
        (Err(e), _) | (_, Err(e)) => return Err(format!("打开日志 {} 失败：{e}", log.display())),
    };
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg("server")
        .args(["-addr", &format!(":{}", h.port())])
        .arg("-data")
        .arg(dir.join("domains.json"))
        .args(["-turn-port", &h.turn_port().to_string()]);
    if !h.public_ip.is_empty() {
        cmd.args(["-public-ip", &h.public_ip]);
    }
    // 这些环境变量会覆盖数据目录里的设置，桌面版拉起的服务端不继承
    for k in [
        "RDESK_ADDR",
        "RDESK_DATA",
        "RDESK_NO_AUTH",
        "RDESK_CLUSTER_KEY",
        "RDESK_PEERS",
        "RDESK_NODE_URL",
        "RDESK_TLS_CERT",
        "RDESK_TLS_KEY",
        "RDESK_ADMIN_USER",
    ] {
        cmd.env_remove(k);
    }
    // 令牌与密码走环境变量，不出现在进程列表里。
    // 管理员账号以 admin.json 为准；这里给一个用不上的随机密码只为满足必填检查
    cmd.env("RDESK_AGENT_TOKEN", &h.agent_token)
        .env("RDESK_ADMIN_PASS", random_hex(24))
        .env("RDESK_EXIT_WITH_PARENT", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(out)
        .stderr(err)
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    cmd.spawn().map_err(|e| format!("启动服务端失败：{e}"))
}

/// 日志最后几行（启动失败时给用户看）
fn log_tail(n: usize) -> String {
    let b = std::fs::read(log_path()).unwrap_or_default();
    let text = String::from_utf8_lossy(&b[b.len().saturating_sub(4096)..]).to_string();
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

pub fn random_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    getrandom::getrandom(&mut b).expect("系统随机数不可用");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// 本机可供其他设备连接的地址（局域网 / 虚拟内网 IPv4）
fn lan_urls(port: u16) -> Vec<String> {
    crate::webrtc::host_ips()
        .into_iter()
        .filter(|ip| !ip.is_loopback())
        .map(|ip| format!("ws://{ip}:{port}"))
        .collect()
}

/// GET /config.json 里的 host 部分
pub fn view(h: &Host) -> serde_json::Value {
    let dir = data_dir();
    let st = STATUS.lock().unwrap().clone();
    let cl = crate::server::local::read_cluster(&dir);
    serde_json::json!({
        "supported": true,
        "enabled": h.enabled,
        "state": st.state,
        "error": st.error,
        "port": h.port(),
        "turn_port": h.turn_port(),
        "public_ip": h.public_ip,
        "use_self": h.use_self,
        "admin_user": crate::server::local::admin_user(&dir),
        "cluster": {"on": !cl.key.is_empty(), "url": cl.url, "peers": cl.peers},
        "urls": lan_urls(h.port()),
        "data_dir": dir.to_string_lossy(),
        "log_path": log_path().to_string_lossy(),
    })
}

/// POST /host：校验并保存“本机作为服务器”设置；之后由调用方 reload() 并让 Agent 重连
pub fn save(v: &serde_json::Value) -> Result<(), String> {
    let mut s = desktop::load();
    let mut h = s.host.clone();
    let num = |k: &str| v[k].as_u64();
    h.enabled = v["enabled"].as_bool().unwrap_or(false);
    if let Some(p) = num("port") {
        h.port = u16::try_from(p)
            .ok()
            .filter(|p| *p > 0)
            .ok_or("端口应为 1–65535")?;
    }
    if let Some(p) = num("turn_port") {
        h.turn_port = Some(u16::try_from(p).map_err(|_| "TURN 端口应为 0–65535（0 表示关闭）")?);
    }
    let ip = v["public_ip"].as_str().unwrap_or("").trim();
    if !ip.is_empty() && ip.parse::<std::net::IpAddr>().is_err() {
        return Err("公网 IP 格式不正确".into());
    }
    h.public_ip = ip.to_string();
    h.use_self = v["use_self"].as_bool().unwrap_or(false);
    if h.agent_token.is_empty() {
        h.agent_token = random_hex(24);
    }
    let dir = data_dir();
    // 管理员账号：填了密码就设置（或更换）；首次开启必须设置
    let user = v["admin_user"].as_str().unwrap_or("").trim();
    let user = if user.is_empty() { "admin" } else { user };
    let pass = v["admin_pass"].as_str().unwrap_or("");
    if !pass.is_empty() {
        crate::server::local::set_admin(&dir, user, pass)?;
    } else if h.enabled && crate::server::local::admin_user(&dir).is_none() {
        return Err("请设置管理后台的管理员密码（至少 8 位）".into());
    }
    // 集群：只在页面带了 cluster 字段时修改
    if let Some(c) = v.get("cluster").filter(|c| c.is_object()) {
        let old = crate::server::local::read_cluster(&dir);
        let mut cl = old.clone();
        if c["on"].as_bool().unwrap_or(false) {
            let key = c["key"].as_str().unwrap_or("").trim();
            if !key.is_empty() {
                cl.key = key.to_string();
            }
            if cl.key.is_empty() {
                return Err("加入集群需要填写集群密钥（与其他节点相同）".into());
            }
            if cl.key.len() > 256 || cl.key.chars().any(|c| c.is_control()) {
                return Err("集群密钥格式不正确".into());
            }
            cl.peers = c["peers"]
                .as_str()
                .unwrap_or("")
                .split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect();
            if cl.peers.len() > 16 {
                return Err("种子节点最多 16 个".into());
            }
            for p in &cl.peers {
                desktop::normalize_server(p).map_err(|e| format!("种子节点 {p}：{e}"))?;
            }
            let url = c["url"].as_str().unwrap_or("").trim();
            cl.url = if url.is_empty() {
                // 没填本节点地址：用第一个局域网地址（其他节点、设备由此连过来）
                lan_urls(h.port()).into_iter().next().unwrap_or_default()
            } else {
                desktop::normalize_server(url).map_err(|e| format!("本节点地址：{e}"))?
            };
        } else {
            cl.key.clear();
        }
        if cl != old {
            crate::server::local::write_cluster(&dir, &cl)?;
        }
    }
    s.host = h;
    desktop::save(&s).map_err(|e| format!("{e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_settings_saved() {
        let _g = desktop::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("rdesk-hostsrv-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("RDESK_DESKTOP_CONFIG", dir.join("desktop.json"));
        // 首次开启必须设置管理员密码
        assert!(save(&serde_json::json!({"enabled": true})).is_err());
        assert!(save(&serde_json::json!({"enabled": true, "admin_pass": "short"})).is_err());
        assert!(save(
            &serde_json::json!({"enabled": true, "port": 70000, "admin_pass": "password1"})
        )
        .is_err());
        assert!(save(
            &serde_json::json!({"enabled": true, "public_ip": "x", "admin_pass": "password1"})
        )
        .is_err());
        save(&serde_json::json!({"enabled": true, "port": 9090, "turn_port": 0, "use_self": true, "admin_pass": "password1"})).unwrap();
        let s = desktop::load();
        assert!(s.host.enabled && s.host.port() == 9090 && s.host.turn_port() == 0);
        assert_eq!(s.host.agent_token.len(), 48);
        assert_eq!(
            s.effective(),
            (
                "ws://127.0.0.1:9090".to_string(),
                s.host.agent_token.clone()
            )
        );
        assert!(s.configured());
        assert_eq!(
            crate::server::local::admin_user(&data_dir()).as_deref(),
            Some("admin")
        );
        // 之后不填密码也能保存；令牌不变
        let tok = s.host.agent_token.clone();
        save(&serde_json::json!({"enabled": true, "port": 9090, "cluster": {"on": true, "key": "k1", "peers": "1.2.3.4:8080", "url": "http://5.6.7.8:9090"}})).unwrap();
        let s = desktop::load();
        assert_eq!(s.host.agent_token, tok);
        assert!(!s.host.use_self);
        assert_eq!(s.effective(), (String::new(), String::new()));
        let cl = crate::server::local::read_cluster(&data_dir());
        assert_eq!(
            (cl.key.as_str(), cl.url.as_str()),
            ("k1", "ws://5.6.7.8:9090")
        );
        assert_eq!(cl.peers, vec!["ws://1.2.3.4:8080"]);
        // 密钥留空沿用；关掉集群清除密钥
        save(&serde_json::json!({"enabled": true, "cluster": {"on": true, "key": "", "peers": "", "url": "ws://5.6.7.8:9090"}})).unwrap();
        assert_eq!(crate::server::local::read_cluster(&data_dir()).key, "k1");
        save(&serde_json::json!({"enabled": false, "cluster": {"on": false}})).unwrap();
        assert!(crate::server::local::read_cluster(&data_dir())
            .key
            .is_empty());
        assert!(!desktop::load().host.enabled);
        std::env::remove_var("RDESK_DESKTOP_CONFIG");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
