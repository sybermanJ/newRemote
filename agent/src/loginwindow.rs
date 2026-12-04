//! macOS 登录窗口（开机后未登录、注销后、快速切换用户时的登录界面）支持。
//!
//! 问题：普通 Agent 是当前用户的 LaunchAgent / 桌面版进程，运行在该用户的图形会话（Aqua）里。
//! 屏幕回到登录窗口时，屏幕前已经不是这个会话，截到的只有黑屏，键鼠也注入不到登录界面。
//!
//! 做法（Apple DTS 推荐的“登录窗口代理”）：
//! - 安装一个系统级 LaunchAgent `/Library/LaunchAgents/com.rdesk.loginwindow.plist`，
//!   `LimitLoadToSessionType = LoginWindow`：launchd 只在登录窗口会话出现时以 root 启动它，
//!   用户登录后随登录窗口会话一起结束。
//! - 它用与本机用户相同的设备身份文件（device.json）、访问密码（pw.json）和桌面版设置（desktop.json），
//!   所以在服务器上是同一台设备、同一个数字 ID。
//! - 同一时刻只允许“屏幕前的那个会话”连服务器（/dev/console 的属主 = 本进程用户）：
//!   登录窗口时 root 助手接管，用户登录后助手退出、用户的 Agent 接管；快速切换用户时后台用户的 Agent 暂停。
//! - 锁屏（未切换用户）仍是用户自己的会话；锁屏后显示器常会睡眠，截屏全黑，所以有控制端时会唤醒显示器。
//!
//! 安装：`sudo rdesk-agent install --login-window`（桌面版本机页面里也有按钮，会弹出管理员密码框）。

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::path::{Path, PathBuf};

pub const LABEL: &str = "com.rdesk.loginwindow";
pub const PLIST: &str = "/Library/LaunchAgents/com.rdesk.loginwindow.plist";
/// 助手程序（root 所有，普通用户改不了；登录窗口里以 root 运行）
pub const EXE: &str = "/Library/Application Support/rdesk/rdesk-agent";
pub const LOG: &str = "/Library/Logs/rdesk-loginwindow.log";
/// 助手的本机状态页端口（与用户 Agent 的 47800 错开，快速切换用户时两者可能同时在运行）
pub const STATUS_PORT: u16 = 47802;

/// 登录窗口助手是否已安装
pub fn installed() -> bool {
    cfg!(target_os = "macos") && Path::new(PLIST).exists()
}

/// 已安装的助手程序与当前运行的程序不同（App 升级后助手不会自动更新），需关闭再开启一次来替换
pub fn stale() -> bool {
    if !installed() {
        return false;
    }
    // 状态页每秒都会问：按助手文件的修改时间缓存比较结果，文件没变就不再读
    use std::sync::Mutex;
    static CACHE: Mutex<Option<(std::time::SystemTime, bool)>> = Mutex::new(None);
    let Ok(cur) = std::env::current_exe() else {
        return false;
    };
    let Ok(mtime) = std::fs::metadata(EXE).and_then(|m| m.modified()) else {
        return false;
    };
    let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((t, v)) = *c {
        if t == mtime {
            return v;
        }
    }
    let v = match (std::fs::read(EXE), std::fs::read(cur)) {
        (Ok(a), Ok(b)) => a != b,
        _ => false,
    };
    *c = Some((mtime, v));
    v
}

#[cfg(unix)]
pub fn my_uid() -> u32 {
    extern "C" {
        fn getuid() -> u32;
    }
    unsafe { getuid() }
}

/// 屏幕前（控制台）用户的 uid；登录窗口时为 0（root）
#[cfg(unix)]
pub fn console_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/dev/console").ok().map(|m| m.uid())
}

