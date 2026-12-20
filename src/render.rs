//! Execute the agent's source ranges, context cards and inspected frame
//! holds with one continuous ffmpeg encode. No model, silence threshold or
//! topic heuristic chooses edits here. Reports use output timestamps.

use std::path::Path;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::process::Command;

use crate::cards;
use crate::clips::ClipSelection;

const X264: [&str; 8] = [
    "-c:v", "libx264", "-preset", "veryfast", "-crf", "18", "-pix_fmt", "yuv420p",
];
const AAC: [&str; 4] = ["-c:a", "aac", "-b:a", "192k"];

/// Run ffmpeg or ffprobe (from PATH) and return its stdout.
async fn run(command: &mut Command) -> Result<Vec<u8>> {
    let program = command
        .as_std()
        .get_program()
        .to_string_lossy()
        .into_owned();
    let output = command
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .with_context(|| format!("could not start {program}"))?;
    if !output.status.success() {
        bail!(
            "{program} failed: {}",
            crate::app::tail(&String::from_utf8_lossy(&output.stderr), 500)
        );
    }
    Ok(output.stdout)
}

/// ffprobe's streams and format, as JSON.
pub async fn media_info(path: &Path) -> Result<Value> {
    let out = run(Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_format",
            "-of",
            "json",
        ])
        .arg(path))
    .await?;
    Ok(serde_json::from_slice(&out)?)
}

fn duration_seconds(info: &Value) -> f64 {
    info["format"]["duration"]
        .as_str()
        .and_then(|d| d.parse().ok())
        .unwrap_or(0.0)
}

/// One JPEG frame at a timestamp.
pub async fn frame(path: &Path, at_ms: i64) -> Result<Vec<u8>> {
    if at_ms < 0 {
        bail!("Frame timestamp must be nonnegative.");
    }
    let out = run(Command::new("ffmpeg")
        .args(["-v", "error", "-ss", &seconds(at_ms), "-i"])
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-f",
            "image2pipe",
            "-vcodec",
            "mjpeg",
            "-",
        ]))
    .await?;
    if out.is_empty() {
        bail!("No frame at that timestamp.");
    }
    Ok(out)
}

fn seconds(ms: i64) -> String {
    format!("{}", ms as f64 / 1000.0)
}

/// Output timeline, removed ranges and the agent's cards, holds and source.
pub fn edit_report(selection: &ClipSelection) -> Value {
    let ranges: Vec<(i64, i64, String)> = if selection.keep.is_empty() {
        vec![(
            selection.start_ms,
            selection.end_ms,
            "Original excerpt".into(),
        )]
    } else {
        selection
            .keep
            .iter()
            .map(|r| (r.start_ms, r.end_ms, r.reason.clone()))
            .collect()
    };
    let (mut timeline, mut cuts) = (Vec::new(), Vec::new());
    let mut output = 0;
    let mut previous = selection.start_ms;
    for (start, end, reason) in ranges {
        if previous < start {
            cuts.push(json!({
                "output_ms": output,
                "removed_source_start_ms": previous,
                "removed_source_end_ms": start,
                "reason": reason,
            }));
        }
        timeline.push(json!({
            "output_start_ms": output,
            "output_end_ms": output + end - start,
            "start_ms": start,
            "end_ms": end,
            "reason": reason,
        }));
        output += end - start;
        previous = end;
    }
    if previous < selection.end_ms {
        cuts.push(json!({
            "output_ms": output,
            "removed_source_start_ms": previous,
            "removed_source_end_ms": selection.end_ms,
            "reason": "End at the selected conclusion",
        }));
    }
    json!({
        "title": selection.title,
        "duration_ms": output,
        "timeline": timeline,
        "cuts": cuts,
        "annotations": selection.annotations,
        "visual_holds": selection.visual_holds,
        "source": selection.source,
    })
}

