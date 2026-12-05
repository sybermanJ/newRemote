//! 本机状态页：Agent 在 127.0.0.1 上提供只读的实时远程状态（被控端自己也能看到谁在连、连接质量如何）。
//!   GET /             状态网页（每秒刷新）
//!   GET /status.json  JSON 数据（`rdesk-agent status` 读取）
//!   POST /disconnect  断开所有远程控制（须带 X-Rdesk: 1 头，防止其它网站跨站提交）
//!   POST /permission?kind=accessibility|screen  macOS：弹出授权提示并打开系统设置对应页面（须带 X-Rdesk: 1）
//! 桌面模式（rdesk-agent desktop）另有：
//!   POST /loginwindow?on=1|0  macOS：开/关登录界面远程（弹出管理员密码框；须带 X-Rdesk: 1）
//!   GET /config.json  服务器设置（不含令牌本身）
//!   POST /config      保存设置并重连（JSON，须带 X-Rdesk: 1）
//!   POST /join        用加入码/加入链接加入域：向服务器换取设备注册令牌，保存并重连（JSON，须带 X-Rdesk: 1）
//!   POST /apply       没有加入码时提交加入申请 {domain,server} / 取消 {cancel:true}，后台任务等管理员批准后自动保存令牌并重连
//!   POST /host        本机作为服务器：开关、端口、管理员账号、加入集群（JSON，须带 X-Rdesk: 1，见 hostsrv.rs）
//!   POST /theme       只保存色境（界面配色）设置（JSON，须带 X-Rdesk: 1）
//!   GET /theme/realms.css、/theme/realm.js  色境样式与切换脚本（与管理后台同一份）
//!   POST /quit        退出程序（须带 X-Rdesk: 1）
//!   另在 端口+2（默认 47802）提供 App“远程管理”页的内置管理后台网页（见 webproxy.rs），/status.json 带 console_port
//! 只监听回环地址；端口被占用时仅提示并跳过。

use crate::stats::Local;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const DEFAULT_PORT: u16 = 47800;

const PAGE: &str = include_str!("status.html");

/// 本机状态页发给会话循环的操作
pub enum Ctl {
    /// 断开所有控制端
    Kick,
    /// 桌面版设置已修改，按新设置重连
    Reload,
    /// macOS：本会话不在屏幕前了（登录窗口 / 切换用户），断开让屏幕前的会话接管
    Yield,
}

/// 读取一个 HTTP 请求（请求头 + 不超过 16 KB 的请求体）
async fn read_request(s: &mut tokio::net::TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 4096];
    let deadline = std::time::Duration::from_secs(5);
    loop {
        let n = tokio::time::timeout(deadline, s.read(&mut tmp)).await.ok()?.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_string();
            let len: usize = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok())?
                })
                .unwrap_or(0);
            if len > 16 * 1024 {
                return None;
            }
            let mut body = buf[end + 4..].to_vec();
            while body.len() < len {
                let n = tokio::time::timeout(deadline, s.read(&mut tmp)).await.ok()?.ok()?;
                if n == 0 {
                    return None;
                }
                body.extend_from_slice(&tmp[..n]);
            }
            body.truncate(len);
            return Some((head, body));
        }
        if buf.len() > 8192 {
            return None;
        }
    }
}

/// GET /config.json：桌面版设置，不返回令牌本身
fn config_json() -> serde_json::Value {
    let s = crate::desktop::load();
    #[cfg(feature = "server")]
    let host = crate::hostsrv::view(&s.host);
    #[cfg(not(feature = "server"))]
    let host = serde_json::json!({"supported": false});
    serde_json::json!({
        "configured": s.configured(),
        // 实际连接的服务器（本机作为服务器并连自己时是本机地址；App 的“远程管理”用它）
        "server": s.effective().0,
        // 用户填写的服务器地址
        "own_server": s.server,
        "host": host,
        "default_server": crate::desktop::DEFAULT_SERVER,
        "domain_name": s.domain_name,
        "apply": s.apply.as_ref().map(|a| serde_json::json!({"domain": a.domain, "server": a.server, "status": a.status})),
        "token_set": !s.token.is_empty(),
        "name": s.name,
        "access": if s.access.is_empty() { "auto" } else { s.access.as_str() },
        "autostart": s.autostart,
        "theme": s.theme.normalized(),
        "config_path": crate::desktop::settings_path().to_string_lossy(),
        "log_path": crate::service::log_file().to_string_lossy(),
    })
}

