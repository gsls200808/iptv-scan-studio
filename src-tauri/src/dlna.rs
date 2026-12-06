use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::scan::validate::DEFAULT_UA;

const SSDP_ADDR: &str = "239.255.255.250:1900";
const SEARCH_TARGET: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";
const AV_SERVICE: &str = "urn:schemas-upnp-org:service:AVTransport:1";

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DlnaDevice {
    pub name: String,
    pub ip: String,
    pub location: String,
    pub control_url: String,
}

#[derive(Serialize)]
pub struct PushResult {
    pub mode: String,
    pub play_url: String,
}

// ---------- 通用小工具 ----------

fn b64_encode(input: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(input.len() * 4 / 3 + 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(A[((n >> 18) & 63) as usize] as char);
        out.push(A[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(A[((n >> 6) & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(A[(n & 63) as usize] as char);
        }
    }
    out
}

fn b64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'-' | b'+' => Some(62),
            b'_' | b'/' => Some(63),
            _ => None,
        }
    }
    let mut codes = Vec::with_capacity(s.len());
    for c in s.bytes() {
        if c == b'=' {
            continue;
        }
        codes.push(val(c)?);
    }
    let mut out = Vec::with_capacity(codes.len() * 3 / 4 + 3);
    for chunk in codes.chunks(4) {
        if chunk.len() < 2 {
            return None;
        }
        let n = (chunk[0] << 18)
            | (chunk.get(1).copied().unwrap_or(0) << 12)
            | (chunk.get(2).copied().unwrap_or(0) << 6)
            | chunk.get(3).copied().unwrap_or(0);
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn header_value(msg: &str, key: &str) -> Option<String> {
    msg.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        if k.trim().eq_ignore_ascii_case(key) {
            Some(v.trim().to_string())
        } else {
            None
        }
    })
}

fn tag_text(xml: &str, tag: &str) -> Option<String> {
    let re = Regex::new(&format!("(?is)<{tag}[^>]*>(.*?)</{tag}>")).ok()?;
    re.captures(xml)
        .map(|c| c[1].trim().to_string())
        .filter(|s| !s.is_empty())
}

fn url_origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let host = rest.split('/').next()?;
    Some(format!("{scheme}://{host}"))
}

/// 把相对地址按 playlist 地址补全为绝对地址。
fn resolve_url(base: &str, rel: &str) -> String {
    if rel.starts_with("http://") || rel.starts_with("https://") {
        return rel.to_string();
    }
    let (scheme, rest) = match base.split_once("://") {
        Some(v) => v,
        None => return rel.to_string(),
    };
    if let Some(stripped) = rel.strip_prefix("//") {
        return format!("{scheme}://{stripped}");
    }
    let authority = rest.split('/').next().unwrap_or("");
    if rel.starts_with('/') {
        return format!("{scheme}://{authority}{rel}");
    }
    let path = rest.split('?').next().unwrap_or(rest);
    let dir = match path.rfind('/') {
        Some(i) => &path[..=i],
        None => "/",
    };
    format!("{scheme}://{authority}{dir}{rel}")
}

// ---------- SSDP 发现 ----------

fn local_ipv4s() -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    if let Ok(ifaces) = if_addrs::get_if_addrs() {
        for it in ifaces {
            if it.is_loopback() {
                continue;
            }
            if let IpAddr::V4(v4) = it.ip() {
                if v4.is_unspecified() || v4.is_link_local() {
                    continue;
                }
                out.push(v4);
            }
        }
    }
    out
}

