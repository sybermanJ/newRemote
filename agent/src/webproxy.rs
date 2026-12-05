//! 桌面 App“远程管理”页的本机入口：127.0.0.1:<状态页端口+2>（默认 47802）。
//!
//! 管理后台网页（index.html、login.html、vendor/、theme/）用客户端内置的那份（与客户端同版本，服务器打不开也能显示），
//! 其余请求（/api/*、/ws/view、/join/… 等）原样转发到本机设置里的当前服务器（多台时取第一台）。
//! 服务器上的网页管理后台不受影响，没装客户端的电脑、手机照常用浏览器打开服务器。
//!
//! 登录 Cookie 仍由网页（浏览器）保存，本机不保存会话：
//! - 服务器发来的 Set-Cookie 改名为 `名字__<服务器标记>`（标记 = 服务器地址的 SHA-256 前 8 位），去掉 Secure/Domain；
//! - 转发请求时只带当前服务器标记的 Cookie 并还原名字。换了服务器，旧服务器的会话不会被发给新服务器。
//! 防护：只接受 Host 为本机地址的请求（防 DNS 重绑定）；带 Origin 的请求必须来自本页（防其它网站借浏览器调用接口）；
//! 服务器的 Cookie 是 SameSite=Strict，其它网站发起的请求浏览器不会带上。

use crate::stats::Local;
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

/// 相对本机状态页端口的偏移（47800 → 47802；47801 是局域网证书互验握手）
pub const PORT_OFFSET: u16 = 2;

/// 解析出的上游服务器
#[derive(Debug, Clone, PartialEq)]
struct Upstream {
    tls: bool,
    host: String,
    port: u16,
    /// http(s)://主机[:端口]，注入网页用于显示和生成加入链接
    origin: String,
}

impl Upstream {
    /// 本机设置里的服务器地址（ws(s):// 或 http(s)://，可逗号分隔多台）→ 第一台
    fn parse(server: &str) -> Option<Upstream> {
        let s = server.split(',').next()?.trim();
        let (tls, rest) = if let Some(r) = s
            .strip_prefix("wss://")
            .or_else(|| s.strip_prefix("https://"))
        {
            (true, r)
        } else if let Some(r) = s
            .strip_prefix("ws://")
            .or_else(|| s.strip_prefix("http://"))
        {
            (false, r)
        } else {
            (false, s)
        };
        let hostport = rest.split(['/', '?', '#']).next()?;
        if hostport.is_empty() || hostport.contains('@') {
            return None;
        }
        let default = if tls { 443 } else { 80 };
        let (host, port) = match hostport.rsplit_once(':') {
            // IPv6 字面量 [::1]:8080
            Some((h, p)) if !p.contains(']') => (h.to_string(), p.parse().ok()?),
            _ => (hostport.to_string(), default),
        };
        let host = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        if host.is_empty() {
            return None;
        }
        let shown = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.clone()
        };
        let origin = if port == default {
            format!("{}://{shown}", if tls { "https" } else { "http" })
        } else {
            format!("{}://{shown}:{port}", if tls { "https" } else { "http" })
        };
        Some(Upstream {
            tls,
            host,
            port,
            origin,
        })
    }

    fn host_header(&self) -> &str {
        self.origin
            .split_once("://")
            .map(|(_, h)| h)
            .unwrap_or(&self.host)
    }

    /// Cookie 名后缀：区分不同服务器的会话
    fn tag(&self) -> String {
        let h = Sha256::digest(self.origin.as_bytes());
        format!("__{:02x}{:02x}{:02x}{:02x}", h[0], h[1], h[2], h[3])
    }
}

pub fn spawn(port: u16, local: Arc<Mutex<Local>>) {
    tokio::spawn(async move {
        let l = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
            Ok(l) => l,
            Err(e) => {
                eprintln!("远程管理本机入口未启动（127.0.0.1:{port}：{e}）");
                return;
            }
        };
        println!("远程管理（内置网页）：http://127.0.0.1:{port}/");
        loop {
            let Ok((s, _)) = l.accept().await else {
                continue;
            };
            let local = local.clone();
            tokio::spawn(async move {
                let server = local.lock().unwrap().server.clone();
                handle(s, port, &server).await;
            });
        }
    });
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.split("\r\n").skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

/// 读到头部结束（\r\n\r\n）为止；返回（头部，已多读到的正文开头）
async fn read_head<R: AsyncRead + Unpin>(r: &mut R, max: usize) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 4096];
    loop {
        let n = tokio::time::timeout(std::time::Duration::from_secs(30), r.read(&mut tmp))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_string();
            return Some((head, buf[end + 4..].to_vec()));
        }
        if buf.len() > max {
            return None;
        }
    }
}