/// POST /config：校验并保存设置，返回错误文字
fn save_config(body: &[u8]) -> Result<(), String> {
    let v: serde_json::Value = serde_json::from_slice(body).map_err(|_| "请求格式错误".to_string())?;
    let mut s = crate::desktop::load();
    s.server = crate::desktop::normalize_server(v["server"].as_str().unwrap_or("")).map_err(|e| e.to_string())?;
    let token = v["token"].as_str().unwrap_or("").trim();
    if token.len() > 512 || token.chars().any(|c| c.is_control()) {
        return Err("设备注册令牌格式不正确".into());
    }
    // 留空表示沿用已保存的令牌
    if !token.is_empty() {
        if token != s.token {
            s.domain_name.clear(); // 手动换了令牌：之前用加入码加入的域名不再准确
            s.apply = None;
        }
        s.token = token.to_string();
    }
    if s.token.is_empty() {
        return Err("请填写设备注册令牌".into());
    }
    s.name = crate::notify::clean(v["name"].as_str().unwrap_or("").trim(), 64);
    let access = v["access"].as_str().unwrap_or("auto");
    s.access = crate::notify::Access::parse(access).ok_or("被控策略只能是 auto、ask 或 deny")?.as_str().to_string();
    s.autostart = v["autostart"].as_bool().unwrap_or(false);
    crate::desktop::save(&s).map_err(|e| format!("{e:#}"))?;
    crate::desktop::set_autostart(s.autostart).map_err(|e| format!("设置已保存，但开机自启设置失败：{e:#}"))?;
    Ok(())
}

/// POST /host：本机作为服务器（需带服务端的完整构建）
fn save_host(body: &[u8]) -> Result<(), String> {
    #[cfg(feature = "server")]
    {
        let v: serde_json::Value = serde_json::from_slice(body).map_err(|_| "请求格式错误".to_string())?;
        crate::hostsrv::save(&v)?;
        crate::hostsrv::reload();
        Ok(())
    }
    #[cfg(not(feature = "server"))]
    {
        let _ = body;
        Err("这个版本不含服务端，不能作为服务器".into())
    }
}

/// POST /join：兑换加入码（或加入链接）→ 保存服务器地址和域设备注册令牌 → 重连。
/// 请求 {code, server}：code 是加入码或加入链接；链接自带服务器地址，否则用 server（再否则已保存的、默认服务器）。
async fn join(body: &[u8]) -> Result<serde_json::Value, String> {
    let v: serde_json::Value = serde_json::from_slice(body).map_err(|_| "请求格式错误".to_string())?;
    let (link_server, code) = crate::desktop::parse_join(v["code"].as_str().unwrap_or("")).map_err(|e| e.to_string())?;
    let mut s = crate::desktop::load();
    let server = match link_server {
        Some(x) => x,
        None => {
            let typed = v["server"].as_str().unwrap_or("").trim();
            let pick = if !typed.is_empty() {
                typed
            } else if !s.server.is_empty() {
                s.server.as_str()
            } else {
                crate::desktop::DEFAULT_SERVER
            };
            crate::desktop::normalize_server(pick).map_err(|e| e.to_string())?
        }
    };
    let j = crate::desktop::redeem_join(&server, &code).await.map_err(|e| e.to_string())?;
    // 首次加入时默认开机自启（与首次手动设置时页面的默认勾选一致）；有未完成的申请一并清掉
    crate::desktop::save_joined(&mut s, server, &j)?;
    crate::desktop::APPLY_WAKE.notify_one();
    Ok(serde_json::json!({"ok": true, "domain": j.domain, "name": s.domain_name}))
}

