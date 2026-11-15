//! MP3 downloads on YouTube's pages: the MP3 chip on a video card (beside the Transcript chip), the watch page's MP3
//! button. Like Transcripts it only messages the extension's worker, which relays to the local helper; the helper makes
//! the file (yt-dlp, FFmpeg) into the MP3 folder the person chose. No Azure, no AI.
//!
//! Gating: `on()` is false until `chrome.storage.local` `ytcMp3V1` says a paired helper can make MP3s, and always on TV
//! (this file is compiled out of the TV bundle with the rest of the Cargo feature `transcribe`). While false nothing is
//! written into a card and nothing is sent. With it on: one batched status message per page render, nothing while idle,
//! and the worker pushes each running download's stage and percent (`tsm:`).

use crate::{bridge, json, render, tv, util::{esc_into, is_video_id, next_id}};
use std::cell::RefCell;
use std::collections::HashMap;

pub const KEY: &str = "ytcMp3V1";
pub const PREFIX: &str = "tsm:";
const WATCH: &str = "ytc-tsm-w";
const AGAIN: &str = "ytc-tsm-a";
const SEND_MAX: usize = 200;
const MAX_VIDEOS: usize = 3000;
/// A click a page script made (the bridge's bit): ignored like every control of this feature.
const UNTRUSTED: u32 = 128;

/// A note (idle, running), a check (saved), a retry arrow (failed). Lines on a 16-unit box like the Transcript chip's.
const I_NOTE: &str = "<svg viewBox=\"0 0 16 16\" aria-hidden=\"true\"><path class=\"tsm-n\" d=\"M6 12V3.8l7-1.3v8M6 12a2 2 0 1 1-4 0 2 2 0 0 1 4 0Zm7-1.5a2 2 0 1 1-4 0 2 2 0 0 1 4 0Z\"/><path class=\"tsc-c\" d=\"m3.5 8.5 3 3 6-7\"/><path class=\"tsc-r\" d=\"M13 8a5 5 0 1 1-1.5-3.6M13 2.5v3h-3\"/></svg>";
const I_AGAIN: &str = "<svg viewBox=\"0 0 16 16\" aria-hidden=\"true\"><path d=\"M13 8a5 5 0 1 1-1.5-3.6M13 2.5v3h-3\"/></svg>";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Pending {
    Adding,
    Stopping,
    Opening,
}

#[derive(Default)]
struct Known {
    /// The helper's status (`""`: no download).
    status: &'static str,
    percent: Option<u32>,
    reason: String,
    pending: Option<Pending>,
    version: u64,
    asked: bool,
    shown: String,
    /// This tab asked for it: it says when the file is saved or failed.
    mine: bool,
}

enum Reply {
    Status(Vec<(String, u64)>),
    Playlist(String),
    PlaylistStop(String),
    Start(String),
    Cancel(String),
    Reveal(String),
}

/// What this tab knows about a playlist download (by YouTube's list id).
#[derive(Default)]
struct List {
    /// The helper's playlist download id (`""`: none known).
    id: String,
    status: String,
    done: u64,
    total: u64,
    skipped: u64,
    failed: u64,
    error: String,
    pending: bool,
    asked: bool,
    mine: bool,
    title: String,
    shown: String,
}

#[derive(Default)]
struct M {
    on: bool,
    videos: HashMap<String, Known>,
    lists: HashMap<String, List>,
    offline: bool,
    version: u64,
    scan: Option<u32>,
    replies: Vec<(u32, Reply)>,
    in_flight: usize,
    again: bool,
    ever_on: bool,
}

thread_local! {
    static S: RefCell<M> = RefCell::new(M::default());
}
fn with<R>(f: impl FnOnce(&mut M) -> R) -> R {
    S.with(|s| f(&mut s.borrow_mut()))
}

/// A paired helper that can make MP3s, and not the TV app.
pub fn on() -> bool {
    !tv::on() && with(|m| m.on)
}
pub fn ever_on() -> bool {
    with(|m| m.ever_on)
}

pub fn boot() {
    if tv::on() {
        return;
    }
    bridge::storage_get(KEY);
    bridge::storage_watch(KEY);
}

/// chrome.storage answered (or changed elsewhere); true when the key was ours.
pub fn on_storage(key: &str, json_text: &str) -> bool {
    if key != KEY {
        return false;
    }
    let on = super::transcribe::flag_is_on(json_text);
    let was = with(|m| std::mem::replace(&mut m.on, on));
    if tv::on() || was == on {
        return true;
    }
    if on {
        with(|m| m.ever_on = true);
    } else {
        bridge::remove(WATCH);
        bridge::remove(AGAIN);
        with(|m| m.videos.clear());
    }
    super::transcribe::dress_cards();
    if on {
        fill_watch();
        fill_playlist();
        schedule_scan(1);
    } else {
        bridge::remove_all(".tsm-p,.tsm-pr");
        with(|m| m.lists.clear());
    }
    true
}

// ------------------------------------------------------------ what a video shows

struct Look {
    s: &'static str,
    chip: String,
    label: String,
    title: String,
    percent: Option<u32>,
    again: bool,
}

