//! 安装/卸载为开机自启服务，以及打开管理控制台。
//!   rdesk-agent install --server wss://host --token xxx [--name 名称]
//!   rdesk-agent uninstall
//!   rdesk-agent console [--server ...]
//!
//! - Linux：root 运行 → systemd 系统服务（适合无桌面服务器）；普通用户 → systemd 用户服务（带 DISPLAY，可远程桌面）
//! - macOS：LaunchAgent（运行在用户图形会话中，才能截屏和注入键鼠）
//! - Windows：登录时启动的计划任务（运行在用户桌面会话中）
//!
//! 安装时会把程序复制到固定位置，避免用户移动/删除下载的文件后服务失效；
//! macOS 的屏幕录制/辅助功能授权也绑定在这个固定路径上。

use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use std::process::Command;

pub const LABEL: &str = "rdesk-agent";

fn run(cmd: &mut Command) -> Result<()> {
    let out = cmd.output().with_context(|| format!("执行 {cmd:?} 失败"))?;
    if !out.status.success() {
        bail!("{cmd:?} 失败：{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    }
    Ok(())
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(unix)]
fn is_root() -> bool {
    Command::new("id").arg("-u").output().map(|o| String::from_utf8_lossy(&o.stdout).trim() == "0").unwrap_or(false)
}

/// 本机设备身份文件（设备密钥 + 各服务器分配的数字 ID）。可用环境变量 RDESK_STATE 指定。
/// 显式指定了 --id 时按机器 ID 分文件，便于同一台机器跑多个测试实例。
pub fn state_path(instance: Option<&str>) -> PathBuf {
    if let Some(p) = std::env::var_os("RDESK_STATE").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    let file = match instance {
        Some(id) => {
            let safe: String = id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).take(64).collect();
            format!("device-{safe}.json")
        }
        None => "device.json".to_string(),
    };
    #[cfg(target_os = "linux")]
    {
        // root 运行的系统服务可能没有 HOME
        if is_root() {
            return PathBuf::from("/var/lib/rdesk-agent").join(file);
        }
        let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config"));
        return base.join("rdesk").join(file);
    }
    #[cfg(target_os = "macos")]
    {
        return home().join("Library/Application Support/rdesk").join(file);
    }
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(home);
        return base.join("rdesk").join(file);
    }
    #[allow(unreachable_code)]
    home().join(".rdesk").join(file)
}

/// 安装目录与程序路径
fn install_path() -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        if is_root() {
            return PathBuf::from("/usr/local/bin/rdesk-agent");
        }
        return home().join(".local/bin/rdesk-agent");
    }
    #[cfg(target_os = "macos")]
    {
        return home().join("Library/Application Support/rdesk/rdesk-agent");
    }
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(home);
        return base.join("rdesk").join("rdesk-agent.exe");
    }
    #[allow(unreachable_code)]
    home().join("rdesk-agent")
}

