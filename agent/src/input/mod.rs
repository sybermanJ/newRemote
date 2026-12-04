//! 键鼠输入注入：Win/Mac/Linux 用 enigo（Linux 走 x11rb + XTest），其他平台只打印日志。
//! macOS 需要“辅助功能”权限；Windows 要控制 UAC/登录界面需以 SYSTEM 服务 + 会话子进程运行（后续阶段）。
//!
//! 键盘按**物理键位**（浏览器 KeyboardEvent.code）映射，修饰键由被控端自己组合，
//! 这样 Shift+数字、Ctrl+C、F1–F12、小键盘等在不同键盘布局下都与本地按键一致；
//! 中文等无法用按键表达的文字走 type_text（直接输入 Unicode 文本）。

use serde::Deserialize;

/// 单次 type_text 的最大字符数（防止误粘贴超大文本卡住被控端）
pub const MAX_TEXT: usize = 20_000;

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputEvent {
    MouseMove {
        x: f64,
        y: f64,
    },
    MouseDown {
        button: String,
    },
    MouseUp {
        button: String,
    },
    Wheel {
        dx: i32,
        dy: i32,
    },
    KeyDown {
        key: String,
        #[serde(default)]
        code: String,
    },
    KeyUp {
        key: String,
        #[serde(default)]
        code: String,
    },
    /// 直接输入一段文本（中文、粘贴内容等）
    TypeText {
        text: String,
    },
    /// 松开所有仍按着的键和鼠标键（控制端失焦、断开时发送，避免修饰键卡住）
    ReleaseAll,
    /// 切换显示器后更新鼠标坐标映射（Agent 内部使用，不接受控制端发送）；None 表示主显示器
    #[serde(skip)]
    SetArea(Option<Rect>),
}

/// 显示器在键鼠注入坐标空间中的位置（归一化坐标据此换算成绝对坐标）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

pub trait InputSink: Send {
    fn handle(&mut self, ev: InputEvent);
}

#[allow(dead_code)]
pub struct LogSink;
impl InputSink for LogSink {
    fn handle(&mut self, ev: InputEvent) {
        println!("[input] {ev:?}");
    }
}

/// 物理键位（KeyboardEvent.code）里的字符键 → 美式布局下不按 Shift 时的字符。
/// 被控端据此找到同一个物理键；Shift 等修饰键由被控端按住状态决定。
pub fn code_char(code: &str) -> Option<char> {
    if let Some(c) = code.strip_prefix("Key") {
        let mut it = c.chars();
        if let (Some(ch), None) = (it.next(), it.next()) {
            if ch.is_ascii_uppercase() {
                return Some(ch.to_ascii_lowercase());
            }
        }
        return None;
    }
    if let Some(d) = code.strip_prefix("Digit") {
        let mut it = d.chars();
        if let (Some(ch), None) = (it.next(), it.next()) {
            if ch.is_ascii_digit() {
                return Some(ch);
            }
        }
        return None;
    }
    Some(match code {
        "Minus" => '-',
        "Equal" => '=',
        "BracketLeft" => '[',
        "BracketRight" => ']',
        "Backslash" => '\\',
        "Semicolon" => ';',
        "Quote" => '\'',
        "Backquote" => '`',
        "Comma" => ',',
        "Period" => '.',
        "Slash" => '/',
        _ => return None,
    })
}

