//! MP3 downloads: YouTube's best audio through yt-dlp, FFmpeg to MP3 (LAME VBR quality 0, "V0", about 245 kbit/s),
//! ID3v2.3 tags from what yt-dlp knows and the thumbnail as the cover, saved into the MP3 folder the person chose. No
//! Azure, no AI, nothing is uploaded anywhere.
//!
//! Its own queue beside the transcript queue, two downloads at once (`MAX_ACTIVE`). Jobs are kept in
//! `<data>/mp3/jobs.json` (written coalesced, outside the lock; a playlist's waiting videos are a compact list, not job
//! records) and survive a restart: a download that was running starts again (it costs nothing), unless its file is
//! already in its folder. A failure a retry could fix is
//! retried by itself with a growing pause; a video that cannot be had (private, members only, age-restricted, removed)
//! fails at once with the reason. The file is written under a hidden temporary name in the MP3 folder and gets its
//! final name only once it is complete and checked, so a half file never carries the video's title; an existing file
//! is never replaced ("Title (2).mp3").
use crate::process::{self, Lines, run_lines};
use futures_util::future::BoxFuture;
use parking_lot::Mutex;
use scribe_common::{
    Error, Result, Settings, SharedSettings, atomic_json, create_transient_json, now,
    read_json_optional,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{sync::Notify, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use unicode_normalization::UnicodeNormalization;

/// LAME's variable bitrate quality 0 ("V0"): transparent for music, about 245 kbit/s on average.
pub const VBR_QUALITY: &str = "0";
/// Finished jobs kept for the popup and the cards (all unfinished ones are always kept).
const KEEP_FINISHED: usize = 300;
/// Attempts before a failure that a retry could fix is shown.
pub const MAX_ATTEMPTS: u32 = 4;
const TEMP_PREFIX: &str = ".redline-";
const TEMP_SUFFIX: &str = ".mp3.part";
/// The longest file name stem, in bytes: file systems allow 255, and " (999).mp3" and the temporary name need room.
const STEM_BYTES: usize = 180;
pub const NO_FOLDER: &str = "No MP3 folder was chosen, so the download was cancelled.";
/// yt-dlp itself cannot run as asked (too old for an option Redline uses, broken install): no retry helps.
pub const SETUP: &str = "yt-dlp on this computer is out of date or not set up. Update it, then double-click Install Helper.command in Redline’s helper folder.";
pub const NO_PLAYLIST_FOLDER: &str = "No folder was chosen, so the playlist was not downloaded.";
/// Downloads at once (a playlist's videos, or single MP3s): fast, and gentle with YouTube.
pub const MAX_ACTIVE: usize = 2;
/// The most videos one playlist download takes.
pub const MAX_PLAYLIST: usize = 5000;
pub const FOLDER_GONE: &str =
    "The MP3 folder is unavailable. Choose it again in Transcripts settings, MP3 folder.";
const FOLDER_FULL: &str =
    "The MP3 could not be written to its folder. Check that the folder exists and has free space.";

/// Statuses a job moves through: `folder` (waiting for the person to choose the MP3 folder), `queued`, `downloading`,
/// `converting`, `retrying` (waiting before the next attempt), then `saved`, `failed` or `cancelled`.
pub fn active(status: &str) -> bool {
    matches!(
        status,
        "folder" | "queued" | "downloading" | "converting" | "retrying"
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retry {
    /// The video cannot be had this way: say why and stop.
    Never,
    /// A network or tool blip: try again soon.
    Soon,
    /// YouTube's bot check: it usually passes after a pause, the way the player's own retry does (20 s, 1 min, 3 min).
    BotCheck,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub message: String,
    pub retry: Retry,
    pub cancelled: bool,
}
impl Failure {
    pub fn permanent(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry: Retry::Never,
            cancelled: false,
        }
    }
    pub fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry: Retry::Soon,
            cancelled: false,
        }
    }
    fn cancel() -> Self {
        Self {
            message: "Cancelled.".into(),
            retry: Retry::Never,
            cancelled: true,
        }
    }
}
impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        if error.status == 499 {
            Self::cancel()
        } else if error.status == 503 {
            // A missing tool: setup, not a blip.
            Self::permanent(error.message)
        } else {
            Self::transient(error.message)
        }
    }
}

/// yt-dlp could not run as asked: an option it does not know (an old yt-dlp), its usage text, a broken Python install.
/// Exit code 2 is how yt-dlp reports a usage error.
pub fn setup_error(stderr: &[u8], code: Option<i32>) -> bool {
    let text = String::from_utf8_lossy(stderr).to_lowercase();
    code == Some(2)
        || [
            "no such option",
            "usage: yt-dlp",
            "unrecognized arguments",
            "modulenotfounderror",
            "importerror",
            "bad interpreter",
            "requires python",
            "unsupported python",
            "command not found",
        ]
        .iter()
        .any(|part| text.contains(part))
}

/// A finished yt-dlp run's failure, setup errors first.
pub fn classify_run(stderr: &[u8], code: Option<i32>) -> Failure {
    if setup_error(stderr, code) {
        return Failure::permanent(SETUP);
    }
    classify(stderr)
}

/// What yt-dlp's error output means for an MP3: a reason in plain words, and whether trying again could help.
pub fn classify(stderr: &[u8]) -> Failure {
    if setup_error(stderr, None) {
        return Failure::permanent(SETUP);
    }
    let text = String::from_utf8_lossy(stderr).to_lowercase();
    let has = |parts: &[&str]| parts.iter().any(|part| text.contains(part));
    if has(&[
        "members-only",
        "join this channel",
        "available to this channel's members",
        "available to this channel’s members",
    ]) {
        return Failure::permanent("This video is for the channel's members only.");
    }
    if has(&["private video", "video is private"]) {
        return Failure::permanent("This video is private.");
    }
    if has(&[
        "confirm your age",
        "age-restricted",
        "age restricted",
        "inappropriate for some users",
    ]) {
        return Failure::permanent(
            "This video is age-restricted: YouTube shows it only to signed-in viewers.",
        );
    }
    if has(&[
        "available in your country",
        "available in your region",
        "not available in your country",
        "not available in your region",
        "blocked it in your country",
        "geo restrict",
    ]) {
        return Failure::permanent("This video is not available in your region.");
    }
    if has(&[
        "premieres in",
        "live event will begin",
        "this live event",
        "is_upcoming",
        "will begin in",
    ]) {
        return Failure::permanent(
            "This is a live stream or premiere that has not finished yet. Try again once the recording is up.",
        );
    }
    if has(&[
        "video unavailable",
        "video is unavailable",
        "video is not available",
        "has been removed",
        "no longer available",
        "account associated with this video has been terminated",
        "this video does not exist",
        "incomplete youtube id",
        "copyright",
    ]) {
        return Failure::permanent("This video is unavailable or was removed.");
    }
    if has(&[
        "not a bot",
        "bot verification",
        "confirm you're",
        "confirm you’re",
    ]) {
        return Failure {
            message: "YouTube asked to confirm this is not a bot.".into(),
            retry: Retry::BotCheck,
            cancelled: false,
        };
    }
    if has(&["requested format is not available"]) {
        return Failure::permanent("YouTube offered no audio for this video.");
    }
    if has(&["no space left", "disk full", "read-only file system"]) {
        return Failure::permanent(FOLDER_FULL);
    }
    if has(&["http error 429", "too many requests"]) {
        return Failure {
            message: "YouTube is limiting downloads right now.".into(),
            retry: Retry::BotCheck,
            cancelled: false,
        };
    }
    // Network errors, timeouts, HTTP 5xx and googlevideo's 403s, a broken fragment: all worth another try.
    Failure::transient("The download was interrupted.")
}

/// A video that cannot be had at all (private, removed, members only, age-restricted, region-blocked, not yet
/// recorded): in a playlist it is skipped with that reason rather than listed as needing attention.
pub fn unavailable(failure: &Failure) -> bool {
    failure.retry == Retry::Never
        && [
            "This video is private.",
            "This video is unavailable or was removed.",
            "This video is for the channel's members only.",
            "This video is age-restricted: YouTube shows it only to signed-in viewers.",
            "This video is not available in your region.",
            "This is a live stream or premiere that has not finished yet. Try again once the recording is up.",
        ]
        .contains(&failure.message.as_str())
}

/// The pause before attempt `attempts + 1`, or None when the failure is final.
pub fn backoff(retry: Retry, attempts: u32) -> Option<Duration> {
    if attempts >= MAX_ATTEMPTS || attempts == 0 {
        return None;
    }
    let index = (attempts - 1) as usize;
    match retry {
        Retry::Never => None,
        Retry::Soon => [5, 30, 120].get(index).map(|s| Duration::from_secs(*s)),
        Retry::BotCheck => [20, 60, 180].get(index).map(|s| Duration::from_secs(*s)),
    }
}

/// A video title as a file name that macOS, Windows and Linux all accept: no path or reserved characters, no control
/// characters, no leading dot (hidden) or trailing dot/space (Windows), no reserved device name, at most `STEM_BYTES`.
/// Letters of every script and emoji stay.
pub fn file_stem(title: &str, video: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = title.nfc().collect();
    for (index, c) in chars.iter().copied().enumerate() {
        match c {
            '/' | '\\' | '|' => out.push('-'),
            ':' => {
                if chars.get(index + 1).is_some_and(|n| n.is_whitespace()) {
                    out.push_str(" -");
                } else {
                    out.push('-');
                }
            }
            '"' => out.push('\''),
            // Kept apart only between two words ("what?why"), else simply left out ("END?!" is "END!").
            '*' | '?' | '<' | '>' => {
                let word = |c: Option<&char>| c.is_some_and(|c| c.is_alphanumeric());
                if index > 0 && word(chars.get(index - 1)) && word(chars.get(index + 1)) {
                    out.push(' ');
                }
            }
            c if c.is_control()
                || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}') =>
            {
                out.push(' ')
            }
            c if c.is_whitespace() => out.push(' '),
            c => out.push(c),
        }
    }
    let collapsed = out
        .split(' ')
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let mut stem = collapsed
        .trim_start_matches(['.', ' ', '-'])
        .trim_end_matches(['.', ' '])
        .to_owned();
    if stem.len() > STEM_BYTES {
        let mut end = STEM_BYTES;
        while !stem.is_char_boundary(end) {
            end -= 1;
        }
        stem.truncate(end);
        stem = stem.trim_end_matches(['.', ' ', '-']).to_owned();
    }
    let device = stem
        .split('.')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let reserved = matches!(device.as_str(), "con" | "prn" | "aux" | "nul")
        || ((device.starts_with("com") || device.starts_with("lpt"))
            && device.len() == 4
            && matches!(device.as_bytes()[3], b'1'..=b'9'));
    if reserved {
        stem.push_str(" (audio)");
    }
    if stem.is_empty() {
        return video.to_owned();
    }
    stem
}

/// The n-th name tried for a stem: `Title.mp3`, `Title (2).mp3`, …
pub fn file_name(stem: &str, n: u32) -> String {
    if n <= 1 {
        format!("{stem}.mp3")
    } else {
        format!("{stem} ({n}).mp3")
    }
}

/// Gives a complete temporary file its final name in the same folder without ever replacing a file: a hard link
/// fails when the name exists (on case-insensitive file systems too), so the first free name wins even against another
/// program writing the same name. A file system without hard links (exFAT, some shares) takes a rename to a name that
/// was free a moment ago.
pub fn publish(temp: &Path, folder: &Path, stem: &str) -> std::io::Result<PathBuf> {
    std::fs::File::open(temp)?.sync_all()?;
    for n in 1..=999 {
        let target = folder.join(file_name(stem, n));
        match std::fs::hard_link(temp, &target) {
            Ok(()) => {
                std::fs::remove_file(temp)?;
                return Ok(target);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                if std::fs::symlink_metadata(&target).is_ok() {
                    continue;
                }
                std::fs::rename(temp, &target)?;
                return Ok(target);
            }
        }
    }
    Err(std::io::Error::other("Too many files with this name."))
}

/// yt-dlp's progress template line (`ytc-dl <downloaded> <total> <estimate>`) as a percent.
pub fn download_percent(line: &str) -> Option<f64> {
    let mut parts = line.strip_prefix("ytc-dl ")?.split_whitespace();
    let done: f64 = parts.next()?.parse().ok()?;
    let total = parts.next().and_then(|v| v.parse::<f64>().ok());
    let estimate = parts.next().and_then(|v| v.parse::<f64>().ok());
    let total = total.or(estimate).filter(|t| t.is_finite() && *t > 0.)?;
    Some((done / total * 100.).clamp(0., 100.))
}

/// FFmpeg's `-progress` line `out_time_us=…` as a percent of `duration` seconds.
pub fn convert_percent(line: &str, duration: f64) -> Option<f64> {
    let micros: f64 = line.strip_prefix("out_time_us=")?.trim().parse().ok()?;
    (duration.is_finite() && duration > 0.)
        .then(|| (micros / 1e6 / duration * 100.).clamp(0., 100.))
}

fn tag_value(value: &Value) -> Option<String> {
    let text: String = match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    let clean: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .chars()
        .take(500)
        .collect();
    (!clean.is_empty()).then_some(clean)
}

