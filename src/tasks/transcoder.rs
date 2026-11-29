use serde::Deserialize;
use tokio::fs::File;

use super::{Failure, Output, filesystem, process, string};
use crate::{config::Task, db::Version};

#[derive(Deserialize)]
struct Probe {
    streams: Vec<Stream>,
    format: Format,
}

#[derive(Deserialize)]
struct Stream {
    codec_type: String,
    pix_fmt: Option<String>,
    disposition: Option<Disposition>,
}

#[derive(Deserialize)]
struct Disposition {
    attached_pic: u8,
}

#[derive(Deserialize)]
struct Format {
    format_name: String,
}

pub(super) async fn run(task: &Task, current: &Version) -> Result<Output, Failure> {
    let mut probe_cmd = process::command("ffprobe");
    probe_cmd
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file,pipe",
            "-show_entries",
            "format=format_name:stream=codec_type,pix_fmt:stream_disposition=attached_pic",
            "-of",
            "json",
            "-i",
        ])
        .arg(&current.path);
    let (status, stdout, stderr) = process::run(&mut probe_cmd, "ffprobe", 256 * 1024).await?;
    if !status.success() {
        filesystem::ensure_current(current).await?;
        return Err(process::failed("ffprobe", status, &stderr, false));
    }
    let probe: Probe = serde_json::from_slice(&stdout)
        .map_err(|err| Failure::final_error(format!("invalid ffprobe response: {err}")))?;
    let extension = current
        .path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let picture = probe.streams.iter().find(|stream| {
        stream.codec_type == "video"
            && stream
                .disposition
                .as_ref()
                .is_none_or(|d| d.attached_pic == 0)
    });

    let mut cmd = process::command("ffmpeg");
    cmd.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-xerror",
        "-y",
        "-protocol_whitelist",
        "file,pipe",
        "-i",
    ])
    .arg(&current.path);

    let output_ext = if let Some(stream) = picture
        && (probe.format.format_name.ends_with("_pipe")
            || matches!(extension.as_str(), "avif" | "heic" | "heif"))
    {
        image(&mut cmd, task, stream)?
    } else if picture.is_some() {
        video(&mut cmd, task, &extension)?
    } else if probe
        .streams
        .iter()
        .any(|stream| stream.codec_type == "audio")
    {
        let (encoder, extension) = audio_codec(task)?;
        cmd.args(["-map", "0", "-c", "copy", "-c:a", encoder]);
        bitrate(&mut cmd, task, "audiobitrate", "-b:a");
        extension
    } else {
        return Err(Failure::final_error(
            "no supported audio, video or image stream",
        ));
    };

    let destination = if same_extension(&extension, output_ext) {
        current.path.clone()
    } else {
        current.path.with_extension(output_ext)
    };
    let directory = destination
        .parent()
        .ok_or_else(|| Failure::final_error("media file has no parent directory"))?;
    let temp = filesystem::staging_file(directory, &format!(".{output_ext}"))?;
    cmd.arg(temp.path());
    let (status, _, stderr) = process::run(&mut cmd, "ffmpeg", 0).await?;
    if !status.success() {
        filesystem::ensure_current(current).await?;
        return Err(process::failed("ffmpeg", status, &stderr, false));
    }
    let length = temp
        .as_file()
        .metadata()
        .map_err(|err| Failure::io("could not inspect transcoded file", err))?
        .len();
    if length == 0 {
        return Err(Failure::final_error("ffmpeg produced an empty file"));
    }
    filesystem::ensure_current(current).await?;
    let permissions = tokio::fs::metadata(&current.path)
        .await
        .map_err(|err| Failure::io("could not read original media permissions", err))?
        .permissions();
    let staged = File::from_std(
        temp.as_file()
            .try_clone()
            .map_err(|err| Failure::io("could not open transcoded file", err))?,
    );
    staged
        .set_permissions(permissions)
        .await
        .map_err(|err| Failure::io("could not set media permissions", err))?;
    staged
        .sync_all()
        .await
        .map_err(|err| Failure::io("could not sync transcoded file", err))?;
    drop(staged);
    filesystem::publish(temp, &destination, current, true).await
}

