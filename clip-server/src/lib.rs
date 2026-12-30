//! Embedded HTTP server that exposes the exact same API the existing web UI
//! already talks to (`/api/open`, `/api/project`, `/api/cues/shift`, ...).
//!
//! This is a faithful port of the Python `server.py`. Keeping the HTTP contract
//! identical means the 128 KB frontend needs no changes at all: the Tauri
//! window simply loads `http://127.0.0.1:<port>` and everything works.

pub mod ffmpeg;

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use clip_core::cues as cue_ops;
use clip_core::model::{EncodeCfg, ExportMode, OutputCfg, Project, SubTrack};
use clip_core::paths;
use clip_core::presets::{
    current_tier_settings, default_tier_presets_path, profile_catalog, resolve_profile,
    update_global_tier_settings, TierSettings,
};
use clip_core::remap::preview_state;
use clip_core::srt::read_srt_file;
use serde_json::{json, Value};
use tiny_http::{Header, Method, Request, Response, Server};

const VIDEO_EXT: &[&str] = &[".mp4", ".mkv", ".mov", ".avi", ".webm", ".m4v", ".ts", ".flv", ".wmv"];
const SUB_EXT: &[&str] = &[".srt", ".vtt", ".ass", ".ssa"];
const MAX_COMPLETED_TASKS: usize = 20;
const MAX_AUTOSAVE_FILES: usize = 30;

static TASK_FINISH_SEQ: AtomicU64 = AtomicU64::new(0);

pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub web_dir: PathBuf,
    pub ffmpeg_bin: PathBuf,
    pub ffprobe_bin: PathBuf,
    pub autosave_dir: PathBuf,
    pub out_dir: PathBuf,
}

#[derive(Clone)]
struct Task {
    status: String,
    percent: i64,
    message: String,
    result: Option<Value>,
    error: Option<String>,
    finished_seq: Option<u64>,
}

fn prune_completed_tasks(tasks: &mut HashMap<String, Task>, keep: usize) {
    let mut completed: Vec<(u64, String)> = tasks
        .iter()
        .filter(|(_, t)| t.status != "running")
        .map(|(id, t)| (t.finished_seq.unwrap_or(0), id.clone()))
        .collect();
    if completed.len() <= keep {
        return;
    }
    completed.sort_by_key(|(seq, _)| *seq);
    let remove_count = completed.len() - keep;
    for (_, id) in completed.into_iter().take(remove_count) {
        tasks.remove(&id);
    }
}

fn finish_task(
    tasks: &mut HashMap<String, Task>,
    tid: &str,
    status: &str,
    percent: Option<i64>,
    message: &str,
    result: Option<Value>,
    error: Option<String>,
) {
    if let Some(t) = tasks.get_mut(tid) {
        t.status = status.into();
        if let Some(p) = percent {
            t.percent = p;
        }
        t.message = message.into();
        t.result = result;
        t.error = error;
        t.finished_seq = Some(TASK_FINISH_SEQ.fetch_add(1, Ordering::Relaxed));
    }
    prune_completed_tasks(tasks, MAX_COMPLETED_TASKS);
}

struct ExportTaskGuard {
    state: Arc<State>,
    tid: String,
}

impl Drop for ExportTaskGuard {
    fn drop(&mut self) {
        if let Ok(mut tasks) = self.state.tasks.lock() {
            let still_running = tasks
                .get(&self.tid)
                .map_or(false, |t| t.status == "running");
            if still_running {
                finish_task(
                    &mut tasks,
                    &self.tid,
                    "error",
                    None,
                    "导出线程异常终止",
                    None,
                    Some("导出线程意外中断或发生 panic".into()),
                );
            }
        }
    }
}

struct State {
    project: Mutex<Project>,
    tasks: Mutex<HashMap<String, Task>>,
}

fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn uuid_like() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:x}{:x}", now_nanos(), n)
}

/// UTC ISO-8601 without pulling in a date crate.
fn iso_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}+00:00")
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).unwrap()
}

fn respond_json(req: Request, value: &Value, status: u16) {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::from_data(body).with_status_code(status);
    resp.add_header(header("Content-Type", "application/json; charset=utf-8"));
    resp.add_header(header("Cache-Control", "no-store"));
    let _ = req.respond(resp);
}

fn respond_err(req: Request, msg: &str, status: u16) {
    respond_json(req, &json!({ "error": msg }), status);
}

fn respond_bytes(req: Request, data: Vec<u8>, ctype: &str) {
    let mut resp = Response::from_data(data).with_status_code(200);
    resp.add_header(header("Content-Type", ctype));
    let _ = req.respond(resp);
}

/// Absolute path without the Windows `\\?\` verbatim prefix that
/// `std::fs::canonicalize` adds (Python's `os.path.abspath` never does).
fn custom_presets_path() -> PathBuf {
    ffmpeg::clip_home_dir()
        .unwrap_or_else(|| PathBuf::from(".clip-video"))
        .join("custom_presets.json")
}

fn load_custom_presets() -> Value {
    let p = custom_presets_path();
    if let Ok(content) = std::fs::read_to_string(&p) {
        if let Ok(val) = serde_json::from_str::<Value>(&content) {
            return val;
        }
    }
    json!({})
}

fn save_custom_presets(val: &Value) -> Result<(), String> {
    let p = custom_presets_path();
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("无法创建预设目录: {e}"))?;
    }
    let s = serde_json::to_string_pretty(val).map_err(|e| e.to_string())?;
    std::fs::write(&p, s).map_err(|e| e.to_string())
}

fn clean_abs(p: &str) -> String {
    let c = std::fs::canonicalize(p)
        .map(|x| x.to_string_lossy().to_string())
        .unwrap_or_else(|_| p.to_string());
    if let Some(rest) = c.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{}", rest)
    } else if let Some(rest) = c.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        c
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (hi, lo) {
                    out.push((h * 16 + l) as u8);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn split_url(url: &str) -> (String, HashMap<String, String>) {
    let (path, query) = match url.split_once('?') {
        Some((p, q)) => (p.to_string(), q),
        None => (url.to_string(), ""),
    };
    let mut params = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        params.insert(percent_decode(k), percent_decode(v));
    }
    (path, params)
}

fn read_body(req: &mut Request) -> Value {
    let mut buf = Vec::new();
    let _ = req.as_reader().read_to_end(&mut buf);
    if buf.is_empty() {
        return Value::Null;
    }
    serde_json::from_slice(&buf).unwrap_or(Value::Null)
}

// ---------------------------------------------------------------------------
// Autosave / recovery
// ---------------------------------------------------------------------------

fn autosave_path(project: &Project, dir: &Path) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let joined = project
        .sources
        .iter()
        .map(|s| s.path.as_str())
        .collect::<Vec<_>>()
        .join("|");
    let mut h = std::collections::hash_map::DefaultHasher::new();
    joined.hash(&mut h);
    let key = format!("{:016x}", h.finish());
    dir.join(format!("{}.json", &key[..12]))
}

fn prune_autosave_dir(dir: &Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().map(|x| x == "json").unwrap_or(false))
        .map(|p| {
            let mtime = std::fs::metadata(&p)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            (mtime, p)
        })
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, old_path) in files.into_iter().skip(keep) {
        let _ = std::fs::remove_file(old_path);
    }
}

fn save_project_disk(project: &Project, dir: &Path) {
    if project.sources.is_empty() {
        return;
    }
    let payload = json!({
        "version": 2,
        "app": "light-clip-video",
        "saved_at": iso_now(),
        "project": project,
    });
    if let Err(e) = std::fs::create_dir_all(dir) {
        eprintln!("[clip-server] 无法创建自动保存目录 {}: {e}", dir.display());
        return;
    }
    let target = autosave_path(project, dir);
    let tmp = target.with_extension("tmp");
    if std::fs::write(&tmp, serde_json::to_string(&payload).unwrap_or_default()).is_ok() {
        if std::fs::rename(&tmp, &target).is_ok() {
            prune_autosave_dir(dir, MAX_AUTOSAVE_FILES);
        }
    }
}