/// POST /apply：没有加入码时向团队提交加入申请 {domain, server}；{cancel:true} 取消（或清除被拒绝的结果）。
async fn apply(body: &[u8]) -> Result<serde_json::Value, String> {
    let v: serde_json::Value = serde_json::from_slice(body).map_err(|_| "请求格式错误".to_string())?;
    let mut s = crate::desktop::load();
    if v["cancel"].as_bool() == Some(true) {
        s.apply = None;
        crate::desktop::save(&s).map_err(|e| format!("{e:#}"))?;
        crate::desktop::APPLY_WAKE.notify_one();
        return Ok(serde_json::json!({"ok": true}));
    }
    let domain = v["domain"].as_str().unwrap_or("").trim().to_lowercase();
    if domain.is_empty() || domain.len() > 64 || domain.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("请填写团队标识（管理员登录后台时填写的“域”，例如 acme）".into());
    }
    let typed = v["server"].as_str().unwrap_or("").trim();
    let pick = if !typed.is_empty() {
        typed
    } else if !s.server.is_empty() {
        s.server.as_str()
    } else {
        crate::desktop::DEFAULT_SERVER
    };
    let server = crate::desktop::normalize_server(pick).map_err(|e| e.to_string())?;
    let name = if s.name.is_empty() { crate::agent::host_name() } else { s.name.clone() };
    let a = crate::desktop::submit_apply(&server, &domain, &name).await.map_err(|e| e.to_string())?;
    s.apply = Some(a);
    crate::desktop::save(&s).map_err(|e| format!("{e:#}"))?;
    crate::desktop::APPLY_WAKE.notify_one();
    Ok(serde_json::json!({"ok": true}))
}

/// POST /theme：只保存色境设置（不重连服务器）
fn save_theme(body: &[u8]) -> Result<(), String> {
    let v: serde_json::Value = serde_json::from_slice(body).map_err(|_| "请求格式错误".to_string())?;
    let mut s = crate::desktop::load();
    s.theme = crate::desktop::Theme::parse(&v)?;
    crate::desktop::save(&s).map_err(|e| format!("{e:#}"))
}

fn pw_action(pw: &crate::pwauth::Pw, body: &[u8]) -> Result<(), String> {
    let v: serde_json::Value = serde_json::from_slice(body).map_err(|_| "请求格式错误".to_string())?;
    match v["action"].as_str().unwrap_or("") {
        "refresh" => pw.refresh_temp(),
        "temp_on" => pw.set_temp_on(v["on"].as_bool().unwrap_or(true)),
        "perm" => pw.set_perm(v["password"].as_str())?,
        _ => return Err("未知操作".into()),
    }
    Ok(())
}

fn pw_ticket(body: &[u8]) -> Result<String, String> {
    let v: serde_json::Value = serde_json::from_slice(body).map_err(|_| "请求格式错误".to_string())?;
    let id: String = v["id"].as_str().unwrap_or("").chars().filter(|c| c.is_ascii_digit()).collect();
    if id.len() != 9 || id.starts_with('0') {
        return Err("请填写对方的 9 位设备 ID".into());
    }
    let pw = v["password"].as_str().unwrap_or("");
    if pw.trim().is_empty() || pw.len() > 128 {
        return Err("请填写访问密码".into());
    }
    Ok(crate::direct::put_ticket(&id, pw))
}

/// 色境样式与切换脚本：与管理后台共用 server/web/theme/ 下的同一份文件
const REALMS_CSS: &str = include_str!("../../server/web/theme/realms.css");
const REALM_JS: &str = include_str!("../../server/web/theme/realm.js");

