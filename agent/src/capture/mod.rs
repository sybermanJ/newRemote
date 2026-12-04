//! 屏幕采集。
//! - Windows / macOS：xcap（下一步换 DXGI / ScreenCaptureKit + 硬件编码）
//! - Linux：x11rb 纯 Rust X11 协议（无系统库依赖）；Wayland 会话需开启 XWayland 或后续接 PipeWire
//! - 无桌面环境（服务器）：返回错误，Agent 进入“仅远程 Shell”模式
//! - 设置环境变量 RDESK_TEST_PATTERN=1 时输出测试图案（CI/联调用）
//!
//! 多显示器：displays() 列出显示器（坐标与键鼠注入使用同一坐标空间：macOS 为逻辑点，
//! Windows 为物理像素（进程已设为 DPI 感知），X11 为根窗口像素）；select() 切换当前显示器，
//! 采集循环发现选择变化后自动重新打开采集器。

use image::RgbaImage;
use serde::Serialize;
use std::sync::atomic::{AtomicUsize, Ordering};

pub trait Capturer: Send {
    fn capture(&mut self) -> anyhow::Result<RgbaImage>;
}

/// 一块显示器（x/y/w/h 在键鼠注入的坐标空间里）。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Display {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub primary: bool,
}

/// 静止检测：画面与上一帧完全相同时跳过编码与发送（静止时几乎不占 CPU 和带宽）。
/// 每隔 heartbeat 仍放行一帧；force 时（关键帧请求、新控制端加入）立即放行。
pub struct Still {
    prev: Vec<u8>,
    last: std::time::Instant,
    heartbeat: std::time::Duration,
    /// 连续静止的帧数（用于静止时降低检测频率）
    pub idle: u32,
}

impl Still {
    pub fn new(heartbeat: std::time::Duration) -> Self {
        Self {
            prev: Vec::new(),
            last: std::time::Instant::now(),
            heartbeat,
            idle: 0,
        }
    }

    /// 返回 true 表示这一帧可以跳过
    pub fn skip(&mut self, img: &RgbaImage, force: bool) -> bool {
        let same = self.prev.as_slice() == img.as_raw().as_slice();
        if same && !force && self.last.elapsed() < self.heartbeat {
            self.idle = self.idle.saturating_add(1);
            return true;
        }
        if !same {
            self.prev.clear();
            self.prev.extend_from_slice(img.as_raw());
            self.idle = 0;
        }
        self.last = std::time::Instant::now();
        false
    }

    /// 本帧之后应等待的时间：静止超过约 1 秒后把检测频率降到 10 次/秒
    pub fn interval(&self, normal: std::time::Duration) -> std::time::Duration {
        if self.idle > 30 {
            normal.max(std::time::Duration::from_millis(100))
        } else {
            normal
        }
    }
}

/// 新控制端加入等情况下请求立即发一帧（JPEG 共享一路采集，新加入者需要一帧完整画面）
static REFRESH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub fn request_refresh() {
    REFRESH.store(true, Ordering::Relaxed);
}
pub fn take_refresh() -> bool {
    REFRESH.swap(false, Ordering::Relaxed)
}

/// 当前选择的显示器序号（displays() 里的下标）
static SELECTED: AtomicUsize = AtomicUsize::new(0);

pub fn selected() -> usize {
    SELECTED.load(Ordering::Relaxed)
}

/// 切换显示器；序号无效时返回 None。
pub fn select(i: usize) -> Option<Display> {
    let d = displays().into_iter().nth(i)?;
    SELECTED.store(i, Ordering::Relaxed);
    Some(d)
}