/// The ID3 tags yt-dlp knows for a video: a music video's track, artist and album when YouTube names them, else the
/// video's title and channel; the year; the source address as a comment.
pub fn tags(info: &Value, video: &str) -> Vec<(String, String)> {
    let first = |keys: &[&str]| keys.iter().find_map(|k| tag_value(&info[*k]));
    let mut out = vec![];
    if let Some(title) = first(&["track", "title"]) {
        out.push(("title".into(), title));
    }
    if let Some(artist) =
        first(&["artist", "artists", "creator", "uploader", "channel"]).or_else(|| {
            info["artists"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(tag_value)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .filter(|s| !s.is_empty())
        })
    {
        out.push(("artist".into(), artist));
    }
    if let Some(album) = first(&["album"]) {
        out.push(("album".into(), album));
    }
    if let Some(album_artist) = first(&["album_artist"]) {
        out.push(("album_artist".into(), album_artist));
    }
    let year = first(&["release_year"]).or_else(|| {
        first(&["release_date", "upload_date"])
            .filter(|d| d.len() >= 4 && d[..4].bytes().all(|b| b.is_ascii_digit()))
            .map(|d| d[..4].to_owned())
    });
    if let Some(year) = year {
        out.push(("date".into(), year));
    }
    out.push((
        "comment".into(),
        format!("https://www.youtube.com/watch?v={video}"),
    ));
    out
}

/// yt-dlp's download of the best audio and the thumbnail, with progress lines on stdout.
pub fn download_arguments(settings: &Settings, info: &Path, work: &Path) -> Result<Vec<String>> {
    let mut args = process::ytdlp_arguments(settings)?;
    args.extend([
        "--format".into(),
        "bestaudio/best".into(),
        "--no-simulate".into(),
        "--no-mtime".into(),
        "--no-part".into(),
        "--progress".into(),
        "--newline".into(),
        "--progress-template".into(),
        "download:ytc-dl %(progress.downloaded_bytes)s %(progress.total_bytes)s %(progress.total_bytes_estimate)s".into(),
        "--write-thumbnail".into(),
        "--output".into(),
        work.join("source.%(ext)s").to_string_lossy().into_owned(),
        "--output".into(),
        format!("thumbnail:{}", work.join("cover.%(ext)s").to_string_lossy()),
        "--print".into(),
        "after_move:filepath".into(),
        "--load-info-json".into(),
        info.to_string_lossy().into_owned(),
    ]);
    Ok(args)
}

/// FFmpeg: the source's first audio stream to MP3 at VBR V0, nothing else from the source.
pub fn encode_arguments(ffmpeg: &Path, source: &Path, out: &Path) -> Vec<String> {
    let mut args = vec![ffmpeg.to_string_lossy().into_owned()];
    args.extend(process::words(&[
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-y",
        "-i",
    ]));
    args.push(source.to_string_lossy().into_owned());
    args.extend(process::words(&[
        "-map",
        "0:a:0",
        "-vn",
        "-sn",
        "-dn",
        "-map_metadata",
        "-1",
        "-c:a",
        "libmp3lame",
        "-q:a",
        VBR_QUALITY,
        "-progress",
        "pipe:1",
        "-nostats",
        "-f",
        "mp3",
    ]));
    args.push(out.to_string_lossy().into_owned());
    args
}

/// FFmpeg: the MP3 copied as it is, the cover as an attached JPEG picture, the tags as ID3v2.3 (what most players read)
/// plus ID3v1.
pub fn tag_arguments(
    ffmpeg: &Path,
    audio: &Path,
    cover: Option<&Path>,
    tags: &[(String, String)],
    out: &Path,
) -> Vec<String> {
    let mut args = vec![ffmpeg.to_string_lossy().into_owned()];
    args.extend(process::words(&[
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-y",
        "-i",
    ]));
    args.push(audio.to_string_lossy().into_owned());
    if let Some(cover) = cover {
        args.push("-i".into());
        args.push(cover.to_string_lossy().into_owned());
    }
    args.extend(process::words(&["-map", "0:a:0"]));
    if cover.is_some() {
        args.extend(process::words(&[
            "-map",
            "1:v:0",
            "-c:v",
            "mjpeg",
            "-q:v",
            "2",
            "-vf",
            "scale='min(1280,iw)':-2:flags=lanczos,format=yuvj420p",
            "-disposition:v:0",
            "attached_pic",
            "-metadata:s:v",
            "title=Album cover",
            "-metadata:s:v",
            "comment=Cover (front)",
        ]));
    }
    args.extend(process::words(&[
        "-c:a",
        "copy",
        "-map_metadata",
        "-1",
        "-id3v2_version",
        "3",
        "-write_id3v1",
        "1",
    ]));
    for (key, value) in tags {
        args.push("-metadata".into());
        args.push(format!("{key}={value}"));
    }
    args.extend(process::words(&["-f", "mp3"]));
    args.push(out.to_string_lossy().into_owned());
    args
}

pub type Report = Arc<dyn Fn(Value) + Send + Sync>;
/// One download, from the video to its final file. Injected so the queue's rules are tested without the network.
pub trait Mp3Runner: Send + Sync {
    fn run(
        &self,
        settings: Settings,
        job: Value,
        folder: PathBuf,
        work: PathBuf,
        report: Report,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, std::result::Result<PathBuf, Failure>>;
}

#[derive(Default)]
pub struct RealRunner;
impl Mp3Runner for RealRunner {
    fn run(
        &self,
        settings: Settings,
        job: Value,
        folder: PathBuf,
        work: PathBuf,
        report: Report,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, std::result::Result<PathBuf, Failure>> {
        Box::pin(async move { run_real(&settings, &job, &folder, &work, &report, &cancel).await })
    }
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}
fn failed_lines(lines: &Lines) -> Option<Failure> {
    (!lines.success).then(|| classify_run(&lines.stderr, lines.code))
}
fn probe_duration(probe: &Value) -> Option<f64> {
    let parse = |v: &Value| {
        v.as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .or(v.as_f64())
    };
    probe["streams"]
        .as_array()
        .and_then(|s| s.iter().find_map(|s| parse(&s["duration"])))
        .or_else(|| parse(&probe["format"]["duration"]))
        .filter(|d| d.is_finite() && *d > 0.)
}
async fn probe(
    settings: &Settings,
    path: &Path,
    work: &Path,
    cancel: &CancellationToken,
) -> std::result::Result<Value, Failure> {
    let ffprobe = process::executable(settings, "ffprobe")?;
    let mut args = vec![ffprobe.to_string_lossy().into_owned()];
    args.extend(process::words(&[
        "-v",
        "error",
        "-show_entries",
        "stream=codec_type,codec_name,duration:format=duration",
        "-of",
        "json",
    ]));
    args.push(path.to_string_lossy().into_owned());
    let lines = run_lines(
        &args,
        work,
        "Could not inspect the audio.",
        Duration::from_secs(60),
        cancel,
        |_| true,
    )
    .await?;
    if !lines.success {
        return Err(Failure::transient("FFmpeg could not read the audio."));
    }
    serde_json::from_str(&lines.stdout.join("\n"))
        .map_err(|_| Failure::transient("FFmpeg could not read the audio."))
}

/// Checks a finished MP3: an MP3 audio stream as long as the video (a second or 1 % of slack).
pub fn verify(probe: &Value, expected: f64) -> std::result::Result<f64, Failure> {
    let streams = probe["streams"].as_array().cloned().unwrap_or_default();
    let audio = streams.iter().find(|s| s["codec_type"] == "audio");
    if audio.is_none_or(|a| a["codec_name"] != "mp3") {
        return Err(Failure::transient("The converted file is not an MP3."));
    }
    let parse = |v: &Value| v.as_str().and_then(|s| s.parse::<f64>().ok());
    let duration = parse(&probe["format"]["duration"])
        .or_else(|| audio.and_then(|a| parse(&a["duration"])))
        .filter(|d| d.is_finite() && *d > 0.)
        .ok_or_else(|| Failure::transient("The converted MP3 has no length."))?;
    if expected > 0. {
        let slack = (expected * 0.01).max(2.);
        if (duration - expected).abs() > slack {
            return Err(Failure::transient(
                "The converted MP3 is not as long as the video.",
            ));
        }
    }
    Ok(duration)
}

async fn run_real(
    settings: &Settings,
    job: &Value,
    folder: &Path,
    work_root: &Path,
    report: &Report,
    cancel: &CancellationToken,
) -> std::result::Result<PathBuf, Failure> {
    let video = text(job, "video_id").to_owned();
    let id = text(job, "id").to_owned();
    if !crate::jobs::valid_video(&video) || !crate::jobs::valid_id(&id) {
        return Err(Failure::permanent("The download record is invalid."));
    }
    if !folder_returns(folder, cancel).await {
        return Err(Failure::permanent(gone_message(job)));
    }
    std::fs::create_dir_all(work_root)
        .map_err(|_| Failure::transient("The helper's working folder is unavailable."))?;
    let temporary = tempfile::Builder::new()
        .prefix(&format!("mp3-{id}-"))
        .tempdir_in(work_root)
        .map_err(|_| Failure::transient("The helper's working folder is unavailable."))?;
    // A name of its own for each attempt: a child an earlier helper left running after a crash can never write into
    // this attempt's file.
    let temp_out = folder.join(format!(
        "{TEMP_PREFIX}{id}-{}{TEMP_SUFFIX}",
        uuid::Uuid::new_v4().simple()
    ));
    let result = convert(
        settings,
        job,
        &video,
        folder,
        temporary.path(),
        &temp_out,
        report,
        cancel,
    )
    .await;
    // Whatever happened, the hidden temporary file never stays behind (on success it already has its final name).
    let _ = std::fs::remove_file(&temp_out);
    let _ = temporary.close();
    result
}

#[allow(clippy::too_many_arguments)]
async fn convert(
    settings: &Settings,
    job: &Value,
    video: &str,
    folder: &Path,
    work: &Path,
    temp_out: &Path,
    report: &Report,
    cancel: &CancellationToken,
) -> std::result::Result<PathBuf, Failure> {
    let url = format!("https://www.youtube.com/watch?v={video}");
    report(json!({"message":"Reading video details"}));
    let mut args = process::ytdlp_arguments(settings)?;
    args.extend([
        "--format".into(),
        "bestaudio/best".into(),
        "--dump-single-json".into(),
        "--skip-download".into(),
        url.clone(),
    ]);
    let lines = run_lines(
        &args,
        work,
        "Could not read this YouTube video.",
        Duration::from_secs(180),
        cancel,
        |_| true,
    )
    .await?;
    if let Some(failure) = failed_lines(&lines) {
        return Err(failure);
    }
    let info: Value = serde_json::from_str(&lines.stdout.join("\n"))
        .map_err(|_| Failure::transient("YouTube returned unreadable video details."))?;
    if !info.is_object() {
        return Err(Failure::transient(
            "YouTube returned unreadable video details.",
        ));
    }
    if info["is_live"] == true
        || matches!(
            text(&info, "live_status"),
            "is_live" | "is_upcoming" | "post_live"
        )
    {
        return Err(Failure::permanent(
            "This is a live stream or premiere that has not finished yet. Try again once the recording is up.",
        ));
    }
    if info["id"] != video {
        return Err(Failure::permanent(
            "YouTube returned a different video, so the download was stopped.",
        ));
    }
    let title = tag_value(&info["title"]).unwrap_or_else(|| video.to_owned());
    let expected = info["duration"]
        .as_f64()
        .filter(|d| d.is_finite() && *d > 0.)
        .unwrap_or(0.);
    report(json!({"title":title,"duration":expected,"message":"Downloading audio","progress":0}));
    let info_path = work.join("info.json");
    create_transient_json(&info_path, &info)
        .map_err(|_| Failure::transient("The helper's working folder is unavailable."))?;
    let args = download_arguments(settings, &info_path, work)?;
    let mut shown = -1i64;
    let lines = run_lines(
        &args,
        work,
        "Could not download the audio.",
        Duration::from_secs(6 * 3600),
        cancel,
        |line| {
            if let Some(percent) = download_percent(line) {
                let whole = percent.floor() as i64;
                if whole != shown {
                    shown = whole;
                    report(json!({"progress":whole}));
                }
                return false;
            }
            !line.trim().is_empty()
        },
    )
    .await?;
    if let Some(failure) = failed_lines(&lines) {
        return Err(failure);
    }
    let _ = std::fs::remove_file(&info_path);
    let canonical_work = work
        .canonicalize()
        .map_err(|_| Failure::transient("The helper's working folder is unavailable."))?;
    let source = lines
        .stdout
        .iter()
        .rev()
        .map(|l| PathBuf::from(l.trim()))
        .find(|p| p.is_file())
        .and_then(|p| p.canonicalize().ok())
        .filter(|p| p.parent() == Some(canonical_work.as_path()))
        .ok_or_else(|| Failure::transient("YouTube did not deliver an audio file."))?;
    let cover = std::fs::read_dir(work)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_stem().is_some_and(|s| s == "cover")
                && p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                    matches!(
                        e.to_ascii_lowercase().as_str(),
                        "jpg" | "jpeg" | "png" | "webp"
                    )
                })
        });
    let source_probe = probe(settings, &source, work, cancel).await?;
    let duration = probe_duration(&source_probe)
        .or((expected > 0.).then_some(expected))
        .ok_or_else(|| Failure::transient("The downloaded audio has no length."))?;
    if expected > 0. && duration + 3. < expected {
        return Err(Failure::transient(
            "The downloaded audio is shorter than the video.",
        ));
    }
    report(json!({"status":"converting","progress":0,"message":"Converting to MP3"}));
    let ffmpeg = process::executable(settings, "ffmpeg")?;
    let audio = work.join("audio.mp3");
    let mut shown = -1i64;
    let lines = run_lines(
        &encode_arguments(&ffmpeg, &source, &audio),
        work,
        "Could not convert the audio.",
        Duration::from_secs_f64((duration * 2.).max(600.)),
        cancel,
        |line| {
            if let Some(percent) = convert_percent(line, duration) {
                let whole = percent.floor() as i64;
                if whole != shown {
                    shown = whole;
                    report(json!({"progress":whole}));
                }
            }
            false
        },
    )
    .await?;
    if !lines.success {
        if String::from_utf8_lossy(&lines.stderr)
            .to_lowercase()
            .contains("no space left")
        {
            return Err(Failure::permanent(FOLDER_FULL));
        }
        return Err(Failure::transient("FFmpeg could not convert the audio."));
    }
    let _ = std::fs::remove_file(&source);
    let mut tags = tags(&info, video);
    playlist_tags(&mut tags, job);
    // Which download wrote this file: a restart accepts only its own file as proof it finished.
    if let Some(id) = job["id"].as_str().filter(|id| crate::jobs::valid_id(id)) {
        tags.push(("redline_job".into(), id.to_owned()));
    }
    if cancel.is_cancelled() {
        return Err(Failure::cancel());
    }
    if !folder_returns(folder, cancel).await {
        return Err(Failure::permanent(gone_message(job)));
    }
    let mut tagged = false;
    for with_cover in [cover.is_some(), false] {
        let lines = run_lines(
            &tag_arguments(
                &ffmpeg,
                &audio,
                if with_cover { cover.as_deref() } else { None },
                &tags,
                temp_out,
            ),
            work,
            "Could not write the MP3.",
            Duration::from_secs(600),
            cancel,
            |_| false,
        )
        .await?;
        if lines.success {
            tagged = true;
            break;
        }
        let _ = std::fs::remove_file(temp_out);
        if !with_cover {
            break;
        }
    }
    if !tagged {
        return Err(write_failure(folder, job, cancel, Failure::transient(FOLDER_FULL)).await);
    }
    let final_probe = probe(settings, temp_out, work, cancel).await?;
    verify(&final_probe, duration)?;
    if cancel.is_cancelled() {
        return Err(Failure::cancel());
    }
    match publish(
        temp_out,
        folder,
        &playlist_stem(job, &file_stem(&title, video)),
    ) {
        Ok(path) => Ok(path),
        Err(_) => Err(write_failure(folder, job, cancel, Failure::permanent(FOLDER_FULL)).await),
    }
}

/// How long a folder must stay away (a network share or a drive remounting) before it counts as gone, and how often
/// it is looked for meanwhile: every quarter second, so a folder back for a moment between two absences is seen.
pub const FOLDER_GRACE: Duration = Duration::from_secs(12);
pub const FOLDER_POLL: Duration = Duration::from_millis(250);
pub const FOLDER_BACK: &str = "The folder was unavailable for a moment.";

/// True when the folder is there, or comes back within `FOLDER_GRACE`.
pub async fn folder_returns(folder: &Path, cancel: &CancellationToken) -> bool {
    if folder.is_dir() {
        return true;
    }
    let until = tokio::time::Instant::now() + FOLDER_GRACE;
    while tokio::time::Instant::now() < until {
        tokio::select! {
            _ = cancel.cancelled() => return folder.is_dir(),
            _ = tokio::time::sleep(FOLDER_POLL) => {}
        }
        if folder.is_dir() {
            return true;
        }
    }
    false
}