fn recover_project(dir: &Path) -> Option<Value> {
    if !dir.is_dir() {
        return None;
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().map(|x| x == "json").unwrap_or(false))
        .collect();
    files.sort_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
    files.reverse();
    for file in files.into_iter().take(8) {
        let data: Value = match std::fs::read_to_string(&file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
        {
            Some(d) => d,
            None => continue,
        };
        let project: Project = match data
            .get("project")
            .and_then(|p| serde_json::from_value(p.clone()).ok())
        {
            Some(p) => p,
            None => continue,
        };
        if project.sources.is_empty() || project.sources.iter().any(|s| !Path::new(&s.path).is_file()) {
            continue;
        }
        let st = match preview_state(&project) {
            Ok(s) => s,
            Err(_) => continue,
        };
        return Some(json!({
            "project": project,
            "state": st,
            "saved_at": data.get("saved_at").cloned().unwrap_or(Value::Null),
            "file": file.to_string_lossy(),
        }));
    }
    None
}

// ---------------------------------------------------------------------------
// Business handlers
// ---------------------------------------------------------------------------

fn is_media_allowed(state: &State, path: &str) -> bool {
    let p = clean_abs(path);
    let project = state.project.lock().unwrap();
    project.sources.iter().any(|s| clean_abs(&s.path) == p)
}

fn update_project(
    p: Project,
    state: &State,
    autosave_dir: &Path,
) -> Result<clip_core::remap::PreviewState, String> {
    // Validate BEFORE mutating in-memory state or persisting to disk.
    let st = preview_state(&p).map_err(|e| e.to_string())?;
    *state.project.lock().unwrap() = p.clone();
    save_project_disk(&p, autosave_dir);
    Ok(st)
}

fn handle_clips_from_cues(body: &Value, state: &State) -> Result<Value, (String, u16)> {
    let source_id = body
        .get("source_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if source_id.is_empty() {
        return Err(("缺少有效的 source_id".to_string(), 400));
    }
    let mut project = state.project.lock().unwrap().clone();
    let indices: Vec<i64> = body
        .get("indices")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_i64()).collect())
        .unwrap_or_default();
    let track_id = body.get("track_id").and_then(|v| v.as_str());
    let padding_start = body.get("padding_start_ms").and_then(|v| v.as_i64()).unwrap_or(0);
    let padding_end = body.get("padding_end_ms").and_then(|v| v.as_i64()).unwrap_or(0);
    let merge_gap = body.get("merge_gap_ms").and_then(|v| v.as_i64()).unwrap_or(0);
    let id_prefix = body
        .get("id_prefix")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| uuid_like().chars().take(6).collect());
    let clips = clip_core::remap::clips_from_cue_selection(
        &project,
        &source_id,
        &indices,
        track_id,
        padding_start,
        padding_end,
        merge_gap,
        &id_prefix,
    )
    .map_err(|e| (e.to_string(), 500))?;
    if body.get("replace").and_then(|v| v.as_bool()).unwrap_or(true) {
        project.clips = clips.clone();
    } else {
        project.clips.extend(clips.clone());
    }
    let st = preview_state(&project).map_err(|e| (e.to_string(), 500))?;
    *state.project.lock().unwrap() = project.clone();
    Ok(json!({ "clips": clips, "project": project, "state": st }))
}

fn export_batch_info(project: &Project) -> (Vec<String>, String, bool) {
    let st = match preview_state(project) {
        Ok(s) => s,
        Err(_) => {
            let profile = resolve_profile(
                &project.output.profile_mode,
                &project.output.encode,
                &project.output.preset,
                project.output.embed_subtitles,
            );
            let sub_fmt = if profile.encode.subtitle_format == "vtt" { "vtt" } else { "srt" };
            return (Vec::new(), sub_fmt.to_string(), profile.embed_subtitles);
        }
    };
    let profile = resolve_profile(
        &project.output.profile_mode,
        &project.output.encode,
        &project.output.preset,
        project.output.embed_subtitles,
    );
    let sub_fmt = if profile.encode.subtitle_format == "vtt" { "vtt" } else { "srt" };
    let groups: Vec<String> = if sub_fmt == "vtt" {
        st.vtt.keys().cloned().collect()
    } else {
        st.srt.keys().cloned().collect()
    };
    (groups, sub_fmt.to_string(), profile.embed_subtitles)
}

fn export_target(body: &Value, project: &Project) -> Result<Value, String> {
    let (groups, sub_fmt, embed) = export_batch_info(project);
    let res = paths::resolve_export_target(
        project,
        body.get("output_path").and_then(|v| v.as_str()).unwrap_or(""),
        body.get("output_dir").and_then(|v| v.as_str()).unwrap_or(""),
        body.get("output_name").and_then(|v| v.as_str()).unwrap_or(""),
        body.get("overwrite").and_then(|v| v.as_bool()).unwrap_or(false),
        &groups,
        &sub_fmt,
        embed,
        &|p| Path::new(p).exists(),
    )?;
    Ok(serde_json::to_value(res).unwrap_or(Value::Null))
}

/// Auto-match subtitles next to a video: `video.srt` / `video.vtt`, plus
/// multi-language siblings like `video.zh.srt` / `video.en.vtt`.
fn find_sibling_subtitles(video_path: &str) -> Vec<(String, String)> {
    let vp = Path::new(video_path);
    let dir = match vp.parent() {
        Some(d) => d.to_path_buf(),
        None => return Vec::new(),
    };
    let stem = match vp.file_stem() {
        Some(s) => s.to_string_lossy().to_string(),
        None => return Vec::new(),
    };
    let stem_l = stem.to_lowercase();
    let mut out: Vec<(String, String)> = Vec::new();

    // Exact same-name files first.
    for ext in ["srt", "vtt"] {
        let c = dir.join(format!("{stem}.{ext}"));
        if c.is_file() {
            out.push((c.to_string_lossy().to_string(), "zh".to_string()));
        }
    }

    // `stem.<group>.srt|vtt`
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.filter_map(|e| e.ok()) {
            let name = entry.file_name().to_string_lossy().to_string();
            let lower = name.to_lowercase();
            let prefix = format!("{stem_l}.");
            if let Some(rest) = lower.strip_prefix(&prefix) {
                if !(rest.ends_with(".srt") || rest.ends_with(".vtt")) {
                    continue;
                }
                let group = rest
                    .trim_end_matches(".srt")
                    .trim_end_matches(".vtt")
                    .trim_matches('.')
                    .to_string();
                let full = entry.path().to_string_lossy().to_string();
                if !out.iter().any(|(p, _)| p.eq_ignore_ascii_case(&full)) {
                    out.push((full, if group.is_empty() { "zh".to_string() } else { group }));
                }
            }
        }
    }
    out
}

