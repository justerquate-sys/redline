# The Transcripts helper

A native Rust program that does what a browser extension cannot: it runs yt-dlp and FFmpeg, sends the audio to your own
Azure Speech resource, and writes transcripts to a folder you choose. It also makes MP3s, with no Azure at all: yt-dlp's
best audio, FFmpeg to MP3 (LAME VBR V0, about 245 kbit/s), ID3v2.3 tags (title, artist, album and year where yt-dlp
knows them) and the thumbnail as the cover, into the MP3 folder you choose. The extension talks to it on `127.0.0.1:8765` and
through native messaging (only to get its pairing token).

This folder is its own Cargo workspace with its own lockfile, so the extension's crate never pulls these dependencies in.

## Get it

Build from source. A prebuilt release asset may come later.

1. Install Rust with [rustup](https://rustup.rs) (`rust-toolchain.toml` picks 1.99.1 by itself).
2. Install FFmpeg, FFprobe, yt-dlp and a JavaScript runtime yt-dlp supports, on your `PATH` (`FFMPEG_LOCATION` and
   `YTDLP_JS_RUNTIME` in `.env` can point elsewhere). The installer downloads nothing.
3. On macOS, double-click `Install Helper.command`. It builds the helper, registers a background service and the browser
   connection in Chrome's `NativeMessagingHosts` folder, and creates `.env` and `.data` in the checkout's top folder (git
   ignores them). A browser that does not read that folder (not yet confirmed for Brave) pairs through Manual pairing in
   Settings, or with a copy of that file in its own `NativeMessagingHosts` folder.
4. Load `extension/` in your browser, open Redline's popup and choose **Transcripts: Set up**. Enter your Azure endpoint
   and key there. The key goes to the helper's owner-only `.env` and never into browser storage.

The installed service knows its data folder. If a helper is already installed from another folder, these scripts keep
using that folder (its `.env` and `.data`) rather than starting empty here. That folder must keep its
`extension/manifest.json`: the native host reads the extension id it allows from there, so deleting it breaks pairing.

`Start.command` starts an installed helper. `Uninstall Helper.command` removes the service and browser registrations and
keeps your transcripts and settings. Keep the checkout where it is; if you move it, run the installer again.

Automatic install is macOS only. Elsewhere, run it yourself:

```sh
cargo run --locked --release -p scribe-helper -- --root .. check
cargo run --locked --release -p scribe-helper -- --root .. serve
```

and paste a token into Settings → Manual pairing (`HELPER_TOKEN` in `.env`).

## MP3 downloads

`crates/engine/src/mp3.rs`: two downloads at once, in their own queue beside the transcript queue, kept in
`.data/mp3/jobs.json` (the MP3 folder in `.data/mp3/settings.json`). The file is written under a hidden name
(`.redline-<job>-<attempt>.mp3.part`, each attempt its own) in the MP3 folder, checked with FFprobe (an MP3 stream as long as the video), and only then
gets its name: the video's title made safe for macOS and Windows, never replacing a file (`Title (2).mp3`). Cancel or a
failure removes the hidden file; a restart removes any left behind and starts an interrupted download again. Network
blips, timeouts, HTTP 5xx and googlevideo's 403 are retried after 5 s, 30 s and 2 min, YouTube's bot check after 20 s,
1 min and 3 min; a private, members-only, age-restricted, region-blocked or removed video fails at once with that reason.

Routes (all need the pairing token): `GET /mp3/settings`, `POST|GET /mp3/folder/choose` (the system folder dialog),
`POST /mp3/folder/reveal`, `GET|POST /mp3/jobs` (`{video_id, again?}`; without a folder the dialog opens and the
download waits for it, closing the dialog cancels it), `POST /mp3/status` (`{video_ids, list_ids?}`), `POST /mp3/videos/<id>/cancel|reveal`, `POST /mp3/playlists`
(`{list_id, title?}`: lists the playlist with yt-dlp's flat listing and opens the folder dialog at the MP3 folder's new
subfolder for it), `POST /mp3/playlists/<id>/stop|reveal`. Two downloads run at once. A playlist's MP3s are named
`NN - Title.mp3` with album and track tags; a video already saved in the chosen folder (found by the source address in
each MP3's own ID3 tag) is not downloaded again. The source address goes into each MP3 as `TXXX:comment` (FFmpeg 7 cannot write
a `COMM` frame); the "already saved" check reads either. Each MP3 also carries `TXXX:redline_job`, the opaque id of the
download that wrote it: at start every unfinished download (waiting, downloading or converting), and every one a Stop
cancelled while it ran, is checked for its own file, and only that file counts as proof it finished (an older MP3 of the
same video, as in Download again, does not); a running playlist's waiting videos already in its folder are recorded as
saved, with their file, and not fetched again. When a folder is away at start (a drive still mounting), the same checks
run once it is back, before anything is downloaded into it, and its crash-left temporary files go then. A download
saved just after a Stop is written to disk at once.
A folder that is away for a moment (an external drive waking, a sync client) is looked for every quarter second for
12 s before anything is declared gone (so a folder back briefly between two absences is seen); a playlist whose folder is moved or deleted while it runs then stops once, with that reason
(one item in "needs attention"), and a failed write says whether the folder is gone, was away a moment (retried) or is
full. Retry acts only on a failed download (409 otherwise) and never makes a stopped playlist look running or done. At
start the private work folder is emptied best effort (a child an earlier helper left running may still hold a file
there), and every attempt writes its own temporary file; a download's earlier attempts' temporary files go before and
after it runs (only names exactly `.redline-<32 hex>[-<32 hex>].mp3.part` are ever removed). `POST /mp3/jobs/<id>/retry` retries one failed download as it
was asked (a playlist's video into its playlist's folder, or says that folder is gone); a single MP3 is always its own
download into the MP3 folder.

**Folder dialogs never open for a test helper.** Only a helper serving on the installed port 8765 opens the system's
folder dialog. Any other helper, in any build (a test helper must use another port: see Develop), answers from
`SCRIBE_TEST_FOLDER_DIALOG` (`default`: where it would open, `cancel`, or a folder) and otherwise refuses with a
message; `AppState::new` (the in-process tests) is the same.
`POST /queue/attention/dismiss` (`{ids}` or `{all:true}`) removes items from "needs attention" for good
(`.data/attention-dismissed.json`); nothing is deleted, and a new attempt shows again. `/health` lists
`capabilities` (`mp3`, `attention_dismiss`): the extension asks for an update when they are missing. 2.1.0 adds them.

## Costs and privacy

Transcription uses your Azure resource and bills your account. Audio goes to that resource and nowhere else. Transcripts
stay on your computer. There is no telemetry. The helper binds `127.0.0.1` only; every route except `/health` needs the
pairing token, and only a browser-extension origin may call it.

## Develop

```sh
cargo test --locked       # the tests that decode real audio skip without FFmpeg (SCRIBE_TEST_FFMPEG_DIR or PATH)
cargo fmt --all --check
```

Do not start a second helper on the installed service's port or data folder. A test helper takes `--root <temp dir>` and
`serve --port <free port>`. The feature `loopback-speech` (end-to-end tests only, never in a release) lets `.env` name a
Speech stand-in on `127.0.0.1`.

The names `scribe-helper`, `scribe-*` and the native host `com.fulltranscript.helper` stay: installed helpers, their
service and the browser registration depend on them (docs/architecture.md, "Names kept for compatibility").