/// Why writing into the folder failed: it is gone (after the grace), it was away a moment (try again), or it is there
/// and refused the file (`present`: full, read-only).
pub async fn write_failure(
    folder: &Path,
    job: &Value,
    cancel: &CancellationToken,
    present: Failure,
) -> Failure {
    if folder.is_dir() {
        return present;
    }
    if folder_returns(folder, cancel).await {
        Failure::transient(FOLDER_BACK)
    } else {
        Failure::permanent(gone_message(job))
    }
}

// ---------------------------------------------------------------- playlists, pure parts

/// A playlist position as the start of a file name, zero-padded to the playlist's size (at least two digits) so the
/// files sort in playlist order: `01`, `012`.
pub fn position_prefix(position: u64, total: u64) -> String {
    let width = total.max(position).to_string().len().max(2);
    format!("{position:0width$}")
}

/// A playlist video's file name stem: `01 - Title`. A single MP3 keeps its title alone.
pub fn playlist_stem(job: &Value, stem: &str) -> String {
    match (job["position"].as_u64(), job["total"].as_u64()) {
        (Some(position), Some(total)) => format!("{} - {stem}", position_prefix(position, total)),
        _ => stem.to_owned(),
    }
}

/// A playlist video's tags: the album is the playlist, the track number its place in it.
pub fn playlist_tags(tags: &mut Vec<(String, String)>, job: &Value) {
    let Some(album) = job["album"].as_str().filter(|a| !a.is_empty()) else {
        return;
    };
    tags.retain(|(k, _)| k != "album" && k != "track");
    tags.push(("album".into(), album.chars().take(500).collect()));
    if let (Some(position), Some(total)) = (job["position"].as_u64(), job["total"].as_u64()) {
        tags.push(("track".into(), format!("{position}/{total}")));
    }
}

/// One video of a playlist listing: its place, id, title, and why it is skipped (None: it is downloaded).
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub position: u64,
    pub id: String,
    pub title: String,
    pub skip: Option<&'static str>,
}

/// yt-dlp's flat listing of a playlist (`--flat-playlist --dump-single-json`): its title and every entry in order.
/// What cannot be had is marked with the reason and never stops the rest.
pub fn parse_listing(listing: &Value) -> (String, Vec<Entry>) {
    let title = tag_value(&listing["title"]).unwrap_or_default();
    let mut entries = vec![];
    for (index, entry) in listing["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .take(MAX_PLAYLIST)
    {
        let id = text(entry, "id").to_owned();
        let name = tag_value(&entry["title"]).unwrap_or_default();
        let availability = text(entry, "availability");
        let skip = if !crate::jobs::valid_video(&id) {
            Some("Not a video")
        } else if name == "[Private video]" || availability == "private" {
            Some("Private video")
        } else if matches!(name.as_str(), "[Deleted video]" | "[Unavailable video]") {
            Some("Removed from YouTube")
        } else if availability == "subscriber_only" {
            Some("Members only")
        } else if availability == "premium_only" {
            Some("YouTube Premium only")
        } else if availability == "needs_auth" {
            Some("Needs sign-in (age-restricted)")
        } else if matches!(text(entry, "live_status"), "is_live" | "is_upcoming") {
            Some("Live or upcoming")
        } else {
            None
        };
        entries.push(Entry {
            position: entry["playlist_index"].as_u64().unwrap_or(index as u64 + 1),
            id,
            title: if name.is_empty() {
                text(entry, "id").to_owned()
            } else {
                name
            },
            skip,
        });
    }
    (title, entries)
}

/// A YouTube playlist id: letters, digits, `_` and `-`. Watch later, Liked videos and Mixes are not lists yt-dlp can
/// read without an account, or have no end.
pub fn valid_list(id: &str) -> bool {
    (10..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && !matches!(id, "WL" | "LL")
        && !id.starts_with("RD")
}

/// The video an MP3 came from, read from its own ID3 tag (the source address Redline writes as the comment: a `TXXX`
/// or `COMM` frame). Reads frame headers only, skipping the cover, so a folder of hundreds of files is quick. None for
/// a file without it (made elsewhere, or not an MP3). FFmpeg 7 writes the `comment` tag as `TXXX:comment` (it cannot
/// write a `COMM` frame); players that show only `COMM` do not show the address, which is fine: it is Redline's mark.
pub fn mp3_source(path: &Path) -> Option<String> {
    mp3_marks(path).video
}

/// Redline's two marks in an MP3's own ID3 tag: the video it came from (the `comment`, its source address) and the
/// download that wrote it (`redline_job`, an opaque id), so a restart can tell this download's file from an older one.
#[derive(Default, Debug, PartialEq)]
pub struct Marks {
    pub video: Option<String>,
    pub job: Option<String>,
}

pub fn mp3_marks(path: &Path) -> Marks {
    let mut marks = Marks::default();
    let _ = read_marks(path, &mut marks);
    marks
}

fn read_marks(path: &Path, marks: &mut Marks) -> Option<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 10];
    file.read_exact(&mut head).ok()?;
    if &head[..3] != b"ID3" || !matches!(head[3], 3 | 4) {
        return None;
    }
    let syncsafe = |b: &[u8]| b.iter().fold(0u64, |a, x| (a << 7) | (*x as u64 & 0x7f));
    let end = 10 + syncsafe(&head[6..10]);
    let mut pos = 10u64;
    if head[5] & 0x40 != 0 {
        let mut ext = [0u8; 4];
        file.read_exact(&mut ext).ok()?;
        pos += if head[3] == 4 {
            syncsafe(&ext)
        } else {
            4 + u32::from_be_bytes(ext) as u64
        };
    }
    while pos + 10 <= end {
        file.seek(SeekFrom::Start(pos)).ok()?;
        let mut frame = [0u8; 10];
        file.read_exact(&mut frame).ok()?;
        if frame[0] == 0 {
            break;
        }
        let size = if head[3] == 4 {
            syncsafe(&frame[4..8])
        } else {
            u32::from_be_bytes([frame[4], frame[5], frame[6], frame[7]]) as u64
        };
        if size == 0 || pos + 10 + size > end {
            break;
        }
        if matches!(&frame[..4], b"TXXX" | b"COMM") {
            let mut body = vec![0u8; size.min(4096) as usize];
            file.read_exact(&mut body).ok()?;
            let wide = matches!(body.first(), Some(1 | 2));
            // Separators become '|'; UTF-16's high bytes go (the marks are ASCII).
            let text: String = body
                .iter()
                .skip(1)
                .filter(|b| !wide || **b != 0)
                .map(|b| {
                    if *b == 0 {
                        '|'
                    } else if b.is_ascii() {
                        *b as char
                    } else {
                        ' '
                    }
                })
                .collect();
            if let Some(at) = text.find("watch?v=") {
                let id = text.get(at + 8..at + 19).unwrap_or("");
                if crate::jobs::valid_video(id) {
                    marks.video = Some(id.to_owned());
                }
            }
            if let Some(at) = text.find("redline_job") {
                let rest = text[at + "redline_job".len()..].trim_start_matches(['|', ' ']);
                let id = rest.get(..32).unwrap_or("");
                if crate::jobs::valid_id(id) {
                    marks.job = Some(id.to_owned());
                }
            }
        }
        pos += 10 + size;
    }
    Some(())
}

/// The MP3s in a folder by their marks: the download that wrote each, and the video each came from.
#[derive(Default)]
pub struct FolderIndex {
    pub jobs: HashMap<String, PathBuf>,
    pub videos: HashMap<String, PathBuf>,
}
pub fn folder_index(folder: &Path) -> FolderIndex {
    let mut index = FolderIndex::default();
    for path in std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("mp3")))
    {
        let marks = mp3_marks(&path);
        if let Some(job) = marks.job {
            index.jobs.insert(job, path.clone());
        }
        if let Some(video) = marks.video {
            index.videos.insert(video, path);
        }
    }
    index
}

/// The file in `folder` that download `job` wrote (its own mark), if it is there.
pub fn file_of_job(folder: &Path, job: &str) -> Option<PathBuf> {
    std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("mp3")))
        .find(|p| mp3_marks(p).job.as_deref() == Some(job))
}

/// The videos already saved as MP3s in a folder (by their own tags), so running a playlist again fills in only what
/// is missing.
pub fn saved_in(folder: &Path) -> HashSet<String> {
    std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("mp3")))
        .filter_map(|p| mp3_source(&p))
        .collect()
}

// ---------------------------------------------------------------- the queue

/// Finished single downloads kept (the cards and the popup read them); failed ones not removed are kept up to
/// `KEEP_FAILED` besides, for "needs attention".
const KEEP_FAILED: usize = 1000;
/// Failed playlist videos the popup's poll carries at most (the count is always exact).
const POLL_FAILED: usize = 200;
/// Writes of the job record are coalesced: at most one per this, outside the lock.
const PERSIST_EVERY: Duration = Duration::from_millis(500);