fn copy_self(dst: &PathBuf) -> Result<()> {
    let src = std::env::current_exe()?;
    if let Some(dir) = dst.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if src.canonicalize().ok() != dst.canonicalize().ok() {
        // 运行中的旧版本可能占用文件：先改名再复制
        let _ = std::fs::rename(dst, dst.with_extension("old"));
        std::fs::copy(&src, dst).with_context(|| format!("复制程序到 {} 失败", dst.display()))?;
        let _ = std::fs::remove_file(dst.with_extension("old"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dst, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

fn log_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    return home().join("Library/Logs/rdesk-agent.log");
    #[cfg(windows)]
    return install_path().with_file_name("rdesk-agent.log");
    #[allow(unreachable_code)]
    PathBuf::from("/tmp/rdesk-agent.log")
}

pub fn install(run_args: &[String]) -> Result<()> {
    let exe = install_path();
    copy_self(&exe)?;
    let args: Vec<String> = std::iter::once("run".to_string()).chain(run_args.iter().cloned()).collect();

    #[cfg(target_os = "linux")]
    {
        let quoted: Vec<String> = args.iter().map(|a| format!("\"{}\"", a.replace('"', "\\\""))).collect();
        let exec = format!("\"{}\" {}", exe.display(), quoted.join(" "));
        if is_root() {
            let unit = format!(
                "[Unit]\nDescription=rdesk agent\nAfter=network-online.target\nWants=network-online.target\n\n\
                 [Service]\nExecStart={exec}\nRestart=always\nRestartSec=5\n\n[Install]\nWantedBy=multi-user.target\n"
            );
            std::fs::write("/etc/systemd/system/rdesk-agent.service", unit)?;
            run(Command::new("systemctl").arg("daemon-reload"))?;
            run(Command::new("systemctl").args(["enable", "--now", "rdesk-agent"]))?;
            println!("已安装为系统服务（root）：systemctl status rdesk-agent");
        } else {
            let display = std::env::var("DISPLAY").unwrap_or_else(|_| ":0".into());
            let xauth = std::env::var("XAUTHORITY").unwrap_or_default();
            let mut env = format!("Environment=DISPLAY={display}\n");
            if !xauth.is_empty() {
                env.push_str(&format!("Environment=XAUTHORITY={xauth}\n"));
            }
            let unit = format!(
                "[Unit]\nDescription=rdesk agent\nAfter=graphical-session.target\n\n\
                 [Service]\nExecStart={exec}\n{env}Restart=always\nRestartSec=5\n\n[Install]\nWantedBy=default.target\n"
            );
            let dir = home().join(".config/systemd/user");
            std::fs::create_dir_all(&dir)?;
            std::fs::write(dir.join("rdesk-agent.service"), unit)?;
            run(Command::new("systemctl").args(["--user", "daemon-reload"]))?;
            run(Command::new("systemctl").args(["--user", "enable", "--now", "rdesk-agent"]))?;
            println!("已安装为用户服务：systemctl --user status rdesk-agent");
            println!("提示：如需在未登录时也运行，执行 sudo loginctl enable-linger $USER");
        }
    }

    #[cfg(target_os = "macos")]
    {
        let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        let mut prog = format!("<string>{}</string>", esc(&exe.to_string_lossy()));
        for a in &args {
            prog.push_str(&format!("<string>{}</string>", esc(a)));
        }
        let log = log_path();
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>com.rdesk.agent</string>
<key>ProgramArguments</key><array>{prog}</array>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><true/>
<key>ProcessType</key><string>Interactive</string>
<key>StandardOutPath</key><string>{log}</string>
<key>StandardErrorPath</key><string>{log}</string>
</dict></plist>
"#,
            log = esc(&log.to_string_lossy())
        );
        let dir = home().join("Library/LaunchAgents");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("com.rdesk.agent.plist");
        let _ = Command::new("launchctl").arg("unload").arg(&path).output();
        std::fs::write(&path, plist)?;
        run(Command::new("launchctl").arg("load").arg("-w").arg(&path))?;
        println!("已安装为登录项服务（LaunchAgent），日志：{}", log.display());
        println!("首次运行请在「系统设置 → 隐私与安全性」为以下程序授予“屏幕录制”和“辅助功能”权限：");
        println!("  {}", exe.display());
    }

    #[cfg(windows)]
    {
        // Rust 的 Command 会按 Windows 规则自动给参数加引号/转义，这里写普通双引号即可；
        // 若手写 \" ，schtasks 收到的 /TR 会带上字面量反斜杠，计划任务启动失败。
        let quoted: Vec<String> = args.iter().map(|a| format!("\"{}\"", a.replace('"', ""))).collect();
        let tr = format!("\"{}\" {} --background", exe.display(), quoted.join(" "));
        anyhow::ensure!(
            tr.chars().count() <= 261,
            "启动命令过长（{} 字符，schtasks 上限 261）：请缩短 --server/--name 等参数",
            tr.chars().count()
        );
        let _ = Command::new("schtasks").args(["/End", "/TN", LABEL]).output();
        run(Command::new("schtasks").args(["/Create", "/TN", LABEL, "/SC", "ONLOGON", "/RL", "HIGHEST", "/F", "/TR"]).arg(&tr))?;
        run(Command::new("schtasks").args(["/Run", "/TN", LABEL]))?;
        println!("已安装为登录时自动启动的计划任务：{LABEL}");
    }

    println!("程序位置：{}", exe.display());
    Ok(())
}

pub fn uninstall() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        if is_root() {
            let _ = Command::new("systemctl").args(["disable", "--now", "rdesk-agent"]).output();
            let _ = std::fs::remove_file("/etc/systemd/system/rdesk-agent.service");
            let _ = Command::new("systemctl").arg("daemon-reload").output();
        } else {
            let _ = Command::new("systemctl").args(["--user", "disable", "--now", "rdesk-agent"]).output();
            let _ = std::fs::remove_file(home().join(".config/systemd/user/rdesk-agent.service"));
            let _ = Command::new("systemctl").args(["--user", "daemon-reload"]).output();
        }
    }
    #[cfg(target_os = "macos")]
    {
        let path = home().join("Library/LaunchAgents/com.rdesk.agent.plist");
        let _ = Command::new("launchctl").arg("unload").arg("-w").arg(&path).output();
        let _ = std::fs::remove_file(&path);
    }
    #[cfg(windows)]
    {
        let _ = Command::new("schtasks").args(["/End", "/TN", LABEL]).output();
        let _ = Command::new("schtasks").args(["/Delete", "/TN", LABEL, "/F"]).output();
    }
    println!("已卸载服务（程序文件保留在 {}）", install_path().display());
    Ok(())
}