fn ssdp_search(timeout: Duration) -> Vec<String> {
    let msg = format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: {SSDP_ADDR}\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: {SEARCH_TARGET}\r\n\r\n"
    );
    let target: std::net::SocketAddr = match SSDP_ADDR.parse() {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };

    let mut sockets = Vec::new();
    // 逐网卡发送，避免多网卡时只走默认路由
    for ip in local_ipv4s() {
        if let Ok(s) = UdpSocket::bind((ip, 0)) {
            let _ = s.set_multicast_ttl_v4(2);
            let _ = s.set_multicast_loop_v4(true);
            let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
            let _ = s.send_to(msg.as_bytes(), target);
            sockets.push(s);
        }
    }
    if sockets.is_empty() {
        if let Ok(s) = UdpSocket::bind(("0.0.0.0", 0)) {
            let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
            let _ = s.send_to(msg.as_bytes(), target);
            sockets.push(s);
        }
    }

    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 4096];
    let mut found: Vec<String> = Vec::new();
    while Instant::now() < deadline {
        for s in &sockets {
            match s.recv_from(&mut buf) {
                Ok((n, _)) => {
                    let text = String::from_utf8_lossy(&buf[..n]).to_string();
                    if let Some(loc) = header_value(&text, "location") {
                        if !found.iter().any(|f| f.eq_ignore_ascii_case(&loc)) {
                            found.push(loc);
                        }
                    }
                }
                Err(_) => continue,
            }
        }
    }
    found
}

async fn parse_device(location: String) -> Option<DlnaDevice> {
    let client = reqwest::Client::builder()
        .user_agent(DEFAULT_UA)
        .timeout(Duration::from_secs(5))
        .danger_accept_invalid_certs(true)
        .build()
        .ok()?;
    let xml = client.get(&location).send().await.ok()?.text().await.ok()?;
    let name = tag_text(&xml, "friendlyName").unwrap_or_else(|| "DLNA 设备".to_string());

    let re = Regex::new("(?is)<service>(.*?)</service>").ok()?;
    let mut control = None;
    for cap in re.captures_iter(&xml) {
        let block = &cap[1];
        if !block.contains("AVTransport") {
            continue;
        }
        if let Some(u) = tag_text(block, "controlURL") {
            control = Some(if u.starts_with("http://") || u.starts_with("https://") {
                u.clone()
            } else {
                let origin = url_origin(&location).unwrap_or_default();
                if u.starts_with('/') {
                    format!("{origin}{u}")
                } else {
                    format!("{origin}/{u}")
                }
            });
            break;
        }
    }
    let control_url = control?;
    let ip = location
        .split_once("://")
        .and_then(|(_, rest)| rest.split('/').next())
        .and_then(|host| host.split(':').next())
        .unwrap_or_default()
        .to_string();

    Some(DlnaDevice {
        name,
        ip,
        location,
        control_url,
    })
}

pub async fn discover(timeout: Duration) -> Vec<DlnaDevice> {
    let locations = match tokio::task::spawn_blocking(move || ssdp_search(timeout)).await {
        Ok(v) => v,
        Err(_) => Vec::new(),
    };
    let mut devices = Vec::new();
    for loc in locations {
        if let Some(d) = parse_device(loc).await {
            devices.push(d);
        }
    }
    devices
}

// ---------- SOAP 控制 ----------

async fn soap(device: &DlnaDevice, action: &str, body: &str) -> Result<()> {
    let client = reqwest::Client::builder()
        .user_agent(DEFAULT_UA)
        .timeout(Duration::from_secs(8))
        .danger_accept_invalid_certs(true)
        .build()?;
    let resp = client
        .post(&device.control_url)
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .header(
            "SOAPACTION",
            format!("\"{AV_SERVICE}#{action}\""),
        )
        .body(body.to_string())
        .send()
        .await
        .with_context(|| format!("调用 {} 失败", action))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let brief: String = text.chars().take(200).collect();
        return Err(anyhow!("{action} 返回 HTTP {code}: {brief}"));
    }
    Ok(())
}

fn envelope(action: &str, inner: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body><u:{action} xmlns:u=\"{AV_SERVICE}\">{inner}</u:{action}></s:Body></s:Envelope>"
    )
}

fn didl(play_url: &str, title: &str) -> String {
    format!(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\">\
         <item id=\"0\" parentID=\"-1\" restricted=\"1\"><dc:title>{}</dc:title>\
         <upnp:class>object.item.videoItem</upnp:class>\
         <res protocolInfo=\"http-get:*:video/*:*\">{}</res></item></DIDL-Lite>",
        xml_escape(title),
        xml_escape(play_url)
    )
}

