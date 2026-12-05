//! WebRTC 推流：str0m（sans-IO）+ OpenH264 软件编码。
//! 浏览器发起 offer（recvonly 视频），Agent 应答并推送 H.264 视频流。
//! 下一步：VideoToolbox / Media Foundation 硬件编码、TURN 中继。

use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Context;
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, UsageType};
use openh264::formats::{RgbaSliceU8, YUVBuffer};
use openh264::OpenH264API;
use str0m::change::{SdpAnswer, SdpOffer};
use str0m::format::Codec;
use str0m::media::{Frequency, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};

use crate::capture;
use crate::stats::StreamStats;

const MAX_WIDTH: u32 = 1920;

pub struct Params {
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// 服务端内置 STUN 地址，用于获取本机的公网映射地址（srflx 候选）
    pub stun: Option<SocketAddr>,
    /// 本路推流的统计（编码耗时、帧率、码率、RTT、丢包），由会话循环每秒汇总上报
    pub stats: Arc<StreamStats>,
}

/// 发一个 STUN Binding 请求，返回 XOR-MAPPED-ADDRESS（即 NAT 后的公网地址）。
fn stun_mapped(sock: &UdpSocket, server: SocketAddr) -> Option<SocketAddr> {
    const MAGIC: u32 = 0x2112A442;
    let mut req = [0u8; 20];
    req[0..2].copy_from_slice(&0x0001u16.to_be_bytes());
    req[4..8].copy_from_slice(&MAGIC.to_be_bytes());
    let tid: [u8; 12] = std::array::from_fn(|i| (Instant::now().elapsed().subsec_nanos() as usize + i * 31) as u8);
    req[8..20].copy_from_slice(&tid);
    let mut buf = [0u8; 512];
    for _ in 0..3 {
        sock.send_to(&req, server).ok()?;
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            let Ok((n, _)) = sock.recv_from(&mut buf) else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            let b = &buf[..n];
            if n < 20 || b[0..2] != [0x01, 0x01] || b[8..20] != tid {
                continue;
            }
            let mut off = 20;
            while off + 4 <= n {
                let t = u16::from_be_bytes([b[off], b[off + 1]]);
                let l = u16::from_be_bytes([b[off + 2], b[off + 3]]) as usize;
                let v = b.get(off + 4..off + 4 + l)?;
                if t == 0x0020 && l >= 8 && v[1] == 0x01 {
                    let port = u16::from_be_bytes([v[2], v[3]]) ^ (MAGIC >> 16) as u16;
                    let ip = u32::from_be_bytes([v[4], v[5], v[6], v[7]]) ^ MAGIC;
                    return Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port));
                }
                off += 4 + ((l + 3) & !3);
            }
        }
    }
    None
}

/// 枚举可用的本机 IPv4 地址：排除回环、链路本地，以及代理/VPN 软件常用的
/// 198.18.0.0/15 虚拟网段（Clash/Surge 等 TUN 模式），否则对端会拿到连不通的地址。
pub(crate) fn host_ips() -> Vec<IpAddr> {
    let mut ips: Vec<IpAddr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.ip() {
            IpAddr::V4(v)
                if !v.is_loopback()
                    && !v.is_link_local()
                    && !(v.octets()[0] == 198 && (v.octets()[1] & 0xFE) == 18)
                    && !v.is_unspecified() =>
            {
                Some(IpAddr::V4(v))
            }
            _ => None,
        })
        .collect();
    ips.sort();
    ips.dedup();
    if ips.is_empty() {
        ips.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    ips
}

