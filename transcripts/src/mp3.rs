//! MP3 downloads, the parts that need no browser: what a YouTube tab may learn about a video (status, percent, a
//! failure's reason, nothing else), the live map pushed while downloads run, and the popup's compact rows. The helper
//! does the work (`helper/crates/engine/src/mp3.rs`); the worker only relays (`worker.rs`).

use crate::html::esc;
use serde_json::{Value, json};

/// `chrome.storage.local`: the flag a YouTube tab reads for the MP3 controls (`{"on":true}`), written only by the worker
/// when a paired helper says it can make MP3s. Separate from `ytcTranscriptsV1`: MP3 needs no Azure.
pub const KEY: &str = "ytcMp3V1";

pub fn active(status: &str) -> bool {
    matches!(status, "folder" | "queued" | "downloading" | "converting" | "retrying")
}
fn known(status: &str) -> bool {
    active(status) || matches!(status, "saved" | "failed" | "cancelled")
}

/// The helper's answer for some cards, cut to what a tab needs: `{id:{s,p[,r]}}` for the asked ids only.
pub fn card_statuses(answer: &Value, asked: &[String]) -> Value {
    let mut out = serde_json::Map::new();
    for id in asked {
        let entry = &answer["statuses"][id];
        let Some(status) = entry["status"].as_str().filter(|s| known(s)) else { continue };
        let mut card = json!({"s":status,"p":entry["progress"].as_f64().unwrap_or(0.).clamp(0., 100.).round()});
        if let Some(reason) = entry["reason"].as_str().filter(|r| !r.is_empty() && matches!(status, "failed" | "cancelled" | "retrying")) {
            card["r"] = json!(reason.chars().take(200).collect::<String>());
        }
        out.insert(id.clone(), card);
    }
    json!({"statuses":out})
}

/// A playlist download as a page's button needs it.
pub fn playlist_card(p: &Value) -> Value {
    json!({"id":p["id"],"status":p["status"],"done":p["done"],"total":p["total"],"skipped":p["skipped"],"failed":p["failed"],"error":p["error"]})
}

/// The helper's playlists for the lists a tab asked about, by list id.
pub fn list_cards(answer: &Value, asked: &[String]) -> Value {
    let mut out = serde_json::Map::new();
    for list in asked {
        if let Some(p) = answer["playlists"].get(list).filter(|p| p.is_object()) {
            out.insert(list.clone(), playlist_card(p));
        }
    }
    Value::Object(out)
}

pub fn playlist_active(status: &str) -> bool {
    matches!(status, "listing" | "folder" | "running")
}

/// Playlists on their way, by list id (newest first wins): what the live message carries.
pub fn live_playlists(jobs: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for p in jobs["playlists"].as_array().into_iter().flatten() {
        let Some(list) = p["list_id"].as_str() else { continue };
        if playlist_active(p["status"].as_str().unwrap_or("")) && !out.contains_key(list) {
            out.insert(list.to_owned(), playlist_card(p));
        }
    }
    Value::Object(out)
}

/// Unfinished downloads by video, from the helper's job list (newest first): `{id:{s,p}}`.
pub fn live(jobs: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for job in jobs["jobs"].as_array().into_iter().flatten() {
        let (Some(id), Some(status)) = (job["video_id"].as_str(), job["status"].as_str()) else { continue };
        if !crate::core::valid_video_id(id) || !active(status) || out.contains_key(id) {
            continue;
        }
        out.insert(id.to_owned(), json!({"s":status,"p":job["progress"].as_f64().unwrap_or(0.).clamp(0., 100.).round()}));
    }
    Value::Object(out)
}

fn stage(job: &Value) -> String {
    let p = job["progress"].as_f64().unwrap_or(0.).clamp(0., 100.).round();
    match job["status"].as_str().unwrap_or("") {
        "folder" => "Choose a folder".into(),
        "queued" => "Queued".into(),
        "downloading" => format!("Downloading {p}%"),
        "converting" => format!("Converting {p}%"),
        "retrying" => "Trying again soon".into(),
        "failed" => "Failed".into(),
        _ => String::new(),
    }
}

