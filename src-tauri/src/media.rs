use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, Result};
use tokio::process::Command;

pub fn ffmpeg_path() -> String {
    std::env::var("IPTV_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_string())
}

pub fn ffmpeg_version() -> Option<String> {
    let out = std::process::Command::new(ffmpeg_path())
        .arg("-version")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags_no_window()
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Some(text.lines().next().unwrap_or("ffmpeg").to_string())
}

/// 用 ffmpeg 抓取 n 帧（每秒 1 帧），返回文件列表。
pub async fn capture_frames(
    url: &str,
    dir: &Path,
    n: usize,
    timeout: Duration,
    ua: &str,
) -> Result<Vec<PathBuf>> {
    std::fs::create_dir_all(dir)?;
    let pattern = dir.join("frame_%02d.jpg");
    let lower = url.to_ascii_lowercase();
    let mut cmd = Command::new(ffmpeg_path());
    cmd.arg("-y").arg("-hide_banner").arg("-loglevel").arg("error");
    if lower.starts_with("http://") || lower.starts_with("https://") {
        cmd.arg("-user_agent").arg(ua)
            .arg("-rw_timeout").arg("10000000")
            .arg("-reconnect").arg("1")
            .arg("-reconnect_streamed").arg("1")
            .arg("-reconnect_delay_max").arg("2");
    } else if lower.starts_with("rtsp://") {
        cmd.arg("-rtsp_transport").arg("tcp").arg("-stimeout").arg("8000000");
    } else if lower.starts_with("rtp://") || lower.starts_with("udp://") {
        cmd.arg("-timeout").arg("8000000");
        cmd.arg("-f").arg("mpegts");
    }
    cmd.arg("-i").arg(url)
        .arg("-t").arg(format!("{:.1}", n as f32 + 0.8))
        .arg("-vf").arg("fps=1")
        .arg("-frames:v").arg(n.to_string())
        .arg("-q:v").arg("3")
        .arg(pattern.to_string_lossy().to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .creation_flags_no_window();

    let status = match tokio::time::timeout(timeout, cmd.status()).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => bail!("启动 ffmpeg 失败: {e}"),
        Err(_) => bail!("抓帧超时"),
    };
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().map(|x| x == "jpg").unwrap_or(false))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    if files.is_empty() {
        bail!("未抓到画面（状态 {status}）");
    }
    Ok(files)
}

trait NoWindow {
    fn creation_flags_no_window(&mut self) -> &mut Self;
}

impl NoWindow for Command {
    fn creation_flags_no_window(&mut self) -> &mut Self {
        #[cfg(windows)]
        {
            self.creation_flags(0x0800_0000);
        }
        self
    }
}

impl NoWindow for std::process::Command {
    fn creation_flags_no_window(&mut self) -> &mut Self {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            self.creation_flags(0x0800_0000);
        }
        self
    }
}