fn open_media(body: &Value, state: &Arc<State>, cfg: &ServerConfig) -> Result<Value, String> {
    let mut videos: Vec<String> = body
        .get("videos")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    if videos.is_empty() {
        if let Some(v) = body.get("video").and_then(|v| v.as_str()) {
            videos = vec![v.to_string()];
        }
    }
    if videos.is_empty() {
        return Err("请至少选择一个视频文件".into());
    }

    let has_output = body.get("output").is_some();
    let mut output: OutputCfg = body
        .get("output")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    if !has_output {
        output.profile_mode = "source".to_string();
    }
    let name = body
        .get("name")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| {
            Path::new(&videos[0])
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default()
        });

    let mut project = Project {
        name,
        sources: Vec::new(),
        tracks: Vec::new(),
        clips: Vec::new(),
        output,
        cue_edits: Vec::new(),
    };

    let skip_keyframes = body
        .get("skip_keyframes")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    for (i, raw) in videos.iter().enumerate() {
        let path = clean_abs(raw);
        if !Path::new(&path).is_file() {
            return Err(format!("视频不存在: {path}"));
        }
        let mut source = ffmpeg::probe_source(&cfg.ffprobe_bin, &path, &format!("s{}", i + 1))?;
        if !skip_keyframes {
            source.keyframes_ms = ffmpeg::list_keyframes(&cfg.ffprobe_bin, &path);
        }
        project.sources.push(source);
    }

    let mut specs: Vec<Value> = body
        .get("subtitles")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let auto = body
        .get("auto_subtitles")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if specs.is_empty() && auto {
        for source in &project.sources {
            for (path, group) in find_sibling_subtitles(&source.path) {
                let lang = group.clone();
                let label = if group == "zh" {
                    "中文".to_string()
                } else {
                    group.clone()
                };
                specs.push(json!({
                    "path": path,
                    "source_id": source.id.clone(),
                    "group_id": group,
                    "label": label,
                    "lang": lang,
                }));
            }
        }
    }

    for (i, spec) in specs.iter().enumerate() {
        let raw_path = spec.get("path").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let path = clean_abs(&raw_path);
        if !Path::new(&path).is_file() {
            return Err(format!("字幕不存在: {path}"));
        }
        // An empty source_id means "not specified" (the UI always sends a
        // real id, but API callers may send ""). Without this, the track
        // would match no clip: tracks_for_clip only picks tracks whose
        // source_id equals the clip's, so whole-film clips (track_ids empty)
        // would silently export no subtitles at all.
        let source_id = spec
            .get("source_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| {
                project
                    .sources
                    .first()
                    .map(|s| s.id.clone())
                    .unwrap_or_default()
            });
        let group = spec
            .get("group_id")
            .and_then(|v| v.as_str())
            .or_else(|| spec.get("lang").and_then(|v| v.as_str()))
            .map(String::from)
            .unwrap_or_else(|| format!("g{}", i + 1));
        let label = spec
            .get("label")
            .and_then(|v| v.as_str())
            .map(String::from)
            .unwrap_or_else(|| {
                Path::new(&path)
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default()
            });
        let lang = spec.get("lang").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let cues = read_srt_file(&path).map_err(|e| e.to_string())?;
        project.tracks.push(SubTrack {
            id: format!("t{}", i + 1),
            source_id,
            group_id: group,
            label,
            lang,
            path: Some(path),
            origin: "external".into(),
            cues,
            enabled: true,
        });
    }

    let st = preview_state(&project).map_err(|e| e.to_string())?;
    // Embedded subtitle streams in each video, so the UI can offer to
    // extract (separate) them as usable subtitle tracks for clipping.
    let mut embedded: Vec<Value> = Vec::new();
    for source in &project.sources {
        if let Ok(streams) = ffmpeg::probe_subtitle_streams(&cfg.ffprobe_bin, &source.path) {
            for s in streams {
                embedded.push(json!({
                    "source_id": source.id,
                    "index": s.index,
                    "codec": s.codec_name,
                    "language": s.language,
                    "title": s.title,
                    "text": s.codec_name.as_deref().map(clip_core::probe::subtitle_codec_is_text).unwrap_or(false),
                }));
            }
        }
    }
    *state.project.lock().unwrap() = project.clone();
    save_project_disk(&project, &cfg.autosave_dir);
    Ok(json!({ "project": project, "state": st, "embedded_subtitles": embedded }))
}

fn apply_cue_edit(body: &Value, state: &Arc<State>, cfg: &ServerConfig) -> Result<Value, String> {
    let mut project = state.project.lock().unwrap().clone();
    let action = body.get("action").and_then(|v| v.as_str()).unwrap_or("shift");
    let track_id = body
        .get("track_id")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| {
            project
                .tracks
                .first()
                .map(|t| t.id.clone())
                .unwrap_or_default()
        });
    let track_idx = project
        .tracks
        .iter()
        .position(|t| t.id == track_id)
        .ok_or("字幕轨不存在（可能尚未载入字幕）")?;
    let at = iso_now();

    let mut clamped = 0i64;
    let mut applied = 0i64;
    let mut records: Vec<clip_core::model::CueEdit> = Vec::new();

    if action == "reload" {
        let path = project.tracks[track_idx]
            .path
            .clone()
            .ok_or("源字幕文件已不存在，无法重新载入")?;
        if !Path::new(&path).is_file() {
            return Err("源字幕文件已不存在，无法重新载入".into());
        }
        project.tracks[track_idx].cues = read_srt_file(&path).map_err(|e| e.to_string())?;
        cue_ops::append_edits(&mut project, &[], "reload", &track_id, &at);
    } else {
        let source_id = project.tracks[track_idx].source_id.clone();
        let upper = project
            .source(&source_id)
            .and_then(|s| if s.duration_ms > 0 { Some(s.duration_ms) } else { None });
        let scope = body.get("scope").and_then(|v| v.as_str()).unwrap_or("cue");
        let uniform = scope == "track" || scope == "all_tracks";
        let kind = if uniform {
            "global".to_string()
        } else {
            body.get("kind").and_then(|v| v.as_str()).unwrap_or("shift").to_string()
        };
        let cues = project.tracks[track_idx].cues.clone();
        let mut indices: Vec<i64>;
        if action == "set" || action == "set_text" {
            let i = body.get("index").and_then(|v| v.as_i64()).unwrap_or(-1);
            if i < 0 || i as usize >= cues.len() {
                return Err("要设置的字幕行不存在".into());
            }
            indices = vec![i];
        } else {
            indices = body
                .get("indices")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_i64()).collect())
                .unwrap_or_default();
            if uniform {
                indices = (0..cues.len() as i64).collect();
            }
        }
        if indices.is_empty() {
            return Err("没有选中要矫正的字幕行".into());
        }

        if action == "set_text" {
            let i = indices[0];
            let lines: Vec<String> = body
                .get("lines")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(|s| s.as_str().map(|str| str.to_string())).collect())
                .unwrap_or_default();
            let mut new_cues = cues.clone();
            new_cues[i as usize].lines = lines;
            project.tracks[track_idx].cues = new_cues;
        } else if action == "set" {
            let i = indices[0];
            let start = body.get("start_ms").and_then(|v| v.as_i64()).unwrap_or(0);
            let end = body.get("end_ms").and_then(|v| v.as_i64()).unwrap_or(0);
            let (new_cues, recs, cl, ap) =
                cue_ops::set_cue_times(&cues, i, start, end, &track_id, 0, upper, &at);
            project.tracks[track_idx].cues = new_cues;
            clamped = cl;
            applied = ap;
            records = recs;
        } else {
            let mut delta = body.get("delta_ms").and_then(|v| v.as_i64()).unwrap_or(0);
            let edge = body.get("edge").and_then(|v| v.as_str()).unwrap_or("both");
            if uniform {
                delta = cue_ops::global_delta(&cues, delta, upper);
            }
            let (new_cues, recs, cl, ap) =
                cue_ops::shift_cues(&cues, &indices, delta, &track_id, edge, 0, upper, &kind, &at, false);
            project.tracks[track_idx].cues = new_cues;
            clamped = cl;
            applied = ap;
            records = recs;
            if scope == "all_tracks" {
                for ti in 0..project.tracks.len() {
                    if project.tracks[ti].id == track_id || project.tracks[ti].source_id != source_id {
                        continue;
                    }
                    let ocues = project.tracks[ti].cues.clone();
                    let oindices: Vec<i64> = (0..ocues.len() as i64).collect();
                    let otid = project.tracks[ti].id.clone();
                    let (onc, orecs, oc, _) = cue_ops::shift_cues(
                        &ocues, &oindices, delta, &otid, edge, 0, upper, "global", &at, false,
                    );
                    project.tracks[ti].cues = onc;
                    clamped += oc;
                    records.extend(orecs);
                }
            }
        }
        cue_ops::append_edits(&mut project, &records, "", "", "");
    }

    let summary = cue_ops::edit_summary(&project, &track_id);
    let st = preview_state(&project).map_err(|e| e.to_string())?;
    *state.project.lock().unwrap() = project.clone();
    save_project_disk(&project, &cfg.autosave_dir);
    Ok(json!({
        "project": project,
        "state": st,
        "records": records,
        "clamped": clamped,
        "applied_delta_ms": applied,
        "summary": summary,
        "saved_at": at,
    }))
}