struct State {
    /// Downloads, oldest first: single MP3s, and a playlist's videos once they start (the rest wait in the
    /// playlist's `pending`, a compact `[position, id, title]` list).
    jobs: Vec<Value>,
    /// Playlist downloads, oldest first. Counts (`saved`, `already`, `failed`, `cancelled`, `skipped`), the videos
    /// still to download (`pending`), up to 50 skipped videos with their reason.
    playlists: Vec<Value>,
    folder: String,
    active: Vec<(String, CancellationToken)>,
    /// When each waiting retry is due, on tokio's clock (`retry_at` keeps the same moment on disk for a restart).
    due: HashMap<String, tokio::time::Instant>,
    /// A playlist's listing on its way: Stop, a closed dialog and shutdown stop its yt-dlp.
    listing: HashMap<String, CancellationToken>,
    /// Folders that were away when the helper started, so their crash-left temporary files are still to remove.
    unswept: HashSet<PathBuf>,
    /// Changed since the last write, and the version of the change.
    version: u64,
}
struct Inner {
    settings: SharedSettings,
    dir: PathBuf,
    work: PathBuf,
    state: Mutex<State>,
    wake: Notify,
    save: Notify,
    written: Mutex<u64>,
    runner: Arc<dyn Mp3Runner>,
    closing: AtomicBool,
    task: Mutex<Vec<JoinHandle<()>>>,
    runs: Mutex<Vec<JoinHandle<()>>>,
}
#[derive(Clone)]
pub struct Mp3 {
    inner: Arc<Inner>,
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
fn valid_folder(path: &str) -> bool {
    !path.is_empty() && Path::new(path).is_absolute()
}
/// Exactly Redline's own temporary names: `.redline-<job>-<attempt>.mp3.part` (each attempt of a download its own),
/// `.redline-<job>.mp3.part` (earlier builds) and `.redline-write-check-<32 hex>.mp3.part`, every id 32 hex.
pub fn is_temp_name(name: &str) -> bool {
    temp_owner(name).is_some()
}
/// Whose temporary file a name is: `Some(Some(job))` for a download's, `Some(None)` for a folder's write check, `None`
/// for anything that is not exactly one of Redline's names.
pub fn temp_owner(name: &str) -> Option<Option<&str>> {
    let middle = name
        .strip_prefix(TEMP_PREFIX)
        .and_then(|n| n.strip_suffix(TEMP_SUFFIX))?;
    if let Some(check) = middle.strip_prefix("write-check-") {
        return crate::jobs::valid_id(check).then_some(None);
    }
    let job = match middle.split_once('-') {
        Some((job, attempt)) if crate::jobs::valid_id(attempt) => job,
        Some(_) => return None,
        None => middle,
    };
    crate::jobs::valid_id(job).then_some(Some(job))
}
/// Removes Redline's temporary files in `folder` that `drop` picks by their owner.
fn remove_temps_where(folder: &Path, drop: impl Fn(Option<&str>) -> bool) {
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        if entry
            .file_name()
            .to_str()
            .and_then(temp_owner)
            .is_some_and(&drop)
            && entry.file_type().is_ok_and(|t| t.is_file())
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}
fn remove_temps(folder: &Path) {
    remove_temps_where(folder, |_| true);
}
fn num(v: &Value, key: &str) -> u64 {
    v[key].as_u64().unwrap_or(0)
}
fn bump(v: &mut Value, key: &str, by: i64) {
    let n = (num(v, key) as i64 + by).max(0);
    v[key] = json!(n);
}

impl Mp3 {
    /// Opens the queue in `<data>/mp3` (temporary audio goes to `<data>/work`, which the helper empties at start).
    pub fn open(settings: SharedSettings, data: &Path, runner: Arc<dyn Mp3Runner>) -> Result<Self> {
        let dir = data.join("mp3");
        match std::fs::symlink_metadata(&dir) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                return Err(Error::internal(
                    "The MP3 data folder must be a regular folder.",
                ));
            }
            _ => {}
        }
        std::fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        // A damaged record of MP3 preferences or jobs never stops the helper: it is only a list of downloads.
        let folder = read_json_optional(&dir.join("settings.json"))
            .ok()
            .flatten()
            .and_then(|v| v["directory"].as_str().map(str::to_owned))
            .filter(|d| valid_folder(d))
            .unwrap_or_default();
        let stored = read_json_optional(&dir.join("jobs.json"))
            .ok()
            .flatten()
            .unwrap_or(Value::Null);
        let mut jobs: Vec<Value> = stored["jobs"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|j| {
                crate::jobs::valid_id(text(j, "id"))
                    && crate::jobs::valid_video(text(j, "video_id"))
            })
            .collect();
        let mut seen = HashSet::new();
        jobs.retain(|j| seen.insert(text(j, "id").to_owned()));
        let mut playlists: Vec<Value> = stored["playlists"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|p| crate::jobs::valid_id(text(p, "id")) && valid_list(text(p, "list_id")))
            .collect();
        for playlist in &mut playlists {
            // A record from 0.16.0's first build: per-video states become counts.
            if let Some(items) = playlist
                .as_object_mut()
                .and_then(|o| o.remove("items"))
                .and_then(|i| i.as_object().cloned())
            {
                for state in ["saved", "already", "failed", "cancelled"] {
                    playlist[state] = json!(items.values().filter(|v| *v == state).count());
                }
                playlist["pending"] = json!([]);
            }
            if let Some(list) = playlist["skipped"].as_array().cloned() {
                playlist["skipped"] = json!(list.len());
                playlist["skipped_items"] = json!(list.into_iter().take(50).collect::<Vec<_>>());
            }
            // A listing or a folder dialog does not survive the helper; downloads already queued do.
            if matches!(text(playlist, "status"), "listing" | "folder") {
                playlist["status"] = json!("stopped");
                playlist["error"] =
                    json!("The helper restarted before this playlist was ready. Ask for it again.");
                if let Some(o) = playlist.as_object_mut() {
                    o.remove("entries");
                }
            }
        }
        let mut due = HashMap::new();
        let (clock, wall) = (tokio::time::Instant::now(), epoch_ms());
        for job in jobs.iter().filter(|j| text(j, "status") == "retrying") {
            let at = job["retry_at"].as_u64().unwrap_or(0);
            due.insert(
                text(job, "id").to_owned(),
                clock + Duration::from_millis(at.saturating_sub(wall)),
            );
        }
        // Writes are coalesced, so a download may have finished (or even run again and finished) since its record was
        // last written, whatever that record says: queued, running, waiting to retry, a retry, a plain request. Only a
        // file this very download wrote (its own mark) is proof; an older MP3 of the same video (a "Download again") is
        // not. Each folder is read once.
        let mut index: HashMap<PathBuf, FolderIndex> = HashMap::new();
        let mut finished = vec![];
        for job in &mut jobs {
            let status = text(job, "status");
            let unfinished = active(status) && status != "folder";
            // Stopped while it ran: its download may have finished all the same (a Stop racing the last step).
            let stopped_running = status == "cancelled" && job["stopped_running"] == true;
            if !unfinished && !stopped_running {
                continue;
            }
            let place = PathBuf::from(job["folder"].as_str().unwrap_or(&folder));
            let away = !place.as_os_str().is_empty() && !place.is_dir();
            if let Some(o) = job.as_object_mut() {
                o.remove("recheck");
                if !away {
                    o.remove("stopped_running");
                }
            }
            if away && unfinished {
                // Its folder is away for now (a drive still mounting): its own file is looked for once the folder is
                // back, before anything is downloaded.
                job["recheck"] = json!(true);
            }
            let own = if place.as_os_str().is_empty() || away {
                None
            } else {
                index
                    .entry(place.clone())
                    .or_insert_with(|| folder_index(&place))
                    .jobs
                    .get(text(job, "id"))
                    .cloned()
            };
            if let Some(path) = own {
                if let Some(o) = job.as_object_mut() {
                    o.remove("stopped_running");
                }
                job["status"] = json!("saved");
                job["progress"] = json!(100);
                job["error"] = Value::Null;
                job["path"] = json!(path.to_string_lossy());
                job["message"] = json!("Saved");
                job["updated_at"] = json!(now());
                finished.push(text(job, "id").to_owned());
            } else if matches!(text(job, "status"), "downloading" | "converting") {
                // (A cancelled job with no file of its own stays cancelled.)
                // Interrupted by a restart: it starts again from the beginning; nothing was charged.
                job["status"] = json!("queued");
                job["progress"] = json!(0);
                job["attempts"] = json!(job["attempts"].as_u64().unwrap_or(1).saturating_sub(1));
                job["message"] = json!("Starting again after the helper restarted");
                job["updated_at"] = json!(now());
            }
        }
        for job in &mut jobs {
            if text(job, "status") == "folder" {
                if folder.is_empty() {
                    // The folder dialog closed with the helper: nothing will answer it now.
                    job["status"] = json!("cancelled");
                    job["error"] = json!(NO_FOLDER);
                    job["message"] = json!(NO_FOLDER);
                } else {
                    job["status"] = json!("queued");
                }
            }
        }
        // Hidden temporary files of downloads that stopped with the helper, in every folder downloads go to.
        let mut folders: HashSet<PathBuf> = playlists
            .iter()
            .filter_map(|p| p["folder"].as_str().map(PathBuf::from))
            .collect();
        if !folder.is_empty() {
            folders.insert(PathBuf::from(&folder));
        }
        let mut unswept = HashSet::new();
        for place in folders {
            if place.is_dir() {
                remove_temps(&place);
            } else {
                unswept.insert(place);
            }
        }
        let mut state = State {
            jobs,
            playlists,
            folder,
            active: vec![],
            due,
            listing: HashMap::new(),
            unswept,
            version: 1,
        };
        for id in &finished {
            Self::finish(&mut state, id, "saved");
        }
        // A running playlist's video taken from its waiting list and saved just before the helper stopped may still be
        // in the list on disk with no job record: its file in the playlist's folder (by its tag) is the proof. (The list
        // never holds a video that was already there when it was made.) It gets a proper saved record, with its file.
        let stamp = now();
        let mut found = vec![];
        for playlist in state
            .playlists
            .iter_mut()
            .filter(|p| text(p, "status") == "running")
        {
            let place = PathBuf::from(text(playlist, "folder"));
            if let Some(o) = playlist.as_object_mut() {
                o.remove("recheck");
            }
            if playlist["pending"].as_array().is_none_or(|a| a.is_empty()) {
                continue;
            }
            if !place.is_dir() {
                // Away for now: the waiting list is checked against the folder once it is back.
                playlist["recheck"] = json!(true);
                continue;
            }
            let videos = &index
                .entry(place.clone())
                .or_insert_with(|| folder_index(&place))
                .videos;
            let (id, total, album, folder_text) = (
                playlist["id"].clone(),
                playlist["total"].clone(),
                playlist["title"].clone(),
                playlist["folder"].clone(),
            );
            let Some(pending) = playlist["pending"].as_array_mut() else {
                continue;
            };
            pending.retain(|entry| {
                let Some(path) = videos.get(entry[1].as_str().unwrap_or("")) else {
                    return true;
                };
                found.push(json!({"id":uuid::Uuid::new_v4().simple().to_string(),"video_id":entry[1],"title":entry[2],"status":"saved","progress":100,"message":"Saved","error":Value::Null,"attempts":1,"path":path.to_string_lossy(),"created_at":stamp,"updated_at":stamp,"playlist":id,"folder":folder_text,"position":entry[0],"total":total,"album":album}));
                false
            });
        }
        for job in found {
            let id = text(&job, "id").to_owned();
            state.jobs.push(job);
            Self::finish(&mut state, &id, "saved");
        }
        let ids: Vec<String> = state
            .playlists
            .iter()
            .map(|p| text(p, "id").to_owned())
            .collect();
        for id in ids {
            Self::settle_playlist(&mut state, &id);
        }
        let mp3 = Self {
            inner: Arc::new(Inner {
                settings,
                dir,
                work: data.join("work"),
                state: Mutex::new(state),
                wake: Notify::new(),
                save: Notify::new(),
                written: Mutex::new(0),
                runner,
                closing: AtomicBool::new(false),
                task: Mutex::new(vec![]),
                runs: Mutex::new(vec![]),
            }),
        };
        mp3.write_now();
        let worker = mp3.clone();
        let saver = mp3.clone();
        *mp3.inner.task.lock() = vec![
            tokio::spawn(async move { worker.worker().await }),
            tokio::spawn(async move { saver.saver().await }),
        ];
        Ok(mp3)
    }

    /// A change to save: written by the saver, coalesced, outside the lock.
    fn changed(&self, state: &mut State) {
        state.version += 1;
        self.inner.save.notify_one();
    }
    /// A change someone made on purpose (a folder, a removal, a cancel): on disk before the answer goes back.
    fn changed_now(&self, state: parking_lot::MutexGuard<'_, State>) {
        let mut state = state;
        state.version += 1;
        drop(state);
        self.write_now();
    }
    /// Serializes under the lock (no disk), writes outside it; an older snapshot never replaces a newer one.
    fn write_now(&self) {
        let (version, bytes) = {
            let state = self.inner.state.lock();
            (
                state.version,
                serde_json::to_vec(
                    &json!({"schema_version":2,"jobs":state.jobs,"playlists":state.playlists}),
                ),
            )
        };
        let Ok(bytes) = bytes else { return };
        let mut written = self.inner.written.lock();
        if version <= *written {
            return;
        }
        if scribe_common::atomic_write(&self.inner.dir.join("jobs.json"), &bytes).is_ok() {
            *written = version;
        }
    }
    async fn saver(&self) {
        loop {
            self.inner.save.notified().await;
            tokio::time::sleep(PERSIST_EVERY).await;
            let me = self.clone();
            let _ = tokio::task::spawn_blocking(move || me.write_now()).await;
            if self.inner.closing.load(Ordering::SeqCst) {
                break;
            }
        }
    }

    fn prune(state: &mut State) {
        let finished_single = |j: &Value| {
            !active(text(j, "status"))
                && !(text(j, "status") == "failed" && j["dismissed_at"].is_null())
        };
        let done = state.jobs.iter().filter(|j| finished_single(j)).count();
        if done > KEEP_FINISHED {
            let mut drop = done - KEEP_FINISHED;
            state.jobs.retain(|j| {
                if drop > 0 && finished_single(j) {
                    drop -= 1;
                    false
                } else {
                    true
                }
            });
        }
        let failed = state
            .jobs
            .iter()
            .filter(|j| text(j, "status") == "failed")
            .count();
        if failed > KEEP_FAILED {
            let mut drop = failed - KEEP_FAILED;
            state.jobs.retain(|j| {
                if drop > 0 && text(j, "status") == "failed" {
                    drop -= 1;
                    false
                } else {
                    true
                }
            });
        }
        let lists = state
            .playlists
            .iter()
            .filter(|p| !playlist_active(text(p, "status")))
            .count();
        if lists > 50 {
            let mut drop = lists - 50;
            state.playlists.retain(|p| {
                if drop > 0 && !playlist_active(text(p, "status")) {
                    drop -= 1;
                    false
                } else {
                    true
                }
            });
        }
    }
    fn patch(&self, id: &str, patch: Value, lasting: bool) {
        let mut state = self.inner.state.lock();
        if let Some(job) = state.jobs.iter_mut().find(|j| text(j, "id") == id) {
            // A cancelled or finished job keeps its ending; a late progress line never revives it.
            if !active(text(job, "status")) {
                return;
            }
            if let (Some(job), Some(patch)) = (job.as_object_mut(), patch.as_object()) {
                for (k, v) in patch {
                    job.insert(k.clone(), v.clone());
                }
                job.insert("updated_at".into(), json!(now()));
            }
        }
        if lasting {
            self.changed(&mut state);
        }
    }

    pub fn folder(&self) -> String {
        self.inner.state.lock().folder.clone()
    }
    pub fn settings(&self) -> Value {
        json!({"directory":self.folder()})
    }

    /// Makes a chosen folder the MP3 folder (it must exist and take a file), then starts what waited for it.
    pub fn set_folder(&self, path: &Path) -> Result<Value> {
        let path = std::fs::canonicalize(path)
            .map_err(|_| Error::bad_request("The selected folder is unavailable."))?;
        if !path.is_dir() {
            return Err(Error::bad_request("The selected folder is unavailable."));
        }
        let probe = path.join(format!(
            "{TEMP_PREFIX}write-check-{}{TEMP_SUFFIX}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&probe, b"").map_err(|_| {
            Error::bad_request("Redline cannot write to this folder. Choose another one.")
        })?;
        let _ = std::fs::remove_file(&probe);
        let directory = path.to_string_lossy().into_owned();
        atomic_json(
            &self.inner.dir.join("settings.json"),
            &json!({"directory":directory}),
        )?;
        let mut state = self.inner.state.lock();
        state.folder = directory;
        let stamp = now();
        for job in state
            .jobs
            .iter_mut()
            .filter(|j| text(j, "status") == "folder")
        {
            job["status"] = json!("queued");
            job["message"] = json!("Queued");
            job["updated_at"] = json!(stamp);
        }
        self.changed_now(state);
        self.inner.wake.notify_one();
        Ok(self.settings())
    }

    /// The folder dialog was closed without a folder (or could not open): what waited for it is cancelled, with the
    /// reason.
    pub fn folder_cancelled(&self, reason: Option<&str>) -> Value {
        let mut state = self.inner.state.lock();
        let stamp = now();
        let mut count = 0;
        for job in state
            .jobs
            .iter_mut()
            .filter(|j| text(j, "status") == "folder")
        {
            job["status"] = json!("cancelled");
            job["error"] = json!(reason.unwrap_or(NO_FOLDER));
            job["message"] = json!(reason.unwrap_or(NO_FOLDER));
            job["updated_at"] = json!(stamp);
            count += 1;
        }
        self.changed_now(state);
        json!({"cancelled":count})
    }

    /// A single MP3 of a video, into the MP3 folder: one already waiting or running is that one (never a second); a
    /// saved one is that file unless `again`. Without an MP3 folder it waits for one (`needs_folder`). Never a
    /// playlist's: retrying a playlist's video is `retry`.
    pub fn submit(&self, video: &str, again: bool) -> Result<Value> {
        if !crate::jobs::valid_video(video) {
            return Err(Error::bad_request("Use a valid YouTube video ID."));
        }
        if self.inner.closing.load(Ordering::SeqCst) {
            return Err(Error::conflict(
                "The helper is stopping. Try again shortly.",
            ));
        }
        let mut state = self.inner.state.lock();
        if let Some(job) = state
            .jobs
            .iter()
            .rev()
            .find(|j| text(j, "video_id") == video && active(text(j, "status")))
        {
            let mut job = public(job);
            job["needs_folder"] = json!(text(&job, "status") == "folder");
            return Ok(job);
        }
        if !again
            && let Some(job) = state.jobs.iter().rev().find(|j| {
                text(j, "video_id") == video && j["playlist"].is_null() && saved_file(j).is_some()
            })
        {
            return Ok(public(job));
        }
        let needs_folder = state.folder.is_empty();
        let stamp = now();
        let job = json!({"id":uuid::Uuid::new_v4().simple().to_string(),"video_id":video,"title":video,"status":if needs_folder {"folder"} else {"queued"},"progress":0,"message":if needs_folder {"Choose the MP3 folder"} else {"Queued"},"error":Value::Null,"attempts":0,"created_at":stamp,"updated_at":stamp});
        state.jobs.push(job.clone());
        Self::prune(&mut state);
        self.changed_now(state);
        self.inner.wake.notify_one();
        let mut out = public(&job);
        out["needs_folder"] = json!(needs_folder);
        Ok(out)
    }

    /// Retry of one failed download, as it was asked for: a playlist's video into its playlist's folder with its
    /// number and tags, a single MP3 as a single MP3. A playlist folder moved or deleted meanwhile says so.
    pub fn retry(&self, id: &str) -> Result<Value> {
        let job = {
            let state = self.inner.state.lock();
            state.jobs.iter().find(|j| text(j, "id") == id).cloned()
        }
        .ok_or_else(|| Error::not_found("This download is no longer in the list."))?;
        // Only a failure is retried; a saved, running or cancelled download is not downloaded again from here.
        if text(&job, "status") != "failed" {
            return Err(Error::conflict("Only a failed download can be retried."));
        }
        if job["skipped"] == true {
            return Err(Error::conflict(format!(
                "This video cannot be downloaded: {}",
                text(&job, "error")
            )));
        }
        let video = text(&job, "video_id").to_owned();
        let Some(playlist) = job["playlist"].as_str().map(str::to_owned) else {
            let out = self.submit(&video, true)?;
            // The failure is answered: out of "needs attention", and never retried a second time.
            let mut state = self.inner.state.lock();
            let stamp = now();
            if let Some(old) = state.jobs.iter_mut().find(|j| text(j, "id") == id) {
                old["status"] = json!("retried");
                old["dismissed_at"] = json!(stamp);
            }
            Self::finish(&mut state, id, "retried");
            self.changed_now(state);
            return Ok(out);
        };
        if !Path::new(text(&job, "folder")).is_dir() {
            return Err(Error::conflict(PLAYLIST_FOLDER_GONE));
        }
        let mut state = self.inner.state.lock();
        if let Some(active) = state
            .jobs
            .iter()
            .rev()
            .find(|j| text(j, "video_id") == video && active(text(j, "status")))
        {
            return Ok(public(active));
        }
        let stamp = now();
        let mut next = job.clone();
        for key in [
            "error",
            "path",
            "retry_at",
            "dismissed_at",
            "skipped",
            "counted",
        ] {
            next[key] = Value::Null;
        }
        next["id"] = json!(uuid::Uuid::new_v4().simple().to_string());
        next["status"] = json!("queued");
        next["progress"] = json!(0);
        next["attempts"] = json!(0);
        next["message"] = json!("Queued");
        next["created_at"] = json!(stamp);
        next["updated_at"] = json!(stamp);
        // The old failure leaves "needs attention", and its count moves out of `failed`.
        if let Some(old) = state.jobs.iter_mut().find(|j| text(j, "id") == id) {
            old["status"] = json!("retried");
            old["dismissed_at"] = json!(stamp);
        }
        Self::finish(&mut state, id, "retried");
        if let Some(p) = state
            .playlists
            .iter_mut()
            .find(|p| text(p, "id") == playlist)
        {
            // A finished playlist runs again for this video; a stopped one stays stopped with its reason (its
            // cancelled videos do not come back by themselves, so it never shows as done with videos missing).
            if text(p, "status") == "done" {
                p["status"] = json!("running");
            }
            p["updated_at"] = json!(stamp);
        }
        state.jobs.push(next.clone());
        self.changed_now(state);
        self.inner.wake.notify_one();
        Ok(public(&next))
    }

    /// Stops a video's download (waiting or running). Its temporary files go; a saved MP3 stays.
    pub fn cancel(&self, video: &str) -> Result<Value> {
        if !crate::jobs::valid_video(video) {
            return Err(Error::bad_request("Use a valid YouTube video ID."));
        }
        let mut state = self.inner.state.lock();
        let stamp = now();
        let running: HashSet<String> = state.active.iter().map(|(a, _)| a.clone()).collect();
        let mut stopped = vec![];
        for job in state
            .jobs
            .iter_mut()
            .filter(|j| text(j, "video_id") == video && active(text(j, "status")))
        {
            if running.contains(text(job, "id")) {
                job["stopped_running"] = json!(true);
            }
            job["status"] = json!("cancelled");
            job["error"] = Value::Null;
            job["message"] = json!("Cancelled");
            job["updated_at"] = json!(stamp);
            stopped.push(job.clone());
        }
        for (id, token) in &state.active {
            if stopped.iter().any(|j| text(j, "id") == id) {
                token.cancel();
            }
        }
        let ids: Vec<String> = stopped.iter().map(|j| text(j, "id").to_owned()).collect();
        for id in &ids {
            Self::finish(&mut state, id, "cancelled");
        }
        self.changed_now(state);
        Ok(self.status_of(video))
    }

    /// Removes failed downloads and finished playlists from the lists for good (records stay; asking again works).
    pub fn dismiss(&self, ids: Option<&[String]>) -> usize {
        let mut state = self.inner.state.lock();
        let stamp = now();
        let mut count = 0;
        for job in state
            .jobs
            .iter_mut()
            .filter(|j| text(j, "status") == "failed" && j["dismissed_at"].is_null())
        {
            if ids.is_none_or(|ids| ids.iter().any(|i| i == text(job, "id"))) {
                job["dismissed_at"] = json!(stamp);
                count += 1;
            }
        }
        for playlist in state
            .playlists
            .iter_mut()
            .filter(|p| !playlist_active(text(p, "status")) && p["dismissed_at"].is_null())
        {
            if ids.is_some_and(|ids| ids.iter().any(|i| i == text(playlist, "id"))) {
                playlist["dismissed_at"] = json!(stamp);
                count += 1;
            }
        }
        if count > 0 {
            self.changed_now(state);
        }
        count
    }
    pub fn has_job(&self, id: &str) -> bool {
        self.inner
            .state
            .lock()
            .jobs
            .iter()
            .any(|j| text(j, "id") == id)
    }

    /// Failed downloads not removed, newest first, for the "needs attention" list (a newer try of the same video
    /// replaces its older failure).
    pub fn attention(&self) -> (Vec<Value>, usize) {
        let state = self.inner.state.lock();
        Self::attention_in(&state)
    }
    /// The failures to show (newest first, at most `POLL_FAILED`) and how many there are in all.
    fn attention_in(state: &State) -> (Vec<Value>, usize) {
        let mut seen = HashSet::new();
        let mut out = vec![];
        let mut total = 0;
        for job in state.jobs.iter().rev() {
            if !seen.insert(text(job, "video_id").to_owned()) {
                continue;
            }
            if text(job, "status") == "failed" && job["dismissed_at"].is_null() {
                total += 1;
                if out.len() < POLL_FAILED {
                    out.push(json!({"id":job["id"],"video_id":job["video_id"],"title":text(job,"title").chars().take(300).collect::<String>(),"kind":"mp3_failed","message":text(job,"error").chars().take(800).collect::<String>()}));
                }
            }
        }
        (out, total)
    }

    /// What the popup and the worker's poll read, without paths and bounded whatever the playlist's size: single
    /// downloads (at most `KEEP_FINISHED` finished), a playlist's videos only while they run or when they failed (at
    /// most `POLL_FAILED`), and each playlist as its counts.
    pub fn jobs(&self) -> Value {
        let state = self.inner.state.lock();
        let mut failed = 0;
        let jobs: Vec<Value> = state
            .jobs
            .iter()
            .rev()
            .filter(|j| {
                if j["playlist"].is_null() || active(text(j, "status")) {
                    return true;
                }
                if text(j, "status") == "failed"
                    && j["dismissed_at"].is_null()
                    && failed < POLL_FAILED
                {
                    failed += 1;
                    return true;
                }
                false
            })
            .map(public)
            .collect();
        let (attention, attention_count) = Self::attention_in(&state);
        json!({"jobs":jobs,"directory":state.folder,"attention":attention,"attention_count":attention_count,"playlists":state.playlists.iter().rev().map(|p| public_playlist(p, &state)).collect::<Vec<_>>()})
    }

    fn status_of(&self, video: &str) -> Value {
        let state = self.inner.state.lock();
        match state
            .jobs
            .iter()
            .rev()
            .find(|j| text(j, "video_id") == video)
        {
            Some(job) if text(job, "status") == "saved" && saved_file(job).is_none() => {
                json!({"status":Value::Null})
            }
            Some(job) => card(job),
            None => json!({"status":Value::Null}),
        }
    }

    /// What a card shows for each video: its newest download's status, percent and, for a failure, the reason (a
    /// playlist's video still waiting is queued). A saved file someone deleted in Finder shows as no download.
    pub fn statuses(&self, videos: &[String], lists: &[String]) -> Result<Value> {
        if videos.len() > 200 || videos.iter().any(|v| !crate::jobs::valid_video(v)) {
            return Err(Error::bad_request("Use up to 200 valid YouTube video IDs."));
        }
        if lists.len() > 20 || lists.iter().any(|l| !valid_list(l)) {
            return Err(Error::bad_request(
                "Use up to 20 valid YouTube playlist IDs.",
            ));
        }
        let wanted: HashSet<&str> = videos.iter().map(String::as_str).collect();
        let state = self.inner.state.lock();
        let mut out = serde_json::Map::new();
        for job in state.jobs.iter().rev() {
            let video = text(job, "video_id");
            if !wanted.contains(video) || out.contains_key(video) {
                continue;
            }
            if text(job, "status") == "saved" && saved_file(job).is_none() {
                continue;
            }
            out.insert(video.to_owned(), card(job));
        }
        for p in state
            .playlists
            .iter()
            .filter(|p| text(p, "status") == "running")
        {
            for entry in p["pending"].as_array().into_iter().flatten() {
                if let Some(video) = entry[1].as_str()
                    && wanted.contains(video)
                    && !out.contains_key(video)
                {
                    out.insert(video.to_owned(), json!({"status":"queued","progress":0}));
                }
            }
        }
        let mut found = serde_json::Map::new();
        for playlist in state.playlists.iter().rev() {
            let list = text(playlist, "list_id");
            if lists.iter().any(|l| l == list) && !found.contains_key(list) {
                found.insert(
                    list.to_owned(),
                    playlist_card(&public_playlist(playlist, &state)),
                );
            }
        }
        Ok(json!({"statuses":out,"playlists":found}))
    }

    /// The saved MP3 of a video, for Show in Finder.
    pub fn saved_path(&self, video: &str) -> Result<PathBuf> {
        let state = self.inner.state.lock();
        state
            .jobs
            .iter()
            .rev()
            .filter(|j| text(j, "video_id") == video)
            .find_map(saved_file)
            .ok_or_else(|| {
                Error::not_found("This MP3 is no longer in its folder. Download it again.")
            })
    }

    pub fn is_busy(&self) -> bool {
        self.inner
            .state
            .lock()
            .jobs
            .iter()
            .any(|j| active(text(j, "status")) && text(j, "status") != "folder")
    }

    /// Stops everything at once: running downloads and listings are cancelled (their processes stopped and temporary
    /// files removed), then the record is written.
    pub async fn shutdown(&self) {
        self.inner.closing.store(true, Ordering::SeqCst);
        {
            let state = self.inner.state.lock();
            for (_, token) in &state.active {
                token.cancel();
            }
            for token in state.listing.values() {
                token.cancel();
            }
        }
        self.inner.wake.notify_waiters();
        self.inner.save.notify_one();
        let tasks = std::mem::take(&mut *self.inner.task.lock());
        for task in tasks {
            task.abort();
            let _ = task.await;
        }
        let runs = std::mem::take(&mut *self.inner.runs.lock());
        for run in runs {
            let _ = run.await;
        }
        let me = self.clone();
        let _ = tokio::task::spawn_blocking(move || me.write_now()).await;
    }

    async fn worker(&self) {
        loop {
            let notified = self.inner.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.inner.closing.load(Ordering::SeqCst) {
                break;
            }
            match self.next() {
                Next::Run(job, token) => {
                    let me = self.clone();
                    let mut runs = self.inner.runs.lock();
                    runs.retain(|r| !r.is_finished());
                    runs.push(tokio::spawn(async move { me.run_one(job, token).await }));
                }
                Next::Wait(Some(pause)) => {
                    tokio::select! { _ = notified => {}, _ = tokio::time::sleep(pause) => {} }
                }
                Next::Wait(None) => notified.await,
            }
        }
    }

    /// The next download to start, if a slot is free: a waiting job (single MP3s first come first), else the next video
    /// of the oldest running playlist.
    fn next(&self) -> Next {
        let mut state = self.inner.state.lock();
        if state.active.len() >= MAX_ACTIVE {
            return Next::Wait(None);
        }
        let clock = tokio::time::Instant::now();
        let mut soonest: Option<tokio::time::Instant> = None;
        let mut pick = None;
        let no_folder = state.folder.is_empty();
        for (index, job) in state.jobs.iter().enumerate() {
            // A playlist's video has its own folder; a single MP3 needs the MP3 folder.
            if no_folder && job["folder"].is_null() {
                continue;
            }
            match text(job, "status") {
                "queued" => {
                    pick = Some(index);
                    break;
                }
                "retrying" => {
                    let at = state.due.get(text(job, "id")).copied().unwrap_or(clock);
                    if at <= clock {
                        pick = Some(index);
                        break;
                    }
                    soonest = Some(soonest.map_or(at, |s| s.min(at)));
                }
                _ => {}
            }
        }
        if pick.is_none()
            && let Some(job) = Self::take_pending(&mut state)
        {
            state.jobs.push(job);
            pick = Some(state.jobs.len() - 1);
        }
        let Some(index) = pick else {
            return Next::Wait(soonest.map(|at| {
                at.saturating_duration_since(clock)
                    .max(Duration::from_millis(50))
            }));
        };
        let token = CancellationToken::new();
        let stamp = now();
        let id = text(&state.jobs[index], "id").to_owned();
        state.due.remove(&id);
        let job = &mut state.jobs[index];
        let attempts = job["attempts"].as_u64().unwrap_or(0) + 1;
        job["attempts"] = json!(attempts);
        job["status"] = json!("downloading");
        job["progress"] = json!(0);
        job["message"] = json!("Starting the download");
        job["retry_at"] = Value::Null;
        job["updated_at"] = json!(stamp);
        let job = job.clone();
        state
            .active
            .push((text(&job, "id").to_owned(), token.clone()));
        self.changed(&mut state);
        Next::Run(job, token)
    }

    /// The next waiting video of the oldest running playlist, as a job.
    fn take_pending(state: &mut State) -> Option<Value> {
        let playlist = state.playlists.iter_mut().find(|p| {
            text(p, "status") == "running" && p["pending"].as_array().is_some_and(|a| !a.is_empty())
        })?;
        let entry = playlist["pending"].as_array_mut()?.remove(0);
        let stamp = now();
        let mut job = json!({"id":uuid::Uuid::new_v4().simple().to_string(),"video_id":entry[1],"title":entry[2],"status":"queued","progress":0,"message":"Queued","error":Value::Null,"attempts":0,"created_at":stamp,"updated_at":stamp,"playlist":playlist["id"],"folder":playlist["folder"],"position":entry[0],"total":playlist["total"],"album":playlist["title"]});
        if playlist["recheck"] == true {
            // Its playlist's folder was away at start: this video may be there already.
            job["recheck"] = json!(true);
        }
        Some(job)
    }

    async fn run_one(&self, job: Value, cancel: CancellationToken) {
        let id = text(&job, "id").to_owned();
        let folder = PathBuf::from(
            job["folder"]
                .as_str()
                .map_or_else(|| self.folder(), str::to_owned),
        );
        let settings = self.inner.settings.read().clone();
        let me = self.clone();
        let report_id = id.clone();
        let report: Report = Arc::new(move |patch: Value| {
            let lasting = patch.get("status").is_some() || patch.get("title").is_some();
            me.patch(&report_id, patch, lasting);
        });
        let playlist = job["playlist"].as_str().map(str::to_owned);
        // The folder must be there (or come back within the grace); then what an earlier helper left in it is looked
        // at before anything is downloaded.
        let present = folder_returns(&folder, &cancel).await;
        let found = if present {
            let (me, place, job) = (self.clone(), folder.clone(), job.clone());
            tokio::task::spawn_blocking(move || me.before_run(&place, &job))
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        let result = if !present {
            // Moved or deleted meanwhile: nothing is downloaded into nowhere.
            Err(Failure::permanent(gone_message(&job)))
        } else if let Some(path) = found {
            Ok(path)
        } else {
            let result = self
                .inner
                .runner
                .run(
                    settings,
                    job,
                    folder.clone(),
                    self.inner.work.clone(),
                    report,
                    cancel.clone(),
                )
                .await;
            // A temporary file of this download that a child left over from a crash wrote meanwhile goes too.
            let (place, owner) = (folder.clone(), id.clone());
            let _ = tokio::task::spawn_blocking(move || {
                remove_temps_where(&place, |o| o == Some(owner.as_str()));
            })
            .await;
            result
        };
        let urgent = {
            let mut state = self.inner.state.lock();
            state.active.retain(|(a, _)| *a != id);
            let mut gone = None;
            let closing = self.inner.closing.load(Ordering::SeqCst);
            let stamp = now();
            let mut due = None;
            let mut outcome = None;
            let mut urgent = false;
            if let Some(job) = state.jobs.iter_mut().find(|j| text(j, "id") == id) {
                let attempts = job["attempts"].as_u64().unwrap_or(1) as u32;
                // A Stop that raced this finished download said cancelled on disk: saved goes on disk at once.
                urgent = result.is_ok() && text(job, "status") == "cancelled";
                if let Some(o) = job.as_object_mut() {
                    o.remove("recheck");
                    o.remove("stopped_running");
                }
                match result {
                    Ok(path) => {
                        job["status"] = json!("saved");
                        job["progress"] = json!(100);
                        job["error"] = Value::Null;
                        job["message"] = json!("Saved");
                        job["path"] = json!(path.to_string_lossy());
                        outcome = Some("saved");
                    }
                    // Cancelled meanwhile: counted when it was cancelled.
                    Err(_) if text(job, "status") == "cancelled" => {}
                    Err(_) if closing => {
                        // Stopped with the helper: the next start runs it again.
                        job["status"] = json!("queued");
                        job["progress"] = json!(0);
                        job["attempts"] = json!(attempts.saturating_sub(1));
                    }
                    Err(failure) if failure.cancelled => {
                        job["status"] = json!("cancelled");
                        job["message"] = json!("Cancelled");
                        outcome = Some("cancelled");
                    }
                    Err(failure) => match backoff(failure.retry, attempts) {
                        Some(pause) => {
                            job["status"] = json!("retrying");
                            job["error"] = json!(failure.message);
                            job["message"] = json!(format!(
                                "{} Trying again in {} s.",
                                failure.message,
                                pause.as_secs()
                            ));
                            job["retry_at"] = json!(epoch_ms() + pause.as_millis() as u64);
                            job["progress"] = json!(0);
                            due = Some(tokio::time::Instant::now() + pause);
                        }
                        None => {
                            job["status"] = json!("failed");
                            job["error"] = json!(failure.message);
                            job["message"] = json!(failure.message);
                            job["progress"] = json!(0);
                            if failure.message == PLAYLIST_FOLDER_GONE {
                                gone = playlist.clone();
                            }
                            if job["playlist"].is_string() && unavailable(&failure) {
                                // Nothing to retry: the playlist lists it as skipped, with the reason.
                                job["dismissed_at"] = json!(stamp);
                                job["skipped"] = json!(true);
                                outcome = Some("skipped");
                            } else {
                                outcome = Some("failed");
                            }
                        }
                    },
                }
                job["updated_at"] = json!(stamp);
            }
            if let Some(outcome) = outcome {
                Self::finish(&mut state, &id, outcome);
            }
            if let Some(playlist) = gone {
                // Its folder was moved or deleted: the rest of the playlist stops once, with one reason, rather than every
                // video failing the same way.
                Self::halt_playlist(&mut state, &playlist, Some(PLAYLIST_FOLDER_GONE));
            }
            if let Some(at) = due {
                state.due.insert(id, at);
            }
            Self::prune(&mut state);
            self.changed(&mut state);
            urgent
        };
        if urgent {
            let me = self.clone();
            let _ = tokio::task::spawn_blocking(move || me.write_now()).await;
        }
        self.inner.wake.notify_one();
    }

    /// Before a download runs, its folder there: its earlier attempts' temporary files go; a folder that was away at
    /// start is swept of crash-left temporary files of downloads that will not run again; and a download whose folder
    /// was away at start looks for what it may already have written (its own file, or for a playlist's video its
    /// video, since a playlist's waiting list never holds a video already in its folder), its playlist's waiting list
    /// too. The file found, if any, is this download's result.
    fn before_run(&self, folder: &Path, job: &Value) -> Option<PathBuf> {
        let id = text(job, "id");
        let keep: Option<HashSet<String>> = {
            let mut state = self.inner.state.lock();
            state.unswept.remove(folder).then(|| {
                state
                    .jobs
                    .iter()
                    .filter(|j| active(text(j, "status")))
                    .map(|j| text(j, "id").to_owned())
                    .collect()
            })
        };
        remove_temps_where(folder, |owner| match (owner, &keep) {
            (Some(owner), _) if owner == id => true,
            (Some(owner), Some(keep)) => !keep.contains(owner),
            _ => false,
        });
        if job["recheck"] != true {
            return None;
        }
        let index = folder_index(folder);
        let video = text(job, "video_id");
        let playlist = job["playlist"].as_str();
        let own = index.jobs.get(id).cloned().or_else(|| {
            playlist
                .is_some()
                .then(|| index.videos.get(video).cloned())
                .flatten()
        });
        if let Some(playlist) = playlist {
            let mut state = self.inner.state.lock();
            let stamp = now();
            let mut found = vec![];
            if let Some(p) = state
                .playlists
                .iter_mut()
                .find(|p| text(p, "id") == playlist && p["recheck"] == true)
            {
                let (total, album, folder_text) =
                    (p["total"].clone(), p["title"].clone(), p["folder"].clone());
                if let Some(o) = p.as_object_mut() {
                    o.remove("recheck");
                }
                if let Some(pending) = p["pending"].as_array_mut() {
                    pending.retain(|entry| {
                        let Some(path) = index.videos.get(entry[1].as_str().unwrap_or("")) else {
                            return true;
                        };
                        found.push(json!({"id":uuid::Uuid::new_v4().simple().to_string(),"video_id":entry[1],"title":entry[2],"status":"saved","progress":100,"message":"Saved","error":Value::Null,"attempts":1,"path":path.to_string_lossy(),"created_at":stamp,"updated_at":stamp,"playlist":playlist,"folder":folder_text,"position":entry[0],"total":total,"album":album}));
                        false
                    });
                }
            }
            for job in found {
                let id = text(&job, "id").to_owned();
                state.jobs.push(job);
                Self::finish(&mut state, &id, "saved");
            }
            self.changed(&mut state);
        }
        own
    }

    /// Every MP3 action runs on the blocking pool: some write the record to disk (with fsync) before they answer.
    pub async fn request(&self, action: &str, input: &Value) -> Result<Value> {
        let me = self.clone();
        let action = action.to_owned();
        let input = input.clone();
        tokio::task::spawn_blocking(move || me.request_sync(&action, &input))
            .await
            .map_err(|_| Error::internal("The MP3 request could not finish."))?
    }
    fn request_sync(&self, action: &str, input: &Value) -> Result<Value> {
        let ids = |key: &str| {
            input[key]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };
        match action {
            "mp3Settings" => Ok(self.settings()),
            "mp3Submit" => self.submit(text(input, "video_id"), input["again"] == true),
            "mp3Retry" => self.retry(text(input, "id")),
            "mp3Jobs" => Ok(self.jobs()),
            "mp3Statuses" => self.statuses(&ids("video_ids"), &ids("list_ids")),
            "mp3PlaylistSubmit" => {
                self.playlist_submit(text(input, "list_id"), text(input, "title"))
            }
            "mp3PlaylistFolder" => self.playlist_folder(
                text(input, "id"),
                input["path"].as_str().map(Path::new),
                input["reason"].as_str(),
            ),
            "mp3PlaylistStop" => self.playlist_stop(text(input, "id")),
            "mp3PlaylistPath" => Ok(json!({"path":self.playlist_path(text(input, "id"))?})),
            "mp3Cancel" => self.cancel(text(input, "video_id")),
            "mp3Saved" => Ok(json!({"path":self.saved_path(text(input, "video_id"))?})),
            "mp3SetFolder" => self.set_folder(Path::new(text(input, "path"))),
            "mp3FolderCancelled" => Ok(self.folder_cancelled(input["reason"].as_str())),
            _ => Err(Error::not_found("Unsupported MP3 action.")),
        }
    }
}

