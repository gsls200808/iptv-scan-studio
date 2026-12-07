use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::scan::validate::DEFAULT_UA;

const SSDP_ADDR: &str = "239.255.255.250:1900";
const SEARCH_TARGET: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";
const DLNA_DEVICE_TYPE: &str = "urn:schemas-dlna-org:device:MediaRenderer:1";
const AV_SERVICE: &str = "urn:schemas-upnp-org:service:AVTransport:1";
const DIAL_SERVICE: &str = "urn:dial-multiscreen-org:service:dial:1";
const DIAL_DEVICE_TYPE: &str = "urn:dial-multiscreen-org:device:dial:1";

// ---------- 发现诊断 ----------

#[derive(Serialize, Clone)]
pub struct DlnaDiag {
    pub at: u64,
    pub kind: String,
    pub detail: String,
}

fn diag_store() -> &'static Mutex<VecDeque<DlnaDiag>> {
    static DIAG: OnceLock<Mutex<VecDeque<DlnaDiag>>> = OnceLock::new();
    DIAG.get_or_init(|| Mutex::new(VecDeque::with_capacity(80)))
}

/// 供界面显示最近收到的 M-SEARCH / HTTP 请求，用于定位手机端协议差异。
pub fn diagnostics() -> Vec<DlnaDiag> {
    diag_store()
        .lock()
        .map(|g| g.iter().rev().cloned().collect())
        .unwrap_or_default()
}

fn push_diag(kind: &str, detail: impl Into<String>) {
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut g) = diag_store().lock() {
        g.push_back(DlnaDiag {
            at,
            kind: kind.to_string(),
            detail: detail.into(),
        });
        while g.len() > 80 {
            g.pop_front();
        }
    }
}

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

/// 判断设备描述地址是否指回本机（用于过滤自己的接收端）。
fn location_is_local(loc: &str) -> bool {
    let host = loc
        .split_once("://")
        .and_then(|(_, rest)| rest.split('/').next())
        .and_then(|h| h.split(':').next())
        .unwrap_or("");
    if host.is_empty() {
        return false;
    }
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    local_ipv4s().iter().any(|ip| ip.to_string() == host)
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
        // 本机的接收端也会应答 M-SEARCH，别把自己列进电视列表
        if loc.contains("/dlna/description.xml") && location_is_local(&loc) {
            continue;
        }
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

/// 优先选与手机同子网的网卡，避免多网卡/VPN 时 LOCATION 指向不可达地址。
fn local_ip_for_peer(from: IpAddr) -> Option<Ipv4Addr> {
    let route_ip = local_ip_for(&from.to_string()).or_else(default_local_ip);
    if let IpAddr::V4(peer) = from {
        let same_subnet: Vec<Ipv4Addr> = local_ipv4s()
            .into_iter()
            .filter(|ip| (u32::from(*ip) & 0xffff_ff00) == (u32::from(peer) & 0xffff_ff00))
            .collect();
        if let Some(chosen) = same_subnet
            .iter()
            .find(|ip| Some(**ip) == route_ip)
            .or_else(|| same_subnet.first())
        {
            return Some(*chosen);
        }
    }
    route_ip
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
        let port = ensure_server().await.map_err(|e| e.to_string())?;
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

static SERVER_PORT: OnceLock<u16> = OnceLock::new();

/// 启动本地伪 DLNA 服务（推流记录 + 中转）。优先使用 18080-18094 固定端口，方便电视长期订阅。
pub async fn ensure_server() -> Result<u16> {
    if let Some(p) = SERVER_PORT.get() {
        return Ok(*p);
    }
    let mut bound = None;
    for port in 18080u16..18095 {
        if let Ok(l) = TcpListener::bind(("0.0.0.0", port)).await {
            bound = Some((l, port));
            break;
        }
    }
    let (listener, port) = match bound {
        Some(v) => v,
        None => {
            let l = TcpListener::bind(("0.0.0.0", 0)).await?;
            let p = l.local_addr()?.port();
            (l, p)
        }
    };
    let _ = SERVER_PORT.set(port);
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, addr)) => {
                    // peer 用于记录「被哪台手机投屏」
                    let peer = addr.ip().to_string();
                    tokio::spawn(async move {
                        let _ = handle_conn(stream, peer).await;
                    });
                }
                Err(_) => break,
            }
        }
    });
    Ok(port)
}

pub fn server_port() -> Option<u16> {
    SERVER_PORT.get().copied()
}

/// 本机在默认路由上的 IPv4 地址。
pub fn default_local_ip() -> Option<Ipv4Addr> {
    local_ip_for("")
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

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        _ => "OK",
    }
}

async fn respond(
    s: &mut TcpStream,
    code: u16,
    content_type: &str,
    body: &str,
) -> Result<()> {
    let head = format!(
        "HTTP/1.1 {code} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\n\r\n",
        reason(code),
        body.as_bytes().len()
    );
    s.write_all(head.as_bytes()).await?;
    s.write_all(body.as_bytes()).await?;
    let _ = s.shutdown().await;
    Ok(())
}

async fn respond_bytes(
    s: &mut TcpStream,
    code: u16,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let head = format!(
        "HTTP/1.1 {code} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\n\r\n",
        reason(code),
        body.len()
    );
    s.write_all(head.as_bytes()).await?;
    s.write_all(body).await?;
    let _ = s.shutdown().await;
    Ok(())
}

