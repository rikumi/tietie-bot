use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{anyhow, Result};
use tokio::process::Command;
use tokio::sync::Mutex;

#[derive(Debug, Clone)]
pub struct FfmpegInfo {
    pub path: String,
    pub has_libvpx_vp9: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct GifProfile {
    pub max_width: u32,
    pub fps: f32,
    pub transparent: bool,
    pub dither: bool,
}

fn transcode_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

pub async fn probe_ffmpeg(ffmpeg_path: &str) -> Option<FfmpegInfo> {
    let mut cmd = Command::new(ffmpeg_path);
    cmd.args(["-hide_banner", "-decoders"]);
    let out = tokio::time::timeout(Duration::from_secs(10), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    Some(FfmpegInfo {
        path: ffmpeg_path.to_string(),
        has_libvpx_vp9: stdout.contains("libvpx-vp9"),
    })
}

pub async fn transcode_to_gif(
    ffmpeg: &FfmpegInfo,
    input: &[u8],
    profile: GifProfile,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let _guard = transcode_lock().lock().await;
    let transparent = profile.transparent && ffmpeg.has_libvpx_vp9;
    let paletteuse_opts = if transparent {
        format!(
            "alpha_threshold=128:dither={}",
            if profile.dither { "sierra2_4a" } else { "none" }
        )
    } else {
        format!(
            "dither={}",
            if profile.dither { "sierra2_4a" } else { "none" }
        )
    };
    let filter = format!(
        "fps={},scale=w='min({},iw)':h=-1:flags=lanczos,split[a][b];[a]palettegen{}[p];[b][p]paletteuse={}",
        profile.fps,
        profile.max_width,
        if transparent { "=reserve_transparent=1" } else { "" },
        paletteuse_opts
    );

    let dir = std::env::temp_dir().join(format!("tietie-ffmpeg-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir).await?;
    let input_path = dir.join("input");
    let output_path = dir.join("output.gif");
    tokio::fs::write(&input_path, input).await?;

    let run_once = |force_libvpx: bool| {
        let path = ffmpeg.path.clone();
        let inp = input_path.clone();
        let outp = output_path.clone();
        let vf = filter.clone();
        async move {
            let mut cmd = Command::new(&path);
            cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
            if force_libvpx {
                cmd.args(["-c:v", "libvpx-vp9"]);
            }
            cmd.arg("-i")
                .arg(&inp)
                .args(["-an", "-vf", &vf, "-loop", "0", "-f", "gif"])
                .arg(&outp);
            tokio::time::timeout(timeout, cmd.output()).await
        }
    };

    let mut res = run_once(transparent).await;
    let failed = match &res {
        Ok(Ok(o)) => !o.status.success(),
        _ => true,
    };
    if failed && transparent {
        res = run_once(false).await;
    }

    let final_result = match res {
        Ok(Ok(out)) if out.status.success() => tokio::fs::read(&output_path).await.map_err(Into::into),
        Ok(Ok(out)) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let msg = stderr
                .lines()
                .last()
                .unwrap_or("ffmpeg exited with non-zero status");
            Err(anyhow!("ffmpeg could not convert the file: {msg}"))
        }
        Ok(Err(e)) => Err(anyhow!("ffmpeg spawn failed: {e}")),
        Err(_) => Err(anyhow!("ffmpeg timed out")),
    };

    let _ = tokio::fs::remove_dir_all(&dir).await;
    final_result
}