fn active(status: &str) -> bool {
    matches!(status, "folder" | "queued" | "downloading" | "converting" | "retrying")
}

fn known_status(s: &str) -> &'static str {
    match s {
        "folder" => "folder",
        "queued" => "queued",
        "downloading" => "downloading",
        "converting" => "converting",
        "retrying" => "retrying",
        "saved" => "saved",
        "failed" => "failed",
        "cancelled" => "cancelled",
        _ => "",
    }
}

fn look(v: Option<&Known>, offline: bool) -> Look {
    let status = v.map_or("", |k| k.status);
    let simple = |s, chip: &str, label: &str, title: &str| Look { s, chip: chip.into(), label: label.into(), title: title.into(), percent: None, again: false };
    match v.and_then(|k| k.pending) {
        Some(Pending::Adding) => return simple("wait", "Adding", "Adding", "Adding this MP3 to your downloads"),
        Some(Pending::Stopping) => return simple("wait", "Stopping", "Stopping", "Stopping this download"),
        Some(Pending::Opening) => return simple("wait", "Opening", "Opening", "Showing your MP3 file"),
        None => {}
    }
    let reason = v.map_or("", |k| k.reason.as_str());
    if active(status) && offline {
        return simple("un", "MP3", "Status unavailable", "The helper’s status is unavailable");
    }
    let percent = v.and_then(|k| k.percent);
    match status {
        "folder" => simple("on", "Folder", "Choose a folder", "Choose the MP3 folder in the system dialog. Click to cancel"),
        "queued" => simple("on", "Queued", "MP3 queued", "MP3 queued. Click to cancel"),
        "downloading" => {
            let p = percent.unwrap_or(0);
            Look { s: "on", chip: format!("{p}%"), label: format!("Downloading {p}%"), title: format!("Downloading the MP3, {p}%. Click to cancel"), percent: Some(p), again: false }
        }
        "converting" => {
            let p = percent.unwrap_or(0);
            Look { s: "on", chip: "Converting".into(), label: format!("Converting {p}%"), title: format!("Converting to MP3, {p}%. Click to cancel"), percent: Some(p), again: false }
        }
        "retrying" => {
            let why = if reason.is_empty() { "The download was interrupted." } else { reason };
            simple("on", "Retrying", "Retrying", &format!("{why} Trying again by itself. Click to cancel"))
        }
        "saved" => Look { again: true, ..simple("ok", "", "MP3 saved", "MP3 saved. Show the file") },
        "failed" => {
            let why = if reason.is_empty() { "The MP3 could not be made." } else { reason };
            simple("er", "", "Retry MP3", &format!("{why} Click to try again"))
        }
        _ => simple("", "MP3", "MP3", "Download MP3"),
    }
}

fn look_of(id: &str) -> Look {
    with(|m| look(m.videos.get(id), m.offline))
}

// ------------------------------------------------------------ markup

fn state_attrs(out: &mut String, l: &Look) {
    if !l.s.is_empty() {
        out.push_str(" data-s=\"");
        out.push_str(l.s);
        out.push('"');
    }
    if let Some(p) = l.percent {
        out.push_str(&format!(" style=\"--p:{p}%\""));
    }
    out.push_str(" title=\"");
    esc_into(out, &l.title);
    out.push_str("\" aria-label=\"");
    esc_into(out, &l.title);
    out.push_str("\">");
    out.push_str(I_NOTE);
}

/// The MP3 chip of a card or a playlist row (inside the chips' group, `transcribe::playlist_chip`).
pub fn chip(out: &mut String, id: &str) {
    let l = look_of(id);
    out.push_str("<button type=\"button\" class=\"tsm\" data-act=\"tsm\" data-arg=\"");
    esc_into(out, id);
    out.push('"');
    state_attrs(out, &l);
    out.push_str("<span class=\"tsm-t\">");
    esc_into(out, &l.chip);
    out.push_str("</span></button>");
    schedule_scan(120);
}

/// The chip for `bridge::decorate` (`{}` is the card's video id).
pub fn chip_template() -> String {
    format!("<button type=\"button\" class=\"tsm\" data-act=\"tsm\" data-arg=\"{{}}\" title=\"Download MP3\" aria-label=\"Download MP3\">{I_NOTE}<span class=\"tsm-t\">MP3</span></button>")
}

fn current_video() -> Option<String> {
    let href = bridge::href();
    let (path, q) = href.split_once('?')?;
    (path == "/watch").then_some(())?;
    q.split('&').find_map(|p| p.strip_prefix("v=")).map(|v| v.split('#').next().unwrap_or(v).to_owned()).filter(|v| is_video_id(v))
}

fn watch_markup(id: &str) -> String {
    let l = look_of(id);
    let mut s = format!("<button type=\"button\" id=\"{WATCH}\" class=\"ya-b tsm-w\" data-act=\"tsm-w\" data-arg=\"{id}\"");
    state_attrs(&mut s, &l);
    s.push_str("<span>");
    esc_into(&mut s, &l.label);
    s.push_str("</span></button>");
    s.push_str(&format!("<button type=\"button\" id=\"{AGAIN}\" class=\"ya-b tsm-a\" data-act=\"tsm-again\" data-arg=\"{id}\" title=\"Download the MP3 again\" aria-label=\"Download the MP3 again\"{}>{I_AGAIN}</button>", if l.again { "" } else { " hidden" }));
    s
}