/// Render the selection into `output` and return its verified edit report.
/// Card images are kept under `assets` so retries and recovery reuse them.
pub async fn render(
    video: &Path,
    audio: &Path,
    selection: &ClipSelection,
    output: &Path,
    assets: &Path,
    http: &reqwest::Client,
) -> Result<Value> {
    let mut report = edit_report(selection);
    let info = media_info(video).await?;
    let stream = info["streams"]
        .as_array()
        .and_then(|s| s.iter().find(|s| s["codec_type"] == "video"))
        .context("The source has no video stream.")?;
    let width = stream["width"].as_u64().context("video width")? as u32;
    let height = stream["height"].as_u64().context("video height")? as u32;
    let rate = parse_rate(stream["avg_frame_rate"].as_str().unwrap_or("30/1"));
    let total = seconds(selection.duration_ms());
    let parent = output.parent().context("output has no folder")?;
    tokio::fs::create_dir_all(parent).await?;
    let work = tempfile::Builder::new()
        .prefix(".render-")
        .tempdir_in(parent)?;

    // Seek once to the bounding excerpt; every trim below is relative to it.
    let seek = [
        "-ss".to_owned(),
        seconds(selection.start_ms),
        "-t".to_owned(),
        seconds(selection.end_ms - selection.start_ms),
    ];
    let mut command = Command::new("ffmpeg");
    command
        .args(["-v", "error", "-y"])
        .args(&seek)
        .arg("-i")
        .arg(video);
    command.args(&seek).arg("-i").arg(audio);
    let mut filters = Vec::new();
    let spans = report["timeline"].as_array().cloned().unwrap_or_default();
    let count = spans.len();
    if count > 1 {
        filters.push(format!(
            "[0:v]split={count}{}",
            (0..count).map(|i| format!("[vs{i}]")).collect::<String>()
        ));
        filters.push(format!(
            "[1:a]asplit={count}{}",
            (0..count).map(|i| format!("[as{i}]")).collect::<String>()
        ));
    }
    for (i, span) in spans.iter().enumerate() {
        let start = seconds(span["start_ms"].as_i64().unwrap_or(0) - selection.start_ms);
        let end = seconds(span["end_ms"].as_i64().unwrap_or(0) - selection.start_ms);
        let (v, a) = if count > 1 {
            (format!("vs{i}"), format!("as{i}"))
        } else {
            ("0:v".into(), "1:a".into())
        };
        filters.push(format!(
            "[{v}]trim=start={start}:end={end},setpts=PTS-STARTPTS,fps={rate},setsar=1[v{i}]"
        ));
        filters.push(format!(
            "[{a}]atrim=start={start}:end={end},asetpts=PTS-STARTPTS,aresample=48000,aformat=channel_layouts=stereo[a{i}]"
        ));
    }
    filters.push(format!(
        "{}concat=n={count}:v=1:a=1[base][sound]",
        (0..count)
            .map(|i| format!("[v{i}][a{i}]"))
            .collect::<String>()
    ));
    let mut current = "base".to_owned();
    let mut index = 2;
    let mut overlay = |command: &mut Command,
                       image: &Path,
                       (x, y): (u32, u32),
                       enable: Option<(i64, i64)>,
                       target: String| {
        // One decoded frame; overlay repeats it for as long as it shows.
        command.arg("-i").arg(image);
        let enable = enable
            .map(|(s, e)| format!(":enable='gte(t,{})*lt(t,{})'", seconds(s), seconds(e)))
            .unwrap_or_default();
        filters.push(format!(
            "[{current}][{index}:v]overlay={x}:{y}{enable}[{target}]"
        ));
        current = target;
        index += 1;
    };
    // Full-screen frame holds preserve the speaker's EXISTING drawing.
    for (i, hold) in selection.visual_holds.iter().enumerate() {
        let still = work.path().join(format!("hold-{i}.jpg"));
        tokio::fs::write(&still, frame(video, hold.source_ms).await?).await?;
        overlay(
            &mut command,
            &still,
            (0, 0),
            Some((hold.start_ms, hold.end_ms)),
            format!("hold{i}"),
        );
    }
    for (i, card) in selection.annotations.iter().enumerate() {
        let path = work.path().join(format!("card-{i}.png"));
        let art = match &card.image_url {
            Some(url) => Some(cards::image_asset(http, url, assets).await?),
            None => None,
        };
        let window = Some((card.start_ms, card.end_ms));
        let (card, target) = (card.clone(), path.clone());
        let origin = tokio::task::spawn_blocking(move || {
            save_cropped(cards::card(&card, art, width, height)?, &target)
        })
        .await??;
        overlay(&mut command, &path, origin, window, format!("card{i}"));
    }
    if let Some(source) = &selection.source {
        let path = work.path().join("source.png");
        let (source, target) = (source.clone(), path.clone());
        let origin = tokio::task::spawn_blocking(move || {
            save_cropped(cards::source_bug(&source, width, height)?, &target)
        })
        .await??;
        overlay(&mut command, &path, origin, None, "attributed".into());
    }
    let partial = output.with_extension("partial.mp4");
    command
        .arg("-filter_complex")
        .arg(filters.join(";\n"))
        .args(["-map", &format!("[{current}]"), "-map", "[sound]"])
        .args(X264)
        .args(AAC)
        .args(["-t", &total, "-movflags", "+faststart"])
        .arg(&partial);
    let result = async {
        run(&mut command).await?;
        let verification = verify(&partial, selection.duration_ms()).await?;
        tokio::fs::rename(&partial, output).await?;
        Ok::<_, anyhow::Error>(verification)
    }
    .await;
    let _ = tokio::fs::remove_file(&partial).await;
    report["verification"] = result?;
    Ok(report)
}

