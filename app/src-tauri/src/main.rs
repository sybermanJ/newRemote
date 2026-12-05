//! rdesk 桌面 App（Tauri）：一个窗口，左侧导航切换两个页面
//! - 本机：随包安装的 rdesk-agent（`desktop --no-open`，后台运行，本机可被远程）提供的本机页面
//!   http://127.0.0.1:47800/（设备 ID、服务器设置、谁在控制本机、断开、开机自启）；
//! - 远程管理：管理后台（设备列表、远程桌面、远程终端、文件传输），作为管理端控制其它终端。
//!   网页用随包 rdesk-agent 内置的那份（http://127.0.0.1:47802/，与 App 同版本，不从服务器加载网页和脚本），
//!   接口与查看会话由本机转发到设置里的服务器（见 agent/src/webproxy.rs）；旧版 rdesk-agent 没有时直接打开服务器。
//! 两个页面是同一窗口里的两个子 WebView，切换时互不重载（远程会话不中断）。
//! 关闭窗口只是隐藏，托盘/菜单栏图标可再次打开；“退出”同时结束后台 rdesk-agent。
//! 页面里都是网页（本机 Agent、服务器、App 自带的导航栏），不开放任何 Tauri 接口：
//! 导航栏点击会导航到 https://rdesk.app/<动作>，由 App 拦截处理。
//! 远程管理页同样只能通过 https://rdesk.app/clip#<文字> 把被控端复制的文字写入本机剪贴板（只写不读）。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::menu::{MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::webview::{DownloadEvent, NewWindowResponse, PageLoadEvent, PageLoadPayload, WebviewBuilder};
use tauri::window::WindowBuilder;
use tauri::{AppHandle, LogicalPosition, LogicalSize, Manager, RunEvent, Url, Webview, WebviewUrl, WindowEvent};

const PORT: u16 = 47800;
const LOCAL: &str = "http://127.0.0.1:47800/";
/// 本机页面据此识别自己运行在 App 里（隐藏网页里的“退出”等）
const UA_MARK: &str = "rdesk-app";
/// 左侧导航栏宽度（逻辑像素）
const RAIL: f64 = 210.0;
/// 导航栏的动作地址（被拦截，不会真的访问）
const ACTION_HOST: &str = "rdesk.app";