/// The watch page's MP3 button (after the Transcript button), with Download again beside it once saved.
pub fn watch_button(out: &mut String) {
    if !on() {
        return;
    }
    if let Some(id) = current_video() {
        out.push_str(&watch_markup(&id));
        schedule_scan(120);
    }
}

fn fill_watch() {
    if bridge::any(".ya-slot") && !bridge::any(&format!("#{WATCH}"))
        && let Some(id) = current_video()
    {
        bridge::append(render::ACTIONS, &watch_markup(&id));
    }
}

// ------------------------------------------------------------ playlists

const I_LIST: &str = "<svg viewBox=\"0 0 16 16\" aria-hidden=\"true\"><path d=\"M2.5 4h7M2.5 7.5h7M2.5 11h4M14 4.5v6.3M14 10.8a1.6 1.6 0 1 1-3.2 0 1.6 1.6 0 0 1 3.2 0Z\"/></svg>";

fn list_active(status: &str) -> bool {
    matches!(status, "listing" | "folder" | "running")
}

/// A list id this feature can download: one with an end (not Watch later, Liked videos or a Mix).
pub fn downloadable(list: &str) -> bool {
    (10..=64).contains(&list.len()) && list.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') && !list.starts_with("RD")
}

struct ListLook {
    s: &'static str,
    label: String,
    title: String,
    percent: Option<u32>,
}

fn list_look(l: Option<&List>, offline: bool) -> ListLook {
    let idle = |title: String| ListLook { s: "", label: "Download MP3s".into(), title, percent: None };
    let Some(l) = l else { return idle("Download every video of this playlist as an MP3, into a folder you choose".into()) };
    if l.pending {
        return ListLook { s: "wait", label: if list_active(&l.status) { "Stopping".into() } else { "Starting".into() }, title: "One moment".into(), percent: None };
    }
    if list_active(&l.status) && offline {
        return ListLook { s: "un", label: "Status unavailable".into(), title: "The helper’s status is unavailable".into(), percent: None };
    }
    match l.status.as_str() {
        "listing" => ListLook { s: "on", label: "Listing videos".into(), title: "Listing this playlist’s videos. Click to stop".into(), percent: None },
        "folder" => ListLook { s: "on", label: "Choose a folder".into(), title: "Choose the folder in the system dialog. Click to stop".into(), percent: None },
        "running" => {
            let p = if l.total > 0 { (l.done * 100 / l.total) as u32 } else { 0 };
            ListLook { s: "on", label: format!("{} of {}", l.done, l.total), title: format!("{} of {} saved. Click to stop the rest; finished files stay", l.done, l.total), percent: Some(p) }
        }
        "failed" | "stopped" if !l.error.is_empty() => idle(format!("{} Click to try again", l.error)),
        "done" | "stopped" => {
            let mut last = format!("Last time: {} of {} saved", l.done, l.total);
            if l.skipped > 0 {
                last.push_str(&format!(", {} skipped", l.skipped));
            }
            if l.failed > 0 {
                last.push_str(&format!(", {} failed", l.failed));
            }
            idle(format!("{last}. Click to download what is missing"))
        }
        _ => idle("Download every video of this playlist as an MP3, into a folder you choose".into()),
    }
}

fn list_markup(list: &str, title: &str, compact: bool) -> String {
    with(|m| m.lists.entry(list.to_owned()).or_default().title = title.chars().take(300).collect());
    let l = with(|m| list_look(m.lists.get(list), m.offline));
    let mut s = format!("<button type=\"button\" class=\"{}\" data-act=\"tsm-pl\" data-arg=\"{list}\"", if compact { "tsm-p tsm-pc" } else { "ya-b tsm-p" });
    if !l.s.is_empty() {
        s.push_str(&format!(" data-s=\"{}\"", l.s));
    }
    if let Some(p) = l.percent {
        s.push_str(&format!(" style=\"--p:{p}%\""));
    }
    s.push_str(" title=\"");
    esc_into(&mut s, &l.title);
    s.push_str("\" aria-label=\"");
    esc_into(&mut s, &format!("{}: {}", l.label, l.title));
    s.push_str("\">");
    s.push_str(I_LIST);
    s.push_str("<span>");
    esc_into(&mut s, &l.label);
    s.push_str("</span></button>");
    s
}

fn current_list() -> Option<String> {
    let href = bridge::href();
    let (path, q) = href.split_once('?')?;
    (path == "/playlist").then_some(())?;
    q.split('&').find_map(|p| p.strip_prefix("list=")).map(|v| v.split('#').next().unwrap_or(v).to_owned()).filter(|l| downloadable(l))
}