fn export_subtitles(body: &Value, project: &Project) -> Result<Value, String> {
    let fmt = if body
        .get("format")
        .and_then(|v| v.as_str())
        .unwrap_or(&project.output.encode.subtitle_format)
        == "vtt"
    {
        "vtt"
    } else {
        "srt"
    };

    let (texts, segments): (HashMap<String, String>, Vec<clip_core::remap::Segment>) =
        if !project.clips.is_empty() {
            let st = preview_state(project).map_err(|e| e.to_string())?;
            let t = if fmt == "vtt" { st.vtt } else { st.srt };
            (t, st.segments)
        } else {
            let w = cue_ops::whole_subtitle_text(project);
            let mut m = HashMap::new();
            for (g, ws) in w {
                m.insert(g, if fmt == "vtt" { ws.vtt } else { ws.srt });
            }
            (m, Vec::new())
        };

    let groups: Vec<String> = texts.keys().cloned().collect();
    if groups.is_empty() {
        return Err("没有可导出的字幕轨（很可能没载入字幕）".into());
    }
    let overwrite = body.get("overwrite").and_then(|v| v.as_bool()).unwrap_or(false);
    let target = paths::resolve_export_target(
        project,
        "",
        body.get("output_dir").and_then(|v| v.as_str()).unwrap_or(""),
        body.get("output_name").and_then(|v| v.as_str()).unwrap_or(""),
        overwrite,
        &[],
        fmt,
        false,
        &|p| Path::new(p).exists(),
    )?;
    let base = Path::new(&target["path"])
        .with_extension("")
        .to_string_lossy()
        .to_string();
    let candidates: Vec<String> = if groups.len() == 1 {
        vec![format!("{base}.{fmt}")]
    } else {
        groups
            .iter()
            .map(|g| format!("{base}.{}.{fmt}", paths::safe_group(g)))
            .collect()
    };
    let mut protected: Vec<String> = project.tracks.iter().filter_map(|t| t.path.clone()).collect();
    protected.extend(paths::source_paths(project));
    let (final_paths, renamed) = paths::unique_batch_paths(
        &candidates,
        overwrite,
        &protected,
        &|p| Path::new(p).exists(),
        999,
    )?;
    if let Some(parent) = Path::new(&final_paths[0]).parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("无法创建字幕输出目录: {e}"))?;
    }
    for (g, p) in groups.iter().zip(final_paths.iter()) {
        std::fs::write(p, &texts[g]).map_err(|e| e.to_string())?;
    }

    let subtitles: HashMap<String, String> = groups
        .iter()
        .cloned()
        .zip(final_paths.iter().cloned())
        .collect();
    Ok(json!({
        "subtitles": subtitles,
        "dir": Path::new(&final_paths[0]).parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default(),
        "format": fmt,
        "renamed_from": renamed,
        "count": final_paths.len(),
        "remapped": !project.clips.is_empty(),
        "default_path": target["default_path"],
        "segments": segments,
    }))
}

/// Extract one embedded subtitle stream from a registered video and register
/// it as a usable subtitle track (origin "embedded"). The extracted SRT is
/// stored under `<autosave>/extracted/` so it survives restarts; the source
/// video is never modified. If the same stream was already extracted, the
/// existing track is returned instead of duplicating it.
fn extract_embedded_subtitle(body: &Value, state: &Arc<State>, cfg: &Arc<ServerConfig>) -> Result<Value, String> {
    let mut project = state.project.lock().unwrap().clone();
    let raw_path = body.get("path").and_then(|v| v.as_str()).unwrap_or("");
    let path = clean_abs(raw_path);
    let stream_index = body.get("stream_index").and_then(|v| v.as_i64()).unwrap_or(-1);
    if stream_index < 0 {
        return Err("请指定要提取的内嵌字幕流".into());
    }
    let source = project
        .sources
        .iter()
        .find(|s| s.path == path)
        .or_else(|| {
            body.get("source_id")
                .and_then(|v| v.as_str())
                .and_then(|id| project.sources.iter().find(|s| s.id == id))
        })
        .cloned()
        .ok_or_else(|| "未登记的媒体文件".to_string())?;
    let streams = ffmpeg::probe_subtitle_streams(&cfg.ffprobe_bin, &source.path)?;
    let stream = streams
        .iter()
        .find(|s| s.index == stream_index)
        .ok_or_else(|| format!("视频里没有编号为 {stream_index} 的内嵌字幕流"))?;
    let codec = stream.codec_name.clone().unwrap_or_default();
    let lang = stream.language.clone().unwrap_or_default();
    let title = stream.title.clone().unwrap_or_default();
    let stem = Path::new(&source.path)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "video".to_string());
    let out_path = cfg
        .autosave_dir
        .join("extracted")
        .join(format!("{stem}_{stream_index}.srt"));
    let out_str = out_path.to_string_lossy().to_string();
    if let Some(existing) = project.tracks.iter().find(|t| t.path.as_deref() == Some(out_str.as_str())) {
        let track_id = existing.id.clone();
        let st = preview_state(&project).map_err(|e| e.to_string())?;
        return Ok(json!({ "project": project, "state": st, "track_id": track_id, "path": out_str, "reused": true }));
    }
    ffmpeg::extract_subtitle(&cfg.ffmpeg_bin, &source.path, stream_index, &codec, &out_path)?;
    let cues = read_srt_file(&out_str).map_err(|e| e.to_string())?;
    if cues.is_empty() {
        return Err("该内嵌字幕没有可提取的字幕内容".into());
    }
    let next_id = project
        .tracks
        .iter()
        .filter_map(|t| t.id.strip_prefix('t').and_then(|n| n.parse::<i64>().ok()))
        .max()
        .unwrap_or(0)
        + 1;
    let group = if lang.is_empty() { "embedded".to_string() } else { lang.clone() };
    let label = if !title.is_empty() {
        title.clone()
    } else if !lang.is_empty() {
        format!("内嵌字幕 · {lang}")
    } else {
        format!("内嵌字幕 #{stream_index}")
    };
    let track_id = format!("t{next_id}");
    project.tracks.push(SubTrack {
        id: track_id.clone(),
        source_id: source.id.clone(),
        group_id: group,
        label,
        lang,
        path: Some(out_str.clone()),
        origin: "embedded".into(),
        cues,
        enabled: true,
    });
    let st = preview_state(&project).map_err(|e| e.to_string())?;
    *state.project.lock().unwrap() = project.clone();
    save_project_disk(&project, &cfg.autosave_dir);
    Ok(json!({ "project": project, "state": st, "track_id": track_id, "path": out_str, "reused": false }))
}

/// The exact raw argument string passed to `explorer.exe` on Windows.
///
/// A path with spaces MUST be quoted: the old code passed a single
/// unquoted `/select,<path>` argument, and Explorer then failed to resolve
/// the target and silently fell back to opening the Documents folder
/// (reproduced in the user's interactive session on ybf2 with the real
/// export path `E:\...\The.Office.US.S06E01.1080p.NF.WEB.x264-MRSK_剪辑.mp4`,
/// whose parent folder contains spaces). The quoted form
/// `explorer.exe /select,"<path>"` opens the exact folder with the file
/// selected, and `explorer.exe "<dir>"` opens the exact folder; both were
/// verified the same way. The string is passed verbatim via `raw_arg` so
/// Rust's own argument quoting cannot change it.
fn explorer_args(is_file: bool, target: &str) -> Result<String, String> {
    if target.contains('"') {
        return Err(format!("路径中含有非法字符: {target}"));
    }
    let mut clean = target.replace('/', "\\");
    while clean.ends_with('\\') && clean.len() > 3 {
        clean.pop();
    }
    if is_file {
        Ok(format!("/select,\"{clean}\""))
    } else {
        Ok(format!("\"{clean}\""))
    }
}

fn reveal_path(path: &str, dry_run: bool) -> Result<Value, String> {
    let target = clean_abs(path);
    let is_file = Path::new(&target).is_file();
    let is_dir = Path::new(&target).is_dir();
    if !is_file && !is_dir {
        return Err(format!("路径不存在: {target}"));
    }
    if dry_run {
        return Ok(json!({ "ok": true, "opened": target, "dry_run": true }));
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let args = explorer_args(is_file, &target)?;
        // Never fall back to another folder: if explorer cannot be started,
        // report the failure with the expected path instead of opening
        // Documents / home / This PC.
        std::process::Command::new("explorer")
            .raw_arg(args)
            .spawn()
            .map_err(|e| format!("无法打开文件管理器（目标: {target}）: {e}"))?;
    }
    #[cfg(not(windows))]
    {
        let dir = if is_file {
            Path::new(&target).parent().unwrap_or(Path::new("/")).to_string_lossy().to_string()
        } else {
            target.clone()
        };
        std::process::Command::new("xdg-open")
            .arg(dir)
            .spawn()
            .map_err(|e| format!("无法打开文件管理器（目标: {target}）: {e}"))?;
    }
    Ok(json!({ "ok": true, "opened": target }))
}

/// Walk up to the closest directory that actually exists.
///
/// The folder picker used to open on `default_dir` (`<片名>_剪辑`), which is
/// only created AT EXPORT TIME. `browse()` then returned 500 and the dialog
/// opened empty with a "浏览失败" toast. Falling back to the nearest existing
/// ancestor keeps the picker usable in that very common case.
fn nearest_existing_dir(p: &str) -> Option<String> {
    if p.trim().is_empty() {
        return None;
    }
    let mut cur = PathBuf::from(p);
    loop {
        if cur.is_dir() {
            return Some(clean_abs(&cur.to_string_lossy()));
        }
        if !cur.pop() {
            return None;
        }
    }
}