fn same_extension(original: &str, expected: &str) -> bool {
    original == expected || matches!((original, expected), ("jpeg", "jpg") | ("m4v", "mp4"))
}

fn audio_codec(task: &Task) -> Result<(&'static str, &'static str), Failure> {
    match string(task, "audiocodec").unwrap_or("opus") {
        "opus" | "libopus" => Ok(("libopus", "opus")),
        "aac" => Ok(("aac", "m4a")),
        "mp3" | "libmp3lame" => Ok(("libmp3lame", "mp3")),
        "flac" => Ok(("flac", "flac")),
        "vorbis" | "libvorbis" => Ok(("libvorbis", "ogg")),
        codec => Err(Failure::final_error(format!(
            "unsupported audio codec {codec:?}"
        ))),
    }
}

fn image(
    cmd: &mut tokio::process::Command,
    task: &Task,
    stream: &Stream,
) -> Result<&'static str, Failure> {
    let codec = string(task, "imagecodec").unwrap_or("avif");
    let (encoder, extension) = match codec {
        "avif" | "av1" | "libaom-av1" => ("libaom-av1", "avif"),
        "webp" | "libwebp" => ("libwebp", "webp"),
        "jpg" | "jpeg" | "mjpeg" => ("mjpeg", "jpg"),
        "png" => ("png", "png"),
        _ => {
            return Err(Failure::final_error(format!(
                "unsupported image codec {codec:?}"
            )));
        }
    };
    if matches!(extension, "avif" | "jpg")
        && stream.pix_fmt.as_deref().is_some_and(|format| {
            [
                "rgba", "bgra", "argb", "abgr", "ya", "yuva", "gbrap", "pal8", "ayuv", "vuya",
            ]
            .iter()
            .any(|prefix| format.starts_with(prefix))
        })
    {
        return Err(Failure::final_error(format!(
            "the {extension} conversion would discard image transparency"
        )));
    }
    cmd.args(["-map", "0:v:0", "-frames:v", "1", "-c:v", encoder]);
    if extension == "avif" {
        cmd.args(["-cpu-used", "6", "-f", "avif"]);
    } else {
        cmd.args(["-f", "image2", "-update", "1"]);
    }
    Ok(extension)
}