/// A playlist page's Download MP3s, at the end of its heading row.
pub fn playlist_slot(title: &str) -> String {
    if !on() {
        return String::new();
    }
    let Some(list) = current_list() else { return String::new() };
    schedule_scan(120);
    format!("<span id=\"ytc-tsm-pr\" class=\"tsm-pr\">{}</span>", list_markup(&list, title, false))
}

/// The watch page's playlist panel: the same action, small, in its header.
pub fn panel_button(out: &mut String, list: &str, title: &str) {
    if !on() || !downloadable(list) {
        return;
    }
    out.push_str(&list_markup(list, title, true));
    schedule_scan(120);
}

fn fill_playlist() {
    if bridge::any("#ytc-tsm-pr") {
        return;
    }
    if let Some(list) = current_list() {
        let title = bridge::page_texts(".feed .fh h1").split('\u{1e}').next().unwrap_or("").to_owned();
        bridge::decorate(".feed", ".fh", ".tsm-pr", "class", &format!("<span id=\"ytc-tsm-pr\" class=\"tsm-pr\">{}</span>", list_markup(&list, &title, false)));
    }
}

fn paint_list(list: &str) {
    let l = with(|m| list_look(m.lists.get(list), m.offline));
    let key = format!("{}|{}|{}|{:?}", l.s, l.label, l.title, l.percent);
    let same = with(|m| {
        let v = m.lists.entry(list.to_owned()).or_default();
        std::mem::replace(&mut v.shown, key.clone()) == key
    });
    if same {
        return;
    }
    let sel = format!(".tsm-p[data-arg=\"{list}\"]");
    bridge::attr_all(&sel, "data-s", (!l.s.is_empty()).then(|| l.s.to_owned()));
    bridge::attr_all(&sel, "title", Some(l.title.clone()));
    bridge::attr_all(&sel, "aria-label", Some(format!("{}: {}", l.label, l.title)));
    bridge::attr_all(&sel, "style", l.percent.map(|p| format!("--p:{p}%")));
    bridge::text_all(&format!("{sel} span"), &l.label);
}

/// The helper's word on a playlist (`card`: `{id,status,done,total,skipped,failed,error}`); a change this tab asked for
/// is said in words when it ends.
fn set_list(list: &str, card: Option<&json::Value<'_>>) {
    let num = |k: &str| path(card, &[k]).and_then(json::Value::as_f64).unwrap_or(0.) as u64;
    let told = with(|m| {
        let l = m.lists.entry(list.to_owned()).or_default();
        let before = std::mem::take(&mut l.status);
        l.status = str_at(card, &["status"]).to_owned();
        if let Some(id) = path(card, &["id"]).and_then(json::Value::as_str) {
            l.id = id.to_owned();
        }
        l.done = num("done");
        l.total = num("total");
        l.skipped = num("skipped");
        l.failed = num("failed");
        l.error = str_at(card, &["error"]).chars().take(200).collect();
        if !(l.mine && list_active(&before) && !list_active(&l.status)) {
            return None;
        }
        l.mine = false;
        Some(match l.status.as_str() {
            "done" => {
                let mut t = format!("Playlist saved: {} of {} MP3s", l.done, l.total);
                if l.skipped > 0 {
                    t.push_str(&format!(", {} skipped", l.skipped));
                }
                if l.failed > 0 {
                    t.push_str(&format!(", {} failed (in the toolbar’s list)", l.failed));
                }
                t.push('.');
                t
            }
            "stopped" if l.error.is_empty() => format!("Stopped. {} MP3s kept.", l.done),
            _ if !l.error.is_empty() => l.error.clone(),
            _ => return None,
        })
    });
    if let Some(message) = told {
        super::transcribe::toast(&message);
    }
}

fn list_click(list: &str) {
    let (pending, status, id, title) = with(|m| {
        let l = m.lists.get(list);
        (l.is_some_and(|l| l.pending), l.map(|l| l.status.clone()).unwrap_or_default(), l.map(|l| l.id.clone()).unwrap_or_default(), l.map(|l| l.title.clone()).unwrap_or_default())
    });
    if pending {
        return;
    }
    let stopping = list_active(&status) && !id.is_empty();
    with(|m| {
        let l = m.lists.entry(list.to_owned()).or_default();
        l.pending = true;
        if !stopping {
            l.mine = true;
        }
        m.offline = false;
    });
    paint_list(list);
    if stopping {
        worker(Reply::PlaylistStop(list.to_owned()), &format!("{{\"action\":\"stopMp3Playlist\",\"id\":\"{id}\"}}"));
    } else {
        let title = serde_json::to_string(&title).unwrap_or_else(|_| "\"\"".into());
        worker(Reply::Playlist(list.to_owned()), &format!("{{\"action\":\"startMp3Playlist\",\"listId\":\"{list}\",\"title\":{title}}}"));
    }
}

// ------------------------------------------------------------ status

pub fn page_changed() {
    if !on() {
        return;
    }
    with(|m| {
        if m.videos.len() > MAX_VIDEOS {
            m.videos.retain(|_, v| active(v.status) || v.pending.is_some());
        }
        for v in m.videos.values_mut() {
            v.asked = false;
            v.shown.clear();
        }
        for l in m.lists.values_mut() {
            l.asked = false;
            l.shown.clear();
        }
    });
    schedule_scan(120);
}