/// macOS：安装登录窗口助手（需 root：sudo 或本机页面经管理员授权调用），见 loginwindow.rs。
/// user_args 为 install 后面的参数；没有 --token 时助手跟随该用户桌面版的服务器设置。
pub fn install_login_window(user_args: &[String], for_user: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        use crate::loginwindow as lw;
        if !is_root() {
            bail!("需要管理员权限：sudo rdesk-agent install --login-window");
        }
        // 为哪个用户安装：--for-user > SUDO_USER > 当前屏幕前的用户
        let user = Some(for_user.to_string())
            .filter(|u| !u.is_empty())
            .or_else(|| std::env::var("SUDO_USER").ok().filter(|u| !u.is_empty()))
            .or_else(|| {
                let uid = lw::console_uid()?;
                let o = Command::new("/usr/bin/id").args(["-un", &uid.to_string()]).output().ok()?;
                Some(String::from_utf8_lossy(&o.stdout).trim().to_string())
            })
            .filter(|u| u != "root")
            .context("无法确定为哪个用户安装：请用 sudo 运行，或加上 --for-user 用户名")?;
        anyhow::ensure!(
            user.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)),
            "用户名无效：{user}"
        );
        let id = |flag: &str| -> Result<u32> {
            let o = Command::new("/usr/bin/id").args([flag, &user]).output()?;
            String::from_utf8_lossy(&o.stdout).trim().parse().with_context(|| format!("找不到用户 {user}"))
        };
        let (uid, gid) = (id("-u")?, id("-g")?);
        let home = Command::new("/usr/bin/dscl")
            .args([".", "-read", &format!("/Users/{user}"), "NFSHomeDirectory"])
            .output()
            .ok()
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .split_once(':')
                    .map(|(_, v)| v.trim().to_string())
            })
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(format!("/Users/{user}")));
        let dir = lw::user_state_dir(&home);
        if !dir.exists() {
            std::fs::create_dir_all(&dir)?;
            std::os::unix::fs::chown(&dir, Some(uid), Some(gid))?;
        }
        let state = dir.join("device.json");
        let desktop = dir.join("desktop.json");
        let has_token = user_args.iter().any(|a| a == "--token");
        if !has_token {
            let s: crate::desktop::Settings = std::fs::read(&desktop)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            anyhow::ensure!(
                s.configured(),
                "用户 {user} 的 rdesk 还没有设置服务器：先在 rdesk 里设置好服务器，或加上 --server/--token"
            );
        }
        copy_self(&PathBuf::from(lw::EXE))?;
        std::os::unix::fs::chown(lw::EXE, Some(0), Some(0))?;
        let plist = lw::plist(lw::EXE, &lw::helper_args(user_args), &state, &desktop);
        // 已在登录窗口：先卸下旧的
        let _ = Command::new("launchctl").args(["unload", "-S", "LoginWindow", lw::PLIST]).output();
        std::fs::write(lw::PLIST, plist)?;
        std::os::unix::fs::chown(lw::PLIST, Some(0), Some(0))?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(lw::PLIST, std::fs::Permissions::from_mode(0o644))?;
        }
        // 正处于登录窗口（如远程 SSH 安装）时立即加载；否则下次出现登录窗口时由 launchd 自动启动
        if lw::console_uid() == Some(0) {
            let _ = Command::new("launchctl").args(["load", "-S", "LoginWindow", lw::PLIST]).output();
        }
        println!("已安装登录窗口助手：{}", lw::PLIST);
        println!("  用户：{user}（共用设备身份 {}，在服务器上是同一台设备）", state.display());
        println!("  日志：{}", lw::LOG);
        println!("屏幕回到登录窗口（开机未登录、注销、切换用户）时可远程查看并输入密码登录。");
        println!("若登录窗口仍黑屏：在「系统设置 → 隐私与安全性 → 屏幕录制 / 辅助功能」里添加 {}", lw::EXE);
        return Ok(());
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (user_args, for_user);
        bail!("--login-window 只用于 macOS（Windows/Linux 的登录界面支持另行实现）");
    }
}

