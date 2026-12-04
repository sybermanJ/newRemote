//! 剪贴板同步：文字（含富文本 HTML）、图片、文件。
//! - 控制端 → 被控端：`clipboard_set{text?, html?, image?, files?, paste}`，写入被控端剪贴板；paste=true 时随后模拟一次粘贴快捷键
//!   - text / html：文字与富文本（只有 html 的旧网页不存在，text 总会带上作纯文本替代）
//!   - image：图片（base64 的 PNG/JPEG），写成系统剪贴板图片
//!   - files：被控端本机路径列表（控制端先用 `file_put{clip:true}` 把文件传到被控端临时目录），写成“复制了这些文件”，
//!     在资源管理器 / 访达里粘贴即可复制过去
//! - 被控端 → 控制端：有人在看时每秒检查一次剪贴板，变化后发
//!   `clipboard{text, html?}` / `clipboard{image, w, h}`（PNG）/ `clipboard{files:[{path,name,size,dir}], text}`；
//!   文件由控制端按路径用 `file_get` 下载（见 files.rs）。旧版网页只认 text，图片消息里没有 text 会被忽略
//!
//! arboard 在 Linux（X11）上由持有 Clipboard 的进程提供剪贴板内容，所以放在一个常驻线程里。

use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;

use crate::input::{InputEvent, MAX_TEXT};

/// 文字最多字符数
const MAX_CLIP_TEXT: usize = MAX_TEXT * 10;
/// 富文本 HTML 最多字节数（超过就只同步纯文字）
const MAX_HTML: usize = 2 << 20;
/// 图片编码后（PNG）最多字节数，超过不同步（经服务器转发的单条消息有上限）
pub const MAX_IMAGE: usize = 8 << 20;
/// 图片最多像素数（约 8K×4K），防止解码超大图片占满内存
const MAX_PIXELS: u64 = 33_000_000;
/// 一次最多同步的文件数
const MAX_FILES: usize = 200;

pub enum Cmd {
    Set(Content, bool),
}

/// 剪贴板内容（按优先级：文件 > 文字 > 图片）
#[derive(Debug, Clone, PartialEq)]
pub enum Content {
    Text { text: String, html: Option<String> },
    /// RGBA 像素
    Image { w: usize, h: usize, rgba: Vec<u8> },
    Files(Vec<PathBuf>),
}

impl Content {
    /// 用来判断“变了没有”的指纹（图片只比哈希，不留整张图）
    fn fingerprint(&self) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        match self {
            Content::Text { text, html } => (0u8, text, html).hash(&mut h),
            Content::Image { w, h: ht, rgba } => (1u8, w, ht, rgba).hash(&mut h),
            Content::Files(f) => (2u8, f).hash(&mut h),
        }
        h.finish()
    }

    fn is_empty(&self) -> bool {
        match self {
            Content::Text { text, html } => text.is_empty() && html.as_deref().unwrap_or("").is_empty(),
            Content::Image { rgba, .. } => rgba.is_empty(),
            Content::Files(f) => f.is_empty(),
        }
    }
}

/// 解析控制端的 `clipboard_set`；没有可写的内容时返回 None
pub fn parse_set(v: &serde_json::Value) -> Option<Cmd> {
    let paste = v["paste"].as_bool().unwrap_or(false);
    let c = if let Some(list) = v["files"].as_array().filter(|l| !l.is_empty()) {
        let files: Vec<PathBuf> = list
            .iter()
            .filter_map(|x| x.as_str())
            .filter(|p| !p.is_empty() && p.len() <= 4096)
            .take(MAX_FILES)
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .collect();
        if files.is_empty() {
            return None;
        }
        Content::Files(files)
    } else if let Some(img) = v["image"].as_str().filter(|s| !s.is_empty()) {
        match decode_image(img) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("剪贴板图片无效：{e}");
                return None;
            }
        }
    } else {
        let text: String = v["text"].as_str()?.chars().take(MAX_CLIP_TEXT).collect();
        let html = v["html"].as_str().filter(|h| !h.is_empty() && h.len() <= MAX_HTML).map(str::to_string);
        Content::Text { text, html }
    };
    Some(Cmd::Set(c, paste))
}

fn decode_image(b64: &str) -> Result<Content, String> {
    if b64.len() > MAX_IMAGE * 4 / 3 + 16 {
        return Err("图片太大".into());
    }
    let bytes = B64.decode(b64).map_err(|e| e.to_string())?;
    let r = image::ImageReader::new(std::io::Cursor::new(&bytes)).with_guessed_format().map_err(|e| e.to_string())?;
    let (w, h) = r.into_dimensions().map_err(|e| e.to_string())?;
    if w as u64 * h as u64 > MAX_PIXELS {
        return Err(format!("图片尺寸过大（{w}×{h}）"));
    }
    let img = image::load_from_memory(&bytes).map_err(|e| e.to_string())?.to_rgba8();
    Ok(Content::Image { w: img.width() as usize, h: img.height() as usize, rgba: img.into_raw() })
}