/// 本进程所在会话是否就是屏幕前的会话（非 macOS 恒为 true）
pub fn on_console() -> bool {
    #[cfg(target_os = "macos")]
    {
        console_uid().map_or(true, |u| u == my_uid())
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// 唤醒显示器：锁屏或闲置后显示器睡眠，截屏是全黑的。最多每 10 秒执行一次（caffeinate -u 声明用户活动）。
pub fn wake_display() {
    #[cfg(target_os = "macos")]
    {
        use std::sync::Mutex;
        use std::time::{Duration, Instant};
        static LAST: Mutex<Option<Instant>> = Mutex::new(None);
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(10)) {
            return;
        }
        *last = Some(Instant::now());
        if let Ok(mut c) = std::process::Command::new("/usr/bin/caffeinate")
            .args(["-u", "-t", "3"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            // 回收子进程，避免留下僵尸进程
            std::thread::spawn(move || {
                let _ = c.wait();
            });
        }
    }
}

/// root 进程在用户目录里新建文件后，把属主改回目录属主（否则用户自己的 Agent 读写不了）。
#[cfg(unix)]
pub fn inherit_owner(path: &Path) {
    use std::os::unix::fs::MetadataExt;
    if my_uid() != 0 {
        return;
    }
    let (Some(dir), Ok(f)) = (path.parent(), std::fs::metadata(path)) else {
        return;
    };
    let Ok(d) = std::fs::metadata(dir) else {
        return;
    };
    if d.uid() != 0 && f.uid() != d.uid() {
        let _ = std::os::unix::fs::chown(path, Some(d.uid()), Some(d.gid()));
    }
}

#[cfg(not(unix))]
pub fn inherit_owner(_path: &Path) {}

/// 生成登录窗口助手的 plist
pub fn plist(exe: &str, args: &[String], state: &Path, desktop: &Path) -> String {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let mut prog = format!("<string>{}</string>", esc(exe));
    for a in args {
        prog.push_str(&format!("<string>{}</string>", esc(a)));
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>{LABEL}</string>
<key>LimitLoadToSessionType</key><array><string>LoginWindow</string></array>
<key>ProgramArguments</key><array>{prog}</array>
<key>EnvironmentVariables</key><dict>
<key>RDESK_STATE</key><string>{state}</string>
<key>RDESK_DESKTOP_CONFIG</key><string>{desktop}</string>
</dict>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><true/>
<key>ThrottleInterval</key><integer>5</integer>
<key>ProcessType</key><string>Interactive</string>
<key>StandardOutPath</key><string>{LOG}</string>
<key>StandardErrorPath</key><string>{LOG}</string>
</dict></plist>
"#,
        state = esc(&state.to_string_lossy()),
        desktop = esc(&desktop.to_string_lossy()),
    )
}

/// 助手的启动参数：run --login-window + 关掉局域网发现（端口与用户 Agent 冲突）+ 独立状态页端口 + 用户给的参数
pub fn helper_args(user_args: &[String]) -> Vec<String> {
    let mut out: Vec<String> = ["run", "--login-window", "--lan", "off", "--status-port"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    out.push(STATUS_PORT.to_string());
    let mut it = user_args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--login-window" | "--background" | "--open" | "--no-open" => {}
            // 这些由助手自己决定
            "--for-user" | "--status-port" | "--lan" => {
                it.next();
            }
            _ => out.push(a.clone()),
        }
    }
    out
}

/// 用户的配置目录（device.json、pw.json、desktop.json 所在）
pub fn user_state_dir(home: &Path) -> PathBuf {
    home.join("Library/Application Support/rdesk")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_args_strip_local_flags() {
        let a: Vec<String> = [
            "--login-window",
            "--for-user",
            "bob",
            "--server",
            "ws://x",
            "--token",
            "t",
            "--lan",
            "on",
            "--background",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            helper_args(&a),
            vec![
                "run",
                "--login-window",
                "--lan",
                "off",
                "--status-port",
                "47802",
                "--server",
                "ws://x",
                "--token",
                "t"
            ]
        );
    }

    #[test]
    fn plist_limits_to_login_window() {
        let p = plist(
            EXE,
            &helper_args(&[]),
            Path::new("/Users/a b/x/device.json"),
            Path::new("/Users/a&b/desktop.json"),
        );
        assert!(p.contains(
            "<key>LimitLoadToSessionType</key><array><string>LoginWindow</string></array>"
        ));
        assert!(p.contains("<string>--login-window</string>"));
        assert!(p.contains("/Users/a&amp;b/desktop.json"));
        assert!(p.contains("<string>/Users/a b/x/device.json</string>"));
    }

    #[cfg(unix)]
    #[test]
    fn console_check_does_not_panic() {
        let _ = on_console();
        let _ = console_uid();
    }
}