/// 处理一个 offer：返回 answer，并在后台线程推流，直到 stop 或连接断开。
pub fn start(offer_json: &serde_json::Value, params: Params, stop: Arc<AtomicBool>) -> anyhow::Result<SdpAnswer> {
    let offer: SdpOffer = serde_json::from_value(offer_json.clone()).context("解析 SDP offer 失败")?;
    // 每秒产出一次 PeerStats/MediaEgressStats（RTT、丢包、选中的候选对），供状态面板使用
    let mut rtc = Rtc::builder().set_stats_interval(Some(Duration::from_secs(1))).build(Instant::now());

    // 每个网卡一个 UDP socket，各自作为 host 候选
    let mut sockets = Vec::new();
    for ip in host_ips() {
        match UdpSocket::bind(SocketAddr::new(ip, 0)) {
            Ok(s) => {
                let addr = s.local_addr()?;
                rtc.add_local_candidate(Candidate::host(addr, "udp")?);
                s.set_nonblocking(true)?;
                sockets.push(s);
            }
            Err(e) => eprintln!("绑定 {ip} 失败：{e}"),
        }
    }
    anyhow::ensure!(!sockets.is_empty(), "没有可用网卡");
    // 通过服务端 STUN 获取公网映射地址（跨 NAT 时供对端/TURN 中继连接）
    if let Some(server) = params.stun {
        for sock in &sockets {
            let base = sock.local_addr()?;
            if base.ip().is_ipv4() != server.ip().is_ipv4() {
                continue;
            }
            if let Some(mapped) = stun_mapped(sock, server) {
                if mapped != base {
                    match Candidate::server_reflexive(mapped, base, "udp") {
                        Ok(c) => {
                            rtc.add_local_candidate(c);
                            println!("公网映射地址 {mapped}（本地 {base}）");
                        }
                        Err(e) => eprintln!("添加 srflx 候选失败：{e}"),
                    }
                }
            }
        }
    }
    let answer = rtc.sdp_api().accept_offer(offer).context("接受 offer 失败")?;
    let addrs: Vec<String> = sockets.iter().filter_map(|s| s.local_addr().ok()).map(|a| a.to_string()).collect();
    println!("WebRTC 会话开始，本地候选 {}", addrs.join(", "));

    // 编码线程：采集 → 缩放 → H.264（Annex-B）
    let (frame_tx, frame_rx) = mpsc::sync_channel::<(Instant, Vec<u8>)>(2);
    let force_idr = Arc::new(AtomicBool::new(true));
    let stats = params.stats.clone();
    {
        let (stop, force_idr) = (stop.clone(), force_idr.clone());
        thread::spawn(move || {
            if let Err(e) = encode_loop(params, stop.clone(), force_idr, frame_tx) {
                eprintln!("编码线程退出：{e:#}");
                stop.store(true, Ordering::Relaxed);
            }
        });
    }

    thread::spawn(move || {
        if let Err(e) = rtc_loop(rtc, sockets, frame_rx, force_idr, stop.clone(), &stats) {
            eprintln!("WebRTC 会话错误：{e:#}");
        }
        stop.store(true, Ordering::Relaxed);
        stats.set_connected(false);
        println!("WebRTC 会话结束");
    });
    Ok(answer)
}