/// macOS 的 ANSI 物理键码（kVK_ANSI_*，与键盘布局无关）；c 为 code_char 给出的美式键位字符
#[allow(dead_code)]
pub fn mac_vk(c: char) -> Option<u16> {
    Some(match c {
        'a' => 0,
        's' => 1,
        'd' => 2,
        'f' => 3,
        'h' => 4,
        'g' => 5,
        'z' => 6,
        'x' => 7,
        'c' => 8,
        'v' => 9,
        'b' => 11,
        'q' => 12,
        'w' => 13,
        'e' => 14,
        'r' => 15,
        'y' => 16,
        't' => 17,
        '1' => 18,
        '2' => 19,
        '3' => 20,
        '4' => 21,
        '6' => 22,
        '5' => 23,
        '=' => 24,
        '9' => 25,
        '7' => 26,
        '-' => 27,
        '8' => 28,
        '0' => 29,
        ']' => 30,
        'o' => 31,
        'u' => 32,
        '[' => 33,
        'i' => 34,
        'p' => 35,
        'l' => 37,
        'j' => 38,
        '\'' => 39,
        'k' => 40,
        ';' => 41,
        '\\' => 42,
        ',' => 43,
        '/' => 44,
        'n' => 45,
        'm' => 46,
        '.' => 47,
        '`' => 50,
        _ => return None,
    })
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod native {
    use super::*;
    #[cfg(not(windows))]
    use enigo::Coordinate;
    use enigo::{Axis, Button, Direction, Enigo, Key, Keyboard, Mouse, Settings};

    pub struct EnigoSink {
        enigo: Enigo,
        main: Rect,
        area: Rect,
        keys: Vec<Key>,
        buttons: Vec<Button>,
    }

    impl EnigoSink {
        /// prompt：macOS 上没有“辅助功能”权限时是否弹出系统授权提示（只在第一次尝试时弹）
        pub fn new(prompt: bool) -> anyhow::Result<Self> {
            let settings = Settings { open_prompt_to_get_permissions: prompt, ..Settings::default() };
            let enigo = Enigo::new(&settings)
                .map_err(|e| anyhow::anyhow!("初始化输入失败：{e:?}"))?;
            // enigo 坐标空间（macOS 为逻辑点，与 Retina 像素不同，所以用归一化坐标换算）
            let (w, h) = enigo.main_display().map_err(|e| anyhow::anyhow!("{e:?}"))?;
            let main = Rect { x: 0, y: 0, w, h };
            Ok(Self {
                enigo,
                main,
                area: main,
                keys: Vec::new(),
                buttons: Vec::new(),
            })
        }
    }

    fn button(b: &str) -> Button {
        match b {
            "right" => Button::Right,
            "middle" => Button::Middle,
            "back" => Button::Back,
            "forward" => Button::Forward,
            _ => Button::Left,
        }
    }

    /// Windows：按整个虚拟桌面（所有显示器）归一化的绝对坐标移动鼠标。
    /// enigo 的绝对坐标只覆盖主显示器，副显示器上的点会被夹到主显示器边缘。
    #[cfg(windows)]
    fn move_virtual(x: i32, y: i32) {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE,
            MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN,
        };
        let (vx, vy, vw, vh) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        let norm = |v: i32, o: i32, size: i32| {
            (((v - o) as i64 * 65535) / (size - 1).max(1) as i64).clamp(0, 65535) as i32
        };
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: norm(x, vx, vw),
                    dy: norm(y, vy, vh),
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        unsafe {
            SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        }
    }

    /// 字母/数字在 Windows 上用虚拟键（与布局无关），其他平台用字符找键位。
    fn char_key(c: char) -> Key {
        #[cfg(windows)]
        {
            let k = match c {
                'a' => Key::A,
                'b' => Key::B,
                'c' => Key::C,
                'd' => Key::D,
                'e' => Key::E,
                'f' => Key::F,
                'g' => Key::G,
                'h' => Key::H,
                'i' => Key::I,
                'j' => Key::J,
                'k' => Key::K,
                'l' => Key::L,
                'm' => Key::M,
                'n' => Key::N,
                'o' => Key::O,
                'p' => Key::P,
                'q' => Key::Q,
                'r' => Key::R,
                's' => Key::S,
                't' => Key::T,
                'u' => Key::U,
                'v' => Key::V,
                'w' => Key::W,
                'x' => Key::X,
                'y' => Key::Y,
                'z' => Key::Z,
                '0' => Key::Num0,
                '1' => Key::Num1,
                '2' => Key::Num2,
                '3' => Key::Num3,
                '4' => Key::Num4,
                '5' => Key::Num5,
                '6' => Key::Num6,
                '7' => Key::Num7,
                '8' => Key::Num8,
                '9' => Key::Num9,
                '-' => Key::OEMMinus,
                '=' => Key::OEMPlus,
                ',' => Key::OEMComma,
                '.' => Key::OEMPeriod,
                ';' => Key::OEM1,
                '/' => Key::OEM2,
                '`' => Key::OEM3,
                '[' => Key::OEM4,
                '\\' => Key::OEM5,
                ']' => Key::OEM6,
                '\'' => Key::OEM7,
                _ => Key::Unicode(c),
            };
            return k;
        }
        #[allow(unreachable_code)]
        Key::Unicode(c)
    }

    /// 物理键位 → enigo 按键；不认识的键位返回 None，再按 key 值兜底。
    fn code_key(code: &str) -> Option<Key> {
        if let Some(c) = code_char(code) {
            // macOS：字母/数字/符号键直接发物理键码。enigo 的 Key::Unicode 要经当前键盘布局（TIS）反查键码，
            // 登录窗口里的 root 助手查不到布局，所有字符都会变成键码 0（“a”），密码输不对
            #[cfg(target_os = "macos")]
            if let Some(vk) = super::mac_vk(c) {
                return Some(Key::Other(vk as u32));
            }
            return Some(char_key(c));
        }
        Some(match code {
            "Enter" | "NumpadEnter" => Key::Return,
            "Backspace" => Key::Backspace,
            "Tab" => Key::Tab,
            "Escape" => Key::Escape,
            "Space" => Key::Space,
            "Delete" => Key::Delete,
            #[cfg(not(target_os = "macos"))]
            "Insert" => Key::Insert,
            #[cfg(target_os = "macos")]
            "Insert" => Key::Help,
            "Home" => Key::Home,
            "End" => Key::End,
            "PageUp" => Key::PageUp,
            "PageDown" => Key::PageDown,
            "ArrowUp" => Key::UpArrow,
            "ArrowDown" => Key::DownArrow,
            "ArrowLeft" => Key::LeftArrow,
            "ArrowRight" => Key::RightArrow,
            "CapsLock" => Key::CapsLock,
            "ShiftLeft" => Key::LShift,
            "ShiftRight" => Key::RShift,
            "ControlLeft" => Key::LControl,
            "ControlRight" => Key::RControl,
            #[cfg(target_os = "macos")]
            "AltLeft" => Key::Option,
            #[cfg(target_os = "macos")]
            "AltRight" => Key::ROption,
            #[cfg(not(target_os = "macos"))]
            "AltLeft" => Key::Alt,
            #[cfg(windows)]
            "AltRight" => Key::RMenu,
            #[cfg(all(unix, not(target_os = "macos")))]
            "AltRight" => Key::Alt,
            #[cfg(windows)]
            "MetaRight" | "OSRight" => Key::RWin,
            #[cfg(target_os = "macos")]
            "MetaRight" | "OSRight" => Key::RCommand,
            "MetaLeft" | "OSLeft" | "MetaRight" | "OSRight" => Key::Meta,
            #[cfg(windows)]
            "ContextMenu" => Key::Apps,
            #[cfg(not(target_os = "macos"))]
            "NumLock" => Key::Numlock,
            #[cfg(all(unix, not(target_os = "macos")))]
            "ScrollLock" => Key::ScrollLock,
            #[cfg(windows)]
            "ScrollLock" => Key::Scroll,
            #[cfg(not(target_os = "macos"))]
            "Pause" => Key::Pause,
            #[cfg(not(target_os = "macos"))]
            "PrintScreen" => Key::PrintScr,
            "Numpad0" => Key::Numpad0,
            "Numpad1" => Key::Numpad1,
            "Numpad2" => Key::Numpad2,
            "Numpad3" => Key::Numpad3,
            "Numpad4" => Key::Numpad4,
            "Numpad5" => Key::Numpad5,
            "Numpad6" => Key::Numpad6,
            "Numpad7" => Key::Numpad7,
            "Numpad8" => Key::Numpad8,
            "Numpad9" => Key::Numpad9,
            "NumpadAdd" => Key::Add,
            "NumpadSubtract" => Key::Subtract,
            "NumpadMultiply" => Key::Multiply,
            "NumpadDivide" => Key::Divide,
            "NumpadDecimal" => Key::Decimal,
            "F1" => Key::F1,
            "F2" => Key::F2,
            "F3" => Key::F3,
            "F4" => Key::F4,
            "F5" => Key::F5,
            "F6" => Key::F6,
            "F7" => Key::F7,
            "F8" => Key::F8,
            "F9" => Key::F9,
            "F10" => Key::F10,
            "F11" => Key::F11,
            "F12" => Key::F12,
            "F13" => Key::F13,
            "F14" => Key::F14,
            "F15" => Key::F15,
            "F16" => Key::F16,
            "F17" => Key::F17,
            "F18" => Key::F18,
            "F19" => Key::F19,
            "F20" => Key::F20,
            "AudioVolumeUp" => Key::VolumeUp,
            "AudioVolumeDown" => Key::VolumeDown,
            "AudioVolumeMute" => Key::VolumeMute,
            "MediaPlayPause" => Key::MediaPlayPause,
            "MediaTrackNext" => Key::MediaNextTrack,
            "MediaTrackPrevious" => Key::MediaPrevTrack,
            _ => return None,
        })
    }

    /// 按 key 值兜底（手机虚拟键盘、旧版控制端只发 key）。
    fn key_value(k: &str) -> Option<Key> {
        Some(match k {
            "Enter" => Key::Return,
            "Backspace" => Key::Backspace,
            "Tab" => Key::Tab,
            "Escape" => Key::Escape,
            "Delete" => Key::Delete,
            "ArrowUp" => Key::UpArrow,
            "ArrowDown" => Key::DownArrow,
            "ArrowLeft" => Key::LeftArrow,
            "ArrowRight" => Key::RightArrow,
            "Home" => Key::Home,
            "End" => Key::End,
            "PageUp" => Key::PageUp,
            "PageDown" => Key::PageDown,
            "Shift" => Key::Shift,
            "Control" => Key::Control,
            "Alt" => Key::Alt,
            "Meta" => Key::Meta,
            " " => Key::Space,
            // macOS：小写字母、数字、符号同样直接发物理键码（原因见 code_key）
            #[cfg(target_os = "macos")]
            s if s.chars().count() == 1 && super::mac_vk(s.chars().next()?).is_some() => {
                Key::Other(super::mac_vk(s.chars().next()?)? as u32)
            }
            s if s.chars().count() == 1 => Key::Unicode(s.chars().next()?),
            s => code_key(s)?, // F1 等 key 与 code 同名
        })
    }

    /// 浏览器的 Dead / Process / Unidentified 等不对应按键，忽略
    fn resolve(key: &str, code: &str) -> Option<Key> {
        if matches!(key, "Dead" | "Process" | "Unidentified" | "AltGraph") && code.is_empty() {
            return None;
        }
        code_key(code).or_else(|| key_value(key))
    }

    impl EnigoSink {
        fn release_all(&mut self) {
            for k in std::mem::take(&mut self.keys).into_iter().rev() {
                let _ = self.enigo.key(k, Direction::Release);
            }
            for b in std::mem::take(&mut self.buttons) {
                let _ = self.enigo.button(b, Direction::Release);
            }
        }
    }

    impl InputSink for EnigoSink {
        fn handle(&mut self, ev: InputEvent) {
            let r = match ev {
                InputEvent::MouseMove { x, y } => {
                    let a = self.area;
                    let px = a.x + (x.clamp(0.0, 1.0) * (a.w - 1).max(0) as f64).round() as i32;
                    let py = a.y + (y.clamp(0.0, 1.0) * (a.h - 1).max(0) as f64).round() as i32;
                    #[cfg(windows)]
                    {
                        move_virtual(px, py);
                        Ok(())
                    }
                    #[cfg(not(windows))]
                    self.enigo.move_mouse(px, py, Coordinate::Abs)
                }
                InputEvent::SetArea(area) => {
                    self.area = area.filter(|a| a.w > 0 && a.h > 0).unwrap_or(self.main);
                    Ok(())
                }
                InputEvent::MouseDown { button: b } => {
                    let b = button(&b);
                    if !self.buttons.contains(&b) {
                        self.buttons.push(b);
                    }
                    self.enigo.button(b, Direction::Press)
                }
                InputEvent::MouseUp { button: b } => {
                    let b = button(&b);
                    self.buttons.retain(|x| *x != b);
                    self.enigo.button(b, Direction::Release)
                }
                InputEvent::Wheel { dx, dy } => {
                    let (dx, dy) = (dx.clamp(-20, 20), dy.clamp(-20, 20));
                    let r = if dy != 0 {
                        self.enigo.scroll(dy, Axis::Vertical)
                    } else {
                        Ok(())
                    };
                    r.and_then(|_| {
                        if dx != 0 {
                            self.enigo.scroll(dx, Axis::Horizontal)
                        } else {
                            Ok(())
                        }
                    })
                }
                InputEvent::KeyDown { key, code } => match resolve(&key, &code) {
                    Some(k) => {
                        if !self.keys.contains(&k) {
                            self.keys.push(k);
                        }
                        self.enigo.key(k, Direction::Press)
                    }
                    None => Ok(()),
                },
                InputEvent::KeyUp { key, code } => match resolve(&key, &code) {
                    Some(k) => {
                        self.keys.retain(|x| *x != k);
                        self.enigo.key(k, Direction::Release)
                    }
                    None => Ok(()),
                },
                InputEvent::TypeText { text } => {
                    let text: String = text
                        .chars()
                        .take(MAX_TEXT)
                        .collect::<String>()
                        .replace("\r\n", "\n");
                    self.enigo.text(&text)
                }
                InputEvent::ReleaseAll => {
                    self.release_all();
                    Ok(())
                }
            };
            if let Err(e) = r {
                eprintln!("[input] 注入失败：{e:?}");
            }
        }
    }
}

