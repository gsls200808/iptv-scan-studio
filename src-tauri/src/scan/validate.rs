use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub const DEFAULT_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
(KHTML, like Gecko) Chrome/157.0.0.0 Safari/537.36";

fn client() -> &'static reqwest::Client {
    use std::sync::OnceLock;
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(DEFAULT_UA)
            .redirect(reqwest::redirect::Policy::limited(8))
            .timeout(Duration::from_secs(20))
            .danger_accept_invalid_certs(true)
            .build()
            .expect("http client")
    })
}

/// 校验一个直播源是否有效，返回耗时毫秒。
pub async fn validate(url: &str, timeout: Duration) -> Result<u64> {
    let t0 = Instant::now();
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let resp = client()
            .get(url)
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| anyhow!("请求失败: {e}"))?;
        let status = resp.status();
        if !(status.is_success() || status.as_u16() == 206) {
            bail!("HTTP {}", status.as_u16());
        }
    } else if lower.starts_with("rtsp://") {
        rtsp_check(url, timeout, 2).await?;
    } else if lower.starts_with("rtp://") || lower.starts_with("udp://") {
        let u = url.to_string();
        let wait = timeout.min(Duration::from_secs(5));
        tokio::task::spawn_blocking(move || multicast_check(&u, wait))
            .await
            .map_err(|e| anyhow!("任务失败: {e}"))??;
    } else if let Some(rest) = lower
        .strip_prefix("rtmp://")
        .or_else(|| lower.strip_prefix("tcp://"))
    {
        let hostport = rest.split('/').next().unwrap_or(rest);
        let addr = if hostport.contains(':') { hostport.to_string() } else { format!("{hostport}:1935") };
        tokio::time::timeout(timeout, TcpStream::connect(&addr))
            .await
            .map_err(|_| anyhow!("连接超时"))?
            .map_err(|e| anyhow!("连接失败: {e}"))?;
    } else {
        bail!("不支持的协议");
    }
    Ok(t0.elapsed().as_millis() as u64)
}

struct RtspUrl {
    host: String,
    port: u16,
    path: String,
}

fn parse_rtsp(url: &str) -> Result<RtspUrl> {
    let rest = url
        .strip_prefix("rtsp://")
        .or_else(|| url.strip_prefix("rtsps://"))
        .ok_or_else(|| anyhow!("非法 RTSP 地址"))?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().unwrap_or(554)),
        None => (hostport.to_string(), 554),
    };
    Ok(RtspUrl { host, port, path: path.to_string() })
}

async fn rtsp_check(url: &str, timeout: Duration, redirects: u8) -> Result<()> {
    let u = parse_rtsp(url)?;
    let addr = format!("{}:{}", u.host, u.port);
    let mut stream = tokio::time::timeout(timeout, TcpStream::connect(&addr))
        .await
        .map_err(|_| anyhow!("RTSP 连接超时"))?
        .map_err(|e| anyhow!("RTSP 连接失败: {e}"))?;
    let options = format!(
        "OPTIONS {} RTSP/1.0\r\nCSeq: 1\r\nUser-Agent: Lavf61.9.107\r\nHost: {}\r\n\r\n",
        u.path, u.host
    );
    tokio::time::timeout(timeout, stream.write_all(options.as_bytes()))
        .await
        .map_err(|_| anyhow!("RTSP 写超时"))?
        .map_err(|e| anyhow!("RTSP 写失败: {e}"))?;
    let first = read_rtsp(&mut stream, timeout).await?;
    if first.contains(" 302 ") || first.contains(" 301 ") {
        if redirects == 0 {
            bail!("RTSP 重定向过多");
        }
        let loc = first
            .lines()
            .find_map(|l| l.to_ascii_lowercase().strip_prefix("location:").map(|v| v.trim().to_string()))
            .ok_or_else(|| anyhow!("RTSP 302 缺少 Location"))?;
        let next = if loc.starts_with("rtsp://") {
            loc
        } else if loc.starts_with('/') {
            format!("rtsp://{}:{}{}", u.host, u.port, loc)
        } else {
            let base = format!("rtsp://{}:{}{}", u.host, u.port, u.path);
            let dir = base.rsplit_once('/').map(|x| x.0).unwrap_or(&base).to_string();
            format!("{dir}/{loc}")
        };
        return Box::pin(rtsp_check(&next, timeout, redirects - 1)).await;
    }
    if !first.contains(" 200 ") {
        bail!("RTSP OPTIONS {}", first.lines().next().unwrap_or("无响应"));
    }
    let describe = format!(
        "DESCRIBE {} RTSP/1.0\r\nCSeq: 2\r\nUser-Agent: Lavf61.9.107\r\nAccept: application/sdp\r\nHost: {}\r\n\r\n",
        u.path, u.host
    );
    tokio::time::timeout(timeout, stream.write_all(describe.as_bytes()))
        .await
        .map_err(|_| anyhow!("RTSP 写超时"))?
        .map_err(|e| anyhow!("RTSP 写失败: {e}"))?;
    let body = read_rtsp(&mut stream, timeout).await?;
    if !body.to_ascii_lowercase().contains("application/sdp") {
        bail!("RTSP DESCRIBE 无 SDP");
    }
    Ok(())
}

async fn read_rtsp(stream: &mut TcpStream, timeout: Duration) -> Result<String> {
    let mut buf = vec![0u8; 16 * 1024];
    let mut total = 0usize;
    loop {
        let n = tokio::time::timeout(timeout, stream.read(&mut buf[total..]))
            .await
            .map_err(|_| anyhow!("RTSP 读超时"))?
            .map_err(|e| anyhow!("RTSP 读失败: {e}"))?;
        if n == 0 {
            break;
        }
        total += n;
        if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if total >= buf.len() - 1 {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf[..total]).to_string())
}

fn multicast_check(url: &str, wait: Duration) -> Result<()> {
    let mut addr = url
        .trim_start_matches("rtp://")
        .trim_start_matches("udp://")
        .trim_start_matches("rtp2://");
    addr = addr.trim_start_matches('@');
    if let Some(i) = addr.find('?') {
        addr = &addr[..i];
    }
    let (host, port) = addr
        .rsplit_once(':')
        .ok_or_else(|| anyhow!("组播地址缺少端口"))?;
    let ip: IpAddr = host.parse().map_err(|_| anyhow!("非法组播 IP: {host}"))?;
    let port: u16 = port.parse().map_err(|_| anyhow!("非法端口"))?;
    let sock = UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)))
        .map_err(|e| anyhow!("绑定 UDP:{port} 失败: {e}"))?;
    if ip.is_multicast() {
        if let IpAddr::V4(v4) = ip {
            sock.join_multicast_v4(&v4, &Ipv4Addr::UNSPECIFIED)
                .map_err(|e| anyhow!("加入组播失败: {e}"))?;
        }
    }
    sock.set_read_timeout(Some(wait)).ok();
    let mut buf = vec![0u8; 65536];
    match sock.recv_from(&mut buf) {
        Ok((n, _)) if n > 0 => Ok(()),
        Ok(_) => bail!("未收到数据"),
        Err(e) => bail!("无数据: {e}"),
    }
}
