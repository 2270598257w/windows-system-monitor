//! 网络探测：公网 IP、无线信号、与百度的连接延时。
//!
//! 全部在后台线程里低频执行（每 5 秒一轮，公网 IP 每 60 秒刷新一次），
//! 结果写入共享的 [`NetProbe`]，面板渲染时读取，不会阻塞 UI。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Globalization::MultiByteToWideChar;

/// 一次探测结果。
#[derive(Debug, Clone, Default)]
pub struct NetProbe {
    pub public_ip: Option<String>,
    /// 无线信号描述，例如 `Wi-Fi 88% · MySSID`；没有无线网卡时为"有线"。
    pub wifi: Option<String>,
    pub baidu_ms: Option<f64>,
    pub baidu_error: Option<String>,
}

/// 启动探测线程。
pub fn spawn(shared: Arc<Mutex<NetProbe>>, running: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let mut public_ip: Option<String> = None;
        let mut wifi: Option<String> = None;
        let mut tick: u32 = 0;

        while running.load(Ordering::Relaxed) {
            if tick % 12 == 0 {
                if let Some(ip) = fetch_public_ip() {
                    public_ip = Some(ip);
                }
            }
            if tick % 4 == 0 {
                wifi = read_wifi();
            }
            let baidu_ms: Option<f64>;
            let baidu_error: Option<String>;
            match baidu_latency() {
                Ok(ms) => {
                    baidu_ms = Some(ms);
                    baidu_error = None;
                }
                Err(e) => {
                    baidu_ms = None;
                    baidu_error = Some(e);
                }
            }
            if let Ok(mut guard) = shared.lock() {
                guard.public_ip = public_ip.clone();
                guard.wifi = wifi.clone();
                guard.baidu_ms = baidu_ms;
                guard.baidu_error = baidu_error.clone();
            }

            tick = tick.wrapping_add(1);
            for _ in 0..50 {
                if !running.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    });
}

/// 依次尝试几个纯文本 IP 服务（HTTP，避免引入 TLS 依赖）。
fn fetch_public_ip() -> Option<String> {
    const HOSTS: [(&str, &str); 3] = [
        ("api.ipify.org", "/"),
        ("ifconfig.me", "/"),
        ("ipinfo.io", "/ip"),
    ];
    for (host, path) in HOSTS {
        if let Some(ip) = http_get_ip(host, path) {
            return Some(ip);
        }
    }
    None
}

fn http_get_ip(host: &str, path: &str) -> Option<String> {
    let addrs: Vec<SocketAddr> = (host, 80).to_socket_addrs().ok()?.collect();
    let mut stream = TcpStream::connect_timeout(addrs.first()?, Duration::from_secs(3)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    stream.set_write_timeout(Some(Duration::from_secs(3))).ok()?;
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: curl/8.0\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut buf: Vec<u8> = Vec::new();
    stream.take(8192).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let body = text.split("\r\n\r\n").nth(1).unwrap_or(&text);
    body.lines()
        .map(|l| l.trim())
        .find(|l| l.parse::<std::net::IpAddr>().is_ok())
        .map(|l| l.to_string())
}

/// 与 www.baidu.com:443 建立 TCP 连接并计时。
fn baidu_latency() -> Result<f64, String> {
    let addrs: Vec<SocketAddr> = ("www.baidu.com", 443)
        .to_socket_addrs()
        .map_err(|e| format!("解析失败: {e}"))?
        .collect();
    let mut last = String::new();
    for addr in addrs.iter().take(3) {
        let started = Instant::now();
        match TcpStream::connect_timeout(addr, Duration::from_millis(2000)) {
            Ok(_) => return Ok(started.elapsed().as_secs_f64() * 1000.0),
            Err(e) => last = e.to_string(),
        }
    }
    Err(if last.is_empty() {
        "无法连接".to_string()
    } else {
        "连接超时".to_string()
    })
}

/// 读取无线网卡状态与信号强度（`netsh wlan show interfaces`）。
fn read_wifi() -> Option<String> {
    let out = std::process::Command::new("netsh")
        .args(["wlan", "show", "interfaces"])
        .output()
        .ok()?;
    let text = decode_ansi(&out.stdout);

    let mut ssid: Option<String> = None;
    let mut signal: Option<u8> = None;
    let mut state: Option<String> = None;
    let mut name: Option<String> = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim().to_string();
        match key {
            "SSID" => ssid = Some(value),
            "信号" | "Signal" => signal = value.trim_end_matches('%').trim().parse::<u8>().ok(),
            "状态" | "State" => state = Some(value),
            "名称" | "Name" => name = Some(value),
            _ => {}
        }
    }

    match (signal, ssid, state) {
        (Some(sig), Some(ssid), _) => Some(format!("Wi-Fi {sig}% · {ssid}")),
        (Some(sig), None, _) => Some(format!("Wi-Fi {sig}%")),
        (None, _, Some(st)) => Some(format!("Wi-Fi {st}")),
        _ => {
            let _ = name;
            Some("有线 / 未检测到无线网卡".to_string())
        }
    }
}

/// 把 ANSI（GBK）字节解码为字符串；本身是合法 UTF-8 时直接返回。
fn decode_ansi(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_string();
    }
    unsafe {
        let n = MultiByteToWideChar(936, 0, bytes.as_ptr(), bytes.len() as i32, null_mut(), 0);
        if n <= 0 {
            return String::from_utf8_lossy(bytes).to_string();
        }
        let mut buf = vec![0u16; n as usize];
        MultiByteToWideChar(
            936,
            0,
            bytes.as_ptr(),
            bytes.len() as i32,
            buf.as_mut_ptr(),
            n,
        );
        String::from_utf16_lossy(&buf)
    }
}