fn video(
    cmd: &mut tokio::process::Command,
    task: &Task,
    input_ext: &str,
) -> Result<&'static str, Failure> {
    let video_setting = string(task, "videocodec").unwrap_or("h264");
    let encoder = match video_setting {
        "h264" | "avc" | "libx264" => "libx264",
        "h265" | "hevc" | "libx265" => "libx265",
        "av1" | "libaom-av1" => "libaom-av1",
        "vp9" | "libvpx-vp9" => "libvpx-vp9",
        _ => {
            return Err(Failure::final_error(format!(
                "unsupported video codec {video_setting:?}"
            )));
        }
    };
    let (audio, _) = audio_codec(task)?;
    let extension = match input_ext {
        "mp4" | "m4v"
            if encoder != "libvpx-vp9" && matches!(audio, "aac" | "libopus" | "libmp3lame") =>
        {
            "mp4"
        }
        "mov"
            if matches!(encoder, "libx264" | "libx265")
                && matches!(audio, "aac" | "libmp3lame") =>
        {
            "mov"
        }
        "webm"
            if matches!(encoder, "libaom-av1" | "libvpx-vp9")
                && matches!(audio, "libopus" | "libvorbis") =>
        {
            "webm"
        }
        _ => "mkv",
    };
    cmd.args(["-map", "0", "-c", "copy", "-c:V", encoder, "-c:a", audio]);
    bitrate(cmd, task, "videobitrate", "-b:v");
    bitrate(cmd, task, "audiobitrate", "-b:a");
    if let Some(max_rate) = task
        .options
        .get("videomaxrate")
        .and_then(toml::Value::as_integer)
    {
        if !matches!(encoder, "libx264" | "libx265") {
            return Err(Failure::final_error("videomaxrate requires H.264 or HEVC"));
        }
        let buffer = task
            .options
            .get("videobufsize")
            .and_then(toml::Value::as_integer)
            .or_else(|| max_rate.checked_mul(2))
            .ok_or_else(|| Failure::final_error("videomaxrate is too large"))?;
        cmd.arg("-maxrate:V")
            .arg(format!("{max_rate}k"))
            .arg("-bufsize:V")
            .arg(format!("{buffer}k"));
    }
    if let Some(crf) = task.options.get("videocrf") {
        cmd.arg("-crf").arg(crf.to_string());
        if encoder == "libvpx-vp9" && !task.options.contains_key("videobitrate") {
            cmd.args(["-b:v", "0"]);
        }
    }
    if let Some(rate) = task.options.get("videoframerate") {
        cmd.arg("-r").arg(rate.to_string());
    }
    if let Some(preset) = string(task, "videopreset") {
        if matches!(encoder, "libaom-av1" | "libvpx-vp9") {
            let speed = match preset {
                "ultrafast" | "superfast" | "veryfast" => "8",
                "faster" | "fast" => "6",
                "medium" => "4",
                "slow" | "slower" => "2",
                "veryslow" | "placebo" => "0",
                number if number.parse::<u8>().is_ok_and(|speed| speed <= 8) => number,
                _ => {
                    return Err(Failure::final_error(format!(
                        "unsupported video preset {preset:?}"
                    )));
                }
            };
            cmd.args(["-cpu-used", speed]);
        } else {
            cmd.args(["-preset", preset]);
        }
    }
    video_filters(cmd, task)?;
    Ok(extension)
}

fn video_filters(cmd: &mut tokio::process::Command, task: &Task) -> Result<(), Failure> {
    let mut filters = Vec::new();
    let mode = string(task, "videoscale").unwrap_or("down");
    if let Some(resolution) = string(task, "videoresolution") {
        let (width, height) = dimensions(resolution).ok_or_else(|| {
            Failure::final_error("videoresolution must be WIDTH:HEIGHT, with both at least 2")
        })?;
        let (w, h) = match mode {
            "down" => (format!("'min(iw,{width})'"), format!("'min(ih,{height})'")),
            "fit" => (width.to_string(), height.to_string()),
            "pad" => (
                format!("'max(2,trunc(min({width},{height}*dar)/2)*2)'"),
                format!("'max(2,trunc(min({height},{width}/dar)/2)*2)'"),
            ),
            scale => {
                return Err(Failure::final_error(format!(
                    "unsupported video scale {scale:?}"
                )));
            }
        };
        if mode == "pad" {
            filters.push(format!(
                "scale=w={w}:h={h},setsar=1,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2"
            ));
        } else {
            filters.push(format!(
                "scale=w={w}:h={h}:force_original_aspect_ratio=decrease:force_divisible_by=2"
            ));
        }
    }
    if let Some(format) = string(task, "videopixfmt") {
        if filters.is_empty() {
            filters.push("scale=iw:ih".into());
        }
        filters.push(format!("format=pix_fmts={format}"));
        cmd.arg("-pix_fmt:V").arg(format!("+{format}"));
    }
    if !filters.is_empty() {
        cmd.arg("-filter:V").arg(filters.join(","));
    }
    Ok(())
}

pub(crate) fn dimensions(resolution: &str) -> Option<(u32, u32)> {
    let (width, height) = resolution.split_once([':', 'x', 'X'])?;
    let width = width.parse().ok()?;
    let height = height.parse().ok()?;
    (width >= 2 && height >= 2).then_some((width, height))
}

fn bitrate(cmd: &mut tokio::process::Command, task: &Task, key: &str, arg: &str) {
    if let Some(rate) = task.options.get(key).and_then(toml::Value::as_integer) {
        cmd.arg(arg).arg(format!("{rate}k"));
    }
}