/// Every card is asked about again (a list came back, or the chips were dressed again).
pub fn ask_all() {
    if !on() {
        return;
    }
    with(|m| {
        for v in m.videos.values_mut() {
            v.asked = false;
            v.shown.clear();
        }
    });
    schedule_scan(1);
}

fn schedule_scan(delay: u32) {
    let id = with(|m| {
        if m.scan.is_some() {
            return None;
        }
        let id = next_id();
        m.scan = Some(id);
        Some(id)
    });
    if let Some(id) = id {
        bridge::idle(id, delay);
    }
}

fn worker(reply: Reply, message: &str) {
    let id = next_id();
    with(|m| m.replies.push((id, reply)));
    bridge::worker_send(id, message);
}

fn scan() {
    if !on() {
        return;
    }
    if with(|m| m.in_flight > 0) {
        with(|m| m.again = true);
        return;
    }
    let listed = bridge::attr_list(".tsm[data-arg],.tsm-w[data-arg]", "data-arg");
    let lists_here = bridge::attr_list(".tsm-p[data-arg]", "data-arg");
    let lists: Vec<String> = with(|m| {
        let mut out = vec![];
        for list in lists_here.split('\n').filter(|l| downloadable(l)) {
            let l = m.lists.entry(list.to_owned()).or_default();
            if !l.asked && !l.pending && !out.iter().any(|x| x == list) {
                l.asked = true;
                out.push(list.to_owned());
            }
        }
        for (list, l) in &mut m.lists {
            if list_active(&l.status) && !l.asked && !l.pending && !out.contains(list) {
                l.asked = true;
                out.push(list.clone());
            }
        }
        out.truncate(20);
        out
    });
    let ids = with(|m| {
        let mut ids: Vec<String> = vec![];
        for id in listed.split('\n').filter(|s| is_video_id(s)) {
            let v = m.videos.entry(id.to_owned()).or_default();
            if !v.asked {
                v.asked = true;
                ids.push(id.to_owned());
            }
        }
        for (id, v) in &mut m.videos {
            if active(v.status) && !v.asked && v.pending.is_none() {
                v.asked = true;
                ids.push(id.clone());
            }
        }
        ids
    });
    if ids.is_empty() && lists.is_empty() {
        return;
    }
    let mut chunks: Vec<&[String]> = ids.chunks(SEND_MAX).collect();
    if chunks.is_empty() {
        chunks.push(&[]);
    }
    with(|m| m.in_flight = chunks.len());
    for (n, chunk) in chunks.into_iter().enumerate() {
        let versions: Vec<(String, u64)> = with(|m| chunk.iter().map(|id| (id.clone(), m.videos.get(id).map_or(0, |k| k.version))).collect());
        let ids = serde_json::to_string(chunk).unwrap_or_else(|_| "[]".into());
        let lists = if n == 0 { serde_json::to_string(&lists).unwrap_or_else(|_| "[]".into()) } else { "[]".into() };
        worker(Reply::Status(versions), &format!("{{\"action\":\"getMp3Statuses\",\"videoIds\":{ids},\"listIds\":{lists}}}"));
    }
}

fn paint(id: &str) {
    let l = look_of(id);
    let key = format!("{}|{}|{}|{}|{}", l.s, l.chip, l.label, l.title, l.again);
    let same = with(|m| {
        let v = m.videos.entry(id.to_owned()).or_default();
        let same = v.shown == key;
        v.shown = key;
        same
    });
    if same {
        return;
    }
    let sel = format!(".tsm[data-arg=\"{id}\"],.tsm-w[data-arg=\"{id}\"]");
    bridge::attr_all(&sel, "data-s", (!l.s.is_empty()).then(|| l.s.to_owned()));
    bridge::attr_all(&sel, "title", Some(l.title.clone()));
    bridge::attr_all(&sel, "aria-label", Some(l.title));
    bridge::attr_all(&sel, "style", l.percent.map(|p| format!("--p:{p}%")));
    bridge::text_all(&format!(".tsm[data-arg=\"{id}\"] .tsm-t"), &l.chip);
    bridge::text_all(&format!(".tsm-w[data-arg=\"{id}\"] span"), &l.label);
    bridge::attr_all(&format!(".tsm-a[data-arg=\"{id}\"]"), "hidden", (!l.again).then(String::new));
}

/// What the helper says now; a transition this tab asked for is told in words (saved, failed, no folder chosen).
fn set_known(id: &str, status: &str, percent: Option<u32>, reason: &str, local: bool) {
    let told = with(|m| {
        let next = if local {
            m.version += 1;
            Some(m.version)
        } else {
            None
        };
        let v = m.videos.entry(id.to_owned()).or_default();
        let before = v.status;
        v.status = known_status(status);
        v.percent = percent;
        v.reason = reason.chars().take(200).collect();
        if let Some(n) = next {
            v.version = n;
        }
        if !(v.mine && active(before) && !active(v.status)) {
            return None;
        }
        v.mine = false;
        Some(match v.status {
            "saved" => "MP3 saved. Click its check mark to show the file.".to_owned(),
            "failed" => format!("MP3 failed. {}", if v.reason.is_empty() { "Click to try again." } else { v.reason.as_str() }),
            "cancelled" if !v.reason.is_empty() => v.reason.clone(),
            _ => return None,
        })
    });
    if let Some(message) = told {
        super::transcribe::toast(&message);
    }
}

