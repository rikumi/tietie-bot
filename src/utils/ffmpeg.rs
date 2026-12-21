use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{anyhow, Result};
use tokio::process::Command;
use tokio::sync::Mutex;

pub const TELEGRAM_STATIC_STICKER_MAX_BYTES: usize = 512 * 1024;
pub const TELEGRAM_VIDEO_STICKER_MAX_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone)]
pub struct FfmpegInfo {
    pub path: String,
    pub has_libvpx_vp9: bool,
    pub has_libvpx_vp9_encoder: bool,
    pub has_libwebp_encoder: bool,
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

pub fn sniff_media_mime(data: &[u8]) -> Option<&'static str> {
    if data.len() >= 4 && data[0..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return Some("video/webm");
    }
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if data.len() >= 8 && data[0..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some("image/png");
    }
    if data.len() >= 3 && data[0..3] == [0xFF, 0xD8, 0xFF] {
        return Some("image/jpeg");
    }
    if data.len() >= 6 && (&data[0..6] == b"GIF87a" || &data[0..6] == b"GIF89a") {
        return Some("image/gif");
    }
    if data.len() >= 12 && &data[4..8] == b"ftyp" {
        return Some("video/mp4");
    }
    None
}

pub fn is_animated_webp(data: &[u8]) -> bool {
    if data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return false;
    }
    let mut pos = 12usize;
    while pos + 8 <= data.len() {
        let fourcc = &data[pos..pos + 4];
        let chunk_size = u32::from_le_bytes([
            data[pos + 4],
            data[pos + 5],
            data[pos + 6],
            data[pos + 7],
        ]) as usize;
        let payload_start = pos + 8;
        if fourcc == b"ANIM" {
            return true;
        }
        if fourcc == b"VP8X" && payload_start < data.len() && (data[payload_start] & 0x02) != 0 {
            return true;
        }
        let padded = chunk_size.saturating_add(chunk_size & 1);
        let Some(next) = payload_start.checked_add(padded) else {
            break;
        };
        if next <= pos {
            break;
        }
        pos = next;
    }
    false
}

pub fn is_animated_gif(data: &[u8]) -> bool {
    if data.len() < 14 || (&data[0..6] != b"GIF87a" && &data[0..6] != b"GIF89a") {
        return false;
    }
    let packed = data[10];
    let mut pos = 13usize;
    if (packed & 0x80) != 0 {
        let gct_size = 3usize << ((packed & 0x07) + 1);
        pos = pos.saturating_add(gct_size);
    }
    let mut frames = 0usize;
    while pos < data.len() {
        match data[pos] {
            0x2C => {
                // Image Descriptor
                frames += 1;
                if frames >= 2 {
                    return true;
                }
                if pos + 10 > data.len() {
                    break;
                }
                let img_packed = data[pos + 9];
                pos += 10;
                if (img_packed & 0x80) != 0 {
                    let lct_size = 3usize << ((img_packed & 0x07) + 1);
                    pos = pos.saturating_add(lct_size);
                }
                if pos >= data.len() {
                    break;
                }
                pos += 1; // LZW minimum code size
                while pos < data.len() {
                    let block_len = data[pos] as usize;
                    pos += 1;
                    if block_len == 0 {
                        break;
                    }
                    pos = pos.saturating_add(block_len);
                }
            }
            0x21 => {
                // Extension block
                pos += 2;
                while pos < data.len() {
                    let block_len = data[pos] as usize;
                    pos += 1;
                    if block_len == 0 {
                        break;
                    }
                    pos = pos.saturating_add(block_len);
                }
            }
            0x3B => break, // Trailer
            _ => break,
        }
    }
    false
}

pub fn is_already_telegram_static_sticker_webp(data: &[u8]) -> bool {
    if data.len() > TELEGRAM_STATIC_STICKER_MAX_BYTES {
        return false;
    }
    if sniff_media_mime(data) != Some("image/webp") || is_animated_webp(data) {
        return false;
    }
    let Ok(dim) = imagesize::blob_size(data) else {
        return false;
    };
    (dim.width == 512 && dim.height <= 512) || (dim.height == 512 && dim.width <= 512)
}