/// 测试用：RDESK_TEST_DISPLAYS="1280x720+0+0,1280x720+1280+0" 把屏幕划分成多块“显示器”
/// （Xvfb 没有 xrandr 工具时用来测试多显示器切换）
fn test_displays() -> Option<Vec<Display>> {
    let v = std::env::var("RDESK_TEST_DISPLAYS").ok()?;
    let list: Vec<Display> = v
        .split(',')
        .enumerate()
        .filter_map(|(i, s)| {
            let (size, pos) = s.trim().split_once('+')?;
            let (w, h) = size.split_once('x')?;
            let (x, y) = pos.split_once('+')?;
            Some(Display {
                name: format!("测试显示器 {}", i + 1),
                x: x.parse().ok()?,
                y: y.parse().ok()?,
                w: w.parse().ok()?,
                h: h.parse().ok()?,
                primary: i == 0,
            })
        })
        .filter(|d| d.w > 0 && d.h > 0)
        .collect();
    (!list.is_empty()).then_some(list)
}

#[cfg(any(windows, target_os = "macos"))]
mod native {
    use super::*;
    use anyhow::Context;

    pub struct XcapCapturer {
        monitor: xcap::Monitor,
        /// macOS：已改用 CGDisplayCreateImage 直接取显示器画面（见 capture）
        #[cfg(target_os = "macos")]
        display_image: bool,
        #[cfg(target_os = "macos")]
        last_probe: Option<std::time::Instant>,
    }

    // SAFETY: Windows 上 xcap::Monitor 内含 HMONITOR（裸指针），编译器因此认为它不可 Send。
    // HMONITOR 只是进程内全局有效的显示器句柄，不绑定创建它的线程；采集器在任一时刻只被
    // 一个线程独占使用（Box<dyn Capturer> 移交给编码线程后不再共享），所以跨线程移动是安全的。
    // macOS 上 Monitor 只含 CGDirectDisplayID（u32），本身就满足 Send。
    unsafe impl Send for XcapCapturer {}

    /// 主显示器排第一，其余按位置从左到右、从上到下
    fn monitors() -> anyhow::Result<Vec<xcap::Monitor>> {
        let mut ms = xcap::Monitor::all().context("列出显示器失败")?;
        ms.sort_by_key(|m| {
            (
                !m.is_primary().unwrap_or(false),
                m.x().unwrap_or(0),
                m.y().unwrap_or(0),
            )
        });
        anyhow::ensure!(!ms.is_empty(), "没有可用显示器");
        Ok(ms)
    }

    pub fn displays() -> Vec<Display> {
        monitors()
            .unwrap_or_default()
            .iter()
            .enumerate()
            .map(|(i, m)| Display {
                name: m
                    .name()
                    .ok()
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| format!("显示器 {}", i + 1)),
                x: m.x().unwrap_or(0),
                y: m.y().unwrap_or(0),
                w: m.width().unwrap_or(0),
                h: m.height().unwrap_or(0),
                primary: m.is_primary().unwrap_or(false),
            })
            .collect()
    }

    impl Capturer for XcapCapturer {
        #[cfg(not(target_os = "macos"))]
        fn capture(&mut self) -> anyhow::Result<RgbaImage> {
            self.monitor.capture_image().context("截屏失败")
        }

        /// macOS：xcap 用 CGWindowListCreateImage 合成窗口列表；在登录窗口（root 助手）或锁屏界面下
        /// 它可能失败或只得到全黑画面，这时改用 CGDisplayCreateImage 直接取显示器帧缓冲。
        /// 未授予“屏幕录制”权限时两者都只能拿到桌面背景或黑屏。
        #[cfg(target_os = "macos")]
        fn capture(&mut self) -> anyhow::Result<RgbaImage> {
            if self.display_image {
                if let Some(img) = self.monitor.id().ok().and_then(super::mac::display_image) {
                    return Ok(img);
                }
            }
            let r = self.monitor.capture_image().context("截屏失败");
            let bad = match &r {
                Ok(img) => super::is_black(img),
                Err(_) => true,
            };
            // 全黑或失败：每 2 秒试一次 CGDisplayCreateImage，拿到非黑画面就一直用它
            if bad && self.last_probe.map_or(true, |t| t.elapsed() >= std::time::Duration::from_secs(2)) {
                self.last_probe = Some(std::time::Instant::now());
                if let Some(img) = self.monitor.id().ok().and_then(super::mac::display_image) {
                    if !super::is_black(&img) {
                        if !self.display_image {
                            println!("截屏改用 CGDisplayCreateImage（登录窗口/锁屏）");
                        }
                        self.display_image = true;
                        return Ok(img);
                    }
                }
            }
            r
        }
    }

    pub fn open(i: usize) -> anyhow::Result<Box<dyn Capturer>> {
        let ms = monitors()?;
        let monitor = ms
            .get(i)
            .or_else(|| ms.first())
            .cloned()
            .context("没有可用显示器")?;
        // 锁屏后显示器可能已睡眠（截屏全黑）：开始采集时唤醒
        crate::loginwindow::wake_display();
        Ok(Box::new(XcapCapturer {
            monitor,
            #[cfg(target_os = "macos")]
            display_image: false,
            #[cfg(target_os = "macos")]
            last_probe: None,
        }))
    }
}