async fn handle_conn(mut s: TcpStream, peer: String) -> Result<()> {
    let _ = s.set_nodelay(true);
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let head_end = loop {
        let n = s.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        if buf.len() > 16384 {
            break buf.len();
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end.min(buf.len())]).to_string();
    let mut body: Vec<u8> = if head_end + 4 <= buf.len() {
        buf[head_end + 4..].to_vec()
    } else {
        Vec::new()
    };
    let content_length = header_value(&head, "content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    while body.len() < content_length {
        match s.read(&mut tmp).await {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&tmp[..n]),
        }
    }
    let body_text = String::from_utf8_lossy(&body).to_string();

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

    if path == "/m3u" || path == "/playlist.m3u" || path == "/live.m3u" {
        let body = crate::castlog::to_m3u(&crate::castlog::entries());
        respond(&mut s, 200, "audio/x-mpegurl", &body).await?;
        return Ok(());
    }

    // DIAL 接收端：手机投屏发现与应用启动（学习强国等 App 使用）
    if path.starts_with("/dial/") {
        return handle_dial(
            &mut s,
            &method,
            &path,
            &raw_path,
            &body_text,
            host.as_deref(),
            &peer,
        )
        .await;
    }

    // DLNA 接收端：设备描述、服务描述与 SOAP 控制端点
    if path == "/dlna/description.xml" || path.starts_with("/dlna/") {
        return handle_dlna(&mut s, &method, &path, &head, &body_text, host.as_deref(), &peer)
            .await;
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
                    server_port().unwrap_or(0)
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

// ---------- 接收投屏（DLNA MediaRenderer） ----------

const CM_SERVICE: &str = "urn:schemas-upnp-org:service:ConnectionManager:1";
const RC_SERVICE: &str = "urn:schemas-upnp-org:service:RenderingControl:1";
const RENDERER_DEVICE_TYPE: &str = SEARCH_TARGET;
const RENDERER_UDN: &str = "uuid:9d0b6d2a-1c4e-4ec1-9a53-1f7ac0de0001";
const RENDERER_NAME: &str = "IPTV Scan Studio 投屏接收";
const SSDP_GROUP: [u8; 4] = [239, 255, 255, 250];

static SSDP_READY: AtomicBool = AtomicBool::new(false);

/// 手机投屏过来的播放状态，供 GetTransportInfo 等动作查询。
struct RenderState {
    transport: String,
    uri: String,
    title: String,
    volume: u32,
    muted: bool,
    position: u64,
}

fn render_state() -> &'static Mutex<RenderState> {
    static STATE: OnceLock<Mutex<RenderState>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(RenderState {
            transport: "STOPPED".to_string(),
            uri: String::new(),
            title: String::new(),
            volume: 60,
            muted: false,
            position: 0,
        })
    })
}

/// 手机端 DLNA 列表里显示的名字。
pub fn renderer_name() -> &'static str {
    RENDERER_NAME
}

/// SSDP 是否已在本机 1900 端口监听（监听失败时手机侧搜不到本机）。
pub fn renderer_ready() -> bool {
    SSDP_READY.load(Ordering::Relaxed)
}

fn usn_for(nt: &str) -> String {
    if nt == RENDERER_UDN {
        RENDERER_UDN.to_string()
    } else {
        format!("{RENDERER_UDN}::{nt}")
    }
}

fn renderer_socket() -> Option<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).ok()?;
    // Windows 的 SSDP Discovery 服务常占用 1900，必须开启地址复用才能共存
    sock.set_reuse_address(true).ok()?;
    let addr: SocketAddr = "0.0.0.0:1900".parse().ok()?;
    sock.bind(&addr.into()).ok()?;
    let group = Ipv4Addr::from(SSDP_GROUP);
    for ip in local_ipv4s() {
        let _ = sock.join_multicast_v4(&group, &ip);
    }
    let _ = sock.join_multicast_v4(&group, &Ipv4Addr::UNSPECIFIED);
    sock.set_read_timeout(Some(Duration::from_millis(400))).ok()?;
    Some(sock.into())
}

fn ssdp_reply(ip: Ipv4Addr, port: u16, st: &str) -> String {
    let location = if st == DIAL_SERVICE || st == DIAL_DEVICE_TYPE {
        format!("http://{ip}:{port}/dial/device.xml")
    } else {
        format!("http://{ip}:{port}/dlna/description.xml")
    };
    format!(
        "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=1800\r\nEXT:\r\n\
         LOCATION: {location}\r\n\
         SERVER: Windows/10.0 UPnP/1.0 IPTVScan/1.0\r\n\
         ST: {st}\r\nUSN: {}\r\nBOOTID.UPNP.ORG: 1\r\nCONFIGID.UPNP.ORG: 1\r\n\r\n",
        usn_for(st)
    )
}

/// 去掉 ST 末尾通配符和版本号，兼容 MediaRenderer:2 / :* 等写法。
fn st_family(st: &str) -> String {
    let s = st.trim().trim_end_matches('*').trim_end_matches(':');
    if let Some((base, last)) = s.rsplit_once(':') {
        if !last.is_empty() && last.chars().all(|c| c.is_ascii_digit()) {
            return base.to_string();
        }
    }
    s.to_string()
}

/// 把手机发来的 ST 归一化到本接收端真正实现的类型；None 表示不支持。
fn canonical_st(st: &str) -> Option<&'static str> {
    let s = st.trim();
    if s.eq_ignore_ascii_case("ssdp:all") {
        return Some("ssdp:all");
    }
    if s.eq_ignore_ascii_case(RENDERER_UDN) {
        return Some(RENDERER_UDN);
    }
    if s.eq_ignore_ascii_case("upnp:rootdevice") {
        return Some("upnp:rootdevice");
    }
    let family = st_family(s);
    let upnp_renderer = st_family(RENDERER_DEVICE_TYPE);
    let dlna_renderer = st_family(DLNA_DEVICE_TYPE);
    if family.eq_ignore_ascii_case(&upnp_renderer)
        || family.eq_ignore_ascii_case(&dlna_renderer)
        || family.eq_ignore_ascii_case("urn:schemas-dlna-org:device-1-0")
    {
        return Some(RENDERER_DEVICE_TYPE);
    }
    let dial_family = st_family(DIAL_SERVICE);
    if family.eq_ignore_ascii_case(&dial_family)
        || family.eq_ignore_ascii_case(&st_family(DIAL_DEVICE_TYPE))
    {
        return Some(DIAL_SERVICE);
    }
    for (service, base) in [
        (AV_SERVICE, st_family(AV_SERVICE)),
        (CM_SERVICE, st_family(CM_SERVICE)),
        (RC_SERVICE, st_family(RC_SERVICE)),
    ] {
        if family.eq_ignore_ascii_case(&base) {
            return Some(service);
        }
    }
    None
}