fn path<'a, 'b>(v: Option<&'a json::Value<'b>>, keys: &[&str]) -> Option<&'a json::Value<'b>> {
    keys.iter().fold(v, |at, k| at.and_then(|x| x.get(*k)))
}
fn str_at<'a>(v: Option<&'a json::Value<'_>>, keys: &[&str]) -> &'a str {
    path(v, keys).and_then(json::Value::as_str).unwrap_or("")
}
fn pct_at(v: Option<&json::Value<'_>>, keys: &[&str]) -> Option<u32> {
    path(v, keys).and_then(json::Value::as_f64).map(|p| p.clamp(0., 100.) as u32)
}

fn on_status(batch: Vec<(String, u64)>, reply: Option<&json::Value<'_>>) {
    let ok = path(reply, &["ok"]).and_then(json::Value::as_bool) == Some(true);
    if ok {
        with(|m| m.offline = false);
        let lists: Vec<String> = path(reply, &["data", "playlists"]).and_then(json::Value::as_object).map(|o| o.iter().map(|(k, _)| k.to_string()).collect()).unwrap_or_default();
        for list in lists.iter().filter(|l| downloadable(l)) {
            if with(|m| m.lists.get(list).is_some_and(|l| l.pending)) {
                continue;
            }
            set_list(list, path(reply, &["data", "playlists", list]));
            paint_list(list);
        }
        for (id, version) in &batch {
            let skip = with(|m| m.videos.get(id).is_some_and(|k| k.pending.is_some() || k.version != *version));
            if skip {
                continue;
            }
            let found = path(reply, &["data", "statuses", id]);
            let live = path(reply, &["data", "live", id]);
            let status = if live.is_some() { str_at(live, &["s"]) } else { str_at(found, &["s"]) };
            let percent = pct_at(live, &["p"]).or(pct_at(found, &["p"]));
            set_known(id, status, percent, str_at(found, &["r"]), false);
            paint(id);
        }
    } else {
        with(|m| {
            m.offline = batch.iter().any(|(id, _)| m.videos.get(id).is_some_and(|k| active(k.status)));
            for (id, _) in &batch {
                if let Some(v) = m.videos.get_mut(id) {
                    v.asked = false;
                }
            }
        });
        for (id, _) in &batch {
            paint(id);
        }
    }
    let again = with(|m| {
        m.in_flight = m.in_flight.saturating_sub(1);
        m.in_flight == 0 && std::mem::replace(&mut m.again, false)
    });
    if again {
        schedule_scan(120);
    }
}

/// The worker's live message: each running download's stage and percent, or that the helper stopped answering.
pub fn on_live(text: &str) {
    if !on() {
        return;
    }
    let parsed = json::parse_str(text);
    let root = parsed.as_ref();
    let offline = path(root, &["offline"]).and_then(json::Value::as_bool) == Some(true);
    let live = path(root, &["live"]);
    let (changed, gone) = with(|m| {
        let changed = std::mem::replace(&mut m.offline, offline) != offline;
        let mut gone = false;
        for (id, v) in &mut m.videos {
            if active(v.status) && v.pending.is_none() && path(live, &[id]).is_none() {
                v.asked = false;
                gone = true;
            }
        }
        (changed, gone)
    });
    if let Some(entries) = live.and_then(json::Value::as_object) {
        for (id, job) in entries.iter() {
            let id: &str = id.as_ref();
            if !is_video_id(id) || with(|m| m.videos.get(id).is_some_and(|k| k.pending.is_some())) {
                continue;
            }
            let reason = with(|m| m.videos.get(id).map(|k| k.reason.clone()).unwrap_or_default());
            set_known(id, job.get("s").and_then(json::Value::as_str).unwrap_or(""), job.get("p").and_then(json::Value::as_f64).map(|p| p.clamp(0., 100.) as u32), &reason, false);
            paint(id);
        }
    }
    let lists = path(root, &["playlists"]);
    let mut lists_gone = false;
    with(|m| {
        for (list, l) in &mut m.lists {
            if list_active(&l.status) && !l.pending && path(lists, &[list]).is_none() {
                l.asked = false;
                lists_gone = true;
            }
        }
    });
    if let Some(entries) = lists.and_then(json::Value::as_object) {
        for (list, card) in entries.iter() {
            let list: &str = list.as_ref();
            if !downloadable(list) || with(|m| m.lists.get(list).is_some_and(|l| l.pending)) {
                continue;
            }
            set_list(list, Some(card));
            paint_list(list);
        }
    }
    if !offline && (gone || lists_gone) {
        // A download left the list: ask how it ended (saved, failed, cancelled).
        schedule_scan(1);
    }
    if changed {
        let ids: Vec<String> = with(|m| m.videos.iter().filter(|(_, k)| active(k.status)).map(|(id, _)| id.clone()).collect());
        ids.iter().for_each(|id| paint(id));
    }
}

