//! 文件传输与远端文件浏览（经服务端 WebSocket 转发，base64 分块，按确认控制流量）。
//!
//! 浏览：  查看端 fs_list{rid,path}（path 为空 = 主目录）→ Agent fs_list{rid,path,parent,entries,error}
//! 上传：  查看端 file_put{fid,name,size,dir} → Agent file_ack{fid,off:0,path}
//!         查看端 file_chunk{fid,off,data} → Agent file_ack{fid,off}（查看端最多同时发 WINDOW 块）
//!         查看端 file_end{fid} → Agent file_done{fid,path,size}；file_cancel{fid} 删除未完成的文件
//! 下载：  查看端 file_get{fid,path} → Agent file_meta{fid,name,size}，再发 file_data{fid,off,data,eof}
//!         查看端每收到一块回 file_ack{fid,off}；Agent 未确认的数据不超过 WINDOW 块
//! 出错：  Agent file_error{fid,msg}
//!
//! 能远程控制这台设备的人本来就能用远程终端读写文件，所以这里不另设权限，只做路径与大小上的基本防护。

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::json;
use tokio::sync::mpsc::UnboundedSender;

/// 每块原始字节数（base64 后约 256KB）
pub const CHUNK: usize = 192 * 1024;
/// 未确认的块数上限
pub const WINDOW: u64 = 4;
/// 目录列表最多返回的条目数
const MAX_ENTRIES: usize = 5000;

struct Upload {
    file: File,
    path: PathBuf,
    written: u64,
    size: u64,
}

struct Download {
    ack: mpsc::Sender<u64>,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
pub struct Files {
    uploads: HashMap<String, Upload>,
    downloads: HashMap<String, Download>,
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 默认接收目录：主目录下的 Downloads（没有就用主目录）
fn default_dir() -> PathBuf {
    let h = home();
    let d = h.join("Downloads");
    if d.is_dir() {
        d
    } else {
        h
    }
}

/// 经剪贴板传来的文件的临时目录：系统临时目录/rdesk-clip/<fid>/，顺带清理一天前的旧目录
fn clip_dir(fid: &str) -> std::io::Result<PathBuf> {
    let root = std::env::temp_dir().join("rdesk-clip");
    if let Ok(rd) = fs::read_dir(&root) {
        for e in rd.flatten() {
            let old = e.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.elapsed().ok()).map(|d| d > Duration::from_secs(86400)).unwrap_or(false);
            if old {
                let _ = fs::remove_dir_all(e.path());
            }
        }
    }
    let id: String = fid.chars().filter(|c| c.is_ascii_alphanumeric()).take(40).collect();
    let d = root.join(if id.is_empty() { "x".into() } else { id });
    fs::create_dir_all(&d)?;
    Ok(d)
}

/// 只取文件名部分，去掉路径分隔符、控制字符和 Windows 不允许的字符
pub fn safe_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let s: String = base
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        .take(200)
        .collect();
    let s = s.trim().trim_matches('.').to_string();
    if s.is_empty() {
        "未命名文件".into()
    } else {
        s
    }
}

/// 目标已存在时加序号：a.txt → a (1).txt
fn unique(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    if !p.exists() {
        return p;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    (1..10000).map(|i| dir.join(format!("{stem} ({i}){ext}"))).find(|p| !p.exists()).unwrap_or(p)
}

fn s(v: &serde_json::Value, k: &str, max: usize) -> String {
    v[k].as_str().unwrap_or("").chars().take(max).collect()
}

fn send(out: &UnboundedSender<String>, v: serde_json::Value) {
    let _ = out.send(v.to_string());
}

fn mtime(m: &fs::Metadata) -> u64 {
    m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0)
}