fn search_replies(req: &str, port: u16, from: &IpAddr) -> Vec<String> {
    let Some(st) = header_value(req, "st") else {
        push_diag("m-search", format!("{from} 缺少 ST，忽略"));
        return Vec::new();
    };
    let st = st.trim().to_string();
    let Some(ip) = local_ip_for_peer(*from) else {
        push_diag("m-search", format!("ST={st} from={from} 无法确定本地 IP"));
        return Vec::new();
    };
    if st.eq_ignore_ascii_case("ssdp:all") {
        let replies: Vec<String> = [
            RENDERER_UDN,
            "upnp:rootdevice",
            RENDERER_DEVICE_TYPE,
            DLNA_DEVICE_TYPE,
            DIAL_SERVICE,
            DIAL_DEVICE_TYPE,
            AV_SERVICE,
            CM_SERVICE,
            RC_SERVICE,
        ]
        .iter()
        .map(|s| ssdp_reply(ip, port, s))
        .collect();
        push_diag("m-search", format!("ST={st} from={from} IP={ip} -> 全部类型"));
        return replies;
    }
    match canonical_st(&st) {
        Some(target) => {
            push_diag("m-search", format!("ST={st} from={from} IP={ip} -> {target}"));
            vec![ssdp_reply(ip, port, target)]
        }
        None => {
            push_diag("m-search", format!("ST={st} from={from} 不支持，忽略"));
            Vec::new()
        }
    }
}

fn notify_alive(port: u16) {
    let target = SocketAddr::from((SSDP_GROUP, 1900));
    let mut sent = 0usize;
    for ip in local_ipv4s() {
        let Ok(sock) = UdpSocket::bind((ip, 0)) else {
            continue;
        };
        let _ = sock.set_multicast_ttl_v4(2);
        for nt in [
            RENDERER_DEVICE_TYPE,
            DLNA_DEVICE_TYPE,
            DIAL_SERVICE,
            DIAL_DEVICE_TYPE,
            "upnp:rootdevice",
            RENDERER_UDN,
        ] {
            let location = if nt == DIAL_SERVICE || nt == DIAL_DEVICE_TYPE {
                format!("http://{ip}:{port}/dial/device.xml")
            } else {
                format!("http://{ip}:{port}/dlna/description.xml")
            };
            let msg = format!(
                "NOTIFY * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\n\
                 CACHE-CONTROL: max-age=1800\r\n\
                 LOCATION: {location}\r\n\
                 NT: {nt}\r\nNTS: ssdp:alive\r\n\
                 SERVER: Windows/10.0 UPnP/1.0 IPTVScan/1.0\r\n\
                 USN: {}\r\nBOOTID.UPNP.ORG: 1\r\nCONFIGID.UPNP.ORG: 1\r\n\r\n",
                usn_for(nt)
            );
            if sock.send_to(msg.as_bytes(), target).is_ok() {
                sent += 1;
            }
        }
    }
    push_diag("notify", format!("ssdp:alive 发出 {sent} 个包，端口 {port}"));
}

fn spawn_ssdp(port: u16) {
    // 先同步尝试一次绑定，让界面上的「接收中」状态立刻准确
    let first = renderer_socket();
    if first.is_some() {
        SSDP_READY.store(true, Ordering::Relaxed);
    } else {
        push_diag("ssdp", "1900 端口绑定失败，后台每 20 秒重试");
    }
    std::thread::spawn(move || {
        // 1900 被占用时持续重试，避免开机时机不对就永久降级
        let sock = match first {
            Some(s) => s,
            None => loop {
                if let Some(s) = renderer_socket() {
                    break s;
                }
                std::thread::sleep(Duration::from_secs(20));
            },
        };
        SSDP_READY.store(true, Ordering::Relaxed);
        // 部分手机只被动监听 NOTIFY，启动后连发 3 次降低漏包概率
        for _ in 0..3 {
            notify_alive(port);
            std::thread::sleep(Duration::from_millis(200));
        }
        let mut last_notify = Instant::now();
        let mut buf = [0u8; 2048];
        loop {
            if last_notify.elapsed() >= Duration::from_secs(120) {
                notify_alive(port);
                last_notify = Instant::now();
            }
            match sock.recv_from(&mut buf) {
                Ok((n, from)) => {
                    let text = String::from_utf8_lossy(&buf[..n]).to_string();
                    if text.starts_with("M-SEARCH") {
                        for reply in search_replies(&text, port, &from.ip()) {
                            let _ = sock.send_to(reply.as_bytes(), from);
                        }
                    }
                }
                Err(_) => continue,
            }
        }
    });
}

/// 启动接收端：SSDP 应答 + 主动通告，HTTP 端点复用中转服务的端口。
pub fn start_renderer(port: u16) {
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    spawn_ssdp(port);
}

fn renderer_envelope(service: &str, action: &str, inner: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
         <u:{action}Response xmlns:u=\"{service}\">{inner}</u:{action}Response>\
         </s:Body></s:Envelope>"
    )
}

fn renderer_fault(code: u32, desc: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
         <s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail>\
         <UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\">\
         <errorCode>{code}</errorCode><errorDescription>{desc}</errorDescription>\
         </UPnPError></detail></s:Fault></s:Body></s:Envelope>"
    )
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#10;", "\n")
        .replace("&amp;", "&")
}

fn guess_title(uri: &str) -> String {
    let clean = uri.split('?').next().unwrap_or(uri);
    let last = clean.rsplit('/').next().unwrap_or("");
    let stem = last.rsplit_once('.').map(|(a, _)| a).unwrap_or(last);
    if stem.is_empty() || stem.len() > 80 {
        "手机投屏".to_string()
    } else {
        stem.to_string()
    }
}

fn parse_hms(text: &str) -> u64 {
    let mut secs = 0u64;
    for part in text.trim().split(':') {
        secs = secs * 60 + part.trim().parse::<u64>().unwrap_or(0);
    }
    secs
}

fn hms(secs: u64) -> String {
    format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
}

fn current_didl(st: &RenderState) -> String {
    if st.uri.is_empty() {
        String::new()
    } else {
        didl(&st.uri, &st.title)
    }
}