impl Mp3 {
    /// A playlist's videos as MP3s, each its own file, in a folder of their own. The listing (yt-dlp, every page of
    /// the playlist) starts at once; the folder dialog opens at the same time (`default_folder`: the MP3 folder with a
    /// new subfolder named after the playlist, when there is an MP3 folder). Downloads start once both are done. One
    /// playlist already on its way is that one.
    pub fn playlist_submit(&self, list: &str, title_hint: &str) -> Result<Value> {
        if !valid_list(list) {
            return Err(Error::bad_request(
                "Redline can download a playlist with an end. Watch later, Liked videos and Mixes are not.",
            ));
        }
        if self.inner.closing.load(Ordering::SeqCst) {
            return Err(Error::conflict(
                "The helper is stopping. Try again shortly.",
            ));
        }
        let mut state = self.inner.state.lock();
        if let Some(playlist) = state
            .playlists
            .iter()
            .rev()
            .find(|p| text(p, "list_id") == list && playlist_active(text(p, "status")))
        {
            return Ok(json!({"playlist":public_playlist(playlist, &state),"needs_folder":false}));
        }
        let title = tag_value(&json!(title_hint)).unwrap_or_else(|| "Playlist".to_owned());
        let default = (!state.folder.is_empty())
            .then(|| PathBuf::from(&state.folder).join(file_stem(&title, list)));
        let mut created = false;
        if let Some(path) = &default
            && !path.exists()
        {
            created = std::fs::create_dir(path).is_ok();
        }
        let stamp = now();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let playlist = json!({"id":id,"list_id":list,"title":title,"status":"listing","folder":Value::Null,"listed":false,"total":0,"pending":[],"saved":0,"already":0,"failed":0,"cancelled":0,"skipped":0,"skipped_items":[],"error":Value::Null,"created_at":stamp,"updated_at":stamp,"default_folder":default.as_ref().map(|p| p.to_string_lossy().into_owned()),"default_created":created});
        state.playlists.push(playlist.clone());
        let token = CancellationToken::new();
        state.listing.insert(id.clone(), token.clone());
        Self::prune(&mut state);
        let public = public_playlist(&playlist, &state);
        self.changed_now(state);
        let me = self.clone();
        let list = list.to_owned();
        let task_id = id.clone();
        self.inner.runs.lock().push(tokio::spawn(async move {
            me.list(&task_id, &list, token).await
        }));
        Ok(
            json!({"playlist":public,"needs_folder":true,"default_folder":playlist["default_folder"]}),
        )
    }