fn encode_loop(
    p: Params,
    stop: Arc<AtomicBool>,
    force_idr: Arc<AtomicBool>,
    tx: mpsc::SyncSender<(Instant, Vec<u8>)>,
) -> anyhow::Result<()> {
    let cfg = EncoderConfig::new()
        .bitrate(BitRate::from_bps(p.bitrate_kbps * 1000))
        .max_frame_rate(FrameRate::from_hz(p.fps as f32))
        .usage_type(UsageType::ScreenContentRealTime)
        .skip_frames(true);
    let mut enc = Encoder::with_api_config(OpenH264API::from_source(), cfg)?;
    let mut cap = capture::open()?;
    let interval = Duration::from_millis(1000 / p.fps.max(1) as u64);
    let mut size: Option<(u32, u32)> = None;
    let mut cur = capture::selected();
    // 静止时每秒仍编码一帧（P 帧几乎为 0 字节），让浏览器统计与连接保持活跃
    let mut still = capture::Still::new(Duration::from_secs(1));

    while !stop.load(Ordering::Relaxed) {
        let t0 = Instant::now();
        // 控制端切换了显示器：重新打开采集器（分辨率变化会触发关键帧）
        if capture::selected() != cur {
            cur = capture::selected();
            match capture::open() {
                Ok(c) => cap = c,
                Err(e) => eprintln!("切换显示器失败：{e:#}"),
            }
        }
        let mut img = match cap.capture() {
            Ok(i) => i,
            Err(e) => {
                eprintln!("采集失败：{e:#}");
                thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        // 画面没变：跳过缩放与编码（需要关键帧时除外）
        if still.skip(&img, force_idr.load(Ordering::Relaxed)) {
            if let Some(rest) = still.interval(interval).checked_sub(t0.elapsed()) {
                thread::sleep(rest);
            }
            continue;
        }
        // Retina 等高分屏先缩放，软件编码才跟得上
        if img.width() > MAX_WIDTH {
            let h = img.height() * MAX_WIDTH / img.width();
            img = image::imageops::resize(&img, MAX_WIDTH, h, image::imageops::FilterType::Triangle);
        }
        // H.264 要求宽高为偶数
        let (w, h) = (img.width() & !1, img.height() & !1);
        if (w, h) != (img.width(), img.height()) {
            img = image::imageops::crop_imm(&img, 0, 0, w, h).to_image();
        }
        if size != Some((w, h)) {
            size = Some((w, h));
            force_idr.store(true, Ordering::Relaxed);
        }
        let yuv = YUVBuffer::from_rgb_source(RgbaSliceU8::new(img.as_raw(), (w as usize, h as usize)));
        if force_idr.swap(false, Ordering::Relaxed) {
            enc.force_intra_frame();
        }
        let t_enc = Instant::now();
        let bits = enc.encode(&yuv)?.to_vec();
        if !bits.is_empty() {
            p.stats.frame(bits.len(), t_enc - t0, t_enc.elapsed(), w, h);
            match tx.try_send((Instant::now(), bits)) {
                Err(mpsc::TrySendError::Disconnected(_)) => break,
                Err(mpsc::TrySendError::Full(_)) => force_idr.store(true, Ordering::Relaxed), // 丢帧后补关键帧
                Ok(()) => {}
            }
        }
        if let Some(rest) = interval.checked_sub(t0.elapsed()) {
            thread::sleep(rest);
        }
    }
    Ok(())
}

/// 选 H.264 payload：优先 packetization-mode=1 的 Constrained Baseline（与 OpenH264 输出匹配）。
fn pick_h264_pt(rtc: &mut Rtc, mid: Mid) -> Option<Pt> {
    let w = rtc.writer(mid)?;
    let mut best: Option<(u8, Pt)> = None;
    for p in w.payload_params() {
        let s = p.spec();
        if s.codec != Codec::H264 {
            continue;
        }
        let mut score = 1;
        if s.format.packetization_mode == Some(1) {
            score += 2;
        }
        if matches!(s.format.profile_level_id.map(|v| v >> 8), Some(0x42e0) | Some(0x4200)) {
            score += 1;
        }
        if best.map_or(true, |(b, _)| score > b) {
            best = Some((score, p.pt()));
        }
    }
    best.map(|(_, pt)| pt)
}

fn rtc_loop(
    mut rtc: Rtc,
    sockets: Vec<UdpSocket>,
    frames: mpsc::Receiver<(Instant, Vec<u8>)>,
    force_idr: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    stats: &StreamStats,
) -> anyhow::Result<()> {
    let locals: Vec<SocketAddr> = sockets.iter().map(|s| s.local_addr()).collect::<Result<_, _>>()?;
    let mut buf = vec![0u8; 2000];
    let mut video: Option<(Mid, Pt)> = None;
    let start = Instant::now();
    let mut connected = false;

    loop {
        if stop.load(Ordering::Relaxed) {
            rtc.disconnect();
            return Ok(());
        }
        // 20 秒内没连上就放弃（浏览器会回退到 JPEG）
        if !connected && start.elapsed() > Duration::from_secs(20) {
            anyhow::bail!("ICE 连接超时");
        }

        // 1) 先把 str0m 的输出处理完
        let timeout = loop {
            match rtc.poll_output()? {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    if let Some(i) = locals.iter().position(|a| *a == t.source) {
                        let _ = sockets[i].send_to(&t.contents, t.destination);
                    }
                }
                Output::Event(ev) => match ev {
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => return Ok(()),
                    Event::Connected => {
                        connected = true;
                        stats.set_connected(true);
                        println!("WebRTC 已连接");
                    }
                    Event::MediaAdded(m) if m.kind == MediaKind::Video => {
                        if let Some(pt) = pick_h264_pt(&mut rtc, m.mid) {
                            video = Some((m.mid, pt));
                        } else {
                            anyhow::bail!("浏览器不支持 H.264");
                        }
                    }
                    Event::KeyframeRequest(_) => force_idr.store(true, Ordering::Relaxed),
                    Event::PeerStats(s) => {
                        let pair = s.selected_candidate_pair.as_ref();
                        let rtt = s.rtt.or_else(|| pair.and_then(|p| p.current_round_trip_time));
                        stats.net(rtt, s.egress_loss_fraction, pair.map(|p| p.local.addr), pair.map(|p| p.remote.addr));
                    }
                    // 接收端报告（RR）里的丢包率、RTT 比 PeerStats 的估计更准
                    Event::MediaEgressStats(s) => stats.net(s.rtt, s.loss, None, None),
                    _ => {}
                },
            }
        };

        // 2) 推送已编码的帧
        while let Ok((at, data)) = frames.try_recv() {
            if let (true, Some((mid, pt))) = (connected, video) {
                let ticks = (at - start).as_micros() as u64 * 9 / 100; // 90kHz
                if let Some(w) = rtc.writer(mid) {
                    if let Err(e) = w.write(pt, at, MediaTime::new(ticks, Frequency::NINETY_KHZ), data) {
                        eprintln!("写入视频失败：{e}");
                    }
                }
            }
        }

        // 3) 轮询所有 socket；都没数据就短暂休眠（最多 2ms，保证出帧及时）
        let mut got = false;
        for (i, sock) in sockets.iter().enumerate() {
            loop {
                match sock.recv_from(&mut buf) {
                    Ok((n, source)) => {
                        got = true;
                        rtc.handle_input(Input::Receive(
                            Instant::now(),
                            Receive {
                                proto: Protocol::Udp,
                                source,
                                destination: locals[i],
                                contents: buf[..n].try_into()?,
                            },
                        ))?;
                    }
                    Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => break,
                    Err(e) if e.kind() == ErrorKind::ConnectionReset => break, // Windows ICMP 不可达
                    Err(e) => return Err(e.into()),
                }
            }
        }
        if !got {
            let wait = timeout
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(2));
            if !wait.is_zero() {
                thread::sleep(wait);
            }
        }
        let input = Input::Timeout(Instant::now());
        rtc.handle_input(input)?;
    }
}