fn avt_invoke(action: &str, body: &str, peer: &str) -> Option<String> {
    let mut st = render_state().lock().ok()?;
    match action {
        "SetAVTransportURI" => {
            let uri = xml_unescape(&tag_text(body, "CurrentURI").unwrap_or_default());
            let meta = xml_unescape(&tag_text(body, "CurrentURIMetaData").unwrap_or_default());
            let title = tag_text(&meta, "dc:title")
                .map(|t| xml_unescape(&t))
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| guess_title(&uri));
            st.uri = uri.clone();
            st.title = title.clone();
            st.transport = "STOPPED".to_string();
            st.position = 0;
            if !uri.is_empty() {
                crate::castlog::record_in(&title, &uri, peer);
            }
            Some(String::new())
        }
        "SetNextAVTransportURI" => Some(String::new()),
        "Play" => {
            st.transport = "PLAYING".to_string();
            Some(String::new())
        }
        "Pause" => {
            st.transport = "PAUSED_PLAYBACK".to_string();
            Some(String::new())
        }
        "Stop" => {
            st.transport = "STOPPED".to_string();
            st.position = 0;
            Some(String::new())
        }
        "Seek" => {
            let target = tag_text(body, "Target").unwrap_or_default();
            st.position = parse_hms(&target);
            Some(String::new())
        }
        "Next" | "Previous" => Some(String::new()),
        "GetTransportInfo" => Some(format!(
            "<CurrentTransportState>{}</CurrentTransportState>\
             <CurrentTransportStatus>OK</CurrentTransportStatus><CurrentSpeed>1</CurrentSpeed>",
            st.transport
        )),
        "GetPositionInfo" => Some(format!(
            "<Track>1</Track><TrackDuration>{}</TrackDuration><TrackMetaData>{}</TrackMetaData>\
             <TrackURI>{}</TrackURI><RelTime>{}</RelTime><AbsTime>{}</AbsTime>\
             <RelCount>0</RelCount><AbsCount>2147483647</AbsCount>",
            hms(st.position),
            xml_escape(&current_didl(&st)),
            xml_escape(&st.uri),
            hms(st.position),
            hms(st.position)
        )),
        "GetMediaInfo" => Some(format!(
            "<NrTracks>{}</NrTracks><MediaDuration>0:00:00</MediaDuration>\
             <CurrentURI>{}</CurrentURI><CurrentURIMetaData>{}</CurrentURIMetaData>\
             <NextURI></NextURI><NextURIMetaData></NextURIMetaData>\
             <PlayMedium>NETWORK</PlayMedium><RecordMedium>NOT_IMPLEMENTED</RecordMedium>\
             <WriteStatus>NOT_IMPLEMENTED</WriteStatus>",
            if st.uri.is_empty() { 0 } else { 1 },
            xml_escape(&st.uri),
            xml_escape(&current_didl(&st))
        )),
        "GetTransportSettings" => {
            Some("<PlayMode>NORMAL</PlayMode><RecQualityMode>NOT_IMPLEMENTED</RecQualityMode>".to_string())
        }
        "GetDeviceCapabilities" => Some(
            "<PlayMedia>NETWORK</PlayMedia><RecMedia>NOT_IMPLEMENTED</RecMedia>\
             <RecQualityModes>NOT_IMPLEMENTED</RecQualityModes>"
                .to_string(),
        ),
        "GetCurrentTransportActions" => Some("<Actions>Play,Stop,Pause,Seek</Actions>".to_string()),
        _ => None,
    }
}

fn cm_invoke(action: &str) -> Option<String> {
    match action {
        "GetProtocolInfo" => Some("<Source></Source><Sink>http-get:*:*:*</Sink>".to_string()),
        "GetCurrentConnectionIDs" => Some("<ConnectionIDs>0</ConnectionIDs>".to_string()),
        "GetCurrentConnectionInfo" => Some(
            "<RcsID>0</RcsID><AVTransportID>0</AVTransportID>\
             <ProtocolInfo>http-get:*:*:*</ProtocolInfo><PeerConnectionManager></PeerConnectionManager>\
             <PeerConnectionID>-1</PeerConnectionID><Direction>Input</Direction>\
             <Status>OK</Status>"
                .to_string(),
        ),
        _ => None,
    }
}

fn rc_invoke(action: &str, body: &str) -> Option<String> {
    let mut st = render_state().lock().ok()?;
    match action {
        "GetVolume" => Some(format!("<CurrentVolume>{}</CurrentVolume>", st.volume)),
        "SetVolume" => {
            if let Some(v) = tag_text(body, "DesiredVolume").and_then(|v| v.trim().parse::<u32>().ok())
            {
                st.volume = v.min(100);
            }
            Some(String::new())
        }
        "GetMute" => Some(format!(
            "<CurrentMute>{}</CurrentMute>",
            if st.muted { 1 } else { 0 }
        )),
        "SetMute" => {
            let v = tag_text(body, "DesiredMute").unwrap_or_default();
            st.muted = v.trim() == "1" || v.trim().eq_ignore_ascii_case("true");
            Some(String::new())
        }
        "ListPresets" => Some("<CurrentPresetNameList>FactoryDefaults</CurrentPresetNameList>".to_string()),
        "SelectPreset" => Some(String::new()),
        _ => None,
    }
}

fn soap_dispatch(path: &str, head: &str, body: &str, peer: &str) -> (u16, String) {
    let raw = header_value(head, "soapaction").unwrap_or_default();
    let raw = raw.trim().trim_matches('"').to_string();
    let (service, action) = match raw.split_once('#') {
        Some((s, a)) => (s.to_string(), a.to_string()),
        None => (String::new(), String::new()),
    };
    let service = if service.is_empty() {
        match path {
            "/dlna/cm" => CM_SERVICE.to_string(),
            "/dlna/rc" => RC_SERVICE.to_string(),
            _ => AV_SERVICE.to_string(),
        }
    } else {
        service
    };
    push_diag("soap", format!("{}#{action} from={peer}", service));
    if action.is_empty() {
        return (500, renderer_fault(401, "Invalid Action"));
    }
    let inner = if service.contains("AVTransport") {
        avt_invoke(&action, body, peer)
    } else if service.contains("ConnectionManager") {
        cm_invoke(&action)
    } else if service.contains("RenderingControl") {
        rc_invoke(&action, body)
    } else {
        None
    };
    match inner {
        Some(inner) => (200, renderer_envelope(&service, &action, &inner)),
        None => (500, renderer_fault(401, "Invalid Action")),
    }
}