/// 列目录：目录在前，按名称排序
fn list(path: &str) -> Result<(PathBuf, Vec<serde_json::Value>), String> {
    let p = if path.trim().is_empty() { home() } else { PathBuf::from(path.trim()) };
    let p = fs::canonicalize(&p).map_err(|e| format!("{}：{e}", p.display()))?;
    let mut v: Vec<(bool, String, serde_json::Value)> = Vec::new();
    for e in fs::read_dir(&p).map_err(|e| format!("{}：{e}", p.display()))?.flatten().take(MAX_ENTRIES) {
        let name = e.file_name().to_string_lossy().into_owned();
        // 跟随符号链接取类型；读不到元数据的条目（权限不足等）仍列出名字
        let meta = fs::metadata(e.path()).ok();
        let dir = meta.as_ref().is_some_and(|m| m.is_dir());
        let size = meta.as_ref().filter(|m| m.is_file()).map(|m| m.len()).unwrap_or(0);
        let t = meta.as_ref().map(mtime).unwrap_or(0);
        v.push((!dir, name.to_lowercase(), json!({"name": name, "dir": dir, "size": size, "mtime": t})));
    }
    v.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    Ok((p, v.into_iter().map(|x| x.2).collect()))
}

impl Files {
    /// 处理 fs_* / file_* 消息；返回 true 表示已处理。
    pub fn handle(&mut self, v: &serde_json::Value, out: &UnboundedSender<String>) -> bool {
        let Some(t) = v["type"].as_str() else { return false };
        let fid = s(v, "fid", 40);
        match t {
            "fs_list" => {
                let rid = v["rid"].clone();
                match list(&s(v, "path", 4096)) {
                    Ok((p, entries)) => send(
                        out,
                        json!({"type": "fs_list", "rid": rid, "path": p.to_string_lossy(), "parent": p.parent().map(|x| x.to_string_lossy().into_owned()),
                               "sep": std::path::MAIN_SEPARATOR.to_string(), "entries": entries}),
                    ),
                    Err(e) => send(out, json!({"type": "fs_list", "rid": rid, "error": e})),
                }
            }
            "file_put" => {
                // clip=true：控制端粘贴文件到本机剪贴板，先放进临时目录（每个文件一个子目录，保留原文件名）
                let clip = v["clip"].as_bool().unwrap_or(false).then(|| clip_dir(&fid));
                let dir = match clip {
                    Some(Ok(d)) => d,
                    Some(Err(e)) => {
                        send(out, json!({"type": "file_error", "fid": fid, "msg": format!("无法创建临时目录：{e}")}));
                        return true;
                    }
                    None => Some(s(v, "dir", 4096)).filter(|d| !d.is_empty()).map(PathBuf::from).filter(|d| d.is_dir()).unwrap_or_else(default_dir),
                };
                let path = unique(&dir, &safe_name(&s(v, "name", 1000)));
                match File::create(&path) {
                    Ok(file) => {
                        println!("接收文件：{}", path.display());
                        let size = v["size"].as_u64().unwrap_or(0);
                        send(out, json!({"type": "file_ack", "fid": fid, "off": 0, "path": path.to_string_lossy()}));
                        self.uploads.insert(fid, Upload { file, path, written: 0, size });
                    }
                    Err(e) => send(out, json!({"type": "file_error", "fid": fid, "msg": format!("无法创建 {}：{e}", path.display())})),
                }
            }
            "file_chunk" => {
                let Some(u) = self.uploads.get_mut(&fid) else {
                    send(out, json!({"type": "file_error", "fid": fid, "msg": "上传会话不存在"}));
                    return true;
                };
                let data = B64.decode(v["data"].as_str().unwrap_or("")).unwrap_or_default();
                let off = v["off"].as_u64().unwrap_or(u.written);
                let r = if off != u.written {
                    Err(format!("数据块顺序错误（{off} ≠ {}）", u.written))
                } else if u.size > 0 && u.written + data.len() as u64 > u.size {
                    Err("数据超过声明的文件大小".into())
                } else {
                    u.file.write_all(&data).map_err(|e| format!("写入失败：{e}"))
                };
                match r {
                    Ok(()) => {
                        u.written += data.len() as u64;
                        send(out, json!({"type": "file_ack", "fid": fid, "off": u.written}));
                    }
                    Err(msg) => {
                        let u = self.uploads.remove(&fid).unwrap();
                        drop(u.file);
                        let _ = fs::remove_file(&u.path);
                        send(out, json!({"type": "file_error", "fid": fid, "msg": msg}));
                    }
                }
            }
            "file_end" => {
                if let Some(mut u) = self.uploads.remove(&fid) {
                    let _ = u.file.flush();
                    println!("文件接收完成：{}（{} 字节）", u.path.display(), u.written);
                    send(out, json!({"type": "file_done", "fid": fid, "path": u.path.to_string_lossy(), "size": u.written}));
                }
            }
            "file_get" => {
                let path = PathBuf::from(s(v, "path", 4096));
                match File::open(&path).and_then(|f| f.metadata().map(|m| (f, m))) {
                    Ok((_, m)) if m.is_dir() => send(out, json!({"type": "file_error", "fid": fid, "msg": "不能下载文件夹"})),
                    Ok((f, m)) => {
                        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        send(out, json!({"type": "file_meta", "fid": fid, "name": name, "size": m.len()}));
                        println!("发送文件：{}", path.display());
                        let (ack, ack_rx) = mpsc::channel();
                        let cancel = Arc::new(AtomicBool::new(false));
                        self.downloads.insert(fid.clone(), Download { ack, cancel: cancel.clone() });
                        let out = out.clone();
                        std::thread::spawn(move || {
                            if let Err(msg) = download(f, &fid, &out, ack_rx, &cancel) {
                                send(&out, json!({"type": "file_error", "fid": fid, "msg": msg}));
                            }
                        });
                    }
                    Err(e) => send(out, json!({"type": "file_error", "fid": fid, "msg": format!("无法打开 {}：{e}", path.display())})),
                }
            }
            "file_ack" => {
                if let Some(d) = self.downloads.get(&fid) {
                    if d.ack.send(v["off"].as_u64().unwrap_or(0)).is_err() {
                        self.downloads.remove(&fid); // 下载线程已结束
                    }
                }
            }
            "file_cancel" => {
                if let Some(u) = self.uploads.remove(&fid) {
                    drop(u.file);
                    let _ = fs::remove_file(&u.path);
                }
                if let Some(d) = self.downloads.remove(&fid) {
                    d.cancel.store(true, Ordering::Relaxed);
                }
            }
            _ => return false,
        }
        true
    }