/// 画面是否（几乎）全黑：抽样约 4000 个像素，全部很暗即视为黑屏
#[allow(dead_code)]
fn is_black(img: &RgbaImage) -> bool {
    let px = img.as_raw();
    let n = px.len() / 4;
    if n == 0 {
        return true;
    }
    let step = (n / 4000).max(1);
    (0..n).step_by(step).all(|i| {
        let p = &px[i * 4..i * 4 + 3];
        p[0] < 12 && p[1] < 12 && p[2] < 12
    })
}

/// macOS：CGDisplayCreateImage 直接取显示器画面（登录窗口、锁屏界面也能取到）
#[cfg(target_os = "macos")]
mod mac {
    use image::RgbaImage;
    use std::ffi::c_void;

    type CFTypeRef = *const c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGDisplayCreateImage(display: u32) -> CFTypeRef;
        fn CGImageGetWidth(image: CFTypeRef) -> usize;
        fn CGImageGetHeight(image: CFTypeRef) -> usize;
        fn CGImageGetBytesPerRow(image: CFTypeRef) -> usize;
        fn CGImageGetBitsPerPixel(image: CFTypeRef) -> usize;
        fn CGImageGetDataProvider(image: CFTypeRef) -> CFTypeRef;
        fn CGDataProviderCopyData(provider: CFTypeRef) -> CFTypeRef;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFDataGetBytePtr(data: CFTypeRef) -> *const u8;
        fn CFDataGetLength(data: CFTypeRef) -> isize;
        fn CFRelease(cf: CFTypeRef);
    }

    pub fn display_image(id: u32) -> Option<RgbaImage> {
        unsafe {
            let img = CGDisplayCreateImage(id);
            if img.is_null() {
                return None;
            }
            let out = (|| {
                let (w, h, bpr) = (CGImageGetWidth(img), CGImageGetHeight(img), CGImageGetBytesPerRow(img));
                if w == 0 || h == 0 || CGImageGetBitsPerPixel(img) != 32 || bpr < w * 4 {
                    return None;
                }
                let provider = CGImageGetDataProvider(img);
                if provider.is_null() {
                    return None;
                }
                let data = CGDataProviderCopyData(provider);
                if data.is_null() {
                    return None;
                }
                let len = CFDataGetLength(data).max(0) as usize;
                let ptr = CFDataGetBytePtr(data);
                let mut buf = Vec::with_capacity(w * h * 4);
                if !ptr.is_null() && len >= bpr * (h - 1) + w * 4 {
                    let bytes = std::slice::from_raw_parts(ptr, len);
                    for y in 0..h {
                        // 每行可能有填充字节；像素为 BGRA（与 xcap 相同），换成 RGBA
                        for px in bytes[y * bpr..y * bpr + w * 4].chunks_exact(4) {
                            buf.extend_from_slice(&[px[2], px[1], px[0], 255]);
                        }
                    }
                }
                CFRelease(data);
                RgbaImage::from_raw(w as u32, h as u32, buf)
            })();
            CFRelease(img);
            out
        }
    }
}