/// 当前显示的页面："local" 或 "console"
struct Active(Mutex<&'static str>);

/// 远程管理要切到的子页面（devices / overview …），等管理后台页面加载完成后再切过去（show_page_js）。
/// 不把 #页面 写进 WebView 加载的地址：macOS 上 WKWebView 由 App 发起的加载走 HTTP 代理（如 Clash）时，
/// 会把 #片段 一起发给服务器，服务器把 “/#devices” 当成路径，已登录时回 404 page not found。
struct ConsolePage(Mutex<Option<String>>);

fn agent_path() -> std::path::PathBuf {
    let exe = std::env::current_exe().unwrap_or_default();
    exe.with_file_name(if cfg!(windows) { "rdesk-agent.exe" } else { "rdesk-agent" })
}

/// 启动后台 rdesk-agent（已在运行时它自己会直接退出）
fn start_agent() {
    let mut cmd = Command::new(agent_path());
    cmd.args(["desktop", "--no-open"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    match cmd.spawn() {
        Ok(mut c) => {
            std::thread::spawn(move || {
                let _ = c.wait();
            });
        }
        Err(e) => eprintln!("启动 rdesk-agent 失败：{e}"),
    }
}

/// 向本机 rdesk-agent 发一个 HTTP 请求，返回（状态码, 响应体）
fn local_http(method: &str, path: &str) -> Option<(u16, String)> {
    let mut s = TcpStream::connect_timeout(&([127, 0, 0, 1], PORT).into(), Duration::from_secs(1)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{PORT}\r\nX-Rdesk: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    s.write_all(req.as_bytes()).ok()?;
    let mut out = String::new();
    s.read_to_string(&mut out).ok()?;
    let code = out.split_whitespace().nth(1)?.parse().ok()?;
    out.split_once("\r\n\r\n").map(|(_, b)| (code, b.to_string()))
}

fn json_str(body: &str, key: &str) -> Option<String> {
    Some(body.split(&format!("\"{key}\":\"")).nth(1)?.split('"').next()?.to_string())
}

/// 确保本机运行的是随本 App 安装的同版本 rdesk-agent：
/// 旧版本的桌面后台（升级前启动的）先让它退出，再启动新的。
fn ensure_agent() {
    if let Some((200, body)) = local_http("GET", "/status.json") {
        let ver = json_str(&body, "version").unwrap_or_default();
        if ver == env!("CARGO_PKG_VERSION") {
            return;
        }
        // 只有桌面模式的后台支持 /quit；install 安装的服务会回 404，保持不动
        if matches!(local_http("POST", "/quit"), Some((200, _))) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && local_http("GET", "/status.json").is_some() {
                std::thread::sleep(Duration::from_millis(200));
            }
        } else {
            return;
        }
    }
    start_agent();
}

/// 上次打开远程管理时的服务器地址：换了服务器要重新加载（内置网页的地址不随服务器变）
struct ConsoleServer(Mutex<Option<Url>>);

/// 远程管理页地址：本机内置网页（/status.json 带 console_port 时），否则服务器的管理后台
fn console_url() -> Option<Url> {
    server_url()?;
    proxy_url().or_else(server_url)
}

/// 本机 rdesk-agent 提供的内置管理后台网页
fn proxy_url() -> Option<Url> {
    let (_, body) = local_http("GET", "/status.json")?;
    let port: u16 = body.split("\"console_port\":").nth(1)?.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()?;
    Url::parse(&format!("http://127.0.0.1:{port}/")).ok()
}

/// 本机页面里指向服务器管理后台的链接 → 换成内置网页的同一路径（保留 #页面）
fn to_proxy(u: Url) -> Url {
    let (Some(srv), Some(px)) = (server_url(), proxy_url()) else { return u };
    if u.origin() != srv.origin() {
        return u;
    }
    let mut p = px;
    p.set_path(u.path());
    p.set_query(u.query());
    p.set_fragment(u.fragment());
    p
}

/// 服务器管理后台地址（由本机设置里的 ws(s):// 服务器地址换成 http(s)://）
fn server_url() -> Option<Url> {
    let (_, body) = local_http("GET", "/config.json")?;
    let server = json_str(&body, "server")?;
    // 可填多台服务器（逗号分隔），管理后台打开第一台
    let server = server.split(',').next().unwrap_or("").trim().to_string();
    if server.is_empty() {
        return None;
    }
    let http = server.replacen("wss://", "https://", 1).replacen("ws://", "http://", 1);
    Url::parse(&format!("{}/", http.trim_end_matches('/'))).ok()
}

/// 本机设置里的色境（JSON 对象文字，如 {"mode":"follow","fixed":"tianqing",...}）。
/// 只放行小写字母和 JSON 标点，可直接拼进脚本。
fn theme_json() -> Option<String> {
    let (_, body) = local_http("GET", "/config.json")?;
    let t = body.split("\"theme\":").nth(1)?;
    let t = &t[..t.find('}')? + 1];
    t.chars().all(|c| c.is_ascii_lowercase() || "{}\":,".contains(c)).then(|| t.to_string())
}

/// 把色境同步到一个页面（侧边栏、管理后台）：页面里有 rdeskTheme（theme/realm.js）才生效，旧版服务器的后台忽略
fn push_theme(v: &Webview, theme: &str) {
    let _ = v.eval(format!("window.rdeskTheme && rdeskTheme.set({theme})"));
}

/// 本机页改了色境后：同步到侧边栏和管理后台
fn sync_theme(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        let Some(theme) = theme_json() else { return };
        for label in ["rail", "console"] {
            if let Some(v) = app.get_webview(label) {
                push_theme(&v, &theme);
            }
        }
    });
}

/// 页面加载完成后同步色境
fn on_load(v: Webview, p: PageLoadPayload<'_>) {
    if matches!(p.event(), PageLoadEvent::Finished) {
        std::thread::spawn(move || {
            if let Some(theme) = theme_json() {
                push_theme(&v, &theme);
            }
        });
    }
}

/// 管理后台加载：记日志（排查用）；加载完成时同步色境，有待切换的子页面且已进入后台主页（不是登录页）时切过去。
/// 兜底：仍显示服务器的“404 page not found”时（10 秒内最多一次）回到后台首页，首页加随机参数绕过缓存
fn on_console_load(v: Webview, p: PageLoadPayload<'_>) {
    log_console(&v, &format!("{:?} {}", p.event(), p.url()));
    if matches!(p.event(), PageLoadEvent::Finished) {
        if p.url().path() == "/" {
            let page = v.app_handle().state::<ConsolePage>().0.lock().unwrap().take();
            if let Some(page) = page {
                let _ = v.eval(show_page_js(&page));
            }
        }
        let _ = v.eval(
            "(function(){try{var t=(document.body&&document.body.innerText||'').trim();\
             if(!/^404 page not found/.test(t))return;var k='rdesk404',n=Date.now(),l=+sessionStorage.getItem(k)||0;\
             if(n-l<10000)return;sessionStorage.setItem(k,n);location.replace(location.origin+'/?r='+n+location.hash);}catch(e){}})()",
        );
    }
    on_load(v, p)
}

/// 切换管理后台子页面的脚本：用 history.replaceState 改 #片段再发 hashchange（页面按 hash 路由）。
/// 不直接写 location.hash：App 发起加载的页面里改 hash，WKWebView 会当成一次新的加载，又把 #片段 发给服务器
fn show_page_js(page: &str) -> String {
    format!(
        "history.replaceState(history.state, '', '#' + {page:?}); window.dispatchEvent(new HashChangeEvent('hashchange'))"
    )
}

/// 去掉地址里的 #片段（见 ConsolePage）；返回去掉的片段
fn take_fragment(u: &mut Url) -> Option<String> {
    let f = u.fragment().filter(|f| !f.is_empty()).map(str::to_string);
    u.set_fragment(None);
    f
}

/// 追加一行到 App 日志目录下的 console.log（超过 256 KB 清空重写）
fn log_console(v: &Webview, line: &str) {
    let Ok(dir) = v.app_handle().path().app_log_dir() else { return };
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("console.log");
    let big = std::fs::metadata(&path).map(|m| m.len() > 256 * 1024).unwrap_or(false);
    let f = std::fs::OpenOptions::new().create(true).write(true).append(!big).truncate(big).open(&path);
    if let Ok(mut f) = f {
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let _ = writeln!(f, "{secs} {line}");
    }
}

fn is_local(url: &Url) -> bool {
    url.scheme() == "tauri"
        || url.host_str() == Some("tauri.localhost")
        || (url.host_str() == Some("127.0.0.1") && url.port() == Some(PORT))
}

fn user_agent() -> String {
    #[cfg(target_os = "macos")]
    let base = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Safari/605.1.15";
    #[cfg(windows)]
    let base = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36 Edg/130.0.0.0";
    #[cfg(not(any(target_os = "macos", windows)))]
    let base = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Safari/605.1.15";
    // rdesk-clip/1：管理后台据此知道可以经 https://rdesk.app/clip 写本机剪贴板（旧版 App 没有，页面就不走这条路）
    format!("{base} rdesk-clip/1 {UA_MARK}")
}

/// 远程管理页写本机剪贴板的上限：编码后的地址片段长度（与管理后台页面的 APP_CLIP_MAX 一致；
/// 更长的仍由页面上的“复制到本机”按钮处理）
const CLIP_MAX: usize = 3 << 20;

/// 本机剪贴板写入线程：Linux（X11）上剪贴板内容由持有 Clipboard 的进程提供，所以常驻一个线程持有它。
fn clip_tx() -> &'static std::sync::mpsc::Sender<String> {
    static TX: std::sync::OnceLock<std::sync::mpsc::Sender<String>> = std::sync::OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut cb: Option<arboard::Clipboard> = None;
            for text in rx {
                if cb.is_none() {
                    cb = arboard::Clipboard::new().map_err(|e| eprintln!("剪贴板不可用：{e}")).ok();
                }
                if let Some(c) = cb.as_mut() {
                    if let Err(e) = c.set_text(text) {
                        eprintln!("写入本机剪贴板失败：{e}");
                        cb = None;
                    }
                }
            }
        });
        tx
    })
}