    /// 断开时：删除未完成的上传，停止下载
    pub fn close_all(&mut self) {
        for (_, u) in self.uploads.drain() {
            drop(u.file);
            let _ = fs::remove_file(&u.path);
        }
        for (_, d) in self.downloads.drain() {
            d.cancel.store(true, Ordering::Relaxed);
        }
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        self.close_all();
    }
}

fn download(mut f: File, fid: &str, out: &UnboundedSender<String>, ack: mpsc::Receiver<u64>, cancel: &AtomicBool) -> Result<(), String> {
    let mut buf = vec![0u8; CHUNK];
    let (mut sent, mut acked) = (0u64, 0u64);
    loop {
        // 等确认，未确认的数据不超过 WINDOW 块；60 秒没有确认视为对方已离开
        while sent - acked >= WINDOW * CHUNK as u64 {
            match ack.recv_timeout(Duration::from_secs(60)) {
                Ok(off) => acked = acked.max(off),
                Err(_) => return Err("对方长时间未确认，已停止发送".into()),
            }
        }
        while let Ok(off) = ack.try_recv() {
            acked = acked.max(off);
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let n = f.read(&mut buf).map_err(|e| format!("读取失败：{e}"))?;
        let eof = n == 0;
        let msg = json!({"type": "file_data", "fid": fid, "off": sent, "data": B64.encode(&buf[..n]), "eof": eof});
        if out.send(msg.to_string()).is_err() {
            return Ok(()); // 连接已断开
        }
        sent += n as u64;
        if eof {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name(r"C:\Users\a\报告.docx"), "报告.docx");
        assert_eq!(safe_name("a<b>:c?.txt"), "abc.txt");
        assert_eq!(safe_name(".."), "未命名文件");
        assert_eq!(safe_name(""), "未命名文件");
    }

    #[test]
    fn clip_upload_goes_to_temp() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut f = Files::default();
        let fid = format!("c{}", std::process::id());
        f.handle(&json!({"type": "file_put", "fid": fid, "name": "截图.png", "size": 3, "dir": "/不存在", "clip": true}), &tx);
        let ack: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        let path = PathBuf::from(ack["path"].as_str().unwrap());
        assert_eq!(path, std::env::temp_dir().join("rdesk-clip").join(&fid).join("截图.png"));
        f.handle(&json!({"type": "file_chunk", "fid": fid, "off": 0, "data": B64.encode(b"abc")}), &tx);
        f.handle(&json!({"type": "file_end", "fid": fid}), &tx);
        let _ = rx.try_recv();
        let done: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(done["type"], "file_done");
        assert_eq!(fs::read(&path).unwrap(), b"abc");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn upload_download_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rdesk-files-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut f = Files::default();
        let d = dir.to_string_lossy().to_string();
        let data: Vec<u8> = (0..CHUNK * 2 + 10).map(|i| (i % 251) as u8).collect();
        f.handle(&json!({"type": "file_put", "fid": "u1", "name": "../x.bin", "size": data.len(), "dir": d}), &tx);
        let ack: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(ack["type"], "file_ack");
        let path = PathBuf::from(ack["path"].as_str().unwrap());
        assert_eq!(path, dir.join("x.bin"));
        for (i, c) in data.chunks(CHUNK).enumerate() {
            f.handle(&json!({"type": "file_chunk", "fid": "u1", "off": i * CHUNK, "data": B64.encode(c)}), &tx);
            let a: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
            assert_eq!(a["off"].as_u64().unwrap() as usize, (i * CHUNK + c.len()));
        }
        f.handle(&json!({"type": "file_end", "fid": "u1"}), &tx);
        let done: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(done["type"], "file_done");
        assert_eq!(fs::read(&path).unwrap(), data);
        // 同名再上传得到新文件名
        f.handle(&json!({"type": "file_put", "fid": "u2", "name": "x.bin", "size": 1, "dir": d}), &tx);
        let ack: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert!(ack["path"].as_str().unwrap().ends_with("x (1).bin"));
        f.handle(&json!({"type": "file_cancel", "fid": "u2"}), &tx);
        assert!(!dir.join("x (1).bin").exists());

        // 下载：按确认推进，拼回原文件
        f.handle(&json!({"type": "file_get", "fid": "d1", "path": path.to_string_lossy()}), &tx);
        let mut got = Vec::new();
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        rt.block_on(async {
            loop {
                let m: serde_json::Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
                match m["type"].as_str().unwrap() {
                    "file_meta" => assert_eq!(m["size"].as_u64().unwrap() as usize, data.len()),
                    "file_data" => {
                        got.extend(B64.decode(m["data"].as_str().unwrap()).unwrap());
                        f.handle(&json!({"type": "file_ack", "fid": "d1", "off": got.len()}), &tx);
                        if m["eof"].as_bool().unwrap() {
                            break;
                        }
                    }
                    other => panic!("unexpected {other}"),
                }
            }
        });
        assert_eq!(got, data);
        // 列目录
        f.handle(&json!({"type": "fs_list", "rid": 1, "path": d}), &tx);
        let l: serde_json::Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert!(l["entries"].as_array().unwrap().iter().any(|e| e["name"] == "x.bin" && e["size"] == data.len()));
        fs::remove_dir_all(&dir).unwrap();
    }
}