#[cfg(target_os = "linux")]
mod native {
    use super::*;
    use anyhow::Context;
    use x11rb::connection::Connection;
    use x11rb::protocol::randr::ConnectionExt as _;
    use x11rb::protocol::xproto::{ConnectionExt, ImageFormat, Window};
    use x11rb::rust_connection::RustConnection;

    pub struct X11Capturer {
        conn: RustConnection,
        root: Window,
        area: (i16, i16, u16, u16),
    }

    fn connect() -> anyhow::Result<(RustConnection, usize)> {
        if std::env::var_os("DISPLAY").is_none() {
            anyhow::bail!("没有 DISPLAY 环境变量（无桌面或 Wayland 会话未开启 XWayland）");
        }
        RustConnection::connect(None).context("连接 X11 显示服务失败")
    }

    /// RandR 1.5 的“显示器”列表；没有 RandR 或只有一块时返回整个根窗口
    fn list(conn: &RustConnection, screen: usize) -> Vec<Display> {
        let s = &conn.setup().roots[screen];
        let whole = vec![Display {
            name: "屏幕".into(),
            x: 0,
            y: 0,
            w: s.width_in_pixels as u32,
            h: s.height_in_pixels as u32,
            primary: true,
        }];
        let Ok(Ok(reply)) = conn.randr_get_monitors(s.root, true).map(|c| c.reply()) else {
            return whole;
        };
        let mut v: Vec<Display> = reply
            .monitors
            .iter()
            .filter(|m| m.width > 0 && m.height > 0)
            .map(|m| Display {
                name: conn
                    .get_atom_name(m.name)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| String::from_utf8_lossy(&r.name).into_owned())
                    .unwrap_or_default(),
                x: m.x as i32,
                y: m.y as i32,
                w: m.width as u32,
                h: m.height as u32,
                primary: m.primary,
            })
            .collect();
        if v.is_empty() {
            return whole;
        }
        v.sort_by_key(|d| (!d.primary, d.x, d.y));
        for (i, d) in v.iter_mut().enumerate() {
            if d.name.is_empty() {
                d.name = format!("显示器 {}", i + 1);
            }
        }
        v
    }

    pub fn displays() -> Vec<Display> {
        connect().map(|(c, s)| list(&c, s)).unwrap_or_default()
    }

    pub fn open(i: usize) -> anyhow::Result<Box<dyn Capturer>> {
        let (conn, screen) = connect()?;
        let s = &conn.setup().roots[screen];
        let (root, depth) = (s.root, s.root_depth);
        anyhow::ensure!(depth == 24 || depth == 32, "不支持的颜色深度 {depth}");
        let ds = test_displays().unwrap_or_else(|| list(&conn, screen));
        let d = ds.get(i).or_else(|| ds.first()).context("没有可用显示器")?;
        let area = (d.x as i16, d.y as i16, d.w as u16, d.h as u16);
        Ok(Box::new(X11Capturer { conn, root, area }))
    }

    impl Capturer for X11Capturer {
        fn capture(&mut self) -> anyhow::Result<RgbaImage> {
            let (x, y, w, h) = self.area;
            let reply = self
                .conn
                .get_image(ImageFormat::Z_PIXMAP, self.root, x, y, w, h, !0)?
                .reply()
                .context("X11 GetImage 失败")?;
            let (w, h) = (w as u32, h as u32);
            let data = reply.data;
            anyhow::ensure!(data.len() >= (w * h * 4) as usize, "X11 图像数据长度异常");
            // ZPixmap 24/32 位：每像素 4 字节，小端 BGRX
            let mut rgba = Vec::with_capacity((w * h * 4) as usize);
            for px in data.chunks_exact(4).take((w * h) as usize) {
                rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }
            RgbaImage::from_raw(w, h, rgba).context("构造图像失败")
        }
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod native {
    use super::*;
    pub fn displays() -> Vec<Display> {
        Vec::new()
    }
    pub fn open(_i: usize) -> anyhow::Result<Box<dyn Capturer>> {
        anyhow::bail!("当前平台不支持屏幕采集")
    }
}

/// 测试图案（无显示器环境联调用）。
pub struct TestPattern {
    t: u32,
}

impl Capturer for TestPattern {
    fn capture(&mut self) -> anyhow::Result<RgbaImage> {
        self.t = self.t.wrapping_add(4);
        let (w, h) = (1280u32, 720u32);
        let t = self.t;
        Ok(RgbaImage::from_fn(w, h, |x, y| {
            let bar = (x + t) / 80 % 2 == 0;
            let v = if bar { 200 } else { 60 };
            image::Rgba([v, ((y * 255) / h) as u8, ((x * 255) / w) as u8, 255])
        }))
    }
}

fn test_pattern_enabled() -> bool {
    std::env::var("RDESK_TEST_PATTERN")
        .map(|v| v == "1")
        .unwrap_or(false)
}

/// 列出显示器（主显示器在前）。
pub fn displays() -> Vec<Display> {
    if test_pattern_enabled() {
        return vec![Display {
            name: "测试图案".into(),
            x: 0,
            y: 0,
            w: 1280,
            h: 720,
            primary: true,
        }];
    }
    if let Some(t) = test_displays() {
        return t;
    }
    native::displays()
}

/// 打开当前选择的显示器的采集器；无桌面时返回错误。
pub fn open() -> anyhow::Result<Box<dyn Capturer>> {
    if test_pattern_enabled() {
        return Ok(Box::new(TestPattern { t: 0 }));
    }
    native::open(selected())
}

/// 当前采集方式（展示在远程状态面板的“采集方式”）。
pub fn method() -> &'static str {
    if test_pattern_enabled() {
        return "测试图案";
    }
    if cfg!(target_os = "linux") {
        "X11 GetImage（x11rb）"
    } else if cfg!(target_os = "macos") {
        "CoreGraphics（xcap）"
    } else if cfg!(windows) {
        "GDI（xcap）"
    } else {
        "不支持"
    }
}