/// 键鼠注入当前是否可用（本机状态页显示；macOS 未授予“辅助功能”权限时为 false）
pub static AVAILABLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// 不可用的原因（本机状态页显示）
pub static UNAVAILABLE_REASON: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// 打开键鼠注入。初始化失败时（典型：macOS 启动时还没授予“辅助功能”权限）不再永久退化为只打日志，
/// 而是在收到控制事件时每隔几秒重试，用户授权后无需重启 Agent 即可生效。
pub fn open() -> Box<dyn InputSink> {
    let mut r = Retry { inner: None, area: None, last_try: None, tries: 0 };
    r.try_open();
    Box::new(r)
}

struct Retry {
    inner: Option<Box<dyn InputSink>>,
    /// 尚未可用期间收到的显示器切换，可用后补发
    area: Option<Option<Rect>>,
    last_try: Option<std::time::Instant>,
    tries: u32,
}

impl Retry {
    fn try_open(&mut self) {
        self.last_try = Some(std::time::Instant::now());
        let first = self.tries == 0;
        self.tries += 1;
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        match native::EnigoSink::new(first) {
            Ok(s) => {
                let mut s: Box<dyn InputSink> = Box::new(s);
                if let Some(a) = self.area.take() {
                    s.handle(InputEvent::SetArea(a));
                }
                self.inner = Some(s);
                AVAILABLE.store(true, std::sync::atomic::Ordering::Relaxed);
                UNAVAILABLE_REASON.lock().unwrap().clear();
                if !first {
                    println!("键鼠控制已可用");
                }
                return;
            }
            Err(e) => {
                let mut why = format!("{e:#}");
                if cfg!(target_os = "macos") {
                    why = "没有“辅助功能”权限".to_string();
                }
                if first {
                    eprintln!("键鼠控制暂不可用，收到控制操作时会自动重试：{why}");
                }
                *UNAVAILABLE_REASON.lock().unwrap() = why;
            }
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        if first {
            *UNAVAILABLE_REASON.lock().unwrap() = "本平台不支持键鼠注入".into();
        }
    }
}

impl InputSink for Retry {
    fn handle(&mut self, ev: InputEvent) {
        // macOS：锁屏/闲置后显示器睡眠时画面全黑，有键鼠操作就唤醒显示器（内部节流）
        if !matches!(ev, InputEvent::SetArea(_) | InputEvent::ReleaseAll) {
            crate::loginwindow::wake_display();
        }
        if self.inner.is_none() {
            if let InputEvent::SetArea(a) = ev {
                self.area = Some(a);
                return;
            }
            // macOS 上一旦检测到已授权就立即重试，不等 3 秒
            let due = self.last_try.map(|t| t.elapsed() >= std::time::Duration::from_secs(3)).unwrap_or(true)
                || crate::perm::status().map(|(a, _)| a).unwrap_or(false);
            if due {
                self.try_open();
            }
        }
        match &mut self.inner {
            Some(s) => s.handle(ev),
            // 原因已记录并显示在本机状态页；鼠标移动很频繁，这里不逐条打印
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_virtual_keycodes() {
        // kVK_ANSI_A=0、kVK_ANSI_Q=12、kVK_ANSI_1=18、kVK_ANSI_0=29、kVK_ANSI_Grave=50
        assert_eq!(mac_vk('a'), Some(0));
        assert_eq!(mac_vk('q'), Some(12));
        assert_eq!(mac_vk('1'), Some(18));
        assert_eq!(mac_vk('0'), Some(29));
        assert_eq!(mac_vk('`'), Some(50));
        assert_eq!(mac_vk('\\'), Some(42));
        assert_eq!(mac_vk('A'), None);
        // 每个美式键位字符都有键码，且互不重复
        let all = "abcdefghijklmnopqrstuvwxyz0123456789-=[]\\;',./`";
        let mut seen = std::collections::HashSet::new();
        for c in all.chars() {
            let vk = mac_vk(c).unwrap_or_else(|| panic!("{c} 没有键码"));
            assert!(seen.insert(vk), "{c} 键码重复");
            assert_eq!(code_char(&format!("Key{}", c.to_ascii_uppercase())).is_some(), c.is_ascii_lowercase());
        }
    }

    #[test]
    fn physical_codes() {
        assert_eq!(code_char("KeyA"), Some('a'));
        assert_eq!(code_char("KeyZ"), Some('z'));
        assert_eq!(code_char("Digit7"), Some('7'));
        assert_eq!(code_char("Slash"), Some('/'));
        assert_eq!(code_char("KeyAB"), None);
        assert_eq!(code_char("Keya"), None);
        assert_eq!(code_char("F1"), None);
    }

    #[test]
    fn parse_events() {
        let v: InputEvent =
            serde_json::from_str(r#"{"type":"key_down","key":"A","code":"KeyA"}"#).unwrap();
        assert!(matches!(v, InputEvent::KeyDown { ref code, .. } if code == "KeyA"));
        // 旧版控制端不带 code
        let v: InputEvent = serde_json::from_str(r#"{"type":"key_up","key":"Enter"}"#).unwrap();
        assert!(matches!(v, InputEvent::KeyUp { ref code, .. } if code.is_empty()));
        let v: InputEvent = serde_json::from_str(r#"{"type":"type_text","text":"你好"}"#).unwrap();
        assert!(matches!(v, InputEvent::TypeText { ref text } if text == "你好"));
        let v: InputEvent = serde_json::from_str(r#"{"type":"release_all"}"#).unwrap();
        assert!(matches!(v, InputEvent::ReleaseAll));
    }
}