/// Both streams present and the expected length, within 0.2 seconds.
pub async fn verify(path: &Path, duration_ms: i64) -> Result<Value> {
    let metadata = media_info(path).await?;
    let kinds: Vec<&str> = metadata["streams"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s["codec_type"].as_str())
        .collect();
    if !(kinds.contains(&"audio") && kinds.contains(&"video")) {
        bail!("Edited output is missing audio or video.");
    }
    let actual = duration_seconds(&metadata);
    let expected = duration_ms as f64 / 1000.0;
    if (actual - expected).abs() > 0.2 {
        bail!("Edited duration mismatch: {actual}s vs {expected}s.");
    }
    Ok(json!({ "duration_seconds": actual, "audio_and_video": true }))
}

/// Save a full-frame overlay cropped to its visible pixels and return where
/// they sit, so each frame blends a small box instead of a whole frame.
fn save_cropped(image: image::RgbaImage, path: &Path) -> Result<(u32, u32)> {
    let (mut left, mut top, mut right, mut bottom) = (u32::MAX, u32::MAX, 0, 0);
    for (x, y, pixel) in image.enumerate_pixels() {
        if pixel[3] > 0 {
            (left, top) = (left.min(x), top.min(y));
            (right, bottom) = (right.max(x + 1), bottom.max(y + 1));
        }
    }
    if right == 0 {
        bail!("Overlay {} is empty.", path.display());
    }
    // Even offsets and sizes keep the box aligned with 4:2:0 chroma.
    let (left, top) = (left & !1, top & !1);
    let right = (right + (right - left) % 2).min(image.width());
    let bottom = (bottom + (bottom - top) % 2).min(image.height());
    image::imageops::crop_imm(&image, left, top, right - left, bottom - top)
        .to_image()
        .save(path)?;
    Ok((left, top))
}

fn parse_rate(rate: &str) -> f64 {
    let value = match rate.split_once('/') {
        Some((n, d)) => {
            let (n, d): (f64, f64) = (n.parse().unwrap_or(0.0), d.parse().unwrap_or(0.0));
            if d == 0.0 { 0.0 } else { n / d }
        }
        None => rate.parse().unwrap_or(0.0),
    };
    if value > 0.0 { value } else { 30.0 }
}

/// A short listen across a join on the output timeline. Seek in the
/// rendered file so the audio includes the actual encode and edit.
pub async fn cut_audio(path: &Path, at_ms: i64) -> Result<Vec<u8>> {
    anyhow::ensure!(at_ms >= 0, "Audio timestamp must be nonnegative.");
    let start = (at_ms - 4096).max(0);
    let out = run(Command::new("ffmpeg")
        .args(["-v", "error", "-ss", &seconds(start), "-i"])
        .arg(path)
        .args([
            "-t",
            &seconds(8192),
            "-map",
            "0:a:0",
            "-map_metadata",
            "-1",
            "-ac",
            "1",
            "-ar",
            "16000",
            "-b:a",
            "64k",
            "-f",
            "mp3",
            "-",
        ]))
    .await?;
    anyhow::ensure!(out.len() > 512, "No audio at that timestamp.");
    Ok(out)
}