/// 解码 URL 里的 %XX（页面用 encodeURIComponent 编码的 UTF-8 文字）；格式不对返回 None
fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let h = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(h, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// 远程管理页的导航：https://rdesk.app/… 一律拦截（不会真的访问），其中 /clip#<文字> 写入本机剪贴板
fn console_navigation(url: &Url) -> bool {
    if url.host_str() != Some(ACTION_HOST) {
        return true;
    }
    if url.path() == "/clip" {
        if let Some(text) = url.fragment().filter(|f| f.len() <= CLIP_MAX).and_then(percent_decode) {
            if !text.is_empty() {
                let _ = clip_tx().send(text);
            }
        }
    }
    false
}

fn downloads_dir() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let d = std::path::PathBuf::from(home).join("Downloads");
    d.is_dir().then_some(d)
}

fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// 按窗口大小摆放导航栏和两个页面
fn layout(app: &AppHandle) {
    let Some(w) = app.get_window("main") else { return };
    let (Ok(size), Ok(scale)) = (w.inner_size(), w.scale_factor()) else { return };
    let size = size.to_logical::<f64>(scale);
    let content = LogicalSize::new((size.width - RAIL).max(1.0), size.height);
    if let Some(r) = app.get_webview("rail") {
        let _ = r.set_position(LogicalPosition::new(0.0, 0.0));
        let _ = r.set_size(LogicalSize::new(RAIL, size.height));
    }
    // 不在前台的页面移到窗口外（而不是 hide）：各平台表现一致，切回来时页面状态原样保留
    let active = *app.state::<Active>().0.lock().unwrap();
    for label in ["local", "console"] {
        if let Some(v) = app.get_webview(label) {
            let x = if label == active { RAIL } else { -(size.width + 1000.0) };
            let _ = v.set_position(LogicalPosition::new(x, 0.0));
            let _ = v.set_size(content);
        }
    }
}