// ------------------------------------------------------------ actions

/// A click on the MP3 chip (`tsm`), the watch button (`tsm-w`) or Download again (`tsm-again`).
pub fn on_click(act: &str, arg: &str, mods: u32) -> bool {
    if !on() || !matches!(act, "tsm" | "tsm-w" | "tsm-again" | "tsm-pl") {
        return false;
    }
    if mods & UNTRUSTED != 0 {
        return true;
    }
    if act == "tsm-pl" {
        if downloadable(arg) {
            list_click(arg);
        }
        return true;
    }
    if !is_video_id(arg) {
        return true;
    }
    let id = arg;
    let (pending, status, offline) = with(|m| {
        let v = m.videos.get(id);
        (v.is_some_and(|k| k.pending.is_some()), v.map_or("", |k| k.status), m.offline)
    });
    if pending {
        return true;
    }
    if active(status) && offline {
        super::transcribe::toast("Checking the helper for this download’s latest status");
        with(|m| m.videos.entry(id.to_owned()).or_default().asked = false);
        schedule_scan(1);
        return true;
    }
    // Retrying a failure always makes the file again (it may have been a Download again of a saved one).
    let again = act == "tsm-again" || status == "failed";
    let kind = if active(status) {
        Pending::Stopping
    } else if status == "saved" && !again {
        Pending::Opening
    } else {
        Pending::Adding
    };
    with(|m| {
        let v = m.videos.entry(id.to_owned()).or_default();
        v.pending = Some(kind);
        if kind == Pending::Adding {
            v.mine = true;
        }
        m.offline = false;
    });
    paint(id);
    let owned = id.to_owned();
    match kind {
        Pending::Stopping => worker(Reply::Cancel(owned), &format!("{{\"action\":\"cancelMp3\",\"videoId\":\"{id}\"}}")),
        Pending::Opening => worker(Reply::Reveal(owned), &format!("{{\"action\":\"revealMp3\",\"videoId\":\"{id}\"}}")),
        Pending::Adding => worker(Reply::Start(owned), &format!("{{\"action\":\"startMp3\",\"videoId\":\"{id}\",\"again\":{again}}}")),
    }
    true
}

fn settle(id: &str) {
    with(|m| {
        if let Some(v) = m.videos.get_mut(id) {
            v.pending = None;
        }
    });
    paint(id);
}

fn ask_again(id: &str) {
    with(|m| m.videos.entry(id.to_owned()).or_default().asked = false);
    schedule_scan(1);
}

/// The worker answered; true when the reply was ours.
pub fn on_reply(id: u32, text: &str) -> bool {
    let Some(reply) = with(|m| m.replies.iter().position(|(i, _)| *i == id).map(|at| m.replies.swap_remove(at).1)) else { return false };
    let parsed = json::parse_str(text);
    let root = parsed.as_ref();
    let ok = path(root, &["ok"]).and_then(json::Value::as_bool) == Some(true);
    let error = super::transcribe::gone_message(str_at(root, &["error"]), "The MP3 request could not finish. Try again.");
    let data = path(root, &["data"]);
    match reply {
        Reply::Status(batch) => on_status(batch, root),
        Reply::Start(video) => {
            if !ok {
                with(|m| m.videos.entry(video.clone()).or_default().mine = false);
                set_known(&video, "failed", None, &error, true);
                super::transcribe::toast(&error);
                return settle_and(&video);
            }
            let status = known_status(str_at(data, &["status"]));
            let status = if status.is_empty() { "queued" } else { status };
            set_known(&video, status, pct_at(data, &["progress"]), "", true);
            if status == "saved" {
                with(|m| m.videos.entry(video.clone()).or_default().mine = false);
            }
            super::transcribe::toast(match status {
                "folder" => "Choose the MP3 folder in the dialog that opened. The download starts once you choose it.",
                "saved" => "Already saved. Click its check mark to show the file.",
                _ => "Added to your MP3 downloads. Keep browsing.",
            });
            settle(&video);
            ask_again(&video);
        }
        Reply::Cancel(video) => {
            if ok {
                with(|m| m.videos.entry(video.clone()).or_default().mine = false);
                let status = str_at(data, &["status"]);
                set_known(&video, if status == "saved" { "saved" } else { "cancelled" }, None, "", true);
                super::transcribe::toast(if status == "saved" { "This MP3 had already finished." } else { "MP3 download cancelled." });
            } else {
                super::transcribe::toast(&error);
                ask_again(&video);
            }
            settle(&video);
        }
        Reply::Playlist(list) => {
            with(|m| {
                if let Some(l) = m.lists.get_mut(&list) {
                    l.pending = false;
                }
            });
            if ok {
                set_list(&list, data);
                let status = str_at(data, &["status"]);
                super::transcribe::toast(match status {
                    "listing" | "folder" => "Choose the folder for this playlist in the dialog that opened. Its videos are listed meanwhile.",
                    "running" => "This playlist is already downloading.",
                    _ if !str_at(data, &["error"]).is_empty() => str_at(data, &["error"]),
                    _ => "Playlist download started.",
                });
            } else {
                with(|m| m.lists.entry(list.clone()).or_default().mine = false);
                super::transcribe::toast(&error);
            }
            paint_list(&list);
        }
        Reply::PlaylistStop(list) => {
            with(|m| {
                if let Some(l) = m.lists.get_mut(&list) {
                    l.pending = false;
                }
            });
            if ok {
                with(|m| m.lists.entry(list.clone()).or_default().mine = true);
                set_list(&list, data);
            } else {
                super::transcribe::toast(&error);
            }
            paint_list(&list);
        }
        Reply::Reveal(video) => {
            if ok && path(data, &["revealed"]).and_then(json::Value::as_bool) == Some(true) {
                super::transcribe::toast("MP3 file shown.");
            } else {
                // Moved or deleted in Finder: the card goes back to MP3.
                super::transcribe::toast(&error);
                ask_again(&video);
            }
            settle(&video);
        }
    }
    true
}