/// The popup's MP3 rows: downloads in progress, then failures not removed (newest first, at most `max` in all). Each
/// failure has Retry and a remove control.
pub fn rows(jobs: &Value, max: usize) -> (String, usize, usize) {
    let list = jobs["jobs"].as_array().cloned().unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    let mut running = vec![];
    let mut failed = vec![];
    for job in &list {
        let video = job["video_id"].as_str().unwrap_or("");
        if !seen.insert(video.to_owned()) {
            continue;
        }
        let status = job["status"].as_str().unwrap_or("");
        // A playlist's videos on their way are its row's count.
        if active(status) && job["playlist"].is_string() {
            continue;
        }
        if active(status) {
            running.push(job);
        } else if status == "failed" && job["dismissed"] != true {
            failed.push(job);
        }
    }
    let mut h = String::new();
    let mut lists = 0;
    for p in jobs["playlists"].as_array().into_iter().flatten().filter(|p| p["dismissed"] != true).take(3) {
        let status = p["status"].as_str().unwrap_or("");
        let on = playlist_active(status);
        if on {
            lists += 1;
        }
        let (done, total) = (p["done"].as_u64().unwrap_or(0), p["total"].as_u64().unwrap_or(0));
        let id = esc(p["id"].as_str().unwrap_or(""));
        let title = esc(p["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("Playlist"));
        let mut detail = match status {
            "listing" => "Listing videos".to_owned(),
            "folder" => "Choose a folder".to_owned(),
            "running" => format!("{done} of {total} saved"),
            "failed" | "stopped" if p["error"].as_str().is_some_and(|e| !e.is_empty()) => p["error"].as_str().unwrap_or("").to_owned(),
            "stopped" => format!("Stopped: {done} of {total} saved"),
            _ => format!("{done} of {total} saved"),
        };
        let skipped = p["skipped"].as_u64().unwrap_or(0);
        if skipped > 0 && !matches!(status, "listing" | "folder") {
            detail.push_str(&format!(", {skipped} skipped"));
        }
        if let Some(folder) = p["folder_name"].as_str().filter(|_| !on) {
            detail.push_str(&format!(" in {folder}"));
        }
        let bar = if status == "running" && total > 0 { format!(" style=\"--p:{}%\"", done * 100 / total) } else { String::new() };
        let actions = if on {
            format!("<button type=\"button\" class=\"ptr-link\" data-tx=\"pl-stop\" data-arg=\"{id}\" aria-label=\"Stop downloading {title}. Finished files stay\">Stop</button>")
        } else {
            let folder = if p["folder_name"].is_string() { format!("<button type=\"button\" class=\"ptr-link\" data-tx=\"pl-folder\" data-arg=\"{id}\" aria-label=\"Show the folder of {title}\">Folder</button>") } else { String::new() };
            format!("{folder}<button type=\"button\" class=\"ptr-x\" data-tx=\"mp3-dismiss\" data-arg=\"{id}\" aria-label=\"Remove {title} from this list\" title=\"Remove from this list\">{x}</button>", x = crate::html::icon(crate::html::I_CLOSE))
        };
        h.push_str(&format!("<div class=\"ptr-mp3 ptr-pl\" data-k=\"{id}\"{bar}><span class=\"ptr-mp3t\"><b title=\"{title}\">{title}</b><small>{d}</small></span>{actions}</div>", d = esc(&detail)));
    }
    for job in running.iter().chain(failed.iter()).take(max) {
        let title = job["title"].as_str().filter(|t| !t.is_empty()).unwrap_or("Untitled video");
        let failed = job["status"] == "failed";
        let reason = job["error"].as_str().unwrap_or("");
        let id = esc(job["id"].as_str().unwrap_or(""));
        let video = esc(job["video_id"].as_str().unwrap_or(""));
        let pct = job["progress"].as_f64().unwrap_or(0.).clamp(0., 100.).round();
        let bar = if matches!(job["status"].as_str(), Some("downloading" | "converting")) { format!(" style=\"--p:{pct}%\"") } else { String::new() };
        let detail = if failed && !reason.is_empty() { reason.to_owned() } else { stage(job) };
        h.push_str(&format!(
            "<div class=\"ptr-mp3\" data-k=\"{id}\"{bar}{state}><span class=\"ptr-mp3t\"><b title=\"{t}\">{t}</b><small>{d}</small></span>{actions}</div>",
            t = esc(title),
            d = esc(&detail),
            state = if failed { " data-s=\"er\"" } else { "" },
            actions = if failed {
                format!("<button type=\"button\" class=\"ptr-link\" data-tx=\"mp3-retry\" data-arg=\"{video}\" aria-label=\"Retry the MP3 of {t}\">Retry</button><button type=\"button\" class=\"ptr-x\" data-tx=\"mp3-dismiss\" data-arg=\"{id}\" aria-label=\"Remove {t} from this list\" title=\"Remove from this list\">{x}</button>", t = esc(title), x = crate::html::icon(crate::html::I_CLOSE))
            } else {
                format!("<button type=\"button\" class=\"ptr-link\" data-tx=\"mp3-cancel\" data-arg=\"{video}\" aria-label=\"Cancel the MP3 of {t}\">Cancel</button>", t = esc(title))
            },
        ));
    }
    (h, running.len() + lists, failed.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_tab_learns_only_status_percent_and_reason_for_what_it_asked() {
        let answer = json!({"statuses":{"abcdefghijk":{"status":"failed","progress":0,"reason":"This video is private.","path":"/private/x.mp3","title":"t"},"bbbbbbbbbbb":{"status":"downloading","progress":41.6},"ccccccccccc":{"status":"saved","progress":100},"ddddddddddd":{"status":"weird"}}});
        let asked: Vec<String> = ["abcdefghijk", "bbbbbbbbbbb", "ddddddddddd"].iter().map(|s| s.to_string()).collect();
        let out = card_statuses(&answer, &asked);
        assert_eq!(out, json!({"statuses":{"abcdefghijk":{"s":"failed","p":0.0,"r":"This video is private."},"bbbbbbbbbbb":{"s":"downloading","p":42.0}}}));
        assert!(!out.to_string().contains("/private"));
    }
    #[test]
    fn live_lists_each_unfinished_video_once() {
        let jobs = json!({"jobs":[{"video_id":"abcdefghijk","status":"converting","progress":12},{"video_id":"abcdefghijk","status":"failed"},{"video_id":"bbbbbbbbbbb","status":"saved"},{"video_id":"bad","status":"queued"},{"video_id":"ccccccccccc","status":"folder"}]});
        assert_eq!(live(&jobs), json!({"abcdefghijk":{"s":"converting","p":12.0},"ccccccccccc":{"s":"folder","p":0.0}}));
    }
    #[test]
    fn popup_rows_show_running_then_failures_not_removed_with_escaped_titles() {
        let jobs = json!({"jobs":[
            {"id":"a","video_id":"abcdefghijk","title":"<b>Song</b>","status":"downloading","progress":30},
            {"id":"b","video_id":"bbbbbbbbbbb","title":"Gone","status":"failed","error":"This video is private."},
            {"id":"c","video_id":"ccccccccccc","title":"Removed","status":"failed","dismissed":true},
            {"id":"d","video_id":"bbbbbbbbbbb","title":"Older try","status":"failed"},
            {"id":"e","video_id":"eeeeeeeeeee","title":"Done","status":"saved"}]});
        let (h, running, failed) = rows(&jobs, 5);
        assert_eq!((running, failed), (1, 1));
        assert!(h.contains("&lt;b&gt;Song") && !h.contains("<b>Song"));
        assert!(h.contains("Downloading 30%") && h.contains("This video is private."));
        assert!(h.contains("data-tx=\"mp3-dismiss\" data-arg=\"b\"") && h.contains("data-tx=\"mp3-retry\" data-arg=\"bbbbbbbbbbb\""));
        assert!(!h.contains("Removed") && !h.contains("Older try") && !h.contains("Done"));
        assert!(h.find("Song").unwrap() < h.find("Gone").unwrap());
    }
    #[test]
    fn a_playlist_is_one_row_with_its_count_and_its_videos_fold_into_it() {
        let jobs = json!({"playlists":[
            {"id":"p1","list_id":"PLabcdefghij0123","title":"Road <trip>","status":"running","done":12,"total":87,"skipped":2,"folder_name":"Road trip"},
            {"id":"p2","list_id":"PLzzzzzzzzzz0123","title":"Old","status":"done","done":9,"total":10,"skipped":1,"folder_name":"Old"},
            {"id":"p3","list_id":"PLyyyyyyyyyy0123","title":"Gone","status":"done","done":1,"total":1,"dismissed":true}],
            "jobs":[{"id":"a","video_id":"abcdefghijk","title":"In the list","status":"downloading","progress":5,"playlist":"p1"},
                    {"id":"b","video_id":"bbbbbbbbbbb","title":"List failure","status":"failed","error":"This video is private.","playlist":"p1"}]});
        let (h, running, failed) = rows(&jobs, 6);
        assert_eq!((running, failed), (1, 1));
        assert!(h.contains("Road &lt;trip&gt;") && h.contains("12 of 87 saved, 2 skipped") && h.contains("--p:13%"));
        assert!(h.contains("data-tx=\"pl-stop\" data-arg=\"p1\""));
        assert!(h.contains("9 of 10 saved, 1 skipped in Old") && h.contains("data-tx=\"pl-folder\" data-arg=\"p2\""));
        assert!(!h.contains("In the list") && h.contains("List failure") && !h.contains("Gone"));
        let live = live_playlists(&jobs);
        assert_eq!(live, json!({"PLabcdefghij0123":{"id":"p1","status":"running","done":12,"total":87,"skipped":2,"failed":null,"error":null}}));
    }
}