pub fn spawn(port: u16, local: Arc<Mutex<Local>>, ctl: tokio::sync::mpsc::UnboundedSender<Ctl>, desktop: bool, open: bool) {
    if port == 0 {
        return;
    }
    tokio::spawn(async move {
        let l = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(l) => l,
            Err(e) => {
                eprintln!("本机状态页未启动（127.0.0.1:{port}：{e}）");
                return;
            }
        };
        println!("本机状态页：http://127.0.0.1:{port}/");
        if desktop {
            #[cfg(feature = "server")]
            crate::hostsrv::spawn();
            // App 的“远程管理”页：内置管理后台网页，接口转发到当前服务器
            #[cfg(feature = "server")]
            crate::webproxy::spawn(port.saturating_add(crate::webproxy::PORT_OFFSET), local.clone());
            let c = ctl.clone();
            tokio::spawn(crate::desktop::apply_worker(move || {
                let _ = c.send(Ctl::Reload);
            }));
        }
        if open {
            crate::desktop::open_url(&format!("http://127.0.0.1:{port}/"));
        }
        loop {
            let Ok((mut s, _)) = l.accept().await else {
                continue;
            };
            let local = local.clone();
            let ctl = ctl.clone();
            tokio::spawn(async move {
                let Some((req, body)) = read_request(&mut s).await else {
                    return;
                };
                let path = req.split_whitespace().nth(1).unwrap_or("/");
                // 拒绝跨站读取：浏览器里的其它网站不能通过 DNS 重绑定读本机状态
                let host_ok = req
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix("Host: ")
                            .or_else(|| l.strip_prefix("host: "))
                    })
                    .map(|h| h.starts_with("127.0.0.1") || h.starts_with("localhost"))
                    .unwrap_or(true);
                // 自定义头会触发 CORS 预检，其它网站的页面无法伪造带这个头的请求
                let trusted = req.lines().any(|l| l.eq_ignore_ascii_case("x-rdesk: 1"));
                // 直连控制台（/remote/、/api/*、/ws/view）：附近本域设备不经服务器直接控制
                if host_ok && crate::direct::wants(path) {
                    let path = path.to_string();
                    crate::direct::handle(s, &req, &path, local, port).await;
                    return;
                }
                let forbidden = || ("403 Forbidden", "text/plain; charset=utf-8", "forbidden".to_string());
                let mut quit = false;
                let (status, ctype, body) = if !host_ok {
                    forbidden()
                } else if req.starts_with("POST /disconnect ") {
                    if trusted {
                        let _ = ctl.send(Ctl::Kick);
                        ("200 OK", "application/json", "{\"ok\":true}".to_string())
                    } else {
                        forbidden()
                    }
                } else if req.starts_with("POST /permission?") {
                    if trusted {
                        let kind = path.split("kind=").nth(1).unwrap_or("").split('&').next().unwrap_or("");
                        let v = match crate::perm::request(kind) {
                            Ok(()) => serde_json::json!({"ok": true}),
                            Err(e) => serde_json::json!({"ok": false, "error": e}),
                        };
                        ("200 OK", "application/json", v.to_string())
                    } else {
                        forbidden()
                    }
                } else if req.starts_with("POST /loginwindow?") {
                    // macOS：开/关“登录界面远程”（弹出管理员密码框，以 root 安装/卸载登录窗口助手）
                    if trusted {
                        let on = path.contains("on=1");
                        let r = tokio::task::spawn_blocking(move || crate::service::set_login_window_with_prompt(on))
                            .await
                            .unwrap_or_else(|e| Err(e.to_string()));
                        let v = match r {
                            Ok(()) => serde_json::json!({"ok": true}),
                            Err(e) => serde_json::json!({"ok": false, "error": e}),
                        };
                        ("200 OK", "application/json", v.to_string())
                    } else {
                        forbidden()
                    }
                } else if desktop && path.starts_with("/config.json") {
                    ("200 OK", "application/json", config_json().to_string())
                } else if desktop && req.starts_with("POST /config ") {
                    if !trusted {
                        forbidden()
                    } else {
                        let r = save_config(&body);
                        if r.is_ok() {
                            let _ = ctl.send(Ctl::Reload);
                        }
                        let v = match r {
                            Ok(()) => serde_json::json!({"ok": true}),
                            // 设置已保存、只有开机自启失败时同样重连
                            Err(e) => {
                                if e.starts_with("设置已保存") {
                                    let _ = ctl.send(Ctl::Reload);
                                }
                                serde_json::json!({"ok": false, "error": e})
                            }
                        };
                        ("200 OK", "application/json", v.to_string())
                    }
                } else if desktop && req.starts_with("POST /join ") {
                    if !trusted {
                        forbidden()
                    } else {
                        let v = match join(&body).await {
                            Ok(v) => {
                                let _ = ctl.send(Ctl::Reload);
                                v
                            }
                            Err(e) => serde_json::json!({"ok": false, "error": e}),
                        };
                        ("200 OK", "application/json", v.to_string())
                    }
                } else if desktop && req.starts_with("POST /apply ") {
                    if !trusted {
                        forbidden()
                    } else {
                        let v = apply(&body).await.unwrap_or_else(|e| serde_json::json!({"ok": false, "error": e}));
                        ("200 OK", "application/json", v.to_string())
                    }
                } else if desktop && req.starts_with("POST /host ") {
                    // 本机作为服务器：保存设置，重启（或停止）服务端子进程，Agent 按新设置重连
                    if !trusted {
                        forbidden()
                    } else {
                        let v = match save_host(&body) {
                            Ok(()) => {
                                let _ = ctl.send(Ctl::Reload);
                                serde_json::json!({"ok": true})
                            }
                            Err(e) => serde_json::json!({"ok": false, "error": e}),
                        };
                        ("200 OK", "application/json", v.to_string())
                    }
                } else if desktop && req.starts_with("POST /theme ") {
                    if trusted {
                        let v = match save_theme(&body) {
                            Ok(()) => serde_json::json!({"ok": true}),
                            Err(e) => serde_json::json!({"ok": false, "error": e}),
                        };
                        ("200 OK", "application/json", v.to_string())
                    } else {
                        forbidden()
                    }
                } else if req.starts_with("POST /pw ") {
                    // 访问密码设置：{action: refresh | temp_on{on} | perm{password}}（空密码为清除）
                    if trusted {
                        let pw = local.lock().unwrap().pw.clone();
                        let v = match pw {
                            Some(pw) => match pw_action(&pw, &body) {
                                Ok(()) => serde_json::json!({"ok": true, "pw": pw.view()}),
                                Err(e) => serde_json::json!({"ok": false, "error": e}),
                            },
                            None => serde_json::json!({"ok": false, "error": "不支持访问密码"}),
                        };
                        ("200 OK", "application/json", v.to_string())
                    } else {
                        forbidden()
                    }
                } else if req.starts_with("POST /pw/ticket ") {
                    // 用设备 ID + 密码连接别人：换一次性票据，随后打开 /remote/?pid=&t=
                    if trusted {
                        let v = match pw_ticket(&body) {
                            Ok(t) => serde_json::json!({"ok": true, "ticket": t}),
                            Err(e) => serde_json::json!({"ok": false, "error": e}),
                        };
                        ("200 OK", "application/json", v.to_string())
                    } else {
                        forbidden()
                    }
                } else if path == "/theme/realms.css" {
                    ("200 OK", "text/css; charset=utf-8", REALMS_CSS.to_string())
                } else if path == "/theme/realm.js" {
                    ("200 OK", "text/javascript; charset=utf-8", REALM_JS.to_string())
                } else if desktop && req.starts_with("POST /quit ") {
                    if trusted {
                        quit = true;
                        ("200 OK", "application/json", "{\"ok\":true}".to_string())
                    } else {
                        forbidden()
                    }
                } else if path.starts_with("/status.json") {
                    let mut v = local.lock().unwrap().to_json();
                    // App 据此打开内置的远程管理网页（旧版没有这个字段，App 就直接打开服务器）
                    if cfg!(feature = "server") && desktop {
                        v["console_port"] = (port.saturating_add(2)).into();
                    }
                    ("200 OK", "application/json", v.to_string())
                } else if path == "/" || path.starts_with("/?") {
                    ("200 OK", "text/html; charset=utf-8", PAGE.to_string())
                } else {
                    (
                        "404 Not Found",
                        "text/plain; charset=utf-8",
                        "not found".to_string(),
                    )
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(head.as_bytes()).await;
                let _ = s.write_all(body.as_bytes()).await;
                let _ = s.shutdown().await;
                if quit {
                    println!("已从本机页面退出");
                    std::process::exit(0);
                }
            });
        }
    });
}