fn valid_dir_name(name: &str) -> bool {
    if name.is_empty() || name.chars().any(|c| "\\/:*?\"<>|".contains(c)) {
        return false;
    }
    // "." / "..", trailing dots or spaces are all rejected by Windows.
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || name.ends_with(' ')
        || name.ends_with('.')
    {
        return false;
    }
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    !RESERVED.contains(&stem.as_str())
}

fn mkdir(body: &Value) -> Result<Value, String> {
    let parent = body.get("parent").and_then(|v| v.as_str()).unwrap_or("");
    if parent.trim().is_empty() {
        return Err("请先进入一个盘符或文件夹，再新建子文件夹".into());
    }
    let parent_abs = clean_abs(parent);
    if !Path::new(&parent_abs).is_dir() {
        return Err(format!("父目录不存在: {parent_abs}"));
    }
    let name = body.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if !valid_dir_name(&name) {
        return Err("文件夹名称为空、含非法字符，或是系统保留名（如 CON / .. / 尾部空格）".into());
    }
    let created = Path::new(&parent_abs).join(&name);
    std::fs::create_dir_all(&created).map_err(|e| e.to_string())?;
    Ok(json!({ "path": created.to_string_lossy() }))
}

fn browse(directory: &str, kind: &str) -> Result<Value, String> {
    if directory.is_empty() {
        let mut entries = Vec::new();
        for c in b'A'..=b'Z' {
            let d = format!("{}:\\", c as char);
            if Path::new(&d).exists() {
                entries.push(json!({ "name": d, "path": d, "is_dir": true, "size": 0 }));
            }
        }
        return Ok(json!({ "path": "", "parent": Value::Null, "entries": entries, "notice": "" }));
    }
    let requested = clean_abs(directory);
    let mut notice = String::new();
    let dir_abs = if Path::new(&requested).is_dir() {
        requested.clone()
    } else {
        match nearest_existing_dir(&requested) {
            Some(p) => {
                notice = format!("「{}」尚不存在，已定位到最近存在的上级文件夹。", requested);
                p
            }
            None => return Err(format!("目录不存在，且找不到有效的上级文件夹: {requested}")),
        }
    };
    let stripped = dir_abs.trim_end_matches(['\\', '/']);
    let parent_raw = Path::new(stripped)
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let parent = if !parent_raw.is_empty() && parent_raw != stripped {
        format!("{}{}", parent_raw, std::path::MAIN_SEPARATOR)
    } else {
        String::new()
    };

    let mut entries = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir_abs) {
        let mut names: Vec<(bool, String, PathBuf)> = rd
            .filter_map(|e| e.ok())
            .map(|e| {
                let p = e.path();
                let is_dir = p.is_dir();
                (is_dir, e.file_name().to_string_lossy().to_string(), p)
            })
            .collect();
        names.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.to_lowercase().cmp(&b.1.to_lowercase())));
        for (is_dir, name, full) in names {
            if name.starts_with('.') {
                continue;
            }
            let ext = full
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
                .unwrap_or_default();
            if kind == "dir" {
                if !is_dir {
                    continue;
                }
            } else if !is_dir {
                let allowed: &[&str] = match kind {
                    "video" => VIDEO_EXT,
                    "sub" => SUB_EXT,
                    _ => &[
                        ".mp4", ".mkv", ".mov", ".avi", ".webm", ".m4v", ".ts", ".flv", ".wmv",
                        ".srt", ".vtt", ".ass", ".ssa",
                    ],
                };
                if !allowed.contains(&ext.as_str()) {
                    continue;
                }
            }
            let size = if is_dir {
                0
            } else {
                std::fs::metadata(&full).map(|m| m.len() as i64).unwrap_or(0)
            };
            entries.push(json!({ "name": name, "path": full.to_string_lossy(), "is_dir": is_dir, "size": size }));
        }
    }
    Ok(json!({ "path": dir_abs, "parent": parent, "entries": entries, "notice": notice }))
}

fn parse_mode(s: &str) -> ExportMode {
    if s == "lossless" {
        ExportMode::Lossless
    } else {
        ExportMode::Precise
    }
}

fn mode_str(m: &ExportMode) -> &'static str {
    match m {
        ExportMode::Lossless => "lossless",
        ExportMode::Precise => "precise",
    }
}

fn check_params(body: &Value, state: &Arc<State>, cfg: &ServerConfig) -> Result<Value, String> {
    let encode_cfg: EncodeCfg = body
        .get("encode")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let project = state.project.lock().unwrap().clone();
    let src = project.sources.first().ok_or("尚未载入视频")?;
    if !Path::new(&src.path).is_file() {
        return Err("尚未载入视频".into());
    }
    let info = ffmpeg::probe_encode_params(&cfg.ffprobe_bin, &src.path)?;
    let total_ms = body.get("total_ms").and_then(|v| v.as_i64()).unwrap_or(0);
    let mode = body
        .get("mode")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| mode_str(&project.output.mode).to_string());
    let clip_count = project.clips.len() as i64;
    let msb = body
        .get("match_source_bitrate")
        .and_then(|v| v.as_bool())
        .unwrap_or(project.output.match_source_bitrate);
    let pm = body
        .get("profile_mode")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| project.output.profile_mode.clone());
    let eval = clip_core::checks::evaluate_encode(
        &info,
        &encode_cfg,
        total_ms,
        &parse_mode(&mode),
        clip_count,
        msb,
        &pm,
    );
    Ok(serde_json::to_value(eval).unwrap_or(Value::Null))
}

fn start_export(body: &Value, state: &Arc<State>, cfg: &Arc<ServerConfig>) -> Result<Value, String> {
    let project = state.project.lock().unwrap().clone();
    {
        let tasks = state.tasks.lock().unwrap();
        if tasks.values().any(|t| t.status == "running") {
            return Err("已有导出任务在进行中".into());
        }
    }
    let target = export_target(body, &project)?;
    let output_path = target.get("path").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let dir = target.get("dir").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if !dir.is_empty() {
        std::fs::create_dir_all(&dir).map_err(|e| format!("无法创建导出目录: {e}"))?;
    }

    let task_id = uuid_like();
    let task = Task {
        status: "running".into(),
        percent: 0,
        message: "准备中".into(),
        result: None,
        error: None,
        finished_seq: None,
    };
    state.tasks.lock().unwrap().insert(task_id.clone(), task);

    let state2 = Arc::clone(state);
    let ffmpeg = cfg.ffmpeg_bin.clone();
    let ffprobe = cfg.ffprobe_bin.clone();
    let out = output_path.clone();
    let tid = task_id.clone();
    let target_for_thread = target.clone();
    thread::spawn(move || {
        let _guard = ExportTaskGuard {
            state: Arc::clone(&state2),
            tid: tid.clone(),
        };
        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let st_prog = Arc::clone(&state2);
            let tid_prog = tid.clone();
            let on_progress = move |pct: i64, msg: &str| {
                if let Some(t) = st_prog.tasks.lock().unwrap().get_mut(&tid_prog) {
                    t.percent = t.percent.max(pct.min(99));
                    t.message = msg.to_string();
                }
            };
            ffmpeg::execute_export(&project, &out, &ffmpeg, &ffprobe, &on_progress)
        }));
        let mut tasks = state2.tasks.lock().unwrap();
        match panic_res {
            Ok(Ok(mut result)) => {
                if let Value::Object(map) = &mut result {
                    map.insert(
                        "renamed_from".into(),
                        target_for_thread.get("renamed_from").cloned().unwrap_or(Value::Null),
                    );
                    map.insert(
                        "default_path".into(),
                        target_for_thread.get("default_path").cloned().unwrap_or(Value::Null),
                    );
                }
                finish_task(
                    &mut tasks,
                    &tid,
                    "done",
                    Some(100),
                    "导出完成",
                    Some(result),
                    None,
                );
            }
            Ok(Err(e)) => {
                if ffmpeg::is_cancelled_error(&e) || ffmpeg::is_abort_requested() {
                    finish_task(
                        &mut tasks,
                        &tid,
                        "cancelled",
                        None,
                        "已取消",
                        None,
                        Some("导出已取消".into()),
                    );
                } else {
                    finish_task(
                        &mut tasks,
                        &tid,
                        "error",
                        None,
                        "导出失败",
                        None,
                        Some(e),
                    );
                }
            }
            Err(payload) => {
                let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                    (*s).to_string()
                } else if let Some(s) = payload.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "未知 panic".to_string()
                };
                finish_task(
                    &mut tasks,
                    &tid,
                    "error",
                    None,
                    "导出线程异常终止",
                    None,
                    Some(format!("导出线程 panic: {msg}")),
                );
            }
        }
    });

    Ok(json!({
        "task_id": task_id,
        "output_path": output_path,
        "renamed_from": target.get("renamed_from").cloned().unwrap_or(Value::Null),
    }))
}