/// 选择能到达电视网卡的本地 IPv4 地址。
fn local_ip_for(device_ip: &str) -> Option<Ipv4Addr> {
    let target = if device_ip.trim().is_empty() {
        "223.5.5.5:80".to_string()
    } else {
        format!("{device_ip}:1900")
    };
    let socket = UdpSocket::bind(("0.0.0.0", 0)).ok()?;
    socket.connect(target).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(v4) => Some(v4),
        _ => None,
    }
}

pub async fn push(
    url: &str,
    mode: &str,
    device: &DlnaDevice,
    title: &str,
) -> Result<PushResult, String> {
    if device.control_url.is_empty() {
        return Err("设备缺少 AVTransport 控制地址".to_string());
    }
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("rtp://") || lower.starts_with("udp://") || lower.starts_with("igmp://") {
        return Err("组播地址无法投屏：DLNA 电视端无法加入组播".to_string());
    }
    if mode == "relay" && !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err("中转模式仅支持 http(s) 单播源".to_string());
    }
    let play_url = if mode == "relay" {
        let port = ensure_proxy().await.map_err(|e| e.to_string())?;
        let ip = local_ip_for(&device.ip).unwrap_or(Ipv4Addr::new(127, 0, 0, 1));
        format!("http://{ip}:{port}/p/{}", b64_encode(url.as_bytes()))
    } else {
        url.to_string()
    };

    let uri_body = envelope(
        "SetAVTransportURI",
        &format!(
            "<InstanceID>0</InstanceID><CurrentURI>{}</CurrentURI><CurrentURIMetaData>{}</CurrentURIMetaData>",
            xml_escape(&play_url),
            xml_escape(&didl(&play_url, title))
        ),
    );
    soap(device, "SetAVTransportURI", &uri_body)
        .await
        .map_err(|e| e.to_string())?;

    let play_body = envelope(
        "Play",
        "<InstanceID>0</InstanceID><Speed>1</Speed>",
    );
    soap(device, "Play", &play_body)
        .await
        .map_err(|e| e.to_string())?;

    Ok(PushResult {
        mode: mode.to_string(),
        play_url,
    })
}

// ---------- 本地中转服务 ----------

static PROXY_PORT: OnceLock<u16> = OnceLock::new();

pub async fn ensure_proxy() -> Result<u16> {
    if let Some(p) = PROXY_PORT.get() {
        return Ok(*p);
    }
    let listener = TcpListener::bind(("0.0.0.0", 0)).await?;
    let port = listener.local_addr()?.port();
    let _ = PROXY_PORT.set(port);
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    tokio::spawn(async move {
                        let _ = handle_conn(stream).await;
                    });
                }
                Err(_) => break,
            }
        }
    });
    Ok(port)
}

fn proxy_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(DEFAULT_UA)
            .connect_timeout(Duration::from_secs(8))
            .danger_accept_invalid_certs(true)
            .redirect(reqwest::redirect::Policy::limited(8))
            .build()
            .expect("proxy client")
    })
}

async fn respond(
    s: &mut TcpStream,
    code: u16,
    content_type: &str,
    body: &str,
) -> Result<()> {
    let head = format!(
        "HTTP/1.1 {code} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\n\r\n",
        if code == 200 { "OK" } else { "Error" },
        body.as_bytes().len()
    );
    s.write_all(head.as_bytes()).await?;
    s.write_all(body.as_bytes()).await?;
    let _ = s.shutdown().await;
    Ok(())
}