/// 启动时探测是否有可用桌面（决定是否提供远程桌面能力）。
pub fn probe() -> Result<(), String> {
    open()
        .and_then(|mut c| c.capture().map(|_| ()))
        .map_err(|e| format!("{e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn still_detection() {
        let a = RgbaImage::from_pixel(4, 4, image::Rgba([1, 2, 3, 255]));
        let b = RgbaImage::from_pixel(4, 4, image::Rgba([9, 2, 3, 255]));
        let mut s = Still::new(std::time::Duration::from_secs(60));
        assert!(!s.skip(&a, false)); // 第一帧
        assert!(s.skip(&a, false)); // 相同 → 跳过
        assert!(!s.skip(&a, true)); // 强制
        assert!(!s.skip(&b, false)); // 变化
        assert!(s.skip(&b, false));
        let mut s = Still::new(std::time::Duration::ZERO);
        assert!(!s.skip(&a, false));
        assert!(!s.skip(&a, false)); // 心跳为 0 时总是放行
    }

    #[test]
    fn parse_test_displays() {
        std::env::set_var("RDESK_TEST_DISPLAYS", "1280x720+0+0, 800x600+1280+60,bad");
        let d = test_displays().unwrap();
        std::env::remove_var("RDESK_TEST_DISPLAYS");
        assert_eq!(d.len(), 2);
        assert_eq!((d[1].x, d[1].y, d[1].w, d[1].h), (1280, 60, 800, 600));
        assert!(d[0].primary && !d[1].primary);
    }
}

#[cfg(test)]
mod black_tests {
    #[test]
    fn black_detection() {
        let black = image::RgbaImage::from_pixel(64, 48, image::Rgba([3, 2, 5, 255]));
        assert!(super::is_black(&black));
        let mut lit = black.clone();
        // 登录窗口大多是深色背景，只要有一处亮像素被抽样到就不算黑屏
        for x in 0..64 {
            lit.put_pixel(x, 10, image::Rgba([200, 200, 200, 255]));
        }
        assert!(!super::is_black(&lit));
    }
}