/// macOS：卸载登录窗口助手（需 root）
pub fn uninstall_login_window() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        use crate::loginwindow as lw;
        if !is_root() {
            bail!("需要管理员权限：sudo rdesk-agent uninstall --login-window");
        }
        let _ = Command::new("launchctl").args(["unload", "-S", "LoginWindow", lw::PLIST]).output();
        let _ = std::fs::remove_file(lw::PLIST);
        let _ = std::fs::remove_file(lw::EXE);
        println!("已卸载登录窗口助手");
        return Ok(());
    }
    #[cfg(not(target_os = "macos"))]
    bail!("--login-window 只用于 macOS");
}

/// 本机页面“登录界面远程”开关：弹出 macOS 管理员密码框，以 root 运行本程序安装/卸载助手
pub fn set_login_window_with_prompt(on: bool) -> std::result::Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let user = Command::new("/usr/bin/id")
            .arg("-un")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .map_err(|e| e.to_string())?;
        // 单引号包起来交给 sh；AppleScript 字符串里再转义反斜杠和双引号
        let sq = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
        let cmd = if on {
            format!("{} install --login-window --for-user {}", sq(&exe.to_string_lossy()), sq(&user))
        } else {
            format!("{} uninstall --login-window", sq(&exe.to_string_lossy()))
        };
        let script = format!(
            "do shell script \"{}\" with prompt \"rdesk 需要管理员权限来设置登录界面远程\" with administrator privileges",
            cmd.replace('\\', "\\\\").replace('"', "\\\"")
        );
        let out = Command::new("/usr/bin/osascript").args(["-e", &script]).output().map_err(|e| e.to_string())?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            if err.contains("-128") {
                return Err("已取消".into());
            }
            return Err(err.trim().to_string());
        }
        return Ok(());
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = on;
        Err("只用于 macOS".into())
    }
}

/// 打开管理控制台：把 ws(s):// 换成 http(s):// 用默认浏览器打开。
pub fn open_console(server: &str) -> Result<()> {
    let url = server.replacen("wss://", "https://", 1).replacen("ws://", "http://", 1);
    println!("打开管理控制台：{url}");
    #[cfg(target_os = "macos")]
    run(Command::new("open").arg(&url))?;
    #[cfg(target_os = "linux")]
    run(Command::new("xdg-open").arg(&url))?;
    #[cfg(windows)]
    run(Command::new("cmd").args(["/C", "start", "", &url]))?;
    Ok(())
}

/// Windows 后台模式：脱离控制台窗口，输出写入日志文件。
#[cfg(windows)]
pub fn detach_console() {
    use std::os::windows::io::IntoRawHandle;
    extern "system" {
        fn FreeConsole() -> i32;
        fn SetStdHandle(n: u32, h: *mut core::ffi::c_void) -> i32;
    }
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    unsafe {
        FreeConsole();
    }
    // 标准库每次写 stdout/stderr 都会重新取标准句柄，替换后 println!/eprintln! 即写入日志
    let path = log_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let open = || std::fs::OpenOptions::new().create(true).append(true).open(&path);
    if let (Ok(out), Ok(err)) = (open(), open()) {
        unsafe {
            SetStdHandle(STD_OUTPUT_HANDLE, out.into_raw_handle() as _);
            SetStdHandle(STD_ERROR_HANDLE, err.into_raw_handle() as _);
        }
    }
}

pub fn log_file() -> PathBuf {
    log_path()
}