/// `rdesk-agent status`：读本机状态页的 JSON，在终端里打印。
pub async fn print(port: u16) -> Result<(), String> {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| format!("连不上本机 Agent（127.0.0.1:{port}：{e}）。Agent 是否在运行？"))?;
    s.write_all(
        format!("GET /status.json HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n")
            .as_bytes(),
    )
    .await
    .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out);
    let body = text.split("\r\n\r\n").nth(1).ok_or("响应格式错误")?;
    let v: serde_json::Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    print!("{}", render_text(&v));
    Ok(())
}

fn dash(v: &serde_json::Value, unit: &str) -> String {
    match v {
        serde_json::Value::Null => "—".into(),
        serde_json::Value::String(s) if s.is_empty() => "—".into(),
        serde_json::Value::String(s) => format!("{s}{unit}"),
        other => format!("{other}{unit}"),
    }
}

fn render_text(v: &serde_json::Value) -> String {
    let i = &v["info"];
    let mut o = String::new();
    let online = v["online"].as_bool().unwrap_or(false);
    let id = v["id"].as_str().unwrap_or("");
    o += &format!(
        "设备 ID：{}\n设备名：{}\n",
        if id.is_empty() {
            "未分配（尚未连上服务器）".to_string()
        } else {
            crate::agent::fmt_id(id)
        },
        v["name"].as_str().unwrap_or("")
    );
    o += &format!(
        "服务器：{} · {}\n",
        v["server"].as_str().unwrap_or(""),
        if online { "已连接" } else { "未连接" }
    );
    o += &format!(
        "客户端：v{} · {} · {}\n",
        i["version"].as_str().unwrap_or(""),
        i["os_version"].as_str().unwrap_or(""),
        i["arch"].as_str().unwrap_or("")
    );
    o += &format!(
        "编码：{} {}（{}）· 采集：{}\n",
        i["encoder"].as_str().unwrap_or(""),
        i["codec"].as_str().unwrap_or(""),
        if i["hw_encode"].as_bool() == Some(true) {
            "硬编"
        } else {
            "软编"
        },
        i["capture"].as_str().unwrap_or("")
    );
    let viewers = v["viewers"].as_array().cloned().unwrap_or_default();
    if viewers.is_empty() {
        o += "当前没有控制端连接\n";
    }
    for w in &viewers {
        o += &format!(
            "控制端：{} · IP {} · 已连接 {} 秒\n",
            w["user"].as_str().unwrap_or(""),
            w["ip"].as_str().unwrap_or(""),
            w["secs"]
        );
    }
    for s in v["streams"].as_array().cloned().unwrap_or_default() {
        let a = &s["agent"];
        let w = &s["view"];
        o += &format!("画面 {}：\n", s["sid"].as_str().unwrap_or(""));
        o += &format!(
            "  网络延时 {} · 帧率 {} · 带宽 {} · 丢包 {}\n",
            dash(
                if w["rtt_ms"].is_null() {
                    &a["rtt_ms"]
                } else {
                    &w["rtt_ms"]
                },
                " ms"
            ),
            dash(&a["fps"], " fps"),
            dash(&a["kbps"], " kbps"),
            dash(
                if w["loss"].is_null() {
                    &a["loss"]
                } else {
                    &w["loss"]
                },
                "%"
            )
        );
        o += &format!(
            "  采集 {} · 编码 {} · 分辨率 {}×{} · 通道 {}\n",
            dash(&a["capture_ms"], " ms"),
            dash(&a["encode_ms"], " ms"),
            dash(&a["width"], ""),
            dash(&a["height"], ""),
            dash(&w["channel"], "")
        );
    }
    o
}