fn settle_and(id: &str) -> bool {
    settle(id);
    true
}

/// A timer fired; true when it was ours.
pub fn on_timer(id: u32) -> bool {
    let due = with(|m| {
        let due = m.scan == Some(id);
        if due {
            m.scan = None;
        }
        due
    });
    if due {
        scan();
    }
    due
}

#[cfg(test)]
mod tests {
    use super::*;
    fn k(status: &'static str, percent: Option<u32>, reason: &str) -> Known {
        Known { status, percent, reason: reason.into(), ..Known::default() }
    }
    #[test]
    fn idle_running_saved_failed() {
        let l = look(None, false);
        assert_eq!((l.s, l.chip.as_str(), l.title.as_str()), ("", "MP3", "Download MP3"));
        let l = look(Some(&k("downloading", Some(37), "")), false);
        assert_eq!((l.s, l.chip.as_str(), l.label.as_str(), l.percent), ("on", "37%", "Downloading 37%", Some(37)));
        assert!(l.title.contains("cancel"));
        let l = look(Some(&k("converting", Some(80), "")), false);
        assert_eq!((l.chip.as_str(), l.label.as_str()), ("Converting", "Converting 80%"));
        assert_eq!(look(Some(&k("queued", None, "")), false).chip, "Queued");
        assert_eq!(look(Some(&k("folder", None, "")), false).label, "Choose a folder");
        let saved = look(Some(&k("saved", None, "")), false);
        assert_eq!((saved.s, saved.label.as_str(), saved.again), ("ok", "MP3 saved", true));
        let failed = look(Some(&k("failed", None, "This video is private.")), false);
        assert_eq!((failed.s, failed.label.as_str()), ("er", "Retry MP3"));
        assert!(failed.title.starts_with("This video is private.") && failed.title.ends_with("Click to try again"));
        let retry = look(Some(&k("retrying", None, "The download was interrupted.")), false);
        assert!(retry.title.contains("Trying again by itself"));
        assert_eq!(look(Some(&k("cancelled", None, "No MP3 folder was chosen")), false).s, "", "cancelled is idle again");
    }
    #[test]
    fn playlists_with_an_end_only_and_their_button_says_where_it_is() {
        assert!(downloadable("PL_pGtHsOvhtxX3WHo-Hi268L78XBziem_") && downloadable("OLAK5uy_abcdefghijkl"));
        for bad in ["WL", "LL", "RDabcdefghijk", "PL<script>xx", ""] {
            assert!(!downloadable(bad), "{bad}");
        }
        let l = |status: &str, done, total, skipped, error: &str| List { status: status.into(), done, total, skipped, error: error.into(), ..List::default() };
        assert_eq!(list_look(None, false).label, "Download MP3s");
        assert_eq!(list_look(Some(&l("listing", 0, 0, 0, "")), false).label, "Listing videos");
        assert_eq!(list_look(Some(&l("folder", 0, 0, 0, "")), false).label, "Choose a folder");
        let running = list_look(Some(&l("running", 12, 87, 0, "")), false);
        assert_eq!((running.s, running.label.as_str(), running.percent), ("on", "12 of 87", Some(13)));
        assert!(running.title.contains("stop the rest"));
        let done = list_look(Some(&l("done", 85, 87, 2, "")), false);
        assert_eq!((done.s, done.label.as_str()), ("", "Download MP3s"));
        assert_eq!(done.title, "Last time: 85 of 87 saved, 2 skipped. Click to download what is missing");
        let failed = list_look(Some(&l("failed", 0, 0, 0, "This playlist is private or does not exist.")), false);
        assert_eq!(failed.title, "This playlist is private or does not exist. Click to try again");
        assert_eq!(list_look(Some(&l("running", 1, 2, 0, "")), true).s, "un", "a stopped helper never offers Stop");
    }
    #[test]
    fn a_stopped_helper_is_quiet_and_never_offers_cancel() {
        let l = look(Some(&k("downloading", Some(10), "")), true);
        assert_eq!((l.s, l.percent), ("un", None));
        assert!(!l.title.contains("cancel"));
    }
}