async fn reply<W: AsyncWrite + Unpin>(w: &mut W, status: &str, ctype: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = w.write_all(head.as_bytes()).await;
    let _ = w.write_all(body).await;
    let _ = w.shutdown().await;
}

/// 本机提供的网页文件（GET 时）：返回内置文件的相对路径
fn local_file(path: &str) -> Option<String> {
    let p = path.split(['?', '#']).next().unwrap_or("");
    match p {
        "/" | "/index.html" => Some("index.html".into()),
        "/login.html" => Some("login.html".into()),
        _ if p.starts_with("/vendor/") || p.starts_with("/theme/") => {
            Some(p.trim_start_matches('/').to_string())
        }
        _ => None,
    }
}

/// 在 HTML 的 <head> 后注入服务器地址（网页用它显示服务器、生成加入链接；地址只含主机名和端口，JSON 转义）
fn inject(html: &[u8], origin: &str) -> Vec<u8> {
    let s = String::from_utf8_lossy(html);
    let js = format!(
        "<script>window.rdeskServer={};</script>",
        serde_json::to_string(origin)
            .unwrap_or_default()
            .replace('<', "\\u003c")
    );
    match s.find("<head>") {
        Some(i) => format!("{}{js}{}", &s[..i + 6], &s[i + 6..]).into_bytes(),
        None => format!("{js}{s}").into_bytes(),
    }
}

fn no_server_page() -> &'static str {
    "<!doctype html><meta charset=utf-8><title>远程管理</title>\
     <body style=\"font:15px system-ui,sans-serif;padding:40px;color:#555\">\
     <h3>还没有设置服务器</h3><p>请先在“设置 → 服务器”里填写服务器地址，再打开远程管理。</p>"
}

async fn handle(mut s: TcpStream, port: u16, server: &str) {
    let Some((head, rest)) = read_head(&mut s, 32 * 1024).await else {
        return;
    };
    let mut first = head.split("\r\n").next().unwrap_or("").split_whitespace();
    let (method, path) = (
        first.next().unwrap_or(""),
        first.next().unwrap_or("/").to_string(),
    );
    let me = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    let host_ok = header(&head, "Host")
        .map(|h| me.iter().any(|m| m == h))
        .unwrap_or(false);
    let origin_ok = header(&head, "Origin")
        .map(|o| me.iter().any(|m| o == format!("http://{m}")))
        .unwrap_or(true);
    if !host_ok || !origin_ok {
        return reply(&mut s, "403 Forbidden", "text/plain", b"forbidden").await;
    }
    let up = Upstream::parse(server);
    if method == "GET" {
        if let Some(rel) = local_file(&path) {
            let Some(up) = &up else {
                return reply(
                    &mut s,
                    "200 OK",
                    "text/html; charset=utf-8",
                    no_server_page().as_bytes(),
                )
                .await;
            };
            return match crate::server::web::file(&rel) {
                Some((b, t)) if rel.ends_with(".html") => {
                    reply(&mut s, "200 OK", t, &inject(b, &up.origin)).await
                }
                Some((b, t)) => reply(&mut s, "200 OK", t, b).await,
                None => reply(&mut s, "404 Not Found", "text/plain", b"404 page not found").await,
            };
        }
    }
    let Some(up) = up else {
        let b = serde_json::json!({"error": "还没有设置服务器"}).to_string();
        return reply(&mut s, "502 Bad Gateway", "application/json", b.as_bytes()).await;
    };
    let tcp = match tokio::time::timeout(
        std::time::Duration::from_secs(10),
        TcpStream::connect((up.host.as_str(), up.port)),
    )
    .await
    {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => return bad_gateway(&mut s, &up, &e.to_string()).await,
        Err(_) => return bad_gateway(&mut s, &up, "连接超时").await,
    };
    let _ = tcp.set_nodelay(true);
    let req = rewrite_request(&head, &up);
    if up.tls {
        match tls_connect(tcp, &up.host).await {
            Ok(t) => pipe(s, t, req, rest, up.tag()).await,
            Err(e) => bad_gateway(&mut s, &up, &e).await,
        }
    } else {
        pipe(s, tcp, req, rest, up.tag()).await
    }
}

async fn bad_gateway(s: &mut TcpStream, up: &Upstream, e: &str) {
    let b = serde_json::json!({"error": format!("连不上服务器 {}：{e}", up.origin)}).to_string();
    reply(s, "502 Bad Gateway", "application/json", b.as_bytes()).await;
}