async fn handle_conn(mut s: TcpStream) -> Result<()> {
    let _ = s.set_nodelay(true);
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    loop {
        let n = s.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 16384 {
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf).to_string();
    let mut lines = head.lines();
    let first = lines.next().unwrap_or_default();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let raw_path = parts.next().unwrap_or("/").to_string();
    let path = raw_path.split('?').next().unwrap_or("/").to_string();

    let mut range: Option<String> = None;
    let mut host: Option<String> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            if key.eq_ignore_ascii_case("range") {
                range = Some(v.trim().to_string());
            } else if key.eq_ignore_ascii_case("host") {
                host = Some(v.trim().to_string());
            }
        }
    }

    let (kind, token) = match path.trim_start_matches('/').split_once('/') {
        Some((k, t)) => (k.to_string(), t.to_string()),
        None => {
            respond(&mut s, 404, "text/plain", "bad path").await?;
            return Ok(());
        }
    };
    let upstream = match b64_decode(&token) {
        Some(v) => String::from_utf8_lossy(&v).to_string(),
        None => {
            respond(&mut s, 400, "text/plain", "bad token").await?;
            return Ok(());
        }
    };

    let mut req = proxy_client().get(&upstream);
    if let Some(r) = range {
        req = req.header(reqwest::header::RANGE, r);
    }
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            respond(&mut s, 502, "text/plain", &format!("upstream: {e}")).await?;
            return Ok(());
        }
    };

    let status = resp.status();
    let code = status.as_u16();
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let lower_ct = ct.to_ascii_lowercase();
    let lower_url = upstream.to_ascii_lowercase();
    let looks_playlist = lower_ct.contains("mpegurl")
        || lower_ct.contains("x-mpegurl")
        || lower_url.contains(".m3u8")
        || lower_url.contains("m3u");

    if kind == "p" && looks_playlist && code < 300 {
        let bytes = resp.bytes().await.unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes).to_string();
        if text.trim_start().starts_with("#EXTM3U") {
            let base = match host {
                Some(h) => format!("http://{h}"),
                None => format!(
                    "http://127.0.0.1:{}",
                    PROXY_PORT.get().copied().unwrap_or(0)
                ),
            };
            let rewritten = rewrite_playlist(&text, &upstream, &base);
            respond(&mut s, 200, "application/vnd.apple.mpegurl", &rewritten).await?;
        } else {
            respond(&mut s, 200, "application/octet-stream", &text).await?;
        }
        return Ok(());
    }

    // 直通流或非 HLS 内容
    let mut head_out = format!(
        "HTTP/1.1 {code} {}\r\nContent-Type: {}\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\n",
        if code == 206 { "Partial Content" } else { "OK" },
        if ct.is_empty() { "application/octet-stream" } else { &ct }
    );
    if let Some(v) = resp
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
    {
        head_out.push_str(&format!("Content-Range: {v}\r\n"));
    }
    if let Some(v) = resp
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
    {
        head_out.push_str(&format!("Content-Length: {v}\r\n"));
    }
    head_out.push_str("\r\n");
    s.write_all(head_out.as_bytes()).await?;
    if method == "HEAD" {
        let _ = s.shutdown().await;
        return Ok(());
    }

    let mut resp = resp;
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if s.write_all(&chunk).await.is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }
    let _ = s.shutdown().await;
    Ok(())
}

fn rewrite_playlist(body: &str, upstream: &str, base: &str) -> String {
    let mut out = String::with_capacity(body.len() + 512);
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            out.push('\n');
            continue;
        }
        if trimmed.starts_with('#') {
            out.push_str(&rewrite_attrs(trimmed, upstream, base));
            out.push('\n');
        } else {
            let abs = resolve_url(upstream, trimmed);
            out.push_str(base);
            out.push_str("/d/");
            out.push_str(&b64_encode(abs.as_bytes()));
            out.push('\n');
        }
    }
    out
}

fn rewrite_attrs(line: &str, upstream: &str, base: &str) -> String {
    let mut out = String::with_capacity(line.len() + 128);
    let mut rest = line;
    while let Some(i) = rest.find("URI=\"") {
        out.push_str(&rest[..i + 5]);
        let after = &rest[i + 5..];
        let end = after.find('"').unwrap_or(after.len());
        let abs = resolve_url(upstream, &after[..end]);
        out.push_str(base);
        out.push_str("/d/");
        out.push_str(&b64_encode(abs.as_bytes()));
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}