// ---------------------------------------------------------------------------
// Static file / media serving
// ---------------------------------------------------------------------------

fn serve_static(req: Request, web_dir: &Path, name: &str) {
    // Path-traversal guard: only plain relative paths inside web_dir (the Vite
    // build output) may be served. Anything else is a 404, never a file read.
    if name.contains("..") || name.contains('\\') || name.starts_with('/') {
        respond_err(req, name, 404);
        return;
    }
    let path = web_dir.join(name);
    // Defense in depth: canonicalize and require the result to stay under
    // web_dir even if a symlink is involved.
    if let (Ok(base), Ok(canon)) = (web_dir.canonicalize(), path.canonicalize()) {
        if !canon.starts_with(&base) {
            respond_err(req, name, 404);
            return;
        }
    }
    match std::fs::read(&path) {
        Ok(data) => {
            let ctype = match path.extension().and_then(|e| e.to_str()) {
                Some("html") => "text/html; charset=utf-8",
                Some("js") => "application/javascript; charset=utf-8",
                Some("css") => "text/css; charset=utf-8",
                Some("json") => "application/json; charset=utf-8",
                Some("svg") => "image/svg+xml",
                Some("png") => "image/png",
                Some("ico") => "image/x-icon",
                Some("woff") => "font/woff",
                Some("woff2") => "font/woff2",
                _ => "application/octet-stream",
            };
            let mut resp = Response::from_data(data).with_status_code(200);
            resp.add_header(header("Content-Type", ctype));
            resp.add_header(header("Cache-Control", "no-store"));
            let _ = req.respond(resp);
        }
        Err(_) => respond_err(req, name, 404),
    }
}

fn serve_media(mut req: Request, path: &Path, ctype: &str) {
    let size = match std::fs::metadata(path) {
        Ok(m) => m.len() as i64,
        Err(_) => {
            respond_err(req, "not found", 404);
            return;
        }
    };
    let mut start = 0i64;
    let mut end = size - 1;
    let mut status = 200u16;
    if let Some(h) = req
        .headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("range"))
    {
        let val = h.value.as_str().to_string();
        if let Some(inner) = val.strip_prefix("bytes=") {
            let parts: Vec<&str> = inner.split('-').collect();
            if parts.len() == 2 {
                if !parts[0].is_empty() {
                    start = parts[0].parse().unwrap_or(0);
                }
                if !parts[1].is_empty() {
                    end = parts[1].parse::<i64>().unwrap_or(size - 1).min(size - 1);
                }
                status = 206;
                if start >= size {
                    let mut resp = Response::empty(416);
                    resp.add_header(header("Content-Range", &format!("bytes */{size}")));
                    let _ = req.respond(resp);
                    return;
                }
            }
        }
    }
    let len = (end - start + 1).max(0) as u64;
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => {
            respond_err(req, "not found", 404);
            return;
        }
    };
    let _ = file.seek(SeekFrom::Start(start as u64));
    let reader = file.take(len);
    let mut resp = Response::new(status.into(), vec![], Box::new(reader), Some(len as usize), None);
    resp.add_header(header("Content-Type", ctype));
    resp.add_header(header("Accept-Ranges", "bytes"));
    if status == 206 {
        resp.add_header(header("Content-Range", &format!("bytes {start}-{end}/{size}")));
    }
    resp.add_header(header("Cache-Control", "no-store"));
    let _ = req.respond(resp);
}

fn media_ctype(path: &str) -> &'static str {
    match Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .as_deref()
    {
        Some("mp4") | Some("m4v") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mkv") => "video/x-matroska",
        Some("mov") => "video/quicktime",
        Some("ts") => "video/mp2t",
        _ => "video/mp4",
    }
}

// ---------------------------------------------------------------------------
// Routing
// ---------------------------------------------------------------------------

fn route_get(req: Request, route: &str, q: &HashMap<String, String>, state: &Arc<State>, cfg: &Arc<ServerConfig>) {
    let get = |k: &str| q.get(k).map(|s| s.as_str()).unwrap_or("");

    match route {
        // Vite build output (web/dist): index.html plus hashed /assets/* files.
        "/" | "/index.html" => serve_static(req, &cfg.web_dir, "index.html"),
        r if r.starts_with("/assets/") => {
            serve_static(req, &cfg.web_dir, r.trim_start_matches('/'))
        }
        "/api/project" => {
            let project = state.project.lock().unwrap().clone();
            match preview_state(&project) {
                Ok(st) => respond_json(req, &json!({ "project": project, "state": st }), 200),
                Err(e) => respond_err(req, &e.to_string(), 500),
            }
        }
        "/api/project/recover" => match recover_project(&cfg.autosave_dir) {
            Some(v) => respond_json(req, &v, 200),
            None => respond_json(req, &json!({ "project": Value::Null }), 200),
        },
        "/api/browse" => match browse(get("dir"), if get("kind").is_empty() { "all" } else { get("kind") }) {
            Ok(v) => respond_json(req, &v, 200),
            Err(e) => respond_err(req, &e, 500),
        },
        "/api/config" => respond_json(
            req,
            &json!({
                "ffmpeg": cfg.ffmpeg_bin.to_string_lossy(),
                "ffprobe": cfg.ffprobe_bin.to_string_lossy(),
                "outdir": cfg.out_dir.to_string_lossy(),
                "cwd": std::env::current_dir().map(|p| p.to_string_lossy().to_string()).unwrap_or_default(),
            }),
            200,
        ),
        "/api/profiles" => respond_json(req, &json!({ "profiles": profile_catalog() }), 200),
        "/api/tier-presets" => respond_json(
            req,
            &json!({
                "settings": current_tier_settings(),
                "default": TierSettings::default(),
                "path": default_tier_presets_path().to_string_lossy(),
            }),
            200,
        ),
        "/api/custom-presets" => respond_json(
            req,
            &json!({
                "presets": load_custom_presets(),
                "path": custom_presets_path().to_string_lossy(),
            }),
            200,
        ),
        "/api/export/default" => {
            let project = state.project.lock().unwrap().clone();
            if project.sources.is_empty() {
                respond_err(req, "尚未载入视频", 400);
                return;
            }
            let body = json!({
                "output_dir": get("dir"),
                "output_name": get("name"),
                "overwrite": matches!(get("overwrite"), "1" | "true" | "True"),
            });
            match export_target(&body, &project) {
                Ok(v) => respond_json(req, &v, 200),
                Err(e) => respond_err(req, &e, 500),
            }
        }
        "/api/encode-params" => {
            let path = get("path");
            if path.is_empty() || !is_media_allowed(state, path) || !Path::new(path).is_file() {
                respond_err(req, "未登记的媒体文件", 403);
                return;
            }
            match ffmpeg::probe_encode_params(&cfg.ffprobe_bin, path) {
                Ok(info) => respond_json(req, &serde_json::to_value(info).unwrap_or(Value::Null), 200),
                Err(e) => respond_err(req, &e, 500),
            }
        }
        "/api/subtitles/embedded" => {
            let path = get("path");
            if path.is_empty() || !is_media_allowed(state, path) || !Path::new(path).is_file() {
                respond_err(req, "未登记的媒体文件", 403);
                return;
            }
            match ffmpeg::probe_subtitle_streams(&cfg.ffprobe_bin, path) {
                Ok(streams) => respond_json(
                    req,
                    &json!({
                        "streams": streams.iter().map(|s| json!({
                            "index": s.index,
                            "codec": s.codec_name,
                            "language": s.language,
                            "title": s.title,
                            "text": s.codec_name.as_deref().map(clip_core::probe::subtitle_codec_is_text).unwrap_or(false),
                        })).collect::<Vec<_>>(),
                    }),
                    200,
                ),
                Err(e) => respond_err(req, &e, 500),
            }
        }
        "/api/export/status" => {
            let id = get("id");
            let tasks = state.tasks.lock().unwrap();
            match tasks.get(id) {
                Some(t) => respond_json(
                    req,
                    &json!({
                        "status": t.status,
                        "percent": t.percent,
                        "message": t.message,
                        "result": t.result,
                        "error": t.error,
                    }),
                    200,
                ),
                None => respond_err(req, "未知任务", 404),
            }
        }
        "/api/media" => {
            let path = get("path").to_string();
            if path.is_empty() || !is_media_allowed(state, &path) || !Path::new(&path).is_file() {
                respond_err(req, "未登记的媒体文件", 403);
                return;
            }
            let ct = media_ctype(&path);
            serve_media(req, Path::new(&path), ct);
        }
        "/api/thumb" => {
            let path = get("path").to_string();
            let t: f64 = get("t").parse().unwrap_or(0.0);
            if !is_media_allowed(state, &path) {
                respond_err(req, "未登记的媒体文件", 403);
                return;
            }
            match ffmpeg::thumb_jpeg(&cfg.ffmpeg_bin, &path, t) {
                Some(data) => respond_bytes(req, data, "image/jpeg"),
                None => respond_err(req, "thumbnail failed", 500),
            }
        }
        "/api/waveform" => {
            let path = get("path").to_string();
            if !is_media_allowed(state, &path) {
                respond_err(req, "未登记的媒体文件", 403);
                return;
            }
            match ffmpeg::waveform_png(&cfg.ffmpeg_bin, &path) {
                Some(data) => respond_bytes(req, data, "image/png"),
                None => respond_err(req, "waveform failed", 500),
            }
        }
        // No favicon is shipped; answer 204 so browsers don't log a 404.
        "/favicon.ico" => {
            let _ = req.respond(Response::empty(204));
        }
        _ => respond_err(req, &format!("未知路由 {route}"), 404),
    }
}