async fn tls_connect(
    tcp: TcpStream,
    host: &str,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, String> {
    use rustls::pki_types::ServerName;
    static CFG: std::sync::OnceLock<Result<Arc<rustls::ClientConfig>, String>> =
        std::sync::OnceLock::new();
    let cfg = CFG
        .get_or_init(|| {
            let roots = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .map(|b| Arc::new(b.with_root_certificates(roots).with_no_client_auth()))
            .map_err(|e| e.to_string())
        })
        .clone()?;
    let name = ServerName::try_from(host.to_string()).map_err(|e| e.to_string())?;
    tokio_rustls::TlsConnector::from(cfg)
        .connect(name, tcp)
        .await
        .map_err(|e| format!("TLS 握手失败：{e}"))
}

/// 改写转发给服务器的请求头：Host/Origin 换成服务器的；只带本服务器的 Cookie（还原名字）；
/// 普通请求一律 Connection: close（每个连接只转发一个请求，下一个请求再判断是否由本机提供网页）
fn rewrite_request(head: &str, up: &Upstream) -> String {
    let tag = up.tag();
    let mut lines = head.split("\r\n");
    let mut out = String::with_capacity(head.len() + 64);
    out.push_str(lines.next().unwrap_or(""));
    out.push_str("\r\n");
    let upgrade = header(head, "Upgrade").is_some();
    let mut cookies = Vec::new();
    for l in lines {
        let Some((k, v)) = l.split_once(':') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        match k.to_ascii_lowercase().as_str() {
            "host" | "referer" | "keep-alive" | "proxy-connection" => {}
            "origin" => out.push_str(&format!("Origin: {}\r\n", up.origin)),
            "connection" if !upgrade => {}
            "cookie" => {
                for c in v.split(';') {
                    let c = c.trim();
                    if let Some((n, val)) = c.split_once('=') {
                        if let Some(n) = n.strip_suffix(tag.as_str()) {
                            cookies.push(format!("{n}={val}"));
                        }
                    }
                }
            }
            _ => {
                out.push_str(l);
                out.push_str("\r\n");
            }
        }
    }
    out.push_str(&format!("Host: {}\r\n", up.host_header()));
    if !cookies.is_empty() {
        out.push_str(&format!("Cookie: {}\r\n", cookies.join("; ")));
    }
    if !upgrade {
        out.push_str("Connection: close\r\n");
    }
    out.push_str("\r\n");
    out
}

/// 改写服务器的响应头：Set-Cookie 加上服务器标记，去掉 Secure（本机页面是 http）和 Domain
fn rewrite_response(head: &str, tag: &str) -> String {
    let mut out = String::with_capacity(head.len() + 64);
    for (i, l) in head.split("\r\n").enumerate() {
        if i > 0 {
            if let Some((k, v)) = l.split_once(':') {
                if k.trim().eq_ignore_ascii_case("set-cookie") {
                    let mut parts = v.trim().split(';').map(str::trim);
                    let Some((n, val)) = parts.next().and_then(|c| c.split_once('=')) else {
                        continue;
                    };
                    let mut c = format!("Set-Cookie: {n}{tag}={val}");
                    for a in parts {
                        let al = a.to_ascii_lowercase();
                        if al == "secure" || al.starts_with("domain=") || a.is_empty() {
                            continue;
                        }
                        c.push_str("; ");
                        c.push_str(a);
                    }
                    out.push_str(&c);
                    out.push_str("\r\n");
                    continue;
                }
            }
        }
        out.push_str(l);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    out
}

/// 双向转发：请求头 + 已读到的正文先发给服务器；服务器的响应头改写后发回，其余字节原样转发（含 WebSocket）
async fn pipe<U: AsyncRead + AsyncWrite + Unpin>(
    client: TcpStream,
    upstream: U,
    req: String,
    rest: Vec<u8>,
    tag: String,
) {
    let (mut cr, mut cw) = client.into_split();
    let (mut ur, mut uw) = tokio::io::split(upstream);
    let up = async move {
        uw.write_all(req.as_bytes()).await?;
        uw.write_all(&rest).await?;
        tokio::io::copy(&mut cr, &mut uw).await?;
        uw.shutdown().await
    };
    let down = async move {
        let Some((head, body)) = read_head(&mut ur, 64 * 1024).await else {
            reply(
                &mut cw,
                "502 Bad Gateway",
                "text/plain; charset=utf-8",
                "服务器没有响应".as_bytes(),
            )
            .await;
            return;
        };
        if cw
            .write_all(rewrite_response(&head, &tag).as_bytes())
            .await
            .is_err()
            || cw.write_all(&body).await.is_err()
        {
            return;
        }
        let _ = tokio::io::copy(&mut ur, &mut cw).await;
        let _ = cw.shutdown().await;
    };
    tokio::pin!(up, down);
    tokio::select! {
        _ = &mut down => {}
        r = &mut up => {
            // 浏览器发完请求后半关闭：继续等响应；连接出错就结束
            if r.is_ok() {
                down.await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_upstream() {
        let u = Upstream::parse("ws://r.xtox.net:8080, ws://b:1").unwrap();
        assert_eq!(
            (u.tls, u.host.as_str(), u.port, u.origin.as_str()),
            (false, "r.xtox.net", 8080, "http://r.xtox.net:8080")
        );
        let u = Upstream::parse("wss://a.example.com/").unwrap();
        assert_eq!(
            (u.tls, u.port, u.origin.as_str(), u.host_header()),
            (true, 443, "https://a.example.com", "a.example.com")
        );
        let u = Upstream::parse("ws://[::1]:8080").unwrap();
        assert_eq!(
            (u.host.as_str(), u.port, u.origin.as_str()),
            ("::1", 8080, "http://[::1]:8080")
        );
        assert_eq!(Upstream::parse(""), None);
        assert_eq!(Upstream::parse("ws://user@evil"), None);
        assert_ne!(
            Upstream::parse("ws://a:1").unwrap().tag(),
            Upstream::parse("ws://a:2").unwrap().tag()
        );
    }

    #[test]
    fn request_rewrite() {
        let up = Upstream::parse("ws://srv:8080").unwrap();
        let tag = up.tag();
        let head = format!(
            "POST /api/login HTTP/1.1\r\nHost: 127.0.0.1:47802\r\nOrigin: http://127.0.0.1:47802\r\nReferer: http://127.0.0.1:47802/login.html\r\n\
             Connection: keep-alive\r\nCookie: rdesk_session{tag}=abc; rdesk_session__deadbeef=other; x=1\r\nContent-Length: 2"
        );
        let r = rewrite_request(&head, &up);
        assert!(r.starts_with("POST /api/login HTTP/1.1\r\n"));
        assert!(r.contains("Host: srv:8080\r\n") && r.contains("Origin: http://srv:8080\r\n"));
        assert!(r.contains("Cookie: rdesk_session=abc\r\n"), "{r}");
        assert!(
            !r.contains("other")
                && !r.contains("x=1")
                && !r.contains("Referer")
                && !r.contains("keep-alive")
        );
        assert!(
            r.contains("Connection: close\r\n")
                && r.contains("Content-Length: 2\r\n")
                && r.ends_with("\r\n\r\n")
        );
        // WebSocket 升级保留 Connection: Upgrade
        let ws = "GET /ws/view?id=1 HTTP/1.1\r\nHost: localhost:47802\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nOrigin: http://localhost:47802";
        let r = rewrite_request(ws, &up);
        assert!(r.contains("Connection: Upgrade\r\n") && !r.contains("Connection: close"));
    }

    #[test]
    fn response_rewrite() {
        let head = "HTTP/1.1 200 OK\r\nSet-Cookie: rdesk_session=abc; Path=/; Max-Age=10; HttpOnly; SameSite=Strict; Secure; Domain=x\r\nContent-Length: 2";
        let r = rewrite_response(head, "__01020304");
        assert!(r.contains("Set-Cookie: rdesk_session__01020304=abc; Path=/; Max-Age=10; HttpOnly; SameSite=Strict\r\n"), "{r}");
        assert!(r.starts_with("HTTP/1.1 200 OK\r\n") && r.ends_with("Content-Length: 2\r\n\r\n"));
    }

    #[test]
    fn files_and_inject() {
        assert_eq!(local_file("/?r=1").as_deref(), Some("index.html"));
        assert_eq!(
            local_file("/vendor/xterm.js").as_deref(),
            Some("vendor/xterm.js")
        );
        assert_eq!(local_file("/api/me"), None);
        assert_eq!(local_file("/join/K7QM48TZ"), None);
        let h = inject(b"<html><head><title>x</title>", "http://a:1</script>");
        let h = String::from_utf8(h).unwrap();
        assert!(h.starts_with("<html><head><script>window.rdeskServer=\"http://a:1\\u003c/script>\";</script><title>"), "{h}");
        assert!(crate::server::web::file("index.html").is_some());
    }
}