/// RGBA → PNG（快速压缩：屏幕截图类图片压缩率已足够）
pub fn encode_png(w: usize, h: usize, rgba: &[u8]) -> Option<Vec<u8>> {
    use image::ImageEncoder;
    let mut out = Vec::new();
    let enc = image::codecs::png::PngEncoder::new_with_quality(
        &mut out,
        image::codecs::png::CompressionType::Fast,
        image::codecs::png::FilterType::Adaptive,
    );
    enc.write_image(rgba, w as u32, h as u32, image::ExtendedColorType::Rgba8).ok()?;
    Some(out)
}

/// 读取当前剪贴板（文件 > 文字 > 图片；Excel/Word 复制时同时带图片，优先按文字同步）
fn read(c: &mut arboard::Clipboard) -> Content {
    if let Ok(f) = c.get().file_list() {
        if !f.is_empty() {
            return Content::Files(f.into_iter().take(MAX_FILES).collect());
        }
    }
    let text = c.get_text().unwrap_or_default();
    if !text.is_empty() {
        let html = c.get().html().ok().filter(|h| !h.is_empty() && h.len() <= MAX_HTML);
        return Content::Text { text, html };
    }
    if let Ok(img) = c.get_image() {
        if img.width as u64 * img.height as u64 <= MAX_PIXELS {
            return Content::Image { w: img.width, h: img.height, rgba: img.bytes.into_owned() };
        }
    }
    Content::Text { text: String::new(), html: None }
}

fn write(c: &mut arboard::Clipboard, content: &Content) -> Result<(), arboard::Error> {
    match content {
        Content::Text { text, html: Some(html) } => c.set_html(html.as_str(), Some(text.as_str())),
        Content::Text { text, html: None } => c.set_text(text.as_str()),
        Content::Image { w, h, rgba } => c.set_image(arboard::ImageData { width: *w, height: *h, bytes: rgba.as_slice().into() }),
        Content::Files(f) => c.set().file_list(f),
    }
}

/// 发给控制端的 `clipboard` 消息；内容太大时返回 None
fn message(content: &Content) -> Option<String> {
    let v = match content {
        Content::Text { text, html } => {
            if text.len() > 1_000_000 {
                return None;
            }
            match html {
                Some(h) => serde_json::json!({"type": "clipboard", "text": text, "html": h}),
                None => serde_json::json!({"type": "clipboard", "text": text}),
            }
        }
        Content::Image { w, h, rgba } => {
            let png = encode_png(*w, *h, rgba)?;
            if png.len() > MAX_IMAGE {
                eprintln!("剪贴板图片过大（{} KB），不同步", png.len() / 1024);
                return None;
            }
            serde_json::json!({"type": "clipboard", "image": B64.encode(png), "w": w, "h": h})
        }
        Content::Files(files) => {
            let list: Vec<_> = files
                .iter()
                .map(|p| {
                    let m = std::fs::metadata(p).ok();
                    serde_json::json!({
                        "path": p.to_string_lossy(),
                        "name": p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.to_string_lossy().into_owned()),
                        "size": m.as_ref().map(|m| m.len()).unwrap_or(0),
                        "dir": m.map(|m| m.is_dir()).unwrap_or(false),
                    })
                })
                .collect();
            // text 给只认文字的旧版网页：至少能拿到路径
            let text = files.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("\n");
            serde_json::json!({"type": "clipboard", "files": list, "text": text})
        }
    };
    Some(v.to_string())
}

/// 粘贴快捷键：macOS 为 ⌘V，其余为 Ctrl+V（按物理键位发送给输入线程）。
fn paste_keys(input: &mpsc::Sender<InputEvent>) {
    let m = if cfg!(target_os = "macos") {
        "MetaLeft"
    } else {
        "ControlLeft"
    };
    let k = |down: bool, key: &str, code: &str| {
        let (key, code) = (key.to_string(), code.to_string());
        if down {
            InputEvent::KeyDown { key, code }
        } else {
            InputEvent::KeyUp { key, code }
        }
    };
    let mk = if cfg!(target_os = "macos") {
        "Meta"
    } else {
        "Control"
    };
    for ev in [
        k(true, mk, m),
        k(true, "v", "KeyV"),
        k(false, "v", "KeyV"),
        k(false, mk, m),
    ] {
        let _ = input.send(ev);
    }
}

#[derive(Clone)]
pub struct Handle {
    pub tx: mpsc::Sender<Cmd>,
    /// 有控制端在线时才轮询（无人查看时不读剪贴板）
    pub watch: Arc<AtomicBool>,
}