async fn respond_subscribe(s: &mut TcpStream) -> Result<()> {
    static NEXT_SID: AtomicU64 = AtomicU64::new(1);
    let sid = format!(
        "uuid:{}0000-0000-0000-0000-{:012}",
        "9d0b6d2a-1c4e-4ec1-9a53-",
        NEXT_SID.fetch_add(1, Ordering::Relaxed)
    );
    let head = format!(
        "HTTP/1.1 200 OK\r\nSID: {sid}\r\nTIMEOUT: Second-1800\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    s.write_all(head.as_bytes()).await?;
    let _ = s.shutdown().await;
    Ok(())
}

const ICON_PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFAAH/q842iQAAAABJRU5ErkJggg==";

fn description_xml(base: &str) -> String {
    let base = xml_escape(base);
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n\
         <root xmlns=\"urn:schemas-upnp-org:device-1-0\" xmlns:dlna=\"urn:schemas-dlna-org:device-1-0\">\
         <specVersion><major>1</major><minor>0</minor></specVersion>\
         <URLBase>{base}/</URLBase>\
         <device>\
         <deviceType>{RENDERER_DEVICE_TYPE}</deviceType>\
         <friendlyName>{RENDERER_NAME}</friendlyName>\
         <manufacturer>IPTV Scan Studio</manufacturer>\
         <manufacturerURL>https://github.com/</manufacturerURL>\
         <modelDescription>接收手机投屏并实时生成 M3U 播放列表</modelDescription>\
         <modelName>IPTVScanRenderer</modelName>\
         <modelNumber>1</modelNumber>\
         <modelURL>https://github.com/</modelURL>\
         <serialNumber>iptv-scan-studio</serialNumber>\
         <UDN>{RENDERER_UDN}</UDN>\
         <UPC>000000000000</UPC>\
         <dlna:X_DLNADOC>DMR</dlna:X_DLNADOC>\
         <dlna:X_DLNACAT>AVC</dlna:X_DLNACAT>\
         <presentationURL>{base}/</presentationURL>\
         <iconList><icon>\
         <mimetype>image/png</mimetype><width>1</width><height>1</height><depth>8</depth>\
         <url>{base}/dlna/icon.png</url>\
         </icon></iconList>\
         <serviceList>\
         <service><serviceType>{AV_SERVICE}</serviceType>\
         <serviceId>urn:upnp-org:serviceId:AVTransport</serviceId>\
         <SCPDURL>/dlna/AVTransport.xml</SCPDURL>\
         <controlURL>/dlna/avt</controlURL>\
         <eventSubURL>/dlna/avt</eventSubURL></service>\
         <service><serviceType>{CM_SERVICE}</serviceType>\
         <serviceId>urn:upnp-org:serviceId:ConnectionManager</serviceId>\
         <SCPDURL>/dlna/ConnectionManager.xml</SCPDURL>\
         <controlURL>/dlna/cm</controlURL>\
         <eventSubURL>/dlna/cm</eventSubURL></service>\
         <service><serviceType>{RC_SERVICE}</serviceType>\
         <serviceId>urn:upnp-org:serviceId:RenderingControl</serviceId>\
         <SCPDURL>/dlna/RenderingControl.xml</SCPDURL>\
         <controlURL>/dlna/rc</controlURL>\
         <eventSubURL>/dlna/rc</eventSubURL></service>\
         </serviceList></device></root>"
    )
}

// ---------- DIAL 接收端 ----------

fn dial_state() -> &'static Mutex<Option<String>> {
    static STATE: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(None))
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn dial_param(params: &str, candidates: &[&str]) -> Option<String> {
    for pair in params.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if candidates.iter().any(|c| k.eq_ignore_ascii_case(c)) {
            let decoded = percent_decode(v).trim().to_string();
            if !decoded.is_empty() {
                return Some(decoded);
            }
        }
    }
    None
}

fn dial_launch_url(raw_path: &str, body: &str) -> Option<String> {
    let mut params = String::new();
    if let Some((_, q)) = raw_path.split_once('?') {
        params.push_str(q);
    }
    if !body.is_empty() {
        if !params.is_empty() {
            params.push('&');
        }
        params.push_str(body);
    }
    let keys = [
        "url", "uri", "src", "source", "playUrl", "play_url", "mediaUrl", "media_url",
        "videoUrl", "video_url", "contentUrl", "content_url", "stream", "payload",
    ];
    if let Some(v) = dial_param(&params, &keys) {
        if v.starts_with("http://") || v.starts_with("https://") {
            return Some(v);
        }
    }
    for token in params.split(|c: char| matches!(c, '&' | ' ' | '\r' | '\n' | '"' | '\'')) {
        let t = percent_decode(token);
        if t.starts_with("http://") || t.starts_with("https://") {
            return Some(t.trim_end_matches(['}', ',']).to_string());
        }
    }
    None
}

fn dial_description_xml(base: &str) -> String {
    let base = xml_escape(base);
    let apps = [
        "YouTube",
        "Netflix",
        "xuexi",
        "xuexiqiangguo",
        "com.xuexi",
        "IPTVScan",
    ];
    let app_list: String = apps
        .iter()
        .map(|a| {
            format!(
                "<application><name>{}</name><allowStop>true</allowStop></application>",
                xml_escape(a)
            )
        })
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n\
         <root xmlns=\"urn:dial-multiscreen-org:schemas:dial\" xmlns:upnp=\"urn:schemas-upnp-org:device-1-0\">\
         <specVersion><major>1</major><minor>1</minor></specVersion>\
         <URLBase>{base}/dial/</URLBase>\
         <device>\
         <deviceType>{DIAL_DEVICE_TYPE}</deviceType>\
         <friendlyName>{RENDERER_NAME}</friendlyName>\
         <manufacturer>IPTV Scan Studio</manufacturer>\
         <modelName>IPTVScanDial</modelName>\
         <modelDescription>接收手机投屏并实时生成 M3U 播放列表</modelDescription>\
         <UDN>{RENDERER_UDN}</UDN>\
         <serviceList>\
         <service><serviceType>{DIAL_SERVICE}</serviceType>\
         <serviceId>urn:dial-multiscreen-org:serviceId:dial</serviceId>\
         <controlURL>/dial</controlURL>\
         <eventSubURL></eventSubURL>\
         <SCPDURL></SCPDURL></service>\
         </serviceList>\
         <applicationList>{app_list}</applicationList>\
         </device></root>"
    )
}

fn dial_app_status_xml(app: &str, running: bool) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n\
         <service xmlns=\"urn:dial-multiscreen-org:schemas:dial\">\
         <name>{}</name><options allowStop=\"true\"/>\
         <state>{}</state><additionalData></additionalData></service>",
        xml_escape(app),
        if running { "running" } else { "stopped" }
    )
}

