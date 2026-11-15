#![allow(clippy::unwrap_used)]
//! A 5,000-video playlist with a stand-in listing and a stand-in download that saves at once (no network): how big
//! the job record on disk gets, how big the status read the worker polls each second is, how long one status read
//! takes, and how long the whole playlist takes. Run by hand: `cargo test --release -p scribe-engine --test mp3_scale
//! -- --ignored --nocapture`.
use futures_util::future::BoxFuture;
use parking_lot::RwLock;
use scribe_common::{Settings, SharedSettings};
use scribe_engine::{
    Engine,
    mp3::{Failure, Mp3Runner, Report},
    pipeline::{PipelineRunner, RunFuture, Update},
};
use scribe_library::Library;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

struct Instant3;
impl Mp3Runner for Instant3 {
    fn run(
        &self,
        _: Settings,
        job: Value,
        folder: PathBuf,
        _: PathBuf,
        _: Report,
        _: CancellationToken,
    ) -> BoxFuture<'static, Result<PathBuf, Failure>> {
        Box::pin(async move {
            // A download that takes a moment, so the status is read many times while the playlist runs.
            tokio::time::sleep(Duration::from_millis(5)).await;
            let video = job["video_id"].as_str().unwrap().to_owned();
            let path = folder.join(format!("{video}.mp3"));
            std::fs::write(&path, b"ID3").unwrap();
            Ok(path)
        })
    }
}
struct NoPipeline;
impl PipelineRunner for NoPipeline {
    fn run(
        &self,
        _: Settings,
        _: Value,
        _: Update,
        _: PathBuf,
        _: PathBuf,
        _: CancellationToken,
    ) -> RunFuture {
        Box::pin(async { Err(scribe_common::Error::bad_request("unused")) })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement, run by hand"]
async fn a_five_thousand_video_playlist_stays_proportional() {
    let n = 5000;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let entries: Vec<Value> = (1..=n).map(|i| json!({"id":format!("v{i:010}"),"title":format!("A long enough synthetic track title number {i}")})).collect();
    std::fs::write(
        root.join("listing.json"),
        json!({"title":"Big","entries":entries}).to_string(),
    )
    .unwrap();
    let tool = root.join(".venv/bin/yt-dlp");
    std::fs::create_dir_all(tool.parent().unwrap()).unwrap();
    std::fs::write(
        &tool,
        format!("#!/bin/sh\ncat '{}'\n", root.join("listing.json").display()),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let config: SharedSettings = Arc::new(RwLock::new(Settings {
        root: root.into(),
        data_dir: root.join("data"),
        speech_key: String::new(),
        speech_endpoint: String::new(),
        helper_token: "t".into(),
        ffmpeg_location: String::new(),
        cookies_browser: String::new(),
        js_runtime: String::new(),
        chunk_seconds: 600,
        audio_speed: 1.0,
    }));
    let library = Arc::new(Library::open(&config.read().data_dir).unwrap());
    let engine = Engine::open_with_runners(
        config,
        library,
        Arc::new(NoPipeline),
        Arc::new(Instant3),
        true,
    )
    .await
    .unwrap();
    let music = root.join("Music");
    std::fs::create_dir_all(&music).unwrap();
    engine
        .request("mp3SetFolder", json!({"path":music}))
        .await
        .unwrap();
    let r = engine
        .request(
            "mp3PlaylistSubmit",
            json!({"list_id":"PLabcdefghij0123","title":"Big"}),
        )
        .await
        .unwrap();
    let id = r["playlist"]["id"].as_str().unwrap().to_owned();
    let started = Instant::now();
    engine
        .request(
            "mp3PlaylistFolder",
            json!({"id":id,"path":music.join("Big")}),
        )
        .await
        .unwrap();
    let jobs_file = root.join("data/mp3/jobs.json");
    let (mut max_file, mut max_poll, mut max_read, mut reads) =
        (0u64, 0usize, Duration::ZERO, 0u32);
    loop {
        let t = Instant::now();
        let jobs = engine.request("mp3Jobs", json!({})).await.unwrap();
        let read = t.elapsed();
        let size = jobs.to_string().len();
        reads += 1;
        max_read = max_read.max(read);
        max_poll = max_poll.max(size);
        max_file = max_file.max(std::fs::metadata(&jobs_file).map(|m| m.len()).unwrap_or(0));
        let p = jobs["playlists"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == id)
            .cloned()
            .unwrap();
        if p["status"] == "done" {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(1200),
            "too slow: {p}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let took = started.elapsed();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let end_file = std::fs::metadata(&jobs_file).map(|m| m.len()).unwrap_or(0);
    let end_poll = engine
        .request("mp3Jobs", json!({}))
        .await
        .unwrap()
        .to_string()
        .len();
    println!(
        "MEASURE {n} videos: done in {:.1} s; jobs.json max {} KB, at the end {} KB; status read max {} KB, at the end {} KB; slowest status read {:.1} ms over {reads} reads",
        took.as_secs_f64(),
        max_file / 1024,
        end_file / 1024,
        max_poll / 1024,
        end_poll / 1024,
        max_read.as_secs_f64() * 1000.
    );
    engine.shutdown().await.unwrap();
}