    async fn list(&self, id: &str, list: &str, cancel: CancellationToken) {
        let settings = self.inner.settings.read().clone();
        let result = async {
            std::fs::create_dir_all(&self.inner.work)
                .map_err(|_| Failure::transient("The helper's working folder is unavailable."))?;
            let mut args = process::ytdlp_arguments(&settings)?;
            args.retain(|a| a != "--no-playlist");
            args.extend([
                "--yes-playlist".into(),
                "--flat-playlist".into(),
                "--dump-single-json".into(),
                format!("https://www.youtube.com/playlist?list={list}"),
            ]);
            let lines = run_lines(
                &args,
                &self.inner.work,
                "Could not read this playlist.",
                Duration::from_secs(600),
                &cancel,
                |_| true,
            )
            .await?;
            if !lines.success {
                return Err(classify_listing(&lines.stderr, lines.code));
            }
            let listing: Value = serde_json::from_str(&lines.stdout.join("\n"))
                .map_err(|_| Failure::transient("YouTube returned an unreadable playlist."))?;
            Ok(parse_listing(&listing))
        }
        .await;
        let ready = {
            let mut state = self.inner.state.lock();
            state.listing.remove(id);
            let Some(playlist) = state.playlists.iter_mut().find(|p| text(p, "id") == id) else {
                return;
            };
            if !matches!(text(playlist, "status"), "listing" | "folder") {
                return;
            }
            playlist["updated_at"] = json!(now());
            match result {
                Ok((title, entries)) => {
                    if !title.is_empty() {
                        playlist["title"] = json!(title);
                    }
                    playlist["total"] = json!(entries.len());
                    playlist["entries"] = json!(
                        entries
                            .iter()
                            .map(|e| json!([e.position, e.id, e.title, e.skip]))
                            .collect::<Vec<_>>()
                    );
                    playlist["listed"] = json!(true);
                    if playlist["folder"].is_null() {
                        playlist["status"] = json!("folder");
                    }
                }
                Err(failure) if failure.cancelled => return,
                Err(failure) => {
                    playlist["status"] = json!("failed");
                    playlist["error"] = json!(failure.message);
                }
            }
            let ready = playlist["listed"] == true && playlist["folder"].is_string();
            self.changed(&mut state);
            ready
        };
        if ready {
            let me = self.clone();
            let id = id.to_owned();
            let _ = tokio::task::spawn_blocking(move || me.enqueue(&id)).await;
        }
    }

    /// The folder dialog answered for a playlist (`None`: closed, or it could not open). A subfolder made for it and
    /// not chosen is removed again (only while empty).
    pub fn playlist_folder(
        &self,
        id: &str,
        path: Option<&Path>,
        reason: Option<&str>,
    ) -> Result<Value> {
        let chosen = match path {
            Some(path) => {
                let path = std::fs::canonicalize(path)
                    .map_err(|_| Error::bad_request("The selected folder is unavailable."))?;
                let probe = path.join(format!(
                    "{TEMP_PREFIX}write-check-{}{TEMP_SUFFIX}",
                    uuid::Uuid::new_v4().simple()
                ));
                if !path.is_dir() || std::fs::write(&probe, b"").is_err() {
                    let _ = self.playlist_folder(
                        id,
                        None,
                        Some("Redline cannot write to that folder. Choose another one."),
                    );
                    return Err(Error::bad_request(
                        "Redline cannot write to this folder. Choose another one.",
                    ));
                }
                let _ = std::fs::remove_file(&probe);
                Some(path)
            }
            None => None,
        };
        let (ready, out) = {
            let mut state = self.inner.state.lock();
            let Some(index) = state.playlists.iter().position(|p| text(p, "id") == id) else {
                return Err(Error::not_found("This playlist download is gone."));
            };
            let still = matches!(
                text(&state.playlists[index], "status"),
                "listing" | "folder"
            );
            if chosen.is_none()
                && still
                && let Some(token) = state.listing.remove(id)
            {
                // Nothing will use the listing: its yt-dlp stops now.
                token.cancel();
            }
            let playlist = &mut state.playlists[index];
            if playlist["default_created"] == true
                && let Some(default) = playlist["default_folder"].as_str()
                && chosen.as_deref().and_then(|c| c.to_str())
                    != std::fs::canonicalize(default)
                        .ok()
                        .as_deref()
                        .and_then(|d| d.to_str())
            {
                let _ = std::fs::remove_dir(default);
            }
            playlist["updated_at"] = json!(now());
            match &chosen {
                Some(path) if still => {
                    playlist["folder"] = json!(path.to_string_lossy());
                    if playlist["listed"] != true {
                        playlist["status"] = json!("listing");
                    }
                }
                None if still => {
                    playlist["status"] = json!("stopped");
                    playlist["error"] = json!(reason.unwrap_or(NO_PLAYLIST_FOLDER));
                }
                _ => {}
            }
            let ready = still && playlist["listed"] == true && playlist["folder"].is_string();
            let out = public_playlist(&state.playlists[index], &state);
            self.changed_now(state);
            (ready, out)
        };
        if ready {
            self.enqueue(id);
        }
        Ok(out)
    }