async fn respond_created(s: &mut TcpStream, location: &str) -> Result<()> {
    let head = format!(
        "HTTP/1.1 201 Created\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\n\r\n"
    );
    s.write_all(head.as_bytes()).await?;
    let _ = s.shutdown().await;
    Ok(())
}

async fn handle_dial(
    s: &mut TcpStream,
    method: &str,
    path: &str,
    raw_path: &str,
    body: &str,
    host: Option<&str>,
    peer: &str,
) -> Result<()> {
    push_diag("dial", format!("{method} {path} from={peer}"));
    let base = match host.map(str::trim).filter(|h| !h.is_empty()) {
        Some(h) => format!("http://{h}"),
        None => format!(
            "http://{}:{}",
            default_local_ip().unwrap_or(Ipv4Addr::new(127, 0, 0, 1)),
            server_port().unwrap_or(0)
        ),
    };
    if path == "/dial/device.xml" {
        respond(
            s,
            200,
            "text/xml; charset=\"utf-8\"",
            &dial_description_xml(&base),
        )
        .await?;
        return Ok(());
    }
    if let Some(app) = path.strip_prefix("/dial/apps/") {
        let app = app.trim_matches('/');
        let location = format!("/dial/apps/{app}");
        if method.eq_ignore_ascii_case("GET") {
            let running = dial_state()
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .as_deref()
                == Some(app);
            respond(
                s,
                200,
                "text/xml; charset=\"utf-8\"",
                &dial_app_status_xml(app, running),
            )
            .await?;
            return Ok(());
        }
        if method.eq_ignore_ascii_case("DELETE") {
            if let Ok(mut g) = dial_state().lock() {
                *g = None;
            }
            respond(s, 200, "text/plain", "").await?;
            return Ok(());
        }
        if method.eq_ignore_ascii_case("POST") {
            if let Some(url) = dial_launch_url(raw_path, body) {
                let title = guess_title(&url);
                crate::castlog::record_in(&title, &url, peer);
                push_diag("dial", format!("启动应用 {app} -> 记录 {url}"));
            } else {
                push_diag("dial", format!("启动应用 {app}，未解析到媒体 URL"));
            }
            if let Ok(mut g) = dial_state().lock() {
                *g = Some(app.to_string());
            }
            respond_created(s, &location).await?;
            return Ok(());
        }
    }
    respond(s, 404, "text/plain", "not found").await?;
    Ok(())
}