fn route_post(mut req: Request, route: &str, state: &Arc<State>, cfg: &Arc<ServerConfig>) {
    let body = read_body(&mut req);
    match route {
        "/api/open" => match open_media(&body, state, cfg) {
            Ok(v) => respond_json(req, &v, 200),
            Err(e) => respond_err(req, &e, 500),
        },
        "/api/project" => {
            let project: Option<Project> = body
                .get("project")
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            match project {
                Some(p) => match update_project(p, state, &cfg.autosave_dir) {
                    Ok(st) => respond_json(req, &json!({ "state": st }), 200),
                    Err(e) => respond_err(req, &e, 500),
                },
                None => respond_err(req, "无效的工程数据", 500),
            }
        }
        "/api/cues/shift" => match apply_cue_edit(&body, state, cfg) {
            Ok(v) => respond_json(req, &v, 200),
            Err(e) => respond_err(req, &e, 500),
        },
        "/api/export-subtitles" => {
            let project = state.project.lock().unwrap().clone();
            match export_subtitles(&body, &project) {
                Ok(v) => respond_json(req, &v, 200),
                Err(e) => respond_err(req, &e, 500),
            }
        }
        "/api/subtitles/extract" => match extract_embedded_subtitle(&body, state, cfg) {
            Ok(v) => respond_json(req, &v, 200),
            Err(e) => respond_err(req, &e, 500),
        },
        "/api/project/load" => {
            let project: Option<Project> = body
                .get("project")
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            match project {
                Some(p) => {
                    if p.sources.is_empty() {
                        respond_err(req, "工程里没有源视频", 500);
                        return;
                    }
                    let missing: Vec<String> = p
                        .sources
                        .iter()
                        .filter(|s| !Path::new(&s.path).is_file())
                        .map(|s| s.path.clone())
                        .collect();
                    if !missing.is_empty() {
                        respond_err(req, &format!("工程引用的视频已不存在：{}", missing.join("、")), 500);
                        return;
                    }
                    *state.project.lock().unwrap() = p.clone();
                    match preview_state(&p) {
                        Ok(st) => respond_json(req, &json!({ "project": p, "state": st }), 200),
                        Err(e) => respond_err(req, &e.to_string(), 500),
                    }
                }
                None => respond_err(req, "无效的工程数据", 500),
            }
        }
        "/api/preview" => {
            let project: Option<Project> = body
                .get("project")
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            match project {
                Some(p) => match preview_state(&p) {
                    Ok(st) => respond_json(req, &json!({ "state": st }), 200),
                    Err(e) => respond_err(req, &e.to_string(), 500),
                },
                None => respond_err(req, "无效的工程数据", 500),
            }
        }
        "/api/tier-presets" => {
            match serde_json::from_value::<TierSettings>(body.clone()) {
                Ok(new_settings) => {
                    match update_global_tier_settings(new_settings) {
                        Ok(()) => respond_json(req, &json!({ "ok": true, "settings": current_tier_settings() }), 200),
                        Err(e) => respond_err(req, &format!("保存预设配置失败: {e}"), 500),
                    }
                }
                Err(e) => respond_err(req, &format!("无效的预设数据: {e}"), 400),
            }
        }
        "/api/tier-presets/reset" => {
            match update_global_tier_settings(TierSettings::default()) {
                Ok(()) => respond_json(req, &json!({ "ok": true, "settings": current_tier_settings() }), 200),
                Err(e) => respond_err(req, &format!("重置预设配置失败: {e}"), 500),
            }
        }
        "/api/custom-presets" => {
            let presets = body.get("presets").unwrap_or(&body);
            match save_custom_presets(presets) {
                Ok(()) => respond_json(req, &json!({ "ok": true, "presets": load_custom_presets() }), 200),
                Err(e) => respond_err(req, &format!("保存自定义预设失败: {e}"), 500),
            }
        }
        "/api/export/abort" => {
            crate::ffmpeg::abort_active_export();
            respond_json(req, &json!({ "ok": true }), 200);
        }
        "/api/check-params" => match check_params(&body, state, cfg) {
            Ok(v) => respond_json(req, &v, 200),
            Err(e) => respond_err(req, &e, 500),
        },
        "/api/snap" => {
            let project = state.project.lock().unwrap().clone();
            let source_id = body.get("source_id").and_then(|v| v.as_str()).unwrap_or("");
            let ms = body.get("ms").and_then(|v| v.as_i64()).unwrap_or(0);
            let tol = body.get("tolerance_ms").and_then(|v| v.as_i64()).unwrap_or(500);
            let b = clip_core::remap::snap_to_cue(&project, source_id, ms, tol);
            respond_json(req, &json!({ "boundary": b }), 200);
        }
        "/api/clips/from-cues" => match handle_clips_from_cues(&body, state) {
            Ok(v) => respond_json(req, &v, 200),
            Err((e, status)) => respond_err(req, &e, status),
        },
        "/api/export" => match start_export(&body, state, cfg) {
            Ok(v) => respond_json(req, &v, 200),
            Err(e) => respond_err(req, &e, 500),
        },
        "/api/reveal" => {
            let path = body.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let dry = body.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false);
            match reveal_path(path, dry) {
                Ok(v) => respond_json(req, &v, 200),
                Err(e) => respond_err(req, &e, 500),
            }
        }
        "/api/mkdir" => match mkdir(&body) {
            Ok(v) => respond_json(req, &v, 200),
            Err(e) => respond_err(req, &e, 500),
        },
        _ => respond_err(req, &format!("未知路由 {route}"), 404),
    }
}

fn handle(mut req: Request, state: &Arc<State>, cfg: &Arc<ServerConfig>) {
    let method = req.method().clone();
    let url = req.url().to_string();
    let (route, query) = split_url(&url);
    match method {
        Method::Get => route_get(req, &route, &query, state, cfg),
        Method::Post => route_post(req, &route, state, cfg),
        _ => {
            let _ = req.respond(Response::empty(405));
        }
    }
}

/// Bind a fresh listener and serve. Intended to be spawned on a background thread.
pub fn run(cfg: ServerConfig) -> std::io::Result<()> {
    let listener = std::net::TcpListener::bind(format!("{}:{}", cfg.host, cfg.port))?;
    run_with_listener(listener, cfg)
}