/// 启动剪贴板线程。out 用来把 `clipboard` 消息发给会话循环。
pub fn spawn(
    out: Arc<std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>>,
    input: mpsc::Sender<InputEvent>,
) -> Handle {
    let (tx, rx) = mpsc::channel::<Cmd>();
    let watch = Arc::new(AtomicBool::new(false));
    let w = watch.clone();
    std::thread::spawn(move || {
        let mut cb: Option<arboard::Clipboard> = None;
        let mut last: Option<u64> = None;
        let mut warned = false;
        loop {
            let cmd = match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            };
            let watching = w.load(Ordering::Relaxed);
            if cmd.is_none() && !watching {
                last = None; // 下次有人查看时不把旧内容当作“变化”推送
                continue;
            }
            if cb.is_none() {
                match arboard::Clipboard::new() {
                    Ok(c) => cb = Some(c),
                    Err(e) => {
                        if !warned {
                            eprintln!("剪贴板不可用：{e}");
                            warned = true;
                        }
                        continue;
                    }
                }
            }
            let c = cb.as_mut().unwrap();
            match cmd {
                Some(Cmd::Set(content, paste)) => match write(c, &content) {
                    Ok(()) => {
                        // 以写入后读回的内容为基线（系统可能改写 HTML/图片格式），避免把刚写入的内容又推回控制端
                        std::thread::sleep(Duration::from_millis(30));
                        last = Some(read(c).fingerprint());
                        if paste {
                            // 给系统一点时间完成剪贴板所有权切换，再按粘贴键
                            std::thread::sleep(Duration::from_millis(30));
                            paste_keys(&input);
                        }
                    }
                    Err(e) => eprintln!("写入剪贴板失败：{e}"),
                },
                None => {
                    // 剪贴板为空或读不出时按空文字处理，这样第一次轮询也能记下基线
                    let content = read(c);
                    let fp = content.fingerprint();
                    if last == Some(fp) {
                        continue;
                    }
                    let first = last.is_none();
                    last = Some(fp);
                    // 刚开始查看时只记下当前内容，不主动推送（避免泄露查看前复制的内容）
                    if first || content.is_empty() {
                        continue;
                    }
                    if let Some(msg) = message(&content) {
                        if let Some(o) = out.lock().unwrap().as_ref() {
                            let _ = o.send(msg);
                        }
                    }
                }
            }
        }
    });
    Handle { tx, watch }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_text_html() {
        let Some(Cmd::Set(c, paste)) = parse_set(&json!({"text": "你好", "html": "<b>你好</b>", "paste": true})) else { panic!() };
        assert!(paste);
        assert_eq!(c, Content::Text { text: "你好".into(), html: Some("<b>你好</b>".into()) });
        // 旧版网页：只有 text
        let Some(Cmd::Set(c, paste)) = parse_set(&json!({"text": "a"})) else { panic!() };
        assert!(!paste);
        assert_eq!(c, Content::Text { text: "a".into(), html: None });
        assert!(parse_set(&json!({})).is_none());
    }

    #[test]
    fn image_roundtrip() {
        let rgba: Vec<u8> = (0..4 * 3 * 2).map(|i| i as u8).collect();
        let png = encode_png(3, 2, &rgba).unwrap();
        let Some(Cmd::Set(c, _)) = parse_set(&json!({"image": B64.encode(&png)})) else { panic!() };
        assert_eq!(c, Content::Image { w: 3, h: 2, rgba: rgba.clone() });
        let m: serde_json::Value = serde_json::from_str(&message(&c).unwrap()).unwrap();
        assert_eq!((m["w"].as_u64(), m["h"].as_u64()), (Some(3), Some(2)));
        assert!(m["text"].is_null());
        assert!(parse_set(&json!({"image": "不是图片"})).is_none());
    }

    #[test]
    fn files() {
        let d = std::env::temp_dir().join(format!("rdesk-cliptest-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("a.txt");
        std::fs::write(&f, b"hello").unwrap();
        let p = f.to_string_lossy().to_string();
        // 不存在的路径被丢掉
        let Some(Cmd::Set(c, _)) = parse_set(&json!({"files": [p, "/不存在/x"], "paste": true})) else { panic!() };
        assert_eq!(c, Content::Files(vec![f.clone()]));
        let m: serde_json::Value = serde_json::from_str(&message(&c).unwrap()).unwrap();
        assert_eq!(m["files"][0]["name"], "a.txt");
        assert_eq!(m["files"][0]["size"], 5);
        assert_eq!(m["files"][0]["dir"], false);
        assert_eq!(m["text"], p.as_str());
        assert!(parse_set(&json!({"files": ["/不存在/x"]})).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn fingerprint_changes() {
        let a = Content::Text { text: "x".into(), html: None };
        let b = Content::Text { text: "x".into(), html: Some("<i>x</i>".into()) };
        assert_ne!(a.fingerprint(), b.fingerprint());
        assert_eq!(a.fingerprint(), a.clone().fingerprint());
    }
}