#[cfg(test)]
mod theme_tests {
    /// App 侧边栏随 App 打包的色境文件（app/ui/theme/）必须与管理后台、本机页用的同一份一致
    #[test]
    fn app_theme_files_in_sync() {
        assert_eq!(super::REALMS_CSS, include_str!("../../app/ui/theme/realms.css"), "请把 server/web/theme/realms.css 复制到 app/ui/theme/");
        assert_eq!(super::REALM_JS, include_str!("../../app/ui/theme/realm.js"), "请把 server/web/theme/realm.js 复制到 app/ui/theme/");
    }

    /// 八套色境都有完整的语义令牌，且与 Agent 端认识的色境名单一致
    #[test]
    fn realms_complete() {
        let all: Vec<&str> = crate::desktop::REALMS_LIGHT.iter().chain(crate::desktop::REALMS_DARK.iter()).copied().collect();
        for k in &all {
            let sel = format!(":root[data-realm=\"{k}\"], [data-realm-preview=\"{k}\"] {{");
            let block = super::REALMS_CSS.split(&sel).nth(1).unwrap_or_else(|| panic!("缺少色境 {k}"));
            let block = block.split('}').next().unwrap();
            for t in ["--bg:", "--surface:", "--inset:", "--line:", "--text:", "--text-2:", "--text-3:", "--nav-bg:", "--nav-text:", "--nav-muted:",
                "--nav-active-bg:", "--nav-active-text:", "--accent:", "--on-accent:", "--accent-soft:", "--link:", "--point:", "--seal:", "--kpi:",
                "--ok:", "--ok-bg:", "--warn:", "--warn-bg:", "--danger:", "--danger-bg:"] {
                assert!(block.contains(t), "色境 {k} 缺少令牌 {t}");
            }
            assert!(super::REALM_JS.contains(&format!("key: '{k}'")), "realm.js 缺少色境 {k}");
        }
    }
}