const AVT_SCPD: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<scpd xmlns="urn:schemas-upnp-org:service-1-0">
<specVersion><major>1</major><minor>0</minor></specVersion>
<actionList>
<action><name>SetAVTransportURI</name><argumentList>
<argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
<argument><name>CurrentURI</name><direction>in</direction><relatedStateVariable>AVTransportURI</relatedStateVariable></argument>
<argument><name>CurrentURIMetaData</name><direction>in</direction><relatedStateVariable>AVTransportURIMetaData</relatedStateVariable></argument>
</argumentList></action>
<action><name>SetNextAVTransportURI</name><argumentList>
<argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
<argument><name>NextURI</name><direction>in</direction><relatedStateVariable>NextAVTransportURI</relatedStateVariable></argument>
<argument><name>NextURIMetaData</name><direction>in</direction><relatedStateVariable>NextAVTransportURIMetaData</relatedStateVariable></argument>
</argumentList></action>
<action><name>Play</name><argumentList>
<argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
<argument><name>Speed</name><direction>in</direction><relatedStateVariable>TransportPlaySpeed</relatedStateVariable></argument>
</argumentList></action>
<action><name>Pause</name><argumentList>
<argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
</argumentList></action>
<action><name>Stop</name><argumentList>
<argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
</argumentList></action>
<action><name>Seek</name><argumentList>
<argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
<argument><name>Unit</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_SeekMode</relatedStateVariable></argument>
<argument><name>Target</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_SeekTarget</relatedStateVariable></argument>
</argumentList></action>
<action><name>Next</name><argumentList>
<argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
</argumentList></action>
<action><name>Previous</name><argumentList>
<argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
</argumentList></action>
<action><name>GetTransportInfo</name><argumentList>
<argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
<argument><name>CurrentTransportState</name><direction>out</direction><relatedStateVariable>TransportState</relatedStateVariable></argument>
<argument><name>CurrentTransportStatus</name><direction>out</direction><relatedStateVariable>TransportStatus</relatedStateVariable></argument>
<argument><name>CurrentSpeed</name><direction>out</direction><relatedStateVariable>TransportPlaySpeed</relatedStateVariable></argument>
</argumentList></action>
<action><name>GetPositionInfo</name><argumentList>
<argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
<argument><name>Track</name><direction>out</direction><relatedStateVariable>CurrentTrack</relatedStateVariable></argument>
<argument><name>TrackDuration</name><direction>out</direction><relatedStateVariable>CurrentTrackDuration</relatedStateVariable></argument>
<argument><name>TrackMetaData</name><direction>out</direction><relatedStateVariable>CurrentTrackMetaData</relatedStateVariable></argument>
<argument><name>TrackURI</name><direction>out</direction><relatedStateVariable>CurrentTrackURI</relatedStateVariable></argument>
<argument><name>RelTime</name><direction>out</direction><relatedStateVariable>RelativeTimePosition</relatedStateVariable></argument>
<argument><name>AbsTime</name><direction>out</direction><relatedStateVariable>AbsoluteTimePosition</relatedStateVariable></argument>
<argument><name>RelCount</name><direction>out</direction><relatedStateVariable>RelativeCounterPosition</relatedStateVariable></argument>
<argument><name>AbsCount</name><direction>out</direction><relatedStateVariable>AbsoluteCounterPosition</relatedStateVariable></argument>
</argumentList></action>
<action><name>GetMediaInfo</name><argumentList>
<argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
<argument><name>NrTracks</name><direction>out</direction><relatedStateVariable>NumberOfTracks</relatedStateVariable></argument>
<argument><name>MediaDuration</name><direction>out</direction><relatedStateVariable>CurrentMediaDuration</relatedStateVariable></argument>
<argument><name>CurrentURI</name><direction>out</direction><relatedStateVariable>AVTransportURI</relatedStateVariable></argument>
<argument><name>CurrentURIMetaData</name><direction>out</direction><relatedStateVariable>AVTransportURIMetaData</relatedStateVariable></argument>
<argument><name>NextURI</name><direction>out</direction><relatedStateVariable>NextAVTransportURI</relatedStateVariable></argument>
<argument><name>NextURIMetaData</name><direction>out</direction><relatedStateVariable>NextAVTransportURIMetaData</relatedStateVariable></argument>
<argument><name>PlayMedium</name><direction>out</direction><relatedStateVariable>PlaybackStorageMedium</relatedStateVariable></argument>
<argument><name>RecordMedium</name><direction>out</direction><relatedStateVariable>RecordStorageMedium</relatedStateVariable></argument>
<argument><name>WriteStatus</name><direction>out</direction><relatedStateVariable>RecordMediumWriteStatus</relatedStateVariable></argument>
</argumentList></action>
<action><name>GetTransportSettings</name><argumentList>
<argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
<argument><name>PlayMode</name><direction>out</direction><relatedStateVariable>CurrentPlayMode</relatedStateVariable></argument>
<argument><name>RecQualityMode</name><direction>out</direction><relatedStateVariable>CurrentRecordQualityMode</relatedStateVariable></argument>
</argumentList></action>
<action><name>GetDeviceCapabilities</name><argumentList>
<argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
<argument><name>PlayMedia</name><direction>out</direction><relatedStateVariable>PossiblePlaybackStorageMedia</relatedStateVariable></argument>
<argument><name>RecMedia</name><direction>out</direction><relatedStateVariable>PossibleRecordStorageMedia</relatedStateVariable></argument>
<argument><name>RecQualityModes</name><direction>out</direction><relatedStateVariable>PossibleRecordQualityModes</relatedStateVariable></argument>
</argumentList></action>
<action><name>GetCurrentTransportActions</name><argumentList>
<argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
<argument><name>Actions</name><direction>out</direction><relatedStateVariable>CurrentTransportActions</relatedStateVariable></argument>
</argumentList></action>
</actionList>
<serviceStateTable>
<stateVariable sendEvents="no"><name>A_ARG_TYPE_InstanceID</name><dataType>ui4</dataType></stateVariable>
<stateVariable sendEvents="no"><name>A_ARG_TYPE_SeekMode</name><dataType>string</dataType><allowedValueList><allowedValue>REL_TIME</allowedValue></allowedValueList></stateVariable>
<stateVariable sendEvents="no"><name>A_ARG_TYPE_SeekTarget</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>TransportState</name><dataType>string</dataType><allowedValueList><allowedValue>STOPPED</allowedValue><allowedValue>PLAYING</allowedValue><allowedValue>PAUSED_PLAYBACK</allowedValue><allowedValue>TRANSITIONING</allowedValue></allowedValueList></stateVariable>
<stateVariable sendEvents="no"><name>TransportStatus</name><dataType>string</dataType><allowedValueList><allowedValue>OK</allowedValue><allowedValue>ERROR_OCCURRED</allowedValue></allowedValueList></stateVariable>
<stateVariable sendEvents="no"><name>TransportPlaySpeed</name><dataType>string</dataType><allowedValueList><allowedValue>1</allowedValue></allowedValueList></stateVariable>
<stateVariable sendEvents="no"><name>AVTransportURI</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>AVTransportURIMetaData</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>NextAVTransportURI</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>NextAVTransportURIMetaData</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>CurrentTrack</name><dataType>ui4</dataType></stateVariable>
<stateVariable sendEvents="no"><name>CurrentTrackDuration</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>CurrentTrackMetaData</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>CurrentTrackURI</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>RelativeTimePosition</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>AbsoluteTimePosition</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>RelativeCounterPosition</name><dataType>i4</dataType></stateVariable>
<stateVariable sendEvents="no"><name>AbsoluteCounterPosition</name><dataType>i4</dataType></stateVariable>
<stateVariable sendEvents="no"><name>NumberOfTracks</name><dataType>ui4</dataType></stateVariable>
<stateVariable sendEvents="no"><name>CurrentMediaDuration</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>PlaybackStorageMedium</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>RecordStorageMedium</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>RecordMediumWriteStatus</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>PossiblePlaybackStorageMedia</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>PossibleRecordStorageMedia</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>PossibleRecordQualityModes</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>CurrentPlayMode</name><dataType>string</dataType><allowedValueList><allowedValue>NORMAL</allowedValue></allowedValueList></stateVariable>
<stateVariable sendEvents="no"><name>CurrentRecordQualityMode</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>CurrentTransportActions</name><dataType>string</dataType></stateVariable>
</serviceStateTable>
</scpd>
"#;

const CM_SCPD: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<scpd xmlns="urn:schemas-upnp-org:service-1-0">
<specVersion><major>1</major><minor>0</minor></specVersion>
<actionList>
<action><name>GetProtocolInfo</name><argumentList>
<argument><name>Source</name><direction>out</direction><relatedStateVariable>SourceProtocolInfo</relatedStateVariable></argument>
<argument><name>Sink</name><direction>out</direction><relatedStateVariable>SinkProtocolInfo</relatedStateVariable></argument>
</argumentList></action>
<action><name>GetCurrentConnectionIDs</name><argumentList>
<argument><name>ConnectionIDs</name><direction>out</direction><relatedStateVariable>CurrentConnectionIDs</relatedStateVariable></argument>
</argumentList></action>
<action><name>GetCurrentConnectionInfo</name><argumentList>
<argument><name>ConnectionID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_ConnectionID</relatedStateVariable></argument>
<argument><name>RcsID</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_RcsID</relatedStateVariable></argument>
<argument><name>AVTransportID</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_AVTransportID</relatedStateVariable></argument>
<argument><name>ProtocolInfo</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_ProtocolInfo</relatedStateVariable></argument>
<argument><name>PeerConnectionManager</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_ConnectionManager</relatedStateVariable></argument>
<argument><name>PeerConnectionID</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_ConnectionID</relatedStateVariable></argument>
<argument><name>Direction</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_Direction</relatedStateVariable></argument>
<argument><name>Status</name><direction>out</direction><relatedStateVariable>A_ARG_TYPE_ConnectionStatus</relatedStateVariable></argument>
</argumentList></action>
</actionList>
<serviceStateTable>
<stateVariable sendEvents="yes"><name>SourceProtocolInfo</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="yes"><name>SinkProtocolInfo</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="yes"><name>CurrentConnectionIDs</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>A_ARG_TYPE_ConnectionStatus</name><dataType>string</dataType><allowedValueList><allowedValue>OK</allowedValue><allowedValue>ContentFormatMismatch</allowedValue><allowedValue>InsufficientBandwidth</allowedValue><allowedValue>UnreliableChannel</allowedValue><allowedValue>Unknown</allowedValue></allowedValueList></stateVariable>
<stateVariable sendEvents="no"><name>A_ARG_TYPE_ConnectionManager</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>A_ARG_TYPE_Direction</name><dataType>string</dataType><allowedValueList><allowedValue>Input</allowedValue><allowedValue>Output</allowedValue></allowedValueList></stateVariable>
<stateVariable sendEvents="no"><name>A_ARG_TYPE_ProtocolInfo</name><dataType>string</dataType></stateVariable>
<stateVariable sendEvents="no"><name>A_ARG_TYPE_ConnectionID</name><dataType>i4</dataType></stateVariable>
<stateVariable sendEvents="no"><name>A_ARG_TYPE_AVTransportID</name><dataType>i4</dataType></stateVariable>
<stateVariable sendEvents="no"><name>A_ARG_TYPE_RcsID</name><dataType>i4</dataType></stateVariable>
</serviceStateTable>
</scpd>
"#;

