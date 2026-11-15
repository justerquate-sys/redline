#![allow(clippy::unwrap_used)]
//! The MP3 queue's rules with a stand-in download (no network): folder first, one job per video, saved stays saved,
//! blips retried with a pause, real failures shown at once, cancel, restart, and removing failures from "needs
//! attention". Plus, with FFmpeg present, a real conversion of synthetic audio through the same code a download uses.
use futures_util::future::BoxFuture;
use parking_lot::{Mutex, RwLock};
use scribe_common::{Settings, SharedSettings};
use scribe_engine::{
    Engine,
    mp3::{Failure, Mp3Runner, Report},
    pipeline::{PipelineRunner, RunFuture, Update},
};
use scribe_library::Library;
use serde_json::{Value, json};
use std::{collections::VecDeque, path::PathBuf, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

/// What the stand-in download does on each attempt, in order; then it saves.
#[derive(Clone)]
enum Step {
    Save,
    Fail(Failure),
    /// Waits for cancellation (a long download).
    Hang,
    /// Finishes its file just as it is cancelled (a Stop that races a finished download).
    SaveWhenCancelled,
    /// Waits for a permit, then saves (or finds its folder gone).
    Gate(Arc<tokio::sync::Semaphore>),
}
#[derive(Default)]
struct FakeRunner {
    steps: Mutex<VecDeque<Step>>,
    runs: Mutex<Vec<String>>,
    jobs: Mutex<Vec<Value>>,
}
/// An MP3 as Redline writes it, as far as the "already saved" checks read: an ID3v2.3 tag with the source address
/// and the download that wrote it.
fn tagged(video: &str, job: &str) -> Vec<u8> {
    let mut frames = vec![];
    for body in [
        format!("\0comment\0https://www.youtube.com/watch?v={video}"),
        format!("\0redline_job\0{job}"),
    ] {
        frames.extend_from_slice(b"TXXX");
        frames.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frames.extend_from_slice(&[0, 0]);
        frames.extend(body.into_bytes());
    }
    let frame = frames;
    let n = frame.len();
    let mut out = vec![
        b'I',
        b'D',
        b'3',
        3,
        0,
        0,
        (n >> 21 & 0x7f) as u8,
        (n >> 14 & 0x7f) as u8,
        (n >> 7 & 0x7f) as u8,
        (n & 0x7f) as u8,
    ];
    out.extend(frame);
    out.extend_from_slice(&[0xff, 0xfb, 0x90, 0x64]);
    out
}
impl Mp3Runner for FakeRunner {
    fn run(
        &self,
        _settings: Settings,
        job: Value,
        folder: PathBuf,
        _work: PathBuf,
        report: Report,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<PathBuf, Failure>> {
        let step = self.steps.lock().pop_front().unwrap_or(Step::Save);
        self.jobs.lock().push(job.clone());
        let video = job["video_id"].as_str().unwrap().to_owned();
        self.runs.lock().push(video.clone());
        Box::pin(async move {
            report(json!({"title":format!("Song {video}: \"live\""),"progress":40}));
            match step {
                Step::Save | Step::SaveWhenCancelled | Step::Gate(_) => {
                    if matches!(step, Step::SaveWhenCancelled) {
                        cancel.cancelled().await;
                    }
                    if let Step::Gate(gate) = &step {
                        gate.acquire().await.unwrap().forget();
                    }
                    if !scribe_engine::mp3::folder_returns(&folder, &cancel).await {
                        // As the real download: a folder away a moment is waited for, a folder gone is said for what
                        // it is.
                        return Err(Failure::permanent(if job["playlist"].is_string() {
                            scribe_engine::mp3::PLAYLIST_FOLDER_GONE
                        } else {
                            scribe_engine::mp3::FOLDER_GONE
                        }));
                    }
                    let temp =
                        folder.join(format!(".redline-{}.mp3.part", job["id"].as_str().unwrap()));
                    std::fs::write(&temp, tagged(&video, job["id"].as_str().unwrap())).unwrap();
                    let stem =
                        scribe_engine::mp3::file_stem(&format!("Song {video}: \"live\""), &video);
                    Ok(scribe_engine::mp3::publish(
                        &temp,
                        &folder,
                        &scribe_engine::mp3::playlist_stem(&job, &stem),
                    )
                    .unwrap())
                }
                Step::Fail(f) => Err(f),
                Step::Hang => {
                    cancel.cancelled().await;
                    Err(Failure {
                        message: "Cancelled.".into(),
                        retry: scribe_engine::mp3::Retry::Never,
                        cancelled: true,
                    })
                }
            }
        })
    }
}
struct FailingPipeline;
impl PipelineRunner for FailingPipeline {
    fn run(
        &self,
        _: Settings,
        _: Value,
        _: Update,
        _: PathBuf,
        _: PathBuf,
        _: CancellationToken,
    ) -> RunFuture {
        Box::pin(async {
            Err(scribe_common::Error::bad_request(
                "Synthetic transcription failure.",
            ))
        })
    }
}
fn settings(root: &std::path::Path) -> SharedSettings {
    Arc::new(RwLock::new(Settings {
        root: root.into(),
        data_dir: root.join("data"),
        speech_key: String::new(),
        speech_endpoint: String::new(),
        helper_token: "test-token".into(),
        ffmpeg_location: String::new(),
        cookies_browser: String::new(),
        js_runtime: String::new(),
        chunk_seconds: 600,
        audio_speed: 1.0,
    }))
}
async fn open(root: &std::path::Path, runner: Arc<FakeRunner>) -> Engine {
    let config = settings(root);
    let library = Arc::new(Library::open(&config.read().data_dir).unwrap());
    Engine::open_with_runners(config, library, Arc::new(FailingPipeline), runner, true)
        .await
        .unwrap()
}
async fn until(engine: &Engine, video: &str, status: &str) -> Value {
    for _ in 0..40_000 {
        let s = engine
            .request("mp3Statuses", json!({"video_ids":[video]}))
            .await
            .unwrap();
        if s["statuses"][video]["status"] == status {
            return s["statuses"][video].clone();
        }
        if s["statuses"][video]["status"] == "failed" && status != "failed" {
            panic!("{video} failed instead of {status}: {s}");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!(
        "{video} never became {status}: {}",
        engine.request("mp3Jobs", json!({})).await.unwrap()
    );
}
async fn folder(engine: &Engine, root: &std::path::Path) -> PathBuf {
    let dir = root.join("Music");
    std::fs::create_dir_all(&dir).unwrap();
    engine
        .request("mp3SetFolder", json!({"path":dir}))
        .await
        .unwrap();
    dir.canonicalize().unwrap()
}
fn files(dir: &std::path::Path) -> Vec<String> {
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

#[tokio::test]
async fn the_first_mp3_waits_for_a_folder_then_saves_once_and_again_only_when_asked() {
    let temp = tempfile::tempdir().unwrap();
    let runner = Arc::new(FakeRunner::default());
    let engine = open(temp.path(), runner.clone()).await;
    let job = engine
        .request("mp3Submit", json!({"video_id":"abcdefghijk"}))
        .await
        .unwrap();
    assert_eq!(job["status"], "folder");
    assert_eq!(job["needs_folder"], true);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        runner.runs.lock().is_empty(),
        "nothing runs before a folder is chosen"
    );
    // The same request again is the same job, not a second one.
    let same = engine
        .request("mp3Submit", json!({"video_id":"abcdefghijk"}))
        .await
        .unwrap();
    assert_eq!(same["id"], job["id"]);
    let dir = folder(&engine, temp.path()).await;
    until(&engine, "abcdefghijk", "saved").await;
    assert_eq!(files(&dir), vec!["Song abcdefghijk - 'live'.mp3"]);
    // Saved: asking again is that file; "again" downloads it once more, beside it.
    let again = engine
        .request("mp3Submit", json!({"video_id":"abcdefghijk"}))
        .await
        .unwrap();
    assert_eq!(again["id"], job["id"]);
    assert_eq!(again["file"], "Song abcdefghijk - 'live'.mp3");
    assert!(
        again
            .to_string()
            .find(&dir.to_string_lossy().into_owned())
            .is_none(),
        "no paths reach the extension"
    );
    engine
        .request("mp3Submit", json!({"video_id":"abcdefghijk","again":true}))
        .await
        .unwrap();
    for _ in 0..2000 {
        if files(&dir).len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        files(&dir),
        vec![
            "Song abcdefghijk - 'live' (2).mp3",
            "Song abcdefghijk - 'live'.mp3"
        ]
    );
    assert_eq!(runner.runs.lock().len(), 2);
    let path = engine
        .request("mp3Saved", json!({"video_id":"abcdefghijk"}))
        .await
        .unwrap();
    assert!(path["path"].as_str().unwrap().ends_with("(2).mp3"));
    // Deleted in Finder: the card goes back to idle.
    for f in files(&dir) {
        std::fs::remove_file(dir.join(f)).unwrap();
    }
    let s = engine
        .request("mp3Statuses", json!({"video_ids":["abcdefghijk"]}))
        .await
        .unwrap();
    assert!(s["statuses"].get("abcdefghijk").is_none(), "{s}");
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn closing_the_folder_dialog_cancels_with_the_reason() {
    let temp = tempfile::tempdir().unwrap();
    let runner = Arc::new(FakeRunner::default());
    let engine = open(temp.path(), runner.clone()).await;
    engine
        .request("mp3Submit", json!({"video_id":"abcdefghijk"}))
        .await
        .unwrap();
    engine
        .request("mp3FolderCancelled", json!({}))
        .await
        .unwrap();
    let s = until(&engine, "abcdefghijk", "cancelled").await;
    assert_eq!(s["reason"], scribe_engine::mp3::NO_FOLDER);
    assert!(runner.runs.lock().is_empty());
    // A later request asks for the folder again.
    let job = engine
        .request("mp3Submit", json!({"video_id":"abcdefghijk"}))
        .await
        .unwrap();
    assert_eq!(job["needs_folder"], true);
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_restart_while_the_folder_dialog_is_open_cancels_with_the_reason() {
    let temp = tempfile::tempdir().unwrap();
    let engine = open(temp.path(), Arc::new(FakeRunner::default())).await;
    engine
        .request("mp3Submit", json!({"video_id":"abcdefghijk"}))
        .await
        .unwrap();
    drop(engine);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let engine = open(temp.path(), Arc::new(FakeRunner::default())).await;
    let s = until(&engine, "abcdefghijk", "cancelled").await;
    assert_eq!(s["reason"], scribe_engine::mp3::NO_FOLDER);
    engine.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn blips_are_retried_with_a_pause_and_real_failures_are_shown_at_once() {
    let temp = tempfile::tempdir().unwrap();
    let runner = Arc::new(FakeRunner::default());
    runner.steps.lock().extend([
        Step::Fail(Failure::transient("The download was interrupted.")),
        Step::Fail(Failure::transient("The download was interrupted.")),
        Step::Save,
        Step::Fail(Failure::permanent("This video is private.")),
    ]);
    let engine = open(temp.path(), runner.clone()).await;
    folder(&engine, temp.path()).await;
    engine
        .request("mp3Submit", json!({"video_id":"aaaaaaaaaaa"}))
        .await
        .unwrap();
    let waiting = until(&engine, "aaaaaaaaaaa", "retrying").await;
    assert_eq!(waiting["reason"], "The download was interrupted.");
    until(&engine, "aaaaaaaaaaa", "saved").await;
    assert_eq!(runner.runs.lock().len(), 3, "two blips, then saved");
    engine
        .request("mp3Submit", json!({"video_id":"bbbbbbbbbbb"}))
        .await
        .unwrap();
    let failed = until(&engine, "bbbbbbbbbbb", "failed").await;
    assert_eq!(failed["reason"], "This video is private.");
    assert_eq!(
        runner.runs.lock().len(),
        4,
        "no retry storm for a private video"
    );
    let jobs = engine.request("mp3Jobs", json!({})).await.unwrap();
    assert_eq!(
        jobs["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["video_id"] == "aaaaaaaaaaa")
            .unwrap()["attempts"],
        3
    );
    // Retrying a failure is a new request: it runs again.
    runner.steps.lock().push_back(Step::Save);
    engine
        .request("mp3Submit", json!({"video_id":"bbbbbbbbbbb"}))
        .await
        .unwrap();
    until(&engine, "bbbbbbbbbbb", "saved").await;
    engine.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_blip_that_never_clears_fails_after_four_attempts() {
    let temp = tempfile::tempdir().unwrap();
    let runner = Arc::new(FakeRunner::default());
    runner
        .steps
        .lock()
        .extend((0..6).map(|_| Step::Fail(Failure::transient("The download was interrupted."))));
    let engine = open(temp.path(), runner.clone()).await;
    folder(&engine, temp.path()).await;
    engine
        .request("mp3Submit", json!({"video_id":"aaaaaaaaaaa"}))
        .await
        .unwrap();
    until(&engine, "aaaaaaaaaaa", "failed").await;
    assert_eq!(
        runner.runs.lock().len(),
        scribe_engine::mp3::MAX_ATTEMPTS as usize
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancel_stops_a_running_download_and_the_queue_goes_on() {
    let temp = tempfile::tempdir().unwrap();
    let runner = Arc::new(FakeRunner::default());
    runner.steps.lock().push_back(Step::Hang);
    let engine = open(temp.path(), runner.clone()).await;
    let dir = folder(&engine, temp.path()).await;
    engine
        .request("mp3Submit", json!({"video_id":"aaaaaaaaaaa"}))
        .await
        .unwrap();
    engine
        .request("mp3Submit", json!({"video_id":"bbbbbbbbbbb"}))
        .await
        .unwrap();
    until(&engine, "aaaaaaaaaaa", "downloading").await;
    // Two at once: the second is not held up by a long first one.
    until(&engine, "bbbbbbbbbbb", "saved").await;
    let s = engine
        .request("mp3Statuses", json!({"video_ids":["aaaaaaaaaaa"]}))
        .await
        .unwrap();
    assert_eq!(s["statuses"]["aaaaaaaaaaa"]["status"], "downloading");
    let r = engine
        .request("mp3Cancel", json!({"video_id":"aaaaaaaaaaa"}))
        .await
        .unwrap();
    assert_eq!(r["status"], "cancelled");
    assert_eq!(
        until(&engine, "aaaaaaaaaaa", "cancelled").await["status"],
        "cancelled"
    );
    assert_eq!(files(&dir).len(), 1);
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_restart_runs_interrupted_downloads_again_and_keeps_dismissals() {
    let temp = tempfile::tempdir().unwrap();
    let runner = Arc::new(FakeRunner::default());
    runner.steps.lock().extend([
        Step::Fail(Failure::permanent("This video is private.")),
        Step::Hang,
    ]);
    let engine = open(temp.path(), runner.clone()).await;
    let dir = folder(&engine, temp.path()).await;
    std::fs::write(
        dir.join(".redline-cccccccccccccccccccccccccccccccc.mp3.part"),
        b"half",
    )
    .unwrap();
    engine
        .request("mp3Submit", json!({"video_id":"aaaaaaaaaaa"}))
        .await
        .unwrap();
    until(&engine, "aaaaaaaaaaa", "failed").await;
    engine
        .request("mp3Submit", json!({"video_id":"bbbbbbbbbbb"}))
        .await
        .unwrap();
    until(&engine, "bbbbbbbbbbb", "downloading").await;
    let attention = engine.request("queueAttention", json!({})).await.unwrap();
    assert_eq!(attention["mp3_attention_count"], 1);
    let id = attention["mp3_attention"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let after = engine
        .request("dismissAttention", json!({"ids":[id]}))
        .await
        .unwrap();
    assert_eq!(after["mp3_attention_count"], 0);
    assert_eq!(after["dismissed"], 1);
    // The helper stops mid-download (its process dies: no shutdown), then starts again.
    drop(engine);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let runner2 = Arc::new(FakeRunner::default());
    let engine = open(temp.path(), runner2.clone()).await;
    until(&engine, "bbbbbbbbbbb", "saved").await;
    assert_eq!(runner2.runs.lock().as_slice(), ["bbbbbbbbbbb"]);
    let jobs = engine.request("mp3Jobs", json!({})).await.unwrap();
    let b = jobs["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["video_id"] == "bbbbbbbbbbb")
        .unwrap()
        .clone();
    assert_eq!(
        b["attempts"], 1,
        "the interrupted attempt does not count against the retries"
    );
    assert_eq!(
        engine.request("queueAttention", json!({})).await.unwrap()["mp3_attention_count"],
        0,
        "a removal survives a restart"
    );
    assert!(
        !files(&dir).iter().any(|f| f.ends_with(".part")),
        "no temporary file is left: {:?}",
        files(&dir)
    );
    // Asked for again, a new failure shows again.
    runner2
        .steps
        .lock()
        .push_back(Step::Fail(Failure::permanent("This video is private.")));
    engine
        .request("mp3Submit", json!({"video_id":"aaaaaaaaaaa"}))
        .await
        .unwrap();
    until(&engine, "aaaaaaaaaaa", "failed").await;
    assert_eq!(
        engine.request("queueAttention", json!({})).await.unwrap()["mp3_attention_count"],
        1
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_removed_transcript_failure_leaves_the_list_and_the_counts_and_comes_back_when_asked_again()
 {
    let temp = tempfile::tempdir().unwrap();
    let engine = open(temp.path(), Arc::new(FakeRunner::default())).await;
    for video in ["aaaaaaaaaaa", "bbbbbbbbbbb"] {
        engine
            .request(
                "submitJob",
                json!({"url":format!("https://www.youtube.com/watch?v={video}")}),
            )
            .await
            .unwrap();
    }
    let mut status = Value::Null;
    for _ in 0..2000 {
        status = engine.request("queueStatus", json!({})).await.unwrap();
        if status["failed"] == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(status["attention_count"], 2, "{status}");
    let first = status["attention"][0]["id"].as_str().unwrap().to_owned();
    let after = engine
        .request("dismissAttention", json!({"ids":[first.clone()]}))
        .await
        .unwrap();
    assert_eq!(after["attention_count"], 1);
    let status = engine.request("queueStatus", json!({})).await.unwrap();
    assert_eq!(
        (status["failed"].as_u64(), status["total"].as_u64()),
        (Some(1), Some(1)),
        "{status}"
    );
    // The two may be in different batches (the first failed before the second came): the batch never counts it either.
    assert!(
        status["batch_progress"]["failed"].as_u64() <= Some(1),
        "{status}"
    );
    assert!(!status["batch_progress"].to_string().contains(&first));
    // The transcript record is still there: nothing was deleted.
    assert_eq!(
        engine.request("getJob", json!({"id":first})).await.unwrap()["status"],
        "failed"
    );
    // Clear all, then a restart: still hidden.
    engine
        .request("dismissAttention", json!({"all":true}))
        .await
        .unwrap();
    engine.shutdown().await.unwrap();
    let engine = open(temp.path(), Arc::new(FakeRunner::default())).await;
    let status = engine.request("queueStatus", json!({})).await.unwrap();
    assert_eq!(status["attention_count"], 0, "{status}");
    // Asking for the video again works, and its new failure shows.
    engine
        .request(
            "submitJob",
            json!({"url":"https://www.youtube.com/watch?v=aaaaaaaaaaa"}),
        )
        .await
        .unwrap();
    let mut count = Value::Null;
    for _ in 0..2000 {
        count = engine.request("queueStatus", json!({})).await.unwrap()["attention_count"].clone();
        if count == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        count,
        1,
        "{}",
        engine.request("queueStatus", json!({})).await.unwrap()
    );
    engine.shutdown().await.unwrap();
}

/// FFmpeg from `SCRIBE_TEST_FFMPEG_DIR` or the PATH; without it this test says so and skips.
fn ffmpeg_dir() -> Option<PathBuf> {
    let found = std::env::var("SCRIBE_TEST_FFMPEG_DIR")
        .ok()
        .map(PathBuf::from)
        .or_else(|| {
            which::which("ffmpeg")
                .ok()
                .and_then(|p| p.parent().map(PathBuf::from))
        });
    if found.is_none() {
        use std::io::Write as _;
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED (no FFmpeg): set SCRIBE_TEST_FFMPEG_DIR or put FFmpeg on PATH to run the real MP3 test."
        );
    }
    found
}
fn run(program: &std::path::Path, args: &[&str]) {
    let status = std::process::Command::new(program)
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "{program:?} {args:?}");
}

/// The real download path (`RealRunner`) with a local stand-in for yt-dlp (it serves synthetic audio and a cover, never
/// the network) and the real FFmpeg: VBR V0 MP3, ID3 tags, the cover as an attached picture, a title full of path
/// characters and emoji as a safe name, the same video twice side by side, and nothing temporary left behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_real_conversion_has_tags_a_cover_a_safe_name_and_never_overwrites() {
    let Some(ff) = ffmpeg_dir() else { return };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let fixtures = root.join("fixtures");
    std::fs::create_dir_all(&fixtures).unwrap();
    let ffmpeg = ff.join("ffmpeg");
    run(
        &ffmpeg,
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=7",
            "-c:a",
            "aac",
            fixtures.join("source.m4a").to_str().unwrap(),
        ],
    );
    run(
        &ffmpeg,
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=320x180",
            "-frames:v",
            "1",
            fixtures.join("cover.png").to_str().unwrap(),
        ],
    );
    let title = "Track / Remix: \"Live\" * ? 🎵 日本";
    std::fs::write(fixtures.join("info.json"), json!({"id":"abcdefghijk","title":title,"duration":7,"uploader":"Synthetic Artist","upload_date":"20240115"}).to_string()).unwrap();
    let script = format!(
        r#"#!/bin/sh
for a in "$@"; do case "$a" in --dump-single-json) cat '{f}/info.json'; exit 0;; --load-info-json) mode=download;; esac; done
if [ "$mode" = download ]; then
  cp '{f}/source.m4a' "$PWD/source.m4a"; cp '{f}/cover.png' "$PWD/cover.png"
  echo 'ytc-dl 512 1024 NA'; echo 'ytc-dl 1024 1024 NA'; echo "$PWD/source.m4a"; exit 0
fi
exit 3
"#,
        f = fixtures.display()
    );
    let tool = root.join(".venv/bin/yt-dlp");
    std::fs::create_dir_all(tool.parent().unwrap()).unwrap();
    std::fs::write(&tool, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let config = settings(root);
    config.write().ffmpeg_location = ff.to_string_lossy().into_owned();
    let library = Arc::new(Library::open(&config.read().data_dir).unwrap());
    let engine = Engine::open_with_runners(
        config,
        library,
        Arc::new(FailingPipeline),
        Arc::new(scribe_engine::mp3::RealRunner),
        true,
    )
    .await
    .unwrap();
    let dir = folder(&engine, root).await;
    engine
        .request("mp3Submit", json!({"video_id":"abcdefghijk"}))
        .await
        .unwrap();
    until(&engine, "abcdefghijk", "saved").await;
    engine
        .request("mp3Submit", json!({"video_id":"abcdefghijk","again":true}))
        .await
        .unwrap();
    for _ in 0..2000 {
        if files(&dir).len() == 2
            && engine.request("mp3Jobs", json!({})).await.unwrap()["jobs"][0]["status"] == "saved"
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let stem = "Track - Remix - 'Live' 🎵 日本";
    assert_eq!(
        files(&dir),
        vec![format!("{stem} (2).mp3"), format!("{stem}.mp3")]
    );
    let probe = std::process::Command::new(ff.join("ffprobe"))
        .args(["-v", "error", "-show_entries", "stream=codec_name,codec_type:stream_disposition=attached_pic:format=duration:format_tags=title,artist,date,comment", "-of", "json"])
        .arg(dir.join(format!("{stem}.mp3")))
        .output()
        .unwrap();
    let probe: Value = serde_json::from_slice(&probe.stdout).unwrap();
    let streams = probe["streams"].as_array().unwrap();
    assert!(
        streams
            .iter()
            .any(|s| s["codec_type"] == "audio" && s["codec_name"] == "mp3"),
        "{probe}"
    );
    assert!(
        streams
            .iter()
            .any(|s| s["codec_name"] == "mjpeg" && s["disposition"]["attached_pic"] == 1),
        "the cover: {probe}"
    );
    let duration: f64 = probe["format"]["duration"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((duration - 7.).abs() < 0.5, "{duration}");
    let tags = &probe["format"]["tags"];
    assert_eq!(tags["title"], title);
    assert_eq!(tags["artist"], "Synthetic Artist");
    assert_eq!(tags["date"], "2024");
    // Both marks Redline reads back: the video, and the download that wrote this file (what a restart checks).
    let marks = scribe_engine::mp3::mp3_marks(&dir.join(format!("{stem}.mp3")));
    assert_eq!(marks.video.as_deref(), Some("abcdefghijk"));
    let first = engine.request("mp3Jobs", json!({})).await.unwrap()["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|j| j["status"] == "saved")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(marks.job.as_deref(), Some(first.as_str()));
    assert!(
        !std::fs::read_dir(root.join("data/work"))
            .unwrap()
            .any(|_| true),
        "temporary audio is gone"
    );
    engine.shutdown().await.unwrap();
}

/// A stand-in yt-dlp that only lists a playlist (never the network): `listing.json` beside it.
fn lister(root: &std::path::Path, listing: &Value) {
    std::fs::write(root.join("listing.json"), listing.to_string()).unwrap();
    let tool = root.join(".venv/bin/yt-dlp");
    std::fs::create_dir_all(tool.parent().unwrap()).unwrap();
    std::fs::write(&tool, format!("#!/bin/sh\nfor a in \"$@\"; do case \"$a\" in --no-playlist) echo 'no-playlist must not be passed' >&2; exit 3;; esac; done\ncat '{}'\n", root.join("listing.json").display())).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}
fn listing(n: usize) -> Value {
    let mut entries: Vec<Value> = (1..=n)
        .map(|i| json!({"id":format!("v{i:010}"),"title":format!("Track {i}")}))
        .collect();
    entries[2] = json!({"id":"privatevid1","title":"[Private video]"});
    if n > 7 {
        entries[5] = json!({"id":"membersvid1","title":"Members","availability":"subscriber_only"});
        entries[7] = json!({"id":"v0000000001","title":"Track 1 again"});
    }
    json!({"title":"Road trip: one/two","entries":entries})
}
async fn playlist_until(engine: &Engine, id: &str, done: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..20_000 {
        let jobs = engine.request("mp3Jobs", json!({})).await.unwrap();
        if let Some(p) = jobs["playlists"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == id)
            && done(p)
        {
            return p.clone();
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!(
        "playlist never got there: {}",
        engine.request("mp3Jobs", json!({})).await.unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_playlist_lists_everything_skips_what_cannot_be_had_names_in_order_and_fills_in_only_what_is_missing()
 {
    let temp = tempfile::tempdir().unwrap();
    lister(temp.path(), &listing(12));
    let runner = Arc::new(FakeRunner::default());
    let engine = open(temp.path(), runner.clone()).await;
    let music = folder(&engine, temp.path()).await;
    let r = engine
        .request(
            "mp3PlaylistSubmit",
            json!({"list_id":"PLabcdefghij0123","title":"Road trip: one/two"}),
        )
        .await
        .unwrap();
    assert_eq!(r["needs_folder"], true);
    let default = PathBuf::from(r["default_folder"].as_str().unwrap());
    assert_eq!(
        default,
        music.join("Road trip - one-two"),
        "a subfolder named after the playlist, made ready"
    );
    assert!(default.is_dir());
    let id = r["playlist"]["id"].as_str().unwrap().to_owned();
    assert!(
        r["playlist"].get("default_folder").is_none()
            && !r["playlist"]
                .to_string()
                .contains(&*music.to_string_lossy()),
        "no path in what the extension sees"
    );
    // Asked again while it is on its way: the same one.
    let again = engine
        .request("mp3PlaylistSubmit", json!({"list_id":"PLabcdefghij0123"}))
        .await
        .unwrap();
    assert_eq!(
        (
            again["playlist"]["id"].as_str(),
            again["needs_folder"].as_bool()
        ),
        (Some(id.as_str()), Some(false))
    );
    engine
        .request("mp3PlaylistFolder", json!({"id":id,"path":default}))
        .await
        .unwrap();
    let p = playlist_until(&engine, &id, |p| p["status"] == "done").await;
    assert_eq!(
        (
            p["total"].as_u64(),
            p["done"].as_u64(),
            p["skipped"].as_u64()
        ),
        (Some(12), Some(9), Some(3)),
        "{p}"
    );
    let reasons: Vec<_> = p["skipped_items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["reason"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        reasons,
        ["Private video", "Members only", "Already in this playlist"]
    );
    let names = files(&default);
    assert_eq!(names.len(), 9);
    assert_eq!(names[0], "01 - Song v0000000001 - 'live'.mp3");
    assert_eq!(names[8], "12 - Song v0000000012 - 'live'.mp3");
    let job = runner
        .jobs
        .lock()
        .iter()
        .find(|j| j["video_id"] == "v0000000012")
        .cloned()
        .unwrap();
    assert_eq!(
        (
            job["album"].as_str(),
            job["position"].as_u64(),
            job["total"].as_u64()
        ),
        (Some("Road trip: one/two"), Some(12), Some(12))
    );
    let statuses = engine
        .request(
            "mp3Statuses",
            json!({"video_ids":[],"list_ids":["PLabcdefghij0123"]}),
        )
        .await
        .unwrap();
    assert_eq!(statuses["playlists"]["PLabcdefghij0123"]["done"], 9);
    // Run again into the same folder after deleting two: only those two are downloaded.
    std::fs::remove_file(default.join(&names[0])).unwrap();
    std::fs::remove_file(default.join(&names[4])).unwrap();
    let runs = runner.runs.lock().len();
    let r = engine
        .request(
            "mp3PlaylistSubmit",
            json!({"list_id":"PLabcdefghij0123","title":"Road trip: one/two"}),
        )
        .await
        .unwrap();
    let id2 = r["playlist"]["id"].as_str().unwrap().to_owned();
    assert_ne!(id2, id, "a new run");
    engine
        .request("mp3PlaylistFolder", json!({"id":id2,"path":default}))
        .await
        .unwrap();
    let p = playlist_until(&engine, &id2, |p| p["status"] == "done").await;
    assert_eq!(
        (
            p["done"].as_u64(),
            p["already"].as_u64(),
            p["saved"].as_u64()
        ),
        (Some(9), Some(7), Some(2)),
        "{p}"
    );
    assert_eq!(runner.runs.lock().len() - runs, 2, "only what was missing");
    assert_eq!(files(&default).len(), 9);
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_playlist_runs_two_at_once_and_stop_cancels_the_rest_but_keeps_finished_files() {
    let temp = tempfile::tempdir().unwrap();
    lister(temp.path(), &listing(10));
    let runner = Arc::new(FakeRunner::default());
    runner
        .steps
        .lock()
        .extend([Step::Save, Step::Save, Step::Hang, Step::Hang, Step::Hang]);
    let engine = open(temp.path(), runner.clone()).await;
    let music = folder(&engine, temp.path()).await;
    let r = engine
        .request(
            "mp3PlaylistSubmit",
            json!({"list_id":"PLabcdefghij0123","title":"Stop me"}),
        )
        .await
        .unwrap();
    let id = r["playlist"]["id"].as_str().unwrap().to_owned();
    let target = music.join("Stop me");
    engine
        .request("mp3PlaylistFolder", json!({"id":id,"path":target}))
        .await
        .unwrap();
    playlist_until(&engine, &id, |p| p["saved"] == 2).await;
    for _ in 0..2000 {
        if runner.runs.lock().len() >= 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let jobs = engine.request("mp3Jobs", json!({})).await.unwrap();
    let running = jobs["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|j| j["status"] == "downloading")
        .count();
    assert_eq!(running, 2, "two at once");
    let stopped = engine
        .request("mp3PlaylistStop", json!({"id":id}))
        .await
        .unwrap();
    assert_eq!(stopped["status"], "stopped");
    let p = playlist_until(&engine, &id, |p| p["left"] == 0).await;
    assert_eq!(
        (p["saved"].as_u64(), p["cancelled"].as_u64()),
        (Some(2), Some(5)),
        "{p}"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        runner.runs.lock().len(),
        4,
        "nothing more starts after Stop"
    );
    assert_eq!(
        files(&target).len(),
        2,
        "finished files stay, nothing half-written"
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_playlist_dialog_stops_it_and_removes_the_empty_subfolder_and_a_failed_video_retries_in_place()
 {
    let temp = tempfile::tempdir().unwrap();
    lister(temp.path(), &listing(4));
    let runner = Arc::new(FakeRunner::default());
    let engine = open(temp.path(), runner.clone()).await;
    let music = folder(&engine, temp.path()).await;
    let r = engine
        .request(
            "mp3PlaylistSubmit",
            json!({"list_id":"PLabcdefghij0123","title":"Never mind"}),
        )
        .await
        .unwrap();
    let id = r["playlist"]["id"].as_str().unwrap().to_owned();
    assert!(music.join("Never mind").is_dir());
    let p = engine
        .request("mp3PlaylistFolder", json!({"id":id}))
        .await
        .unwrap();
    assert_eq!(
        (p["status"].as_str(), p["error"].as_str()),
        (
            Some("stopped"),
            Some(scribe_engine::mp3::NO_PLAYLIST_FOLDER)
        )
    );
    assert!(
        !music.join("Never mind").exists(),
        "the empty subfolder made for it is gone"
    );
    assert!(runner.runs.lock().is_empty());
    // Another folder chosen: the one made for it goes, the downloads go to the chosen one.
    // One video cannot be written (needs attention), one turns out private (skipped, with the reason), one saves.
    runner.steps.lock().extend([
        Step::Fail(Failure::permanent(
            "The MP3 could not be written to its folder. Check that the folder exists and has free space.",
        )),
        Step::Fail(Failure::permanent("This video is private.")),
        Step::Save,
    ]);
    let r = engine
        .request(
            "mp3PlaylistSubmit",
            json!({"list_id":"PLabcdefghij0123","title":"Other"}),
        )
        .await
        .unwrap();
    let id = r["playlist"]["id"].as_str().unwrap().to_owned();
    let elsewhere = temp.path().join("Elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    engine
        .request("mp3PlaylistFolder", json!({"id":id,"path":elsewhere}))
        .await
        .unwrap();
    assert!(!music.join("Other").exists());
    let p = playlist_until(&engine, &id, |p| p["status"] == "done").await;
    assert_eq!(
        (
            p["failed"].as_u64(),
            p["saved"].as_u64(),
            p["skipped"].as_u64()
        ),
        (Some(1), Some(1), Some(2)),
        "{p}"
    );
    assert!(
        p["skipped_items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["reason"] == "Private video" || s["reason"] == "This video is private.")
            .count()
            == 2,
        "{p}"
    );
    let attention = engine.request("queueAttention", json!({})).await.unwrap();
    assert_eq!(
        attention["mp3_attention_count"], 1,
        "a failed video needs attention"
    );
    let failed = attention["mp3_attention"][0]["video_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let failed_job = attention["mp3_attention"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    // A single MP3 of the same video is its own download, into the MP3 folder, whatever the playlist did.
    engine
        .request("mp3Submit", json!({"video_id":failed,"again":true}))
        .await
        .unwrap();
    until(&engine, &failed, "saved").await;
    assert!(
        files(&music)
            .iter()
            .any(|f| f.ends_with(".mp3") && !f.starts_with("0")),
        "a single MP3, unnumbered, in the MP3 folder: {:?}",
        files(&music)
    );
    let p = playlist_until(&engine, &id, |p| p["status"] == "done").await;
    assert_eq!(
        p["failed"], 1,
        "the playlist's failure is untouched by a single MP3"
    );
    // Retry of the playlist's video: into the playlist's folder, with its number.
    engine
        .request("mp3Retry", json!({"id":failed_job}))
        .await
        .unwrap();
    let p = playlist_until(&engine, &id, |p| p["status"] == "done" && p["failed"] == 0).await;
    assert_eq!(p["saved"], 2);
    let names = files(&elsewhere.canonicalize().unwrap());
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(
        names.iter().all(|n| n.len() > 5
            && n[..2].bytes().all(|b| b.is_ascii_digit())
            && &n[2..5] == " - "),
        "{names:?}"
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_single_mp3_never_goes_into_a_playlist_folder_and_a_retry_says_when_that_folder_is_gone()
{
    let temp = tempfile::tempdir().unwrap();
    lister(temp.path(), &listing(4));
    let runner = Arc::new(FakeRunner::default());
    runner.steps.lock().extend([Step::Fail(Failure::permanent(
        "The MP3 could not be written to its folder. Check that the folder exists and has free space.",
    ))]);
    let engine = open(temp.path(), runner.clone()).await;
    // No MP3 folder at all: the playlist goes where it was told.
    let target = temp.path().join("Moving");
    std::fs::create_dir_all(&target).unwrap();
    let r = engine
        .request(
            "mp3PlaylistSubmit",
            json!({"list_id":"PLabcdefghij0123","title":"Moving"}),
        )
        .await
        .unwrap();
    let id = r["playlist"]["id"].as_str().unwrap().to_owned();
    engine
        .request("mp3PlaylistFolder", json!({"id":id,"path":target}))
        .await
        .unwrap();
    let p = playlist_until(&engine, &id, |p| p["status"] == "done").await;
    assert_eq!(p["failed"], 1, "{p}");
    let attention = engine.request("queueAttention", json!({})).await.unwrap();
    let video = attention["mp3_attention"][0]["video_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let job = attention["mp3_attention"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    // The playlist's folder moves away.
    std::fs::rename(&target, temp.path().join("Moved")).unwrap();
    let r = engine
        .request("mp3Retry", json!({"id":job}))
        .await
        .unwrap_err();
    assert_eq!(
        (r.status, r.message.as_str()),
        (409, scribe_engine::mp3::PLAYLIST_FOLDER_GONE)
    );
    // A single MP3 of that video: its own job, waiting for the MP3 folder (none is set), never "folder unavailable".
    let single = engine
        .request("mp3Submit", json!({"video_id":video,"again":true}))
        .await
        .unwrap();
    assert_eq!(
        (
            single["status"].as_str(),
            single["needs_folder"].as_bool(),
            single["playlist"].is_null()
        ),
        (Some("folder"), Some(true), true),
        "{single}"
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_a_closed_dialog_and_shutdown_stop_a_playlist_listing_at_once() {
    let temp = tempfile::tempdir().unwrap();
    let pid_file = temp.path().join("pids");
    // A listing that would take a minute, and says which process it is.
    let tool = temp.path().join(".venv/bin/yt-dlp");
    std::fs::create_dir_all(tool.parent().unwrap()).unwrap();
    std::fs::write(
        &tool,
        format!(
            "#!/bin/sh\necho $$ >> '{}'\nsleep 60\necho '{{}}'\n",
            pid_file.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let engine = open(temp.path(), Arc::new(FakeRunner::default())).await;
    // Stop.
    let r = engine
        .request(
            "mp3PlaylistSubmit",
            json!({"list_id":"PLabcdefghij0001","title":"A"}),
        )
        .await
        .unwrap();
    let pid = listing_started(&pid_file, 1).await;
    let t = std::time::Instant::now();
    engine
        .request("mp3PlaylistStop", json!({"id":r["playlist"]["id"]}))
        .await
        .unwrap();
    process_gone(pid).await;
    assert!(t.elapsed() < Duration::from_secs(7), "{:?}", t.elapsed());
    // The folder dialog closed.
    let r = engine
        .request(
            "mp3PlaylistSubmit",
            json!({"list_id":"PLabcdefghij0002","title":"B"}),
        )
        .await
        .unwrap();
    let pid = listing_started(&pid_file, 2).await;
    engine
        .request("mp3PlaylistFolder", json!({"id":r["playlist"]["id"]}))
        .await
        .unwrap();
    process_gone(pid).await;
    // Shutdown.
    engine
        .request(
            "mp3PlaylistSubmit",
            json!({"list_id":"PLabcdefghij0003","title":"C"}),
        )
        .await
        .unwrap();
    let pid = listing_started(&pid_file, 3).await;
    let t = std::time::Instant::now();
    engine.shutdown().await.unwrap();
    assert!(
        t.elapsed() < Duration::from_secs(7),
        "shutdown waited {:?}",
        t.elapsed()
    );
    assert!(!alive(pid), "no yt-dlp left behind");
}
fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}
async fn listing_started(file: &std::path::Path, n: usize) -> i32 {
    for _ in 0..400 {
        let pids: Vec<i32> = std::fs::read_to_string(file)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect();
        if pids.len() >= n {
            return pids[n - 1];
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the listing never started");
}
async fn process_gone(pid: i32) {
    for _ in 0..800 {
        if !alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("yt-dlp {pid} is still running");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn temporary_files_are_removed_from_playlist_folders_too_and_only_ours() {
    let temp = tempfile::tempdir().unwrap();
    lister(temp.path(), &listing(4));
    let runner = Arc::new(FakeRunner::default());
    runner.steps.lock().extend([Step::Hang, Step::Hang]);
    let engine = open(temp.path(), runner.clone()).await;
    let music = folder(&engine, temp.path()).await;
    let r = engine
        .request(
            "mp3PlaylistSubmit",
            json!({"list_id":"PLabcdefghij0123","title":"Crash"}),
        )
        .await
        .unwrap();
    let id = r["playlist"]["id"].as_str().unwrap().to_owned();
    let target = music.join("Crash");
    engine
        .request("mp3PlaylistFolder", json!({"id":id,"path":target}))
        .await
        .unwrap();
    playlist_until(&engine, &id, |p| p["status"] == "running").await;
    engine
        .request("mp3PlaylistStop", json!({"id":id}))
        .await
        .unwrap();
    // What a crash mid-write leaves: our hidden temporary file, beside someone else's files that look alike.
    let ours = target.join(format!(".redline-{}.mp3.part", "e".repeat(32)));
    std::fs::write(&ours, b"half").unwrap();
    for theirs in [
        ".redline-notours.mp3.part",
        "song.mp3.part",
        ".redline-eeee.mp3",
    ] {
        std::fs::write(target.join(theirs), b"keep").unwrap();
    }
    engine.shutdown().await.unwrap();
    let engine = open(temp.path(), Arc::new(FakeRunner::default())).await;
    assert!(
        !ours.exists(),
        "our temporary file in the playlist's folder is removed at start"
    );
    for theirs in [
        ".redline-notours.mp3.part",
        "song.mp3.part",
        ".redline-eeee.mp3",
    ] {
        assert!(
            target.join(theirs).exists(),
            "{theirs} is not ours and stays"
        );
    }
    engine.shutdown().await.unwrap();
}

/// Writes a job record as an older helper run left it (what a crash leaves on disk), and the MP3 folder.
fn left_on_disk(root: &std::path::Path, music: &std::path::Path, jobs: Value, playlists: Value) {
    let dir = root.join("data/mp3");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("settings.json"),
        json!({"directory":music}).to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("jobs.json"),
        json!({"schema_version":2,"jobs":jobs,"playlists":playlists}).to_string(),
    )
    .unwrap();
}
fn job_id(n: u32) -> String {
    format!("{n:032x}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_playlist_whose_folder_goes_stops_once_with_one_attention_item_and_the_poll_stays_small()
{
    let temp = tempfile::tempdir().unwrap();
    lister(temp.path(), &listing(30));
    let runner = Arc::new(FakeRunner::default());
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    runner.steps.lock().extend([Step::Save, Step::Save]);
    runner
        .steps
        .lock()
        .extend((0..40).map(|_| Step::Gate(gate.clone())));
    let engine = open(temp.path(), runner.clone()).await;
    let music = folder(&engine, temp.path()).await;
    let r = engine
        .request(
            "mp3PlaylistSubmit",
            json!({"list_id":"PLabcdefghij0123","title":"Going"}),
        )
        .await
        .unwrap();
    let id = r["playlist"]["id"].as_str().unwrap().to_owned();
    let target = music.join("Going");
    engine
        .request("mp3PlaylistFolder", json!({"id":id,"path":target}))
        .await
        .unwrap();
    playlist_until(&engine, &id, |p| p["saved"] == 2).await;
    for _ in 0..400 {
        if runner.runs.lock().len() >= 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // The folder goes while two downloads wait to write into it.
    std::fs::remove_dir_all(&target).unwrap();
    gate.add_permits(100);
    let p = playlist_until(&engine, &id, |p| p["status"] == "stopped" && p["left"] == 0).await;
    assert_eq!(p["error"], scribe_engine::mp3::PLAYLIST_FOLDER_GONE, "{p}");
    assert_eq!(p["failed"], 1, "one failure, not one per video: {p}");
    let counted = ["saved", "failed", "cancelled", "skipped"]
        .iter()
        .map(|k| p[*k].as_u64().unwrap())
        .sum::<u64>()
        + p["already"].as_u64().unwrap();
    assert_eq!(
        counted,
        p["total"].as_u64().unwrap(),
        "every video counted once: {p}"
    );
    let attention = engine.request("queueAttention", json!({})).await.unwrap();
    assert_eq!(attention["mp3_attention_count"], 1);
    assert_eq!(
        attention["mp3_attention"][0]["message"],
        scribe_engine::mp3::PLAYLIST_FOLDER_GONE
    );
    assert!(
        !attention.to_string().contains("Transcripts settings"),
        "never the MP3-folder advice for a playlist's folder"
    );
    assert_eq!(runner.runs.lock().len(), 4, "nothing more is attempted");
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn needs_attention_in_the_poll_is_capped_and_its_count_exact() {
    let temp = tempfile::tempdir().unwrap();
    let runner = Arc::new(FakeRunner::default());
    runner
        .steps
        .lock()
        .extend((0..250).map(|_| Step::Fail(Failure::permanent("This video is private."))));
    let engine = open(temp.path(), runner.clone()).await;
    folder(&engine, temp.path()).await;
    for i in 0..250 {
        engine
            .request("mp3Submit", json!({"video_id":format!("a{i:010}")}))
            .await
            .unwrap();
    }
    let mut attention = Value::Null;
    for _ in 0..2000 {
        attention = engine.request("queueAttention", json!({})).await.unwrap();
        if attention["mp3_attention_count"] == 250 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(attention["mp3_attention_count"], 250);
    assert_eq!(attention["mp3_attention"].as_array().unwrap().len(), 200);
    let jobs = engine.request("mp3Jobs", json!({})).await.unwrap();
    assert_eq!(
        (
            jobs["attention"].as_array().unwrap().len(),
            jobs["attention_count"].as_u64()
        ),
        (200, Some(250))
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_playlist_video_saved_just_before_a_crash_is_not_downloaded_again() {
    let temp = tempfile::tempdir().unwrap();
    let music = temp.path().join("Music");
    let target = music.join("List");
    std::fs::create_dir_all(&target).unwrap();
    let target = target.canonicalize().unwrap();
    // Two of three were taken from the waiting list and saved, but the helper stopped before the record said so.
    for (n, video) in ["v0000000001", "v0000000002"].iter().enumerate() {
        std::fs::write(
            target.join(format!("0{} - Song {video}.mp3", n + 1)),
            tagged(video, &job_id(90 + n as u32)),
        )
        .unwrap();
    }
    let pending = json!([
        [1, "v0000000001", "T1"],
        [2, "v0000000002", "T2"],
        [3, "v0000000003", "T3"]
    ]);
    left_on_disk(
        temp.path(),
        &music,
        json!([]),
        json!([{"id":job_id(1),"list_id":"PLabcdefghij0123","title":"List","status":"running","folder":target,"total":3,"pending":pending,"saved":0,"already":0,"failed":0,"cancelled":0,"skipped":0,"skipped_items":[],"created_at":"2026-11-15T00:00:00Z","updated_at":"2026-11-15T00:00:00Z"}]),
    );
    let runner = Arc::new(FakeRunner::default());
    let engine = open(temp.path(), runner.clone()).await;
    let p = playlist_until(&engine, &job_id(1), |p| p["status"] == "done").await;
    assert_eq!(
        runner.runs.lock().as_slice(),
        ["v0000000003"],
        "only the one not saved yet"
    );
    assert_eq!(p["saved"], 3, "{p}");
    let names = files(&target);
    assert_eq!(names.len(), 3, "no second copy: {names:?}");
    assert!(!names.iter().any(|n| n.contains("(2)")), "{names:?}");
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_crash_only_the_downloads_own_file_proves_it_finished() {
    let temp = tempfile::tempdir().unwrap();
    let music = temp.path().join("Music");
    std::fs::create_dir_all(&music).unwrap();
    let music = music.canonicalize().unwrap();
    // A "Download again" of a saved video was running; the old file has the video's tag but another download's mark.
    std::fs::write(
        music.join("Song aaaaaaaaaaa.mp3"),
        tagged("aaaaaaaaaaa", &job_id(7)),
    )
    .unwrap();
    // Another download had finished its own file just before the crash.
    std::fs::write(
        music.join("Song bbbbbbbbbbb.mp3"),
        tagged("bbbbbbbbbbb", &job_id(8)),
    )
    .unwrap();
    let running = |id: String, video: &str| json!({"id":id,"video_id":video,"title":video,"status":"downloading","progress":40,"attempts":1,"created_at":"2026-11-15T00:00:00Z","updated_at":"2026-11-15T00:00:00Z"});
    left_on_disk(
        temp.path(),
        &music,
        json!([
            running(job_id(9), "aaaaaaaaaaa"),
            running(job_id(8), "bbbbbbbbbbb")
        ]),
        json!([]),
    );
    let runner = Arc::new(FakeRunner::default());
    let engine = open(temp.path(), runner.clone()).await;
    let again = until(&engine, "aaaaaaaaaaa", "saved").await;
    assert_eq!(again["status"], "saved");
    assert_eq!(
        runner.runs.lock().as_slice(),
        ["aaaaaaaaaaa"],
        "the Download again runs again; the finished one does not"
    );
    let path = engine
        .request("mp3Saved", json!({"video_id":"aaaaaaaaaaa"}))
        .await
        .unwrap();
    assert_ne!(
        path["path"].as_str().unwrap(),
        music.join("Song aaaaaaaaaaa.mp3").to_string_lossy(),
        "a new copy, not the old file"
    );
    assert_eq!(files(&music).len(), 3);
    let s = engine
        .request("mp3Statuses", json!({"video_ids":["bbbbbbbbbbb"]}))
        .await
        .unwrap();
    assert_eq!(s["statuses"]["bbbbbbbbbbb"]["status"], "saved");
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_that_races_a_finished_download_counts_it_once() {
    let temp = tempfile::tempdir().unwrap();
    lister(temp.path(), &listing(4));
    let runner = Arc::new(FakeRunner::default());
    runner
        .steps
        .lock()
        .extend([Step::Save, Step::SaveWhenCancelled, Step::Hang]);
    let engine = open(temp.path(), runner.clone()).await;
    let music = folder(&engine, temp.path()).await;
    let r = engine
        .request(
            "mp3PlaylistSubmit",
            json!({"list_id":"PLabcdefghij0123","title":"Race"}),
        )
        .await
        .unwrap();
    let id = r["playlist"]["id"].as_str().unwrap().to_owned();
    engine
        .request(
            "mp3PlaylistFolder",
            json!({"id":id,"path":music.join("Race")}),
        )
        .await
        .unwrap();
    for _ in 0..400 {
        if runner.runs.lock().len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    engine
        .request("mp3PlaylistStop", json!({"id":id}))
        .await
        .unwrap();
    playlist_until(&engine, &id, |p| p["left"] == 0 && p["saved"] == 2).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let p = playlist_until(&engine, &id, |_| true).await;
    assert_eq!(
        (
            p["saved"].as_u64(),
            p["cancelled"].as_u64(),
            p["skipped"].as_u64()
        ),
        (Some(2), Some(1), Some(1)),
        "{p}"
    );
    assert_eq!(
        p["saved"].as_u64().unwrap()
            + p["cancelled"].as_u64().unwrap()
            + p["skipped"].as_u64().unwrap(),
        p["total"].as_u64().unwrap()
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_acts_only_on_a_failure_and_keeps_the_counts_right() {
    let temp = tempfile::tempdir().unwrap();
    lister(temp.path(), &listing(4));
    let runner = Arc::new(FakeRunner::default());
    let engine = open(temp.path(), runner.clone()).await;
    let music = folder(&engine, temp.path()).await;
    // A saved single: retry is refused, nothing is downloaded again.
    let single = engine
        .request("mp3Submit", json!({"video_id":"sssssssssss"}))
        .await
        .unwrap();
    until(&engine, "sssssssssss", "saved").await;
    let runs = runner.runs.lock().len();
    let e = engine
        .request("mp3Retry", json!({"id":single["id"]}))
        .await
        .unwrap_err();
    assert_eq!(
        (e.status, e.message.as_str()),
        (409, "Only a failed download can be retried.")
    );
    assert_eq!(runner.runs.lock().len(), runs);
    // A playlist (three videos after one private at listing): one turns out private, one fails, one saves.
    runner.steps.lock().extend([
        Step::Fail(Failure::permanent("This video is private.")),
        Step::Fail(Failure::permanent("The MP3 could not be written to its folder. Check that the folder exists and has free space.")),
        Step::Save,
    ]);
    let r = engine
        .request(
            "mp3PlaylistSubmit",
            json!({"list_id":"PLabcdefghij0123","title":"Retry"}),
        )
        .await
        .unwrap();
    let id = r["playlist"]["id"].as_str().unwrap().to_owned();
    let target = music.join("Retry");
    engine
        .request("mp3PlaylistFolder", json!({"id":id,"path":target}))
        .await
        .unwrap();
    let p = playlist_until(&engine, &id, |p| p["status"] == "done").await;
    assert_eq!(
        (
            p["failed"].as_u64(),
            p["skipped"].as_u64(),
            p["saved"].as_u64()
        ),
        (Some(1), Some(2), Some(1)),
        "{p}"
    );
    // Every record, from disk.
    tokio::time::sleep(Duration::from_millis(900)).await;
    let record: Value =
        serde_json::from_slice(&std::fs::read(temp.path().join("data/mp3/jobs.json")).unwrap())
            .unwrap();
    let find = |f: &dyn Fn(&Value) -> bool| {
        record["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| f(j))
            .cloned()
            .unwrap()
    };
    let skipped = find(&|j| j["skipped"] == true);
    let failed =
        find(&|j| j["status"] == "failed" && j["skipped"] != true && j["playlist"].is_string());
    let saved = find(&|j| j["status"] == "saved" && j["playlist"].is_string());
    // The skipped one: refused with its reason, counts untouched.
    let e = engine
        .request("mp3Retry", json!({"id":skipped["id"]}))
        .await
        .unwrap_err();
    assert_eq!(e.status, 409);
    assert!(
        e.message.contains("This video is private."),
        "{}",
        e.message
    );
    let p = playlist_until(&engine, &id, |_| true).await;
    assert_eq!(
        (p["failed"].as_u64(), p["skipped"].as_u64()),
        (Some(1), Some(2)),
        "a refused retry changes nothing: {p}"
    );
    // The failed one: retried into its folder; the count moves from failed to saved.
    engine
        .request("mp3Retry", json!({"id":failed["id"]}))
        .await
        .unwrap();
    let p = playlist_until(&engine, &id, |p| p["status"] == "done" && p["saved"] == 2).await;
    assert_eq!(
        (
            p["failed"].as_u64(),
            p["skipped"].as_u64(),
            p["saved"].as_u64()
        ),
        (Some(0), Some(2), Some(2)),
        "{p}"
    );
    let e = engine
        .request("mp3Retry", json!({"id":failed["id"]}))
        .await
        .unwrap_err();
    assert_eq!(
        e.message, "Only a failed download can be retried.",
        "the old failure was already retried"
    );
    // A saved playlist video with its folder gone: refused for what it is (not a failure), not for the folder.
    std::fs::rename(&target, temp.path().join("Moved")).unwrap();
    let e = engine
        .request("mp3Retry", json!({"id":saved["id"]}))
        .await
        .unwrap_err();
    assert_eq!(e.message, "Only a failed download can be retried.");
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_a_crash_every_unfinished_download_is_checked_for_its_own_file() {
    let temp = tempfile::tempdir().unwrap();
    let music = temp.path().join("Music");
    let list = music.join("List");
    std::fs::create_dir_all(&list).unwrap();
    let (music, list) = (music.canonicalize().unwrap(), list.canonicalize().unwrap());
    // The record says queued, waiting to retry, or a retry; each had in fact finished its own file before the crash
    // (writes are coalesced). One more is queued with no file: it runs.
    let job = |id: String, video: &str, status: &str, extra: Value| {
        let mut j = json!({"id":id,"video_id":video,"title":video,"status":status,"progress":0,"attempts":1,"retry_at":0,"created_at":"2026-11-15T00:00:00Z","updated_at":"2026-11-15T00:00:00Z"});
        if let (Some(j), Some(extra)) = (j.as_object_mut(), extra.as_object()) {
            j.extend(extra.clone());
        }
        j
    };
    std::fs::write(
        music.join("Song qqqqqqqqqqq.mp3"),
        tagged("qqqqqqqqqqq", &job_id(11)),
    )
    .unwrap();
    std::fs::write(
        music.join("Song rrrrrrrrrrr.mp3"),
        tagged("rrrrrrrrrrr", &job_id(12)),
    )
    .unwrap();
    std::fs::write(
        list.join("02 - Song v0000000002.mp3"),
        tagged("v0000000002", &job_id(13)),
    )
    .unwrap();
    let playlist = json!({"id":job_id(1),"list_id":"PLabcdefghij0123","title":"List","status":"running","folder":list,"total":2,"pending":[],"saved":0,"already":0,"failed":0,"cancelled":0,"skipped":0,"skipped_items":[],"created_at":"2026-11-15T00:00:00Z","updated_at":"2026-11-15T00:00:00Z"});
    left_on_disk(
        temp.path(),
        &music,
        json!([
            job(job_id(11), "qqqqqqqqqqq", "queued", json!({})),
            job(job_id(12), "rrrrrrrrrrr", "retrying", json!({})),
            job(
                job_id(13),
                "v0000000002",
                "queued",
                json!({"playlist":job_id(1),"folder":list,"position":2,"total":2,"album":"List"})
            ),
            job(job_id(14), "zzzzzzzzzzz", "queued", json!({})),
        ]),
        json!([playlist]),
    );
    let runner = Arc::new(FakeRunner::default());
    let engine = open(temp.path(), runner.clone()).await;
    until(&engine, "zzzzzzzzzzz", "saved").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        runner.runs.lock().as_slice(),
        ["zzzzzzzzzzz"],
        "only the download with no file of its own runs"
    );
    for video in ["qqqqqqqqqqq", "rrrrrrrrrrr", "v0000000002"] {
        let s = engine
            .request("mp3Statuses", json!({"video_ids":[video]}))
            .await
            .unwrap();
        assert_eq!(s["statuses"][video]["status"], "saved", "{video}");
    }
    let p = playlist_until(&engine, &job_id(1), |p| p["status"] == "done").await;
    assert_eq!(p["saved"], 1, "{p}");
    assert_eq!(
        files(&music).iter().filter(|f| f.ends_with(".mp3")).count(),
        3,
        "no second copy: {:?}",
        files(&music)
    );
    assert_eq!(files(&list).len(), 1);
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_video_found_saved_from_the_waiting_list_has_a_record_with_its_file() {
    let temp = tempfile::tempdir().unwrap();
    let music = temp.path().join("Music");
    let target = music.join("List");
    std::fs::create_dir_all(&target).unwrap();
    let target = target.canonicalize().unwrap();
    std::fs::write(
        target.join("01 - Song v0000000001.mp3"),
        tagged("v0000000001", &job_id(90)),
    )
    .unwrap();
    left_on_disk(
        temp.path(),
        &music,
        json!([]),
        json!([{"id":job_id(1),"list_id":"PLabcdefghij0123","title":"List","status":"running","folder":target,"total":1,"pending":[[1,"v0000000001","T1"]],"saved":0,"already":0,"failed":0,"cancelled":0,"skipped":0,"skipped_items":[],"created_at":"2026-11-15T00:00:00Z","updated_at":"2026-11-15T00:00:00Z"}]),
    );
    let engine = open(temp.path(), Arc::new(FakeRunner::default())).await;
    let s = engine
        .request("mp3Statuses", json!({"video_ids":["v0000000001"]}))
        .await
        .unwrap();
    assert_eq!(
        s["statuses"]["v0000000001"]["status"], "saved",
        "its button shows saved: {s}"
    );
    let path = engine
        .request("mp3Saved", json!({"video_id":"v0000000001"}))
        .await
        .unwrap();
    assert_eq!(
        path["path"].as_str().unwrap(),
        target.join("01 - Song v0000000001.mp3").to_string_lossy(),
        "Show in Finder finds it"
    );
    let p = playlist_until(&engine, &job_id(1), |p| p["status"] == "done").await;
    assert_eq!(
        (p["saved"].as_u64(), p["left"].as_u64()),
        (Some(1), Some(0)),
        "{p}"
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retrying_one_video_of_a_stopped_playlist_keeps_it_stopped_never_done() {
    let temp = tempfile::tempdir().unwrap();
    lister(temp.path(), &listing(8));
    let runner = Arc::new(FakeRunner::default());
    runner.steps.lock().extend([
        Step::Fail(Failure::permanent("The MP3 could not be written to its folder. Check that the folder exists and has free space.")),
        Step::Hang,
        Step::Hang,
    ]);
    let engine = open(temp.path(), runner.clone()).await;
    let music = folder(&engine, temp.path()).await;
    let r = engine
        .request(
            "mp3PlaylistSubmit",
            json!({"list_id":"PLabcdefghij0123","title":"Stopped"}),
        )
        .await
        .unwrap();
    let id = r["playlist"]["id"].as_str().unwrap().to_owned();
    engine
        .request(
            "mp3PlaylistFolder",
            json!({"id":id,"path":music.join("Stopped")}),
        )
        .await
        .unwrap();
    playlist_until(&engine, &id, |p| p["failed"] == 1).await;
    for _ in 0..400 {
        if runner.runs.lock().len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    engine
        .request("mp3PlaylistStop", json!({"id":id}))
        .await
        .unwrap();
    let p = playlist_until(&engine, &id, |p| p["status"] == "stopped" && p["left"] == 0).await;
    let cancelled = p["cancelled"].as_u64().unwrap();
    assert!(cancelled >= 2, "{p}");
    let failed =
        engine.request("queueAttention", json!({})).await.unwrap()["mp3_attention"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
    engine
        .request("mp3Retry", json!({"id":failed}))
        .await
        .unwrap();
    playlist_until(&engine, &id, |p| p["saved"] == 1 && p["left"] == 0).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let p = playlist_until(&engine, &id, |_| true).await.clone();
    assert_eq!(
        p["status"], "stopped",
        "never done with videos missing: {p}"
    );
    assert_eq!(
        (
            p["saved"].as_u64(),
            p["failed"].as_u64(),
            p["cancelled"].as_u64()
        ),
        (Some(1), Some(0), Some(cancelled)),
        "{p}"
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_away_for_a_moment_does_not_stop_the_playlist() {
    let temp = tempfile::tempdir().unwrap();
    lister(temp.path(), &listing(4));
    let runner = Arc::new(FakeRunner::default());
    runner.steps.lock().extend([Step::Hang, Step::Hang]);
    let engine = open(temp.path(), runner.clone()).await;
    let music = folder(&engine, temp.path()).await;
    let r = engine
        .request(
            "mp3PlaylistSubmit",
            json!({"list_id":"PLabcdefghij0123","title":"Share"}),
        )
        .await
        .unwrap();
    let id = r["playlist"]["id"].as_str().unwrap().to_owned();
    let target = music.join("Share");
    engine
        .request("mp3PlaylistFolder", json!({"id":id,"path":target}))
        .await
        .unwrap();
    for _ in 0..400 {
        if runner.runs.lock().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // The share goes away for 300 ms, just as the next video starts.
    std::fs::rename(&target, music.join("Share.away")).unwrap();
    let first_two: Vec<String> = runner.runs.lock().clone();
    for video in &first_two {
        engine
            .request("mp3Cancel", json!({"video_id":video}))
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    std::fs::rename(music.join("Share.away"), &target).unwrap();
    let p = playlist_until(&engine, &id, |p| p["status"] != "running").await;
    assert_eq!(p["status"], "done", "{p}");
    assert_eq!(
        (
            p["saved"].as_u64(),
            p["failed"].as_u64(),
            p["cancelled"].as_u64()
        ),
        (Some(1), Some(0), Some(2)),
        "{p}"
    );
    assert_eq!(
        engine.request("queueAttention", json!({})).await.unwrap()["mp3_attention_count"],
        0
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_write_failure_says_whether_the_folder_is_gone_away_a_moment_or_full() {
    use scribe_engine::mp3::{FOLDER_BACK, PLAYLIST_FOLDER_GONE, write_failure};
    let temp = tempfile::tempdir().unwrap();
    let folder = temp.path().join("List");
    let playlist_job = json!({"playlist":job_id(1)});
    let full = || {
        Failure::permanent(
            "The MP3 could not be written to its folder. Check that the folder exists and has free space.",
        )
    };
    let cancel = CancellationToken::new();
    // Gone for good: the playlist's folder, never "check free space".
    assert_eq!(
        write_failure(&folder, &playlist_job, &cancel, full()).await,
        Failure::permanent(PLAYLIST_FOLDER_GONE)
    );
    // Away for a moment: try again.
    let back = folder.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        std::fs::create_dir_all(back).unwrap();
    });
    assert_eq!(
        write_failure(&folder, &playlist_job, &cancel, full()).await,
        Failure::transient(FOLDER_BACK)
    );
    // There and refusing the file: full (or read-only).
    assert_eq!(
        write_failure(&folder, &playlist_job, &cancel, full()).await,
        full()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_while_the_last_video_runs_shows_stopped_not_done() {
    let temp = tempfile::tempdir().unwrap();
    lister(temp.path(), &listing(4));
    let runner = Arc::new(FakeRunner::default());
    // Three videos (one is private at listing): two save, the last runs until it is stopped; nothing is left waiting.
    runner
        .steps
        .lock()
        .extend([Step::Save, Step::Save, Step::Hang]);
    let engine = open(temp.path(), runner.clone()).await;
    let music = folder(&engine, temp.path()).await;
    let r = engine
        .request(
            "mp3PlaylistSubmit",
            json!({"list_id":"PLabcdefghij0123","title":"Last"}),
        )
        .await
        .unwrap();
    let id = r["playlist"]["id"].as_str().unwrap().to_owned();
    engine
        .request(
            "mp3PlaylistFolder",
            json!({"id":id,"path":music.join("Last")}),
        )
        .await
        .unwrap();
    playlist_until(&engine, &id, |p| p["saved"] == 2 && p["left"] == 1).await;
    let stopped = engine
        .request("mp3PlaylistStop", json!({"id":id}))
        .await
        .unwrap();
    assert_eq!(stopped["status"], "stopped", "{stopped}");
    let p = playlist_until(&engine, &id, |p| p["left"] == 0).await;
    assert_eq!(
        (
            p["status"].as_str(),
            p["saved"].as_u64(),
            p["cancelled"].as_u64()
        ),
        (Some("stopped"), Some(2), Some(1)),
        "{p}"
    );
    engine.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_helper_starts_even_when_a_leftover_child_still_holds_part_of_its_work_folder() {
    // A crash leaves yt-dlp or FFmpeg running for a moment in the work folder; the next start must not refuse.
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let busy = root.join("data/work/busy");
    std::fs::create_dir_all(&busy).unwrap();
    std::fs::write(busy.join("part.webm"), b"x").unwrap();
    std::fs::set_permissions(&busy, std::fs::Permissions::from_mode(0o500)).unwrap();
    let config = settings(root);
    let library = Arc::new(Library::open(&config.read().data_dir).unwrap());
    let opened = Engine::open_with_runners(
        config,
        library,
        Arc::new(FailingPipeline),
        Arc::new(FakeRunner::default()),
        true,
    )
    .await;
    std::fs::set_permissions(&busy, std::fs::Permissions::from_mode(0o700)).unwrap();
    let engine = opened.expect("the helper refused to start");
    engine.shutdown().await.unwrap();
}

fn record(id: String, video: &str, status: &str, extra: Value) -> Value {
    let mut j = json!({"id":id,"video_id":video,"title":video,"status":status,"progress":0,"attempts":1,"retry_at":0,"created_at":"2026-11-15T00:00:00Z","updated_at":"2026-11-15T00:00:00Z"});
    if let (Some(j), Some(extra)) = (j.as_object_mut(), extra.as_object()) {
        j.extend(extra.clone());
    }
    j
}
fn mp3s(dir: &std::path::Path) -> usize {
    files(dir).iter().filter(|f| f.ends_with(".mp3")).count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_download_whose_folder_is_away_at_start_is_not_downloaded_again() {
    // The downloads finished before the crash, but the record lost it (writes are coalesced); the helper starts again
    // while the drive is still mounting. Once the folder is back, each looks for its own file first.
    let temp = tempfile::tempdir().unwrap();
    let music = temp.path().join("Music");
    let list = music.join("List");
    std::fs::create_dir_all(&list).unwrap();
    let (music, list) = (music.canonicalize().unwrap(), list.canonicalize().unwrap());
    std::fs::write(
        music.join("Song sssssssssss.mp3"),
        tagged("sssssssssss", &job_id(21)),
    )
    .unwrap();
    std::fs::write(
        list.join("01 - Song v0000000001.mp3"),
        tagged("v0000000001", &job_id(22)),
    )
    .unwrap();
    // Taken from the waiting list and saved just before the crash; the list on disk still holds it.
    std::fs::write(
        list.join("02 - Song v0000000002.mp3"),
        tagged("v0000000002", &job_id(77)),
    )
    .unwrap();
    let playlist = json!({"id":job_id(1),"list_id":"PLabcdefghij0123","title":"List","status":"running","folder":list,"total":3,"pending":[[2,"v0000000002","T2"],[3,"v0000000003","T3"]],"saved":0,"already":0,"failed":0,"cancelled":0,"skipped":0,"skipped_items":[],"created_at":"2026-11-15T00:00:00Z","updated_at":"2026-11-15T00:00:00Z"});
    left_on_disk(
        temp.path(),
        &music,
        json!([
            record(job_id(21), "sssssssssss", "converting", json!({})),
            record(
                job_id(22),
                "v0000000001",
                "queued",
                json!({"playlist":job_id(1),"folder":list,"position":1,"total":3,"album":"List"})
            ),
        ]),
        json!([playlist]),
    );
    let away = music.with_extension("away");
    std::fs::rename(&music, &away).unwrap();
    let runner = Arc::new(FakeRunner::default());
    let engine = open(temp.path(), runner.clone()).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    std::fs::rename(&away, &music).unwrap();
    until(&engine, "v0000000003", "saved").await;
    let p = playlist_until(&engine, &job_id(1), |p| p["status"] == "done").await;
    until(&engine, "sssssssssss", "saved").await;
    assert_eq!(
        runner.runs.lock().as_slice(),
        ["v0000000003"],
        "only the video with no file runs"
    );
    assert_eq!(
        (p["saved"].as_u64(), p["left"].as_u64()),
        (Some(3), Some(0)),
        "{p}"
    );
    assert_eq!(mp3s(&music), 1, "no second copy: {:?}", files(&music));
    assert_eq!(mp3s(&list), 3, "no second copy: {:?}", files(&list));
    let saved = engine
        .request("mp3Saved", json!({"video_id":"v0000000002"}))
        .await
        .unwrap();
    assert_eq!(
        saved["path"].as_str().unwrap(),
        list.join("02 - Song v0000000002.mp3").to_string_lossy()
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_racing_a_finished_download_is_saved_on_disk_at_once_and_found_after_a_crash() {
    // The Stop is written at once; the download finishing right after it must be too, not half a second later.
    let temp = tempfile::tempdir().unwrap();
    let runner = Arc::new(FakeRunner::default());
    runner.steps.lock().push_back(Step::SaveWhenCancelled);
    let engine = open(temp.path(), runner.clone()).await;
    let music = folder(&engine, temp.path()).await;
    engine
        .request("mp3Submit", json!({"video_id":"ccccccccccc"}))
        .await
        .unwrap();
    for _ in 0..400 {
        if !runner.runs.lock().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    engine
        .request("mp3Cancel", json!({"video_id":"ccccccccccc"}))
        .await
        .unwrap();
    until(&engine, "ccccccccccc", "saved").await;
    // Well inside the half second a coalesced write waits.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let disk: Value =
        serde_json::from_slice(&std::fs::read(temp.path().join("data/mp3/jobs.json")).unwrap())
            .unwrap();
    let job = disk["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["video_id"] == "ccccccccccc")
        .unwrap();
    assert_eq!(job["status"], "saved", "on disk at once: {job}");
    engine.shutdown().await.unwrap();
    drop(engine);
    assert_eq!(mp3s(&music), 1);

    // The crash came before even that write: the record says cancelled (stopped while it ran) and its own file is
    // there. The start finds it.
    let temp = tempfile::tempdir().unwrap();
    let music = temp.path().join("Music");
    let list = music.join("List");
    std::fs::create_dir_all(&list).unwrap();
    let (music, list) = (music.canonicalize().unwrap(), list.canonicalize().unwrap());
    std::fs::write(
        list.join("01 - Song v0000000001.mp3"),
        tagged("v0000000001", &job_id(31)),
    )
    .unwrap();
    left_on_disk(
        temp.path(),
        &music,
        json!([record(
            job_id(31),
            "v0000000001",
            "cancelled",
            json!({"stopped_running":true,"counted":"cancelled","playlist":job_id(1),"folder":list,"position":1,"total":2,"album":"List"})
        )]),
        json!([{"id":job_id(1),"list_id":"PLabcdefghij0123","title":"List","status":"stopped","folder":list,"total":2,"pending":[],"saved":0,"already":0,"failed":0,"cancelled":2,"skipped":0,"skipped_items":[],"created_at":"2026-11-15T00:00:00Z","updated_at":"2026-11-15T00:00:00Z"}]),
    );
    let runner = Arc::new(FakeRunner::default());
    let engine = open(temp.path(), runner.clone()).await;
    let p = playlist_until(&engine, &job_id(1), |_| true).await;
    assert_eq!(
        (
            p["status"].as_str(),
            p["saved"].as_u64(),
            p["cancelled"].as_u64()
        ),
        (Some("stopped"), Some(1), Some(1)),
        "counted as saved, the playlist still stopped: {p}"
    );
    let s = engine
        .request("mp3Statuses", json!({"video_ids":["v0000000001"]}))
        .await
        .unwrap();
    assert_eq!(s["statuses"]["v0000000001"]["status"], "saved", "{s}");
    assert!(runner.runs.lock().is_empty());
    engine.shutdown().await.unwrap();
}

#[test]
fn temporary_names_carry_their_download_and_nothing_else_is_ours() {
    use scribe_engine::mp3::{is_temp_name, temp_owner};
    let (a, b) = (job_id(5), job_id(6));
    assert_eq!(
        temp_owner(&format!(".redline-{a}-{b}.mp3.part")),
        Some(Some(a.as_str()))
    );
    assert_eq!(
        temp_owner(&format!(".redline-{a}.mp3.part")),
        Some(Some(a.as_str()))
    );
    assert_eq!(
        temp_owner(&format!(".redline-write-check-{a}.mp3.part")),
        Some(None)
    );
    for name in [
        format!(".redline-{a}-x.mp3.part"),
        format!(".redline-{a}-{b}.mp3"),
        format!(".redline-{a}-{b}-{b}.mp3.part"),
        ".redline-notes.mp3.part".into(),
        format!("redline-{a}.mp3.part"),
    ] {
        assert!(!is_temp_name(&name), "{name}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_left_temporary_files_go_once_their_folder_is_back_and_after_a_late_child() {
    // The folder was away at start, so the start could not remove what the crash left in it.
    let temp = tempfile::tempdir().unwrap();
    let music = temp.path().join("Music");
    std::fs::create_dir_all(&music).unwrap();
    let music = music.canonicalize().unwrap();
    let leftovers = [
        format!(".redline-{}.mp3.part", job_id(41)),
        format!(".redline-{}-{}.mp3.part", job_id(41), job_id(99)),
        format!(".redline-{}-{}.mp3.part", job_id(42), job_id(98)),
    ];
    let mine = [".redline-notes.mp3.part", "song.mp3.part", "keep.mp3"];
    for name in leftovers.iter().map(String::as_str).chain(mine) {
        std::fs::write(music.join(name), b"x").unwrap();
    }
    left_on_disk(
        temp.path(),
        &music,
        json!([
            record(job_id(41), "ddddddddddd", "downloading", json!({})),
            record(
                job_id(42),
                "eeeeeeeeeee",
                "failed",
                json!({"error":"Gone."})
            ),
        ]),
        json!([]),
    );
    let away = music.with_extension("away");
    std::fs::rename(&music, &away).unwrap();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let runner = Arc::new(FakeRunner::default());
    runner.steps.lock().push_back(Step::Gate(gate.clone()));
    let engine = open(temp.path(), runner.clone()).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    std::fs::rename(&away, &music).unwrap();
    for _ in 0..2000 {
        if !runner.runs.lock().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // A child left over from the crash writes this download's temporary file after the sweep.
    let late = music.join(format!(".redline-{}-{}.mp3.part", job_id(41), job_id(97)));
    std::fs::write(&late, b"x").unwrap();
    gate.add_permits(1);
    until(&engine, "ddddddddddd", "saved").await;
    let left = files(&music);
    for name in &leftovers {
        assert!(!left.contains(name), "{name} left: {left:?}");
    }
    assert!(!late.exists(), "{left:?}");
    for name in mine {
        assert!(
            left.iter().any(|f| f == name),
            "the person's {name} must stay: {left:?}"
        );
    }
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_back_for_a_moment_between_two_absences_is_seen() {
    // Away, back for half a second (between the old checks at 1.75 s and 3.75 s), away again for longer than the rest
    // of the grace: the moment it was back counts.
    let temp = tempfile::tempdir().unwrap();
    let folder = temp.path().join("Share");
    let away = temp.path().join("Share.away");
    std::fs::create_dir_all(&away).unwrap();
    let (f, a) = (folder.clone(), away.clone());
    let mover = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1900));
        std::fs::rename(&a, &f).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        std::fs::rename(&f, &a).unwrap();
    });
    let started = std::time::Instant::now();
    let back = scribe_engine::mp3::folder_returns(&folder, &CancellationToken::new()).await;
    let took = started.elapsed();
    mover.join().unwrap();
    assert!(
        back,
        "the folder was back for half a second (after {took:?})"
    );
    assert!(took < Duration::from_secs(3), "{took:?}");
}