/// Serve on an already-bound listener (used by the Tauri app so it can pick the
/// port up front and point the webview at it without a race).
pub fn run_with_listener(listener: std::net::TcpListener, cfg: ServerConfig) -> std::io::Result<()> {
    let server = Server::from_listener(listener, None)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;
    let state = Arc::new(State {
        project: Mutex::new(Project::default()),
        tasks: Mutex::new(HashMap::new()),
    });
    let cfg = Arc::new(cfg);

    loop {
        match server.recv() {
            Ok(req) => {
                let state = Arc::clone(&state);
                let cfg = Arc::clone(&cfg);
                thread::spawn(move || handle(req, &state, &cfg));
            }
            Err(_) => {
                // Transient accept error (closed probe connection, etc.).
                thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reveal_file_with_spaces_and_chinese_is_quoted() {
        // dd's real export path: parent folder contains spaces, file name Chinese.
        let args = explorer_args(
            true,
            r"E:\BaiduNetdiskDownload\The.Office.US.S06.Season.6.Complete.1080p.NF.WEB.x264-maximersk [mrsktv]\The.Office.US.S06E01.1080p.NF.WEB.x264-MRSK_剪辑\The.Office.US.S06E01.1080p.NF.WEB.x264-MRSK_剪辑.mp4",
        )
        .unwrap();
        assert_eq!(
            args,
            r#"/select,"E:\BaiduNetdiskDownload\The.Office.US.S06.Season.6.Complete.1080p.NF.WEB.x264-maximersk [mrsktv]\The.Office.US.S06E01.1080p.NF.WEB.x264-MRSK_剪辑\The.Office.US.S06E01.1080p.NF.WEB.x264-MRSK_剪辑.mp4""#
        );
    }

    #[test]
    fn reveal_file_without_spaces_is_quoted_too() {
        assert_eq!(
            explorer_args(true, r"C:\test\nospace\video.mp4").unwrap(),
            r#"/select,"C:\test\nospace\video.mp4""#
        );
    }

    #[test]
    fn reveal_directory_with_spaces_is_quoted() {
        assert_eq!(
            explorer_args(false, r"C:\Users\ybf2\reveal-test\with space").unwrap(),
            r#""C:\Users\ybf2\reveal-test\with space""#
        );
    }

    #[test]
    fn reveal_file_with_forward_slashes_is_normalized() {
        assert_eq!(
            explorer_args(true, "C:/test/nospace/video.mp4").unwrap(),
            r#"/select,"C:\test\nospace\video.mp4""#
        );
    }

    #[test]
    fn reveal_directory_with_trailing_slash_is_stripped() {
        assert_eq!(
            explorer_args(false, r"C:\test\folder\").unwrap(),
            r#""C:\test\folder""#
        );
        assert_eq!(
            explorer_args(false, "C:/test/folder/").unwrap(),
            r#""C:\test\folder""#
        );
    }

    #[test]
    fn reveal_path_with_quote_is_rejected_not_fallback() {
        assert!(explorer_args(true, "C:\\bad\"path\\video.mp4").is_err());
    }

    #[test]
    fn dir_name_rejects_bad_windows_names() {
        assert!(valid_dir_name("剪辑"));
        assert!(valid_dir_name("my folder 2"));
        assert!(!valid_dir_name(""));
        assert!(!valid_dir_name("."));
        assert!(!valid_dir_name(".."));
        assert!(!valid_dir_name("a/b"));
        assert!(!valid_dir_name("a:b"));
        assert!(!valid_dir_name("CON"));
        assert!(!valid_dir_name("com1.txt"));
        assert!(!valid_dir_name("name "));
        assert!(!valid_dir_name("name."));
    }

    #[test]
    fn browse_falls_back_to_nearest_existing_ancestor() {
        // This is the exact shape of the default export folder: it does not
        // exist until the export actually runs.
        let base = std::env::temp_dir().join(format!("clipvideo_browse_{}", std::process::id()));
        let existing = base.join("exists");
        std::fs::create_dir_all(&existing).unwrap();
        let missing = existing.join("new_folder").join("deeper");
        let expected = clean_abs(&existing.to_string_lossy());
        assert_eq!(nearest_existing_dir(&missing.to_string_lossy()), Some(expected.clone()));
        let r = browse(&missing.to_string_lossy(), "dir").unwrap();
        assert_eq!(r["path"].as_str(), Some(expected.as_str()));
        assert!(r["notice"].as_str().unwrap_or("").contains("尚不存在"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn mkdir_without_parent_has_a_helpful_error() {
        let err = mkdir(&json!({ "parent": "", "name": "剪辑" })).unwrap_err();
        assert!(err.contains("请先进入"));
    }

    #[test]
    fn clips_from_cues_rejects_empty_source_id_with_400() {
        let state = State {
            project: Mutex::new(Project::default()),
            tasks: Mutex::new(HashMap::new()),
        };
        let (msg, code) = handle_clips_from_cues(&json!({ "indices": [0] }), &state).unwrap_err();
        assert_eq!(code, 400);
        assert!(msg.contains("source_id"));

        let (_, code2) =
            handle_clips_from_cues(&json!({ "source_id": "   ", "indices": [0] }), &state)
                .unwrap_err();
        assert_eq!(code2, 400);
    }

    #[test]
    fn update_project_rejects_invalid_clip_without_mutating_state() {
        let mut initial = Project::default();
        initial.name = "original".into();
        let state = State {
            project: Mutex::new(initial.clone()),
            tasks: Mutex::new(HashMap::new()),
        };
        let dir = std::env::temp_dir().join(format!("clipvideo_updproj_{}", std::process::id()));
        let mut invalid = Project::default();
        invalid.name = "bad".into();
        invalid.clips.push(clip_core::model::Clip {
            id: "bad_clip".into(),
            source_id: "nonexistent".into(),
            start: clip_core::model::Boundary::at_time(0, 0),
            end: clip_core::model::Boundary::at_time(1000, 0),
            track_ids: vec![],
            label: "bad".into(),
        });
        assert!(update_project(invalid, &state, &dir).is_err());
        assert_eq!(state.project.lock().unwrap().name, "original");
        assert!(!dir.exists());
    }

    #[test]
    fn prune_completed_tasks_caps_at_20_and_keeps_running() {
        let mut tasks = HashMap::new();
        tasks.insert(
            "active".into(),
            Task {
                status: "running".into(),
                percent: 10,
                message: "run".into(),
                result: None,
                error: None,
                finished_seq: None,
            },
        );
        for i in 0..25 {
            let id = format!("t{i}");
            tasks.insert(
                id.clone(),
                Task {
                    status: "running".into(),
                    percent: 0,
                    message: "".into(),
                    result: None,
                    error: None,
                    finished_seq: None,
                },
            );
            finish_task(&mut tasks, &id, "done", Some(100), "done", None, None);
        }
        assert!(tasks.contains_key("active"));
        assert!(!tasks.contains_key("t0"));
        assert!(!tasks.contains_key("t4"));
        assert!(tasks.contains_key("t5"));
        assert!(tasks.contains_key("t24"));
        assert_eq!(tasks.len(), 21);
    }

    #[test]
    fn export_task_guard_marks_running_task_error_on_drop() {
        let state = Arc::new(State {
            project: Mutex::new(Project::default()),
            tasks: Mutex::new(HashMap::new()),
        });
        state.tasks.lock().unwrap().insert(
            "panic_job".into(),
            Task {
                status: "running".into(),
                percent: 50,
                message: "running".into(),
                result: None,
                error: None,
                finished_seq: None,
            },
        );
        {
            let _guard = ExportTaskGuard {
                state: Arc::clone(&state),
                tid: "panic_job".into(),
            };
        }
        let tasks = state.tasks.lock().unwrap();
        let t = tasks.get("panic_job").unwrap();
        assert_eq!(t.status, "error");
        assert!(t.error.as_deref().unwrap_or("").contains("panic"));
    }

    #[test]
    fn prune_autosave_dir_keeps_newest_files() {
        let dir = std::env::temp_dir().join(format!("clipvideo_prune_as_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..5 {
            std::fs::write(dir.join(format!("p_{i}.json")), b"{}").unwrap();
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        prune_autosave_dir(&dir, 3);
        let remaining: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(remaining.len(), 3);
        assert!(remaining.contains(&"p_4.json".to_string()));
        assert!(!remaining.contains(&"p_0.json".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