    /// Listing and folder are both there: the videos not already saved in that folder (by the MP3s' own tags) wait in
    /// the playlist's compact `pending` list; the rest are counted, skipped ones with the reason.
    fn enqueue(&self, id: &str) {
        let Some(folder) = ({
            let state = self.inner.state.lock();
            state
                .playlists
                .iter()
                .find(|p| text(p, "id") == id)
                .map(|p| PathBuf::from(text(p, "folder")))
        }) else {
            return;
        };
        let saved = saved_in(&folder);
        let mut state = self.inner.state.lock();
        let Some(playlist) = state.playlists.iter_mut().find(|p| text(p, "id") == id) else {
            return;
        };
        if !matches!(text(playlist, "status"), "listing" | "folder") {
            return;
        }
        let entries = playlist
            .as_object_mut()
            .and_then(|o| o.remove("entries"))
            .and_then(|e| e.as_array().cloned())
            .unwrap_or_default();
        let mut seen = HashSet::new();
        let (mut pending, mut skipped, mut already, mut skipped_count) = (vec![], vec![], 0, 0);
        for entry in &entries {
            let video = entry[1].as_str().unwrap_or("");
            let reason = entry[3]
                .as_str()
                .or_else(|| (!seen.insert(video.to_owned())).then_some("Already in this playlist"));
            if let Some(reason) = reason {
                skipped_count += 1;
                if skipped.len() < 50 {
                    skipped.push(json!({"position":entry[0],"title":entry[2],"reason":reason}));
                }
                continue;
            }
            if saved.contains(video) {
                already += 1;
                continue;
            }
            pending.push(json!([entry[0], video, entry[2]]));
        }
        let none = pending.is_empty();
        playlist["pending"] = json!(pending);
        playlist["already"] = json!(already);
        playlist["skipped"] = json!(skipped_count);
        playlist["skipped_items"] = json!(skipped);
        playlist["status"] = json!(if none { "done" } else { "running" });
        playlist["updated_at"] = json!(now());
        self.changed_now(state);
        self.inner.wake.notify_waiters();
        self.inner.wake.notify_one();
    }

    /// Stop: the listing (its yt-dlp), what waits and what runs are stopped (temporary files removed); finished files
    /// stay.
    pub fn playlist_stop(&self, id: &str) -> Result<Value> {
        let mut state = self.inner.state.lock();
        let Some(index) = state.playlists.iter().position(|p| text(p, "id") == id) else {
            return Err(Error::not_found("This playlist download is gone."));
        };
        Self::halt_playlist(&mut state, id, None);
        let out = public_playlist(&state.playlists[index], &state);
        self.changed_now(state);
        Ok(out)
    }

    /// A playlist's folder, for Show in Finder.
    pub fn playlist_path(&self, id: &str) -> Result<PathBuf> {
        let state = self.inner.state.lock();
        state
            .playlists
            .iter()
            .find(|p| text(p, "id") == id)
            .and_then(|p| p["folder"].as_str())
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .ok_or_else(|| Error::not_found("This playlist's folder is gone."))
    }

    /// A playlist's video ended (once per job): its count moves, a skipped one is listed with the reason, and a
    /// playlist with nothing left is done.
    fn finish(state: &mut State, id: &str, outcome: &str) {
        let Some(job) = state.jobs.iter_mut().find(|j| text(j, "id") == id) else {
            return;
        };
        // One final state per video: a change of mind (a Stop that raced a finished download, a retry) moves the
        // count from the old state to the new one, never counts twice.
        let before = job["counted"].as_str().map(str::to_owned);
        if before.as_deref() == Some(outcome) {
            return;
        }
        job["counted"] = json!(outcome);
        let job = job.clone();
        let Some(playlist) = job["playlist"].as_str() else {
            return;
        };
        let Some(p) = state
            .playlists
            .iter_mut()
            .find(|p| text(p, "id") == playlist)
        else {
            return;
        };
        let counter = |state: &str| match state {
            "saved" | "failed" | "cancelled" | "skipped" => Some(state.to_owned()),
            _ => None,
        };
        if let Some(old) = before.as_deref().and_then(counter) {
            bump(p, &old, -1);
        }
        if let Some(new) = counter(outcome) {
            bump(p, &new, 1);
        }
        if outcome == "skipped"
            && let Some(items) = p["skipped_items"].as_array_mut()
            && items.len() < 50
        {
            items.push(
                json!({"position":job["position"],"title":job["title"],"reason":job["error"]}),
            );
        }
        let playlist = playlist.to_owned();
        Self::settle_playlist(state, &playlist);
    }

    /// Stops a playlist (Stop, or its folder gone): its listing, what waits and what runs are cancelled (temporary
    /// files removed); finished files stay. `reason`: why, when it was not the person.
    fn halt_playlist(state: &mut State, id: &str, reason: Option<&str>) {
        if let Some(token) = state.listing.remove(id) {
            token.cancel();
        }
        let stamp = now();
        // The playlist is stopped first: cancelling its last running video must never let it settle as done.
        if let Some(playlist) = state.playlists.iter_mut().find(|p| text(p, "id") == id) {
            let waiting = playlist["pending"].as_array().map_or(0, Vec::len) as i64;
            playlist["pending"] = json!([]);
            bump(playlist, "cancelled", waiting);
            if let Some(o) = playlist.as_object_mut() {
                o.remove("entries");
            }
            if playlist_active(text(playlist, "status")) {
                playlist["status"] = json!("stopped");
                playlist["error"] = reason.map_or(Value::Null, |r| json!(r));
            }
            playlist["updated_at"] = json!(stamp);
        }
        let running: HashSet<String> = state.active.iter().map(|(a, _)| a.clone()).collect();
        let mut stopped = vec![];
        for job in state
            .jobs
            .iter_mut()
            .filter(|j| text(j, "playlist") == id && active(text(j, "status")))
        {
            if running.contains(text(job, "id")) {
                job["stopped_running"] = json!(true);
            }
            job["status"] = json!("cancelled");
            job["message"] = json!("Stopped");
            job["updated_at"] = json!(stamp);
            stopped.push(text(job, "id").to_owned());
        }
        for (job, token) in &state.active {
            if stopped.contains(job) {
                token.cancel();
            }
        }
        for job in &stopped {
            Self::finish(state, job, "cancelled");
        }
    }

    /// A running playlist with nothing waiting and nothing running is done.
    fn settle_playlist(state: &mut State, id: &str) {
        let left = state
            .jobs
            .iter()
            .any(|j| text(j, "playlist") == id && active(text(j, "status")));
        if let Some(p) = state.playlists.iter_mut().find(|p| text(p, "id") == id)
            && text(p, "status") == "running"
            && !left
            && p["pending"].as_array().is_none_or(|a| a.is_empty())
        {
            p["status"] = json!("done");
            p["updated_at"] = json!(now());
        }
    }
}

/// Which folder went: a playlist's own, or the MP3 folder (whose advice is Settings).
fn gone_message(job: &Value) -> &'static str {
    if job["playlist"].is_string() {
        PLAYLIST_FOLDER_GONE
    } else {
        FOLDER_GONE
    }
}

pub const PLAYLIST_FOLDER_GONE: &str =
    "This playlist's folder was moved or deleted. Download the playlist again to choose a folder.";

/// Why yt-dlp could not list a playlist, in words.
pub fn classify_listing(stderr: &[u8], code: Option<i32>) -> Failure {
    if setup_error(stderr, code) {
        return Failure::permanent(SETUP);
    }
    let text = String::from_utf8_lossy(stderr).to_lowercase();
    if [
        "does not exist",
        "private",
        "unavailable",
        "not found",
        "no longer available",
    ]
    .iter()
    .any(|p| text.contains(p))
    {
        return Failure::permanent("This playlist is private or does not exist.");
    }
    if ["sign in", "not a bot"].iter().any(|p| text.contains(p)) {
        return Failure::permanent(
            "YouTube asked to sign in before listing this playlist. Try again later.",
        );
    }
    Failure::transient("The playlist could not be read. Try again.")
}

pub fn playlist_active(status: &str) -> bool {
    matches!(status, "listing" | "folder" | "running")
}

/// A playlist download as the extension sees it: counts, the folder's name, never its path or its waiting list.
fn public_playlist(p: &Value, state: &State) -> Value {
    let running = state
        .jobs
        .iter()
        .filter(|j| text(j, "playlist") == text(p, "id") && active(text(j, "status")))
        .count();
    let (saved, already) = (num(p, "saved"), num(p, "already"));
    let left = p["pending"].as_array().map_or(0, Vec::len) + running;
    let folder = Path::new(text(p, "folder"))
        .file_name()
        .map(|n| n.to_string_lossy().into_owned());
    json!({"id":p["id"],"list_id":p["list_id"],"title":p["title"],"status":p["status"],"total":p["total"],"done":saved + already,"saved":saved,"already":already,"failed":num(p,"failed"),"cancelled":num(p,"cancelled"),"left":left,"skipped":num(p,"skipped"),"skipped_items":p["skipped_items"],"error":p["error"],"folder_name":folder,"created_at":p["created_at"],"updated_at":p["updated_at"],"dismissed":!p["dismissed_at"].is_null()})
}

/// What a playlist's button needs.
fn playlist_card(full: &Value) -> Value {
    json!({"id":full["id"],"status":full["status"],"done":full["done"],"total":full["total"],"skipped":full["skipped"],"failed":full["failed"],"error":full["error"]})
}

enum Next {
    Run(Value, CancellationToken),
    Wait(Option<Duration>),
}

fn saved_file(job: &Value) -> Option<PathBuf> {
    (text(job, "status") == "saved")
        .then(|| PathBuf::from(text(job, "path")))
        .filter(|p| p.is_absolute() && p.is_file())
}

/// A job as the extension sees it: no paths, only the file's name.
fn public(job: &Value) -> Value {
    let file = Path::new(text(job, "path"))
        .file_name()
        .map(|n| n.to_string_lossy().into_owned());
    json!({"id":job["id"],"video_id":job["video_id"],"title":job["title"],"status":job["status"],"progress":job["progress"],"message":job["message"],"error":job["error"],"attempts":job["attempts"],"retry_at":job["retry_at"],"file":file,"playlist":job["playlist"],"position":job["position"],"created_at":job["created_at"],"updated_at":job["updated_at"],"dismissed":!job["dismissed_at"].is_null()})
}