/// 切换到某个页面（"local" / "console"）
fn switch(app: &AppHandle, to: &'static str, url: Option<Url>) {
    switch_page(app, to, url, None)
}

/// 切换页面；page 为远程管理里的子页面（devices / overview / clients / domain / account），或本机页面里的 settings
fn switch_page(app: &AppHandle, to: &'static str, url: Option<Url>, page: Option<String>) {
    let app = app.clone();
    // 在独立线程里执行：可能从导航回调里调用，创建子 WebView 要等主线程
    std::thread::spawn(move || {
        if to == "console" {
            let url = match url.map(to_proxy).or_else(console_url) {
                Some(mut u) => {
                    let frag = take_fragment(&mut u);
                    *app.state::<ConsolePage>().0.lock().unwrap() = page.clone().or(frag);
                    u
                }
                None => {
                    if let Some(v) = app.get_webview("local") {
                        let _ = v.eval("alert('请先在“服务器设置”里填写服务器地址')");
                    }
                    return;
                }
            };
            // 内置网页的地址不随服务器变：换了服务器也要重新加载
            let srv = server_url();
            let changed = {
                let st = app.state::<ConsoleServer>();
                let mut last = st.0.lock().unwrap();
                let c = last.as_ref().map(|l| Some(l) != srv.as_ref()).unwrap_or(false);
                *last = srv;
                c
            };
            match app.get_webview("console") {
                Some(v) => {
                    if changed || v.url().map(|u| u.origin() != url.origin()).unwrap_or(true) {
                        let _ = v.navigate(url);
                    } else if v.url().map(|u| u.path() == "/").unwrap_or(false) {
                        // 已在同一服务器的后台主页：直接切页面；在登录页时留到登录后（见 on_console_load）
                        let pending = app.state::<ConsolePage>().0.lock().unwrap().take();
                        if let Some(p) = pending {
                            let _ = v.eval(show_page_js(&p));
                        }
                    }
                }
                None => {
                    if let Err(e) = add_console(&app, url) {
                        eprintln!("打开远程管理失败：{e}");
                        return;
                    }
                }
            }
        }
        if to == "local" {
            // 本机页面分“本机”和“设置”两页
            if let Some(v) = app.get_webview("local") {
                let _ = v.eval(format!("window.rdeskShow && rdeskShow({:?})", page.as_deref().unwrap_or("local")));
            }
        }
        *app.state::<Active>().0.lock().unwrap() = to;
        layout(&app);
        if let Some(v) = app.get_webview(to) {
            let _ = v.set_focus();
        }
        if let Some(r) = app.get_webview("rail") {
            let id = page.as_deref().unwrap_or(to);
            let _ = r.eval(format!("setActive({:?})", id));
        }
        show_window(&app);
    });
}