const RC_SCPD: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<scpd xmlns="urn:schemas-upnp-org:service-1-0">
<specVersion><major>1</major><minor>0</minor></specVersion>
<actionList>
<action><name>ListPresets</name><argumentList>
<argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
<argument><name>CurrentPresetNameList</name><direction>out</direction><relatedStateVariable>PresetNameList</relatedStateVariable></argument>
</argumentList></action>
<action><name>SelectPreset</name><argumentList>
<argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
<argument><name>PresetName</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_PresetName</relatedStateVariable></argument>
</argumentList></action>
<action><name>GetMute</name><argumentList>
<argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
<argument><name>Channel</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_Channel</relatedStateVariable></argument>
<argument><name>CurrentMute</name><direction>out</direction><relatedStateVariable>Mute</relatedStateVariable></argument>
</argumentList></action>
<action><name>SetMute</name><argumentList>
<argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
<argument><name>Channel</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_Channel</relatedStateVariable></argument>
<argument><name>DesiredMute</name><direction>in</direction><relatedStateVariable>Mute</relatedStateVariable></argument>
</argumentList></action>
<action><name>GetVolume</name><argumentList>
<argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
<argument><name>Channel</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_Channel</relatedStateVariable></argument>
<argument><name>CurrentVolume</name><direction>out</direction><relatedStateVariable>Volume</relatedStateVariable></argument>
</argumentList></action>
<action><name>SetVolume</name><argumentList>
<argument><name>InstanceID</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_InstanceID</relatedStateVariable></argument>
<argument><name>Channel</name><direction>in</direction><relatedStateVariable>A_ARG_TYPE_Channel</relatedStateVariable></argument>
<argument><name>DesiredVolume</name><direction>in</direction><relatedStateVariable>Volume</relatedStateVariable></argument>
</argumentList></action>
</actionList>
<serviceStateTable>
<stateVariable sendEvents="no"><name>A_ARG_TYPE_InstanceID</name><dataType>ui4</dataType></stateVariable>
<stateVariable sendEvents="no"><name>A_ARG_TYPE_Channel</name><dataType>string</dataType><allowedValueList><allowedValue>Master</allowedValue></allowedValueList></stateVariable>
<stateVariable sendEvents="no"><name>A_ARG_TYPE_PresetName</name><dataType>string</dataType><allowedValueList><allowedValue>FactoryDefaults</allowedValue></allowedValueList></stateVariable>
<stateVariable sendEvents="no"><name>Volume</name><dataType>ui2</dataType><allowedValueRange><minimum>0</minimum><maximum>100</maximum><step>1</step></allowedValueRange></stateVariable>
<stateVariable sendEvents="no"><name>Mute</name><dataType>boolean</dataType></stateVariable>
<stateVariable sendEvents="yes"><name>PresetNameList</name><dataType>string</dataType></stateVariable>
</serviceStateTable>
</scpd>
"#;

async fn handle_dlna(
    s: &mut TcpStream,
    method: &str,
    path: &str,
    head: &str,
    body: &str,
    host: Option<&str>,
    peer: &str,
) -> Result<()> {
    push_diag(
        "http",
        format!("{method} {path} from={peer} host={}", host.unwrap_or("-")),
    );
    let base = match host.map(str::trim).filter(|h| !h.is_empty()) {
        Some(h) => format!("http://{h}"),
        None => format!(
            "http://{}:{}",
            default_local_ip().unwrap_or(Ipv4Addr::new(127, 0, 0, 1)),
            server_port().unwrap_or(0)
        ),
    };
    match path {
        "/dlna/description.xml" => {
            respond(s, 200, "text/xml; charset=\"utf-8\"", &description_xml(&base)).await?;
        }
        "/dlna/AVTransport.xml" => {
            respond(s, 200, "text/xml; charset=\"utf-8\"", AVT_SCPD).await?;
        }
        "/dlna/ConnectionManager.xml" => {
            respond(s, 200, "text/xml; charset=\"utf-8\"", CM_SCPD).await?;
        }
        "/dlna/RenderingControl.xml" => {
            respond(s, 200, "text/xml; charset=\"utf-8\"", RC_SCPD).await?;
        }
        "/dlna/icon.png" => match b64_decode(ICON_PNG_B64) {
            Some(bytes) => respond_bytes(s, 200, "image/png", &bytes).await?,
            None => respond(s, 404, "text/plain", "not found").await?,
        },
        "/dlna/avt" | "/dlna/cm" | "/dlna/rc" => {
            if method.eq_ignore_ascii_case("SUBSCRIBE") {
                respond_subscribe(s).await?;
            } else if method.eq_ignore_ascii_case("UNSUBSCRIBE") {
                respond(s, 200, "text/plain", "").await?;
            } else if method.eq_ignore_ascii_case("POST") {
                let (code, xml) = soap_dispatch(path, head, body, peer);
                respond(s, code, "text/xml; charset=\"utf-8\"", &xml).await?;
            } else {
                respond(s, 405, "text/plain", "method not allowed").await?;
            }
        }
        _ => {
            respond(s, 404, "text/plain", "not found").await?;
        }
    }
    Ok(())
}