/// The little a card needs: status, percent, and a failure's reason.
fn card(job: &Value) -> Value {
    let status = text(job, "status");
    let mut out = json!({"status":status,"progress":job["progress"].as_f64().unwrap_or(0.).clamp(0., 100.).round()});
    if matches!(status, "failed" | "cancelled" | "retrying") && !job["error"].is_null() {
        out["reason"] = job["error"].clone();
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A minimal ID3v2 tag with one text frame holding a video's address, as FFmpeg writes it.
    fn id3(version: u8, frame: &[u8; 4], encoding: u8, video: &str) -> Vec<u8> {
        let url = format!("https://www.youtube.com/watch?v={video}");
        let mut body = vec![encoding];
        if frame == b"COMM" {
            body.extend_from_slice(b"eng");
        }
        let text: Vec<u8> = format!("comment\0{url}").bytes().collect();
        if encoding == 1 {
            body.extend_from_slice(&[0xff, 0xfe]);
            for b in text {
                body.extend_from_slice(&[b, 0]);
            }
        } else {
            body.extend_from_slice(&text);
        }
        let syncsafe = |n: usize| {
            [
                (n >> 21 & 0x7f) as u8,
                (n >> 14 & 0x7f) as u8,
                (n >> 7 & 0x7f) as u8,
                (n & 0x7f) as u8,
            ]
        };
        let size = if version == 4 {
            syncsafe(body.len())
        } else {
            (body.len() as u32).to_be_bytes()
        };
        let mut cover = b"APIC".to_vec();
        cover.extend_from_slice(&if version == 4 {
            syncsafe(3000)
        } else {
            3000u32.to_be_bytes()
        });
        cover.extend_from_slice(&[0, 0]);
        cover.extend(std::iter::repeat_n(7u8, 3000));
        let mut frames = cover;
        frames.extend_from_slice(frame);
        frames.extend_from_slice(&size);
        frames.extend_from_slice(&[0, 0]);
        frames.extend_from_slice(&body);
        frames.extend(std::iter::repeat_n(0u8, 64));
        let mut out = vec![b'I', b'D', b'3', version, 0, 0];
        out.extend_from_slice(&syncsafe(frames.len()));
        out.extend(frames);
        out.extend_from_slice(&[0xff, 0xfb, 0x90, 0x64]);
        out
    }

    #[test]
    fn an_mp3_names_its_video_by_its_own_tag() {
        let dir = tempfile::tempdir().unwrap();
        for (n, (version, frame, encoding)) in [
            (3, b"TXXX", 0),
            (4, b"TXXX", 3),
            (3, b"COMM", 1),
            (4, b"COMM", 0),
        ]
        .into_iter()
        .enumerate()
        {
            let path = dir.path().join(format!("{n}.mp3"));
            std::fs::write(&path, id3(version, frame, encoding, "abcdefghijk")).unwrap();
            assert_eq!(
                mp3_source(&path).as_deref(),
                Some("abcdefghijk"),
                "v2.{version} {frame:?} encoding {encoding}"
            );
        }
        std::fs::write(dir.path().join("other.mp3"), b"\xff\xfb\x90\x64not tagged").unwrap();
        std::fs::write(dir.path().join("x.txt"), id3(3, b"TXXX", 0, "zzzzzzzzzzz")).unwrap();
        assert_eq!(mp3_source(&dir.path().join("other.mp3")), None);
        let mut broken = id3(3, b"TXXX", 0, "abcdefghijk");
        broken.truncate(40);
        std::fs::write(dir.path().join("broken.mp3"), broken).unwrap();
        assert_eq!(
            mp3_source(&dir.path().join("broken.mp3")),
            None,
            "a cut file is no answer, never a panic"
        );
        assert_eq!(
            saved_in(dir.path()),
            HashSet::from(["abcdefghijk".to_owned()]),
            "only MP3s count"
        );
    }

    #[test]
    fn an_mp3_names_the_download_that_wrote_it() {
        let dir = tempfile::tempdir().unwrap();
        let job = "0123456789abcdef".repeat(2);
        for (n, encoding) in [0u8, 1].into_iter().enumerate() {
            let mut text = format!("redline_job\0{job}").into_bytes();
            let mut body = vec![encoding];
            if encoding == 1 {
                body.extend_from_slice(&[0xff, 0xfe]);
                text = text.into_iter().flat_map(|b| [b, 0]).collect();
            }
            body.extend(text);
            let mut tag = id3(3, b"TXXX", 0, "abcdefghijk");
            // A second TXXX frame after the first (as FFmpeg writes them), the tag's size grown to hold it.
            let mut frame = b"TXXX".to_vec();
            frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
            frame.extend_from_slice(&[0, 0]);
            frame.extend(body);
            let size = tag[6..10]
                .iter()
                .fold(0usize, |a, x| (a << 7) | *x as usize)
                + frame.len();
            tag[6..10].copy_from_slice(&[
                (size >> 21 & 0x7f) as u8,
                (size >> 14 & 0x7f) as u8,
                (size >> 7 & 0x7f) as u8,
                (size & 0x7f) as u8,
            ]);
            tag.splice(10..10, frame);
            let path = dir.path().join(format!("{n}.mp3"));
            std::fs::write(&path, tag).unwrap();
            assert_eq!(
                mp3_marks(&path),
                Marks {
                    video: Some("abcdefghijk".into()),
                    job: Some(job.clone())
                },
                "encoding {encoding}"
            );
            assert!(file_of_job(dir.path(), &job).is_some());
        }
        assert_eq!(file_of_job(dir.path(), &"f".repeat(32)), None);
    }

    #[test]
    fn playlist_files_sort_in_order_and_carry_album_and_track() {
        assert_eq!(position_prefix(1, 9), "01");
        assert_eq!(position_prefix(7, 87), "07");
        assert_eq!(position_prefix(12, 120), "012");
        assert_eq!(position_prefix(1234, 1500), "1234");
        let job = json!({"position":3,"total":120,"album":"Road trip"});
        assert_eq!(playlist_stem(&job, "Song"), "003 - Song");
        assert_eq!(playlist_stem(&json!({}), "Song"), "Song");
        let mut t = vec![
            ("title".to_owned(), "Song".to_owned()),
            ("album".to_owned(), "Single".to_owned()),
        ];
        playlist_tags(&mut t, &job);
        assert!(
            t.contains(&("album".to_owned(), "Road trip".to_owned()))
                && t.contains(&("track".to_owned(), "3/120".to_owned()))
        );
        assert!(!t.contains(&("album".to_owned(), "Single".to_owned())));
        let mut single = vec![("album".to_owned(), "Single".to_owned())];
        playlist_tags(&mut single, &json!({}));
        assert_eq!(single, vec![("album".to_owned(), "Single".to_owned())]);
    }

    #[test]
    fn a_listing_keeps_order_and_says_why_an_entry_is_skipped() {
        let listing = json!({"title":"Mix: one/two","entries":[
            {"id":"aaaaaaaaaaa","title":"First"},
            {"id":"bbbbbbbbbbb","title":"[Private video]"},
            {"id":"ccccccccccc","title":"[Deleted video]"},
            {"id":"ddddddddddd","title":"Members","availability":"subscriber_only"},
            {"id":"eeeeeeeeeee","title":"Soon","live_status":"is_upcoming"},
            {"id":"bad","title":"Not one"},
            {"id":"fffffffffff","title":"Last","playlist_index":9}]});
        let (title, entries) = parse_listing(&listing);
        assert_eq!(title, "Mix: one/two");
        let skips: Vec<_> = entries.iter().map(|e| e.skip).collect();
        assert_eq!(
            skips,
            vec![
                None,
                Some("Private video"),
                Some("Removed from YouTube"),
                Some("Members only"),
                Some("Live or upcoming"),
                Some("Not a video"),
                None
            ]
        );
        assert_eq!(
            entries.iter().map(|e| e.position).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5, 6, 9]
        );
        assert!(valid_list("PLabcdefghij0123") && valid_list("OLAK5uy_abcdefghijkl"));
        for bad in ["WL", "LL", "RDabcdefghij", "PL../../etc", "short"] {
            assert!(!valid_list(bad), "{bad}");
        }
        assert_eq!(
            classify_listing(
                b"ERROR: [youtube:tab] PLx: The playlist does not exist.",
                Some(1)
            )
            .retry,
            Retry::Never
        );
        assert_eq!(
            classify_listing(b"ERROR: timed out", Some(1)).retry,
            Retry::Soon
        );
        assert_eq!(classify_listing(b"", Some(2)).message, SETUP);
    }

    #[test]
    fn titles_become_safe_file_names_on_every_system() {
        assert_eq!(
            file_stem("Song / Remix: \"Live\" * ? <3> |x|", "abcdefghijk"),
            "Song - Remix - 'Live' 3 -x-"
        );
        assert_eq!(file_stem("12:30 news", "abcdefghijk"), "12-30 news");
        assert_eq!(
            file_stem("This is the END?! - Recap", "abcdefghijk"),
            "This is the END! - Recap"
        );
        assert_eq!(file_stem("what?why*not", "abcdefghijk"), "what why not");
        assert_eq!(file_stem("   ...hidden. ", "abcdefghijk"), "hidden");
        assert_eq!(
            file_stem("Rainy day 🌧️ lo-fi 日本語", "abcdefghijk"),
            "Rainy day 🌧️ lo-fi 日本語"
        );
        assert_eq!(
            file_stem("a\u{0}b\nc\td\u{202e}e", "abcdefghijk"),
            "a b c d e"
        );
        assert_eq!(file_stem("CON", "abcdefghijk"), "CON (audio)");
        assert_eq!(file_stem("lpt1.txt", "abcdefghijk"), "lpt1.txt (audio)");
        assert_eq!(file_stem("Console", "abcdefghijk"), "Console");
        assert_eq!(file_stem("", "abcdefghijk"), "abcdefghijk");
        assert_eq!(file_stem("?*<>", "abcdefghijk"), "abcdefghijk");
        let long = "é".repeat(200);
        let stem = file_stem(&long, "abcdefghijk");
        assert!(stem.len() <= STEM_BYTES && stem.chars().all(|c| c == 'é'));
        // Decomposed input comes out composed, so the same title always gives the same name.
        assert_eq!(file_stem("Cafe\u{301}", "abcdefghijk"), "Café");
        assert_eq!(file_name("A", 1), "A.mp3");
        assert_eq!(file_name("A", 3), "A (3).mp3");
    }

    #[test]
    fn publishing_never_replaces_a_file_and_leaves_no_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join(".redline-x.mp3.part");
        std::fs::write(dir.path().join("Song.mp3"), b"theirs").unwrap();
        std::fs::write(&temp, b"ours one").unwrap();
        let first = publish(&temp, dir.path(), "Song").unwrap();
        assert_eq!(first.file_name().unwrap(), "Song (2).mp3");
        assert!(!temp.exists());
        std::fs::write(&temp, b"ours two").unwrap();
        let second = publish(&temp, dir.path(), "Song").unwrap();
        assert_eq!(second.file_name().unwrap(), "Song (3).mp3");
        assert_eq!(
            std::fs::read(dir.path().join("Song.mp3")).unwrap(),
            b"theirs"
        );
        assert_eq!(std::fs::read(first).unwrap(), b"ours one");
        assert_eq!(std::fs::read(second).unwrap(), b"ours two");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(!names.iter().any(|n| is_temp_name(n)), "{names:?}");
    }

    #[test]
    fn failures_say_why_and_only_blips_are_retried() {
        let c = |s: &str| classify(s.as_bytes());
        for (stderr, words) in [
            (
                "ERROR: [youtube] abc: Private video. Sign in if you've been granted access",
                "private",
            ),
            (
                "ERROR: [youtube] abc: Join this channel to get access to members-only content like this video",
                "members",
            ),
            (
                "ERROR: [youtube] abc: Sign in to confirm your age. This video may be inappropriate for some users.",
                "age-restricted",
            ),
            (
                "ERROR: [youtube] abc: Video unavailable. This video has been removed by the uploader",
                "unavailable",
            ),
            (
                "ERROR: [youtube] aaaaaaaaaaa: Video unavailable",
                "unavailable",
            ),
            (
                "ERROR: [youtube] abc: The uploader has not made this video available in your country",
                "region",
            ),
            (
                "ERROR: [youtube] abc: This live event will begin in 3 hours.",
                "live",
            ),
        ] {
            let f = c(stderr);
            assert_eq!(f.retry, Retry::Never, "{stderr}");
            assert!(f.message.contains(words), "{stderr}: {}", f.message);
        }
        for stderr in [
            "ERROR: unable to download video data: HTTP Error 403: Forbidden",
            "ERROR: [download] Got error: Read timed out.",
            "ERROR: unable to download webpage: <urlopen error [Errno 8] nodename nor servname provided>",
            "ERROR: HTTP Error 503: Service Unavailable",
            "",
        ] {
            assert_eq!(c(stderr).retry, Retry::Soon, "{stderr}");
        }
        assert_eq!(
            c("Sign in to confirm you’re not a bot").retry,
            Retry::BotCheck
        );
        // An old yt-dlp that does not know an option Redline passes: setup, at once, never a blip (exit 2 = usage).
        for (stderr, code) in [
            (
                "Usage: yt-dlp [OPTIONS] URL [URL...]\n\nyt-dlp: error: no such option: --js-runtimes",
                Some(2),
            ),
            ("", Some(2)),
            ("ModuleNotFoundError: No module named 'yt_dlp'", Some(1)),
            (
                "/bin/sh: bad interpreter: No such file or directory",
                Some(126),
            ),
        ] {
            let f = classify_run(stderr.as_bytes(), code);
            assert_eq!(
                (f.retry, f.message.as_str()),
                (Retry::Never, SETUP),
                "{stderr}"
            );
        }
        assert_eq!(
            classify_run(b"ERROR: HTTP Error 503", Some(1)).retry,
            Retry::Soon
        );
        assert_eq!(
            c("HTTP Error 429: Too Many Requests").retry,
            Retry::BotCheck
        );
        // Members-only beats the generic sign-in words it also contains.
        assert_eq!(
            c("Sign in. Join this channel to get access to members-only content").retry,
            Retry::Never
        );
    }

    #[test]
    fn retries_back_off_and_stop() {
        assert_eq!(backoff(Retry::Soon, 1), Some(Duration::from_secs(5)));
        assert_eq!(backoff(Retry::Soon, 2), Some(Duration::from_secs(30)));
        assert_eq!(backoff(Retry::Soon, 3), Some(Duration::from_secs(120)));
        assert_eq!(backoff(Retry::Soon, MAX_ATTEMPTS), None);
        assert_eq!(backoff(Retry::BotCheck, 1), Some(Duration::from_secs(20)));
        assert_eq!(backoff(Retry::BotCheck, 3), Some(Duration::from_secs(180)));
        assert_eq!(backoff(Retry::Never, 1), None);
    }

    #[test]
    fn progress_lines_read_as_percent() {
        assert_eq!(download_percent("ytc-dl 50 200 NA"), Some(25.));
        assert_eq!(download_percent("ytc-dl 50 NA 100"), Some(50.));
        assert_eq!(download_percent("ytc-dl 50 NA NA"), None);
        assert_eq!(download_percent("ytc-dl 300 200 NA"), Some(100.));
        assert_eq!(download_percent("/path/to/source.webm"), None);
        assert_eq!(convert_percent("out_time_us=30000000", 60.), Some(50.));
        assert_eq!(convert_percent("out_time_us=N/A", 60.), None);
        assert_eq!(convert_percent("progress=end", 60.), None);
    }

    #[test]
    fn arguments_ask_for_best_audio_v0_and_never_a_shell() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".venv/bin")).unwrap();
        std::fs::write(root.join(".venv/bin/yt-dlp"), "").unwrap();
        let settings = Settings {
            root: root.into(),
            data_dir: root.join("data"),
            speech_key: String::new(),
            speech_endpoint: String::new(),
            helper_token: String::new(),
            ffmpeg_location: "/tools".into(),
            cookies_browser: String::new(),
            js_runtime: "node:/usr/bin/node".into(),
            chunk_seconds: 600,
            audio_speed: 1.0,
        };
        let args =
            download_arguments(&settings, &root.join("w/info.json"), &root.join("w")).unwrap();
        let at = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .map(|i| args[i + 1].clone())
        };
        assert_eq!(at("--format").as_deref(), Some("bestaudio/best"));
        assert_eq!(at("--ffmpeg-location").as_deref(), Some("/tools"));
        assert_eq!(at("--js-runtimes").as_deref(), Some("node:/usr/bin/node"));
        assert!(
            args.contains(&"--no-playlist".to_owned())
                && args.contains(&"--write-thumbnail".to_owned())
                && args.contains(&"--ignore-config".to_owned())
        );
        assert!(
            at("--progress-template")
                .unwrap()
                .starts_with("download:ytc-dl ")
        );
        assert!(
            args.iter()
                .any(|a| a.starts_with("thumbnail:") && a.ends_with("cover.%(ext)s"))
        );
        let encode = encode_arguments(
            Path::new("/ff"),
            Path::new("/w/source.webm"),
            Path::new("/w/audio.mp3"),
        );
        let at = |flag: &str| {
            encode
                .iter()
                .position(|a| a == flag)
                .map(|i| encode[i + 1].clone())
        };
        assert_eq!(at("-c:a").as_deref(), Some("libmp3lame"));
        assert_eq!(at("-q:a").as_deref(), Some("0"));
        assert_eq!(at("-map").as_deref(), Some("0:a:0"));
        let tags = vec![("title".to_owned(), "A; rm -rf / $(x)".to_owned())];
        let tagged = tag_arguments(
            Path::new("/ff"),
            Path::new("/w/audio.mp3"),
            Some(Path::new("/w/cover.webp")),
            &tags,
            Path::new("/m/.part"),
        );
        assert!(
            tagged.contains(&"title=A; rm -rf / $(x)".to_owned()),
            "a tag is one argument, never shell text"
        );
        assert!(tagged.contains(&"attached_pic".to_owned()) && tagged.contains(&"3".to_owned()));
        assert_eq!(tagged.last().unwrap(), "/m/.part");
    }

    #[test]
    fn tags_prefer_music_metadata_and_fall_back_to_the_video() {
        let music = json!({"title":"Artist - Song (Official Video)","track":"Song","artist":"Artist","album":"Album","release_year":2021,"uploader":"ArtistVEVO"});
        let t = tags(&music, "abcdefghijk");
        let get = |t: &[(String, String)], k: &str| {
            t.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone())
        };
        assert_eq!(get(&t, "title").as_deref(), Some("Song"));
        assert_eq!(get(&t, "artist").as_deref(), Some("Artist"));
        assert_eq!(get(&t, "album").as_deref(), Some("Album"));
        assert_eq!(get(&t, "date").as_deref(), Some("2021"));
        let plain =
            json!({"title":"A talk\nwith a newline","uploader":"Channel","upload_date":"20240115"});
        let t = tags(&plain, "abcdefghijk");
        assert_eq!(get(&t, "title").as_deref(), Some("A talk with a newline"));
        assert_eq!(get(&t, "artist").as_deref(), Some("Channel"));
        assert_eq!(get(&t, "album"), None);
        assert_eq!(get(&t, "date").as_deref(), Some("2024"));
        assert_eq!(
            get(&t, "comment").as_deref(),
            Some("https://www.youtube.com/watch?v=abcdefghijk")
        );
    }

    #[test]
    fn a_finished_file_must_be_an_mp3_as_long_as_the_video() {
        let probe = |codec: &str, d: &str| json!({"streams":[{"codec_type":"audio","codec_name":codec},{"codec_type":"video","codec_name":"mjpeg"}],"format":{"duration":d}});
        assert!(verify(&probe("mp3", "212.4"), 212.).is_ok());
        assert!(verify(&probe("mp3", "3601"), 3605.).is_ok());
        assert!(verify(&probe("mp3", "100"), 212.).is_err());
        assert!(verify(&probe("opus", "212"), 212.).is_err());
        assert!(verify(&json!({"streams":[]}), 212.).is_err());
    }
}