pub async fn probe_ffmpeg(ffmpeg_path: &str) -> Option<FfmpegInfo> {
    let mut dec_cmd = Command::new(ffmpeg_path);
    dec_cmd.args(["-hide_banner", "-decoders"]);
    let dec_out = tokio::time::timeout(Duration::from_secs(10), dec_cmd.output())
        .await
        .ok()?
        .ok()?;
    if !dec_out.status.success() {
        return None;
    }
    let dec_stdout = String::from_utf8_lossy(&dec_out.stdout);

    let mut enc_cmd = Command::new(ffmpeg_path);
    enc_cmd.args(["-hide_banner", "-encoders"]);
    let enc_stdout = match tokio::time::timeout(Duration::from_secs(10), enc_cmd.output()).await {
        Ok(Ok(o)) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => String::new(),
    };

    Some(FfmpegInfo {
        path: ffmpeg_path.to_string(),
        has_libvpx_vp9: dec_stdout.contains("libvpx-vp9"),
        has_libvpx_vp9_encoder: enc_stdout.contains("libvpx-vp9"),
        has_libwebp_encoder: enc_stdout.contains("libwebp"),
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

/// Convert an arbitrary static image (PNG, JPEG, WEBP, GIF, etc.) into a Telegram-compliant
/// static `.webp` sticker (one side exactly 512px, the other <= 512px, <= 512 KB, alpha preserved).
pub async fn transcode_to_telegram_webp_sticker(
    ffmpeg: &FfmpegInfo,
    input: &[u8],
    timeout: Duration,
) -> Result<Vec<u8>> {
    if is_already_telegram_static_sticker_webp(input) {
        return Ok(input.to_vec());
    }
    if !ffmpeg.has_libwebp_encoder {
        return Err(anyhow!("ffmpeg does not have libwebp encoder"));
    }

    let _guard = transcode_lock().lock().await;
    let dir = std::env::temp_dir().join(format!("tietie-webp-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir).await?;
    let input_path = dir.join("input");
    let output_path = dir.join("sticker.webp");
    tokio::fs::write(&input_path, input).await?;

    let vf = "scale='if(gte(iw,ih),512,-1)':'if(gte(iw,ih),-1,512)':flags=lanczos";
    let qualities = [90u8, 75, 55, 35];
    let mut last_err = anyhow!("failed to encode webp sticker");
    let mut final_result: Option<Vec<u8>> = None;

    for quality in qualities {
        let mut cmd = Command::new(&ffmpeg.path);
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
            .arg("-i")
            .arg(&input_path)
            .args([
                "-an",
                "-frames:v",
                "1",
                "-vf",
                vf,
                "-c:v",
                "libwebp",
                "-lossless",
                "0",
                "-compression_level",
                "6",
                "-q:v",
                &quality.to_string(),
                "-f",
                "webp",
            ])
            .arg(&output_path);

        match tokio::time::timeout(timeout, cmd.output()).await {
            Ok(Ok(out)) if out.status.success() => {
                let bytes = tokio::fs::read(&output_path).await?;
                if bytes.len() <= TELEGRAM_STATIC_STICKER_MAX_BYTES {
                    final_result = Some(bytes);
                    break;
                }
                last_err = anyhow!(
                    "encoded webp sticker still exceeds 512 KB ({} bytes at q={quality})",
                    bytes.len()
                );
            }
            Ok(Ok(out)) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let msg = stderr
                    .lines()
                    .last()
                    .unwrap_or("ffmpeg exited with non-zero status");
                last_err = anyhow!("ffmpeg webp conversion failed: {msg}");
                break;
            }
            Ok(Err(e)) => {
                last_err = anyhow!("ffmpeg spawn failed: {e}");
                break;
            }
            Err(_) => {
                last_err = anyhow!("ffmpeg webp conversion timed out");
                break;
            }
        }
    }

    let _ = tokio::fs::remove_dir_all(&dir).await;
    final_result.ok_or(last_err)
}

/// Convert a video / WebM / animated sticker into a Telegram-compliant VP9 `.webm` video sticker
/// (VP9 codec, one side exactly 512px and the other <= 512px, <= 3s, <= 30fps, no audio, <= 256 KB).
pub async fn transcode_to_telegram_webm_sticker(
    ffmpeg: &FfmpegInfo,
    input: &[u8],
    timeout: Duration,
) -> Result<Vec<u8>> {
    if !ffmpeg.has_libvpx_vp9_encoder {
        return Err(anyhow!("ffmpeg does not have libvpx-vp9 encoder"));
    }

    let _guard = transcode_lock().lock().await;
    let dir = std::env::temp_dir().join(format!("tietie-webm-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir).await?;
    let input_path = dir.join("input");
    let output_path = dir.join("sticker.webm");
    tokio::fs::write(&input_path, input).await?;

    let is_ebml = sniff_media_mime(input) == Some("video/webm");
    let try_libvpx_decoder = is_ebml && ffmpeg.has_libvpx_vp9;
    let scale_expr = "scale='if(gte(iw,ih),512,max(2,min(512,trunc(iw*512/ih/2)*2)))':'if(gte(iw,ih),max(2,min(512,trunc(ih*512/iw/2)*2)),512)':flags=lanczos";

    let profiles: &[(u32, u8, &str, bool)] = &[
        (30, 32, "500k", true),
        (24, 38, "300k", true),
        (20, 45, "180k", true),
        (15, 52, "120k", false),
    ];

    let mut last_err = anyhow!("failed to encode webm sticker");
    let mut final_result: Option<Vec<u8>> = None;

    for &(fps, crf, bitrate, keep_alpha) in profiles {
        let vf = format!("fps={fps},{scale_expr}");
        let pix_fmt = if keep_alpha { "yuva420p" } else { "yuv420p" };

        let run_once = |force_libvpx_dec: bool| {
            let path = ffmpeg.path.clone();
            let inp = input_path.clone();
            let outp = output_path.clone();
            let vf_arg = vf.clone();
            let crf_arg = crf.to_string();
            async move {
                let mut cmd = Command::new(&path);
                cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
                if force_libvpx_dec {
                    cmd.args(["-c:v", "libvpx-vp9"]);
                }
                cmd.arg("-i")
                    .arg(&inp)
                    .args([
                        "-an",
                        "-t",
                        "2.99",
                        "-vf",
                        &vf_arg,
                        "-c:v",
                        "libvpx-vp9",
                        "-pix_fmt",
                        pix_fmt,
                        "-auto-alt-ref",
                        "0",
                        "-b:v",
                        bitrate,
                        "-crf",
                        &crf_arg,
                        "-deadline",
                        "good",
                        "-cpu-used",
                        "4",
                        "-f",
                        "webm",
                    ])
                    .arg(&outp);
                tokio::time::timeout(timeout, cmd.output()).await
            }
        };

        let mut res = run_once(try_libvpx_decoder).await;
        let failed = match &res {
            Ok(Ok(o)) => !o.status.success(),
            _ => true,
        };
        if failed && try_libvpx_decoder {
            res = run_once(false).await;
        }

        match res {
            Ok(Ok(out)) if out.status.success() => {
                let bytes = tokio::fs::read(&output_path).await?;
                if bytes.len() <= TELEGRAM_VIDEO_STICKER_MAX_BYTES {
                    final_result = Some(bytes);
                    break;
                }
                last_err = anyhow!(
                    "encoded webm sticker exceeds 256 KB ({} bytes at fps={fps} crf={crf})",
                    bytes.len()
                );
            }
            Ok(Ok(out)) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let msg = stderr
                    .lines()
                    .last()
                    .unwrap_or("ffmpeg exited with non-zero status");
                last_err = anyhow!("ffmpeg webm conversion failed: {msg}");
                break;
            }
            Ok(Err(e)) => {
                last_err = anyhow!("ffmpeg spawn failed: {e}");
                break;
            }
            Err(_) => {
                last_err = anyhow!("ffmpeg webm conversion timed out");
                break;
            }
        }
    }

    let _ = tokio::fs::remove_dir_all(&dir).await;
    final_result.ok_or(last_err)
}