fn add_console(app: &AppHandle, url: Url) -> tauri::Result<()> {
    let w = app.get_window("main").ok_or(tauri::Error::WindowNotFound)?;
    let size = w.inner_size()?.to_logical::<f64>(w.scale_factor()?);
    let b = WebviewBuilder::new("console", WebviewUrl::External(url))
        .user_agent(&user_agent())
        .on_page_load(on_console_load)
        .on_navigation(console_navigation)
        .on_download(|_, ev| {
            if let DownloadEvent::Requested { destination, .. } = ev {
                if let (Some(dir), Some(name)) = (downloads_dir(), destination.file_name().map(|n| n.to_owned())) {
                    *destination = dir.join(name);
                }
            }
            true
        });
    w.add_child(b, LogicalPosition::new(RAIL, 0.0), LogicalSize::new((size.width - RAIL).max(1.0), size.height))?;
    Ok(())
}

fn quit_all(app: &AppHandle) {
    let _ = local_http("POST", "/quit");
    app.exit(0);
}

/// 导航栏点击：https://rdesk.app/<动作>
fn rail_action(app: &AppHandle, url: &Url) {
    match url.path() {
        "/local" => switch(app, "local", None),
        "/console" => switch(app, "console", None),
        "/settings" => switch_page(app, "local", None, Some("settings".into())),
        "/quit" => quit_all(app),
        p => {
            if let Some(page) = p.strip_prefix("/console/") {
                if !page.is_empty() && page.chars().all(|c| c.is_ascii_lowercase()) {
                    switch_page(app, "console", None, Some(page.to_string()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_clip() {
        assert_eq!(percent_decode("a%20b%E4%BD%A0%E5%A5%BD%0A").as_deref(), Some("a b你好\n"));
        assert_eq!(percent_decode("%E4%BD"), None); // 不完整的 UTF-8
        assert_eq!(percent_decode("%G1"), None);
        assert_eq!(percent_decode("%4"), None);
    }

    #[test]
    fn console_nav() {
        assert!(console_navigation(&Url::parse("http://r.xtox.net:8080/#devices").unwrap()));
        // App 的动作地址永远不放行（不会真的访问 rdesk.app）
        assert!(!console_navigation(&Url::parse("https://rdesk.app/whatever").unwrap()));
        assert!(!console_navigation(&Url::parse("https://rdesk.app/clip").unwrap()));
    }
}

fn main() {
    tauri::Builder::default()
        // 再次打开 App（双击图标、开始菜单）：只把已有窗口调到前面
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_window(app)))
        .manage(Active(Mutex::new("local")))
        .manage(ConsolePage(Mutex::new(None)))
        .manage(ConsoleServer(Mutex::new(None)))
        .setup(|app| {
            // 开机自启时带 --hidden：只在托盘 / 菜单栏运行，不弹窗口
            let hidden = std::env::args().any(|a| a == "--hidden");
            let handle = app.handle().clone();
            let builder = WindowBuilder::new(app, "main")
                .title("rdesk")
                .inner_size(1200.0, 780.0)
                .min_inner_size(760.0, 500.0)
                .visible(!hidden);
            // macOS：隐藏标题栏，红绿灯按钮浮在侧边栏左上角，整体像原生程序（侧边栏顶部可拖动窗口）
            #[cfg(target_os = "macos")]
            let builder = builder.title_bar_style(tauri::TitleBarStyle::Overlay).hidden_title(true);
            let window = builder.build()?;
            let size = window.inner_size()?.to_logical::<f64>(window.scale_factor()?);

            let rail_handle = handle.clone();
            window.add_child(
                WebviewBuilder::new("rail", WebviewUrl::App("rail.html".into())).on_page_load(on_load).on_navigation(move |url| {
                    if url.host_str() == Some(ACTION_HOST) {
                        rail_action(&rail_handle, url);
                        return false;
                    }
                    is_local(url)
                }),
                LogicalPosition::new(0.0, 0.0),
                LogicalSize::new(RAIL, size.height),
            )?;

            let nav_handle = handle.clone();
            let new_handle = handle.clone();
            window.add_child(
                WebviewBuilder::new("local", WebviewUrl::App("index.html".into()))
                    .user_agent(&user_agent())
                    // 本机页面里点到服务器管理后台的链接 → 切到“远程管理”
                    .on_navigation(move |url| {
                        if is_local(url) {
                            return true;
                        }
                        // 本机页改了色境：https://rdesk.app/theme（被拦截，不会真的访问）
                        if url.host_str() == Some(ACTION_HOST) {
                            if url.path() == "/theme" {
                                sync_theme(&nav_handle);
                            }
                            return false;
                        }
                        if url.scheme() == "http" || url.scheme() == "https" {
                            switch(&nav_handle, "console", Some(url.clone()));
                        }
                        false
                    })
                    .on_new_window(move |url, _| {
                        if url.scheme() == "http" || url.scheme() == "https" {
                            switch(&new_handle, "console", Some(url));
                        }
                        NewWindowResponse::Deny
                    }),
                LogicalPosition::new(RAIL, 0.0),
                LogicalSize::new((size.width - RAIL).max(1.0), size.height),
            )?;

            // 托盘 / 菜单栏图标
            let menu = MenuBuilder::new(app)
                .item(&MenuItemBuilder::with_id("show", "打开 rdesk").build(app)?)
                .item(&MenuItemBuilder::with_id("local", "本机").build(app)?)
                .item(&MenuItemBuilder::with_id("console", "远程管理").build(app)?)
                .separator()
                .item(&MenuItemBuilder::with_id("quit", "退出 rdesk").build(app)?)
                .build()?;
            let mut tray = TrayIconBuilder::with_id("rdesk")
                .tooltip("rdesk")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, ev| match ev.id().as_ref() {
                    "show" => show_window(app),
                    "local" => switch(app, "local", None),
                    "console" => switch(app, "console", None),
                    "quit" => quit_all(app),
                    _ => {}
                })
                .on_tray_icon_event(|tray, ev| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
                        show_window(tray.app_handle());
                    }
                });
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;

            // 启动（或升级后重启）后台服务，就绪后切到本机页面
            std::thread::spawn(move || {
                ensure_agent();
                let deadline = Instant::now() + Duration::from_secs(20);
                while Instant::now() < deadline {
                    if local_http("GET", "/status.json").is_some() {
                        if let Some(v) = handle.get_webview("local") {
                            let _ = v.navigate(Url::parse(LOCAL).unwrap());
                        }
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(300));
                }
                if let Some(v) = handle.get_webview("local") {
                    let _ = v.eval(format!(
                        "document.getElementById('t').textContent = '无法启动后台服务 rdesk-agent（{}），请重新安装 rdesk'",
                        agent_path().display().to_string().replace('\\', "\\\\").replace('\'', "\\'")
                    ));
                }
            });
            Ok(())
        })
        .on_window_event(|w, ev| match ev {
            // 关闭窗口只是隐藏：后台继续运行，本机仍可被远程
            WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                let _ = w.hide();
            }
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => layout(w.app_handle()),
            _ => {}
        })
        .build(tauri::generate_context!())
        .expect("启动 rdesk 失败")
        .run(|_app, ev| match ev {
            // macOS：点程序坞图标
            #[cfg(target_os = "macos")]
            RunEvent::Reopen { .. } => show_window(_app),
            // 只有“退出”才退出 App
            RunEvent::ExitRequested { api, code, .. } if code.is_none() => api.prevent_exit(),
            _ => {}
        });
}
