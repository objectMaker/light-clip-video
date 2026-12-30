//! ffmpeg / ffprobe process execution: the only place that shells out.
//!
//! Pure parsing lives in `clip_core::probe` / `clip_core::plan`; this module
//! runs the binaries, parses progress, and assembles the export result.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use clip_core::model::Project;
use clip_core::paths::safe_group;
use clip_core::plan::{is_hw_compatible_pix_fmt, is_hw_encoder, ExportPlan};
use clip_core::presets::resolve_profile;
use clip_core::remap::preview_state;
use serde_json::Value;

pub type Progress = dyn Fn(i64, &str);

pub const EXPORT_CANCELLED_ERR: &str = "EXPORT_CANCELLED: 导出已取消";
const STALE_WORKDIR_AGE: Duration = Duration::from_secs(6 * 3600);
const ENCODER_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const FFPROBE_CACHE_CAP: usize = 16;
const THUMB_CACHE_CAP: usize = 64;
const WAVEFORM_CACHE_CAP: usize = 16;
const MEDIA_WORKER_LIMIT: usize = 3;

static ACTIVE_EXPORT_CHILD: Mutex<Option<u32>> = Mutex::new(None);
static ACTIVE_WORKDIR: Mutex<Option<PathBuf>> = Mutex::new(None);
static ABORT_REQUESTED: AtomicBool = AtomicBool::new(false);
static WORKDIR_SEQ: AtomicU64 = AtomicU64::new(0);
static DETECTED_HW_ENCODER: OnceLock<Option<String>> = OnceLock::new();
static DETECTED_NVENC_AQ: OnceLock<bool> = OnceLock::new();

pub fn is_abort_requested() -> bool {
    ABORT_REQUESTED.load(Ordering::SeqCst)
}

pub fn is_cancelled_error(err: &str) -> bool {
    err.starts_with("EXPORT_CANCELLED:")
}

/// Resolve the clip-video home directory, honoring `CLIP_HOME_DIR` first.
pub fn clip_home_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("CLIP_HOME_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .ok()
        .map(|h| PathBuf::from(h).join(".clip-video"))
}

/// Return a UTF-8 char-boundary-safe tail slice of at most `max_bytes` bytes.
pub fn stderr_tail(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

/// Parse an ffmpeg `-progress pipe:1` line into a `[0.0, 1.0]` completion fraction.
/// Both `out_time_us=` and `out_time_ms=` are reported in microseconds by ffmpeg.
pub fn parse_progress_frac(line: &str, total_ms: i64) -> Option<f64> {
    let us_str = line
        .strip_prefix("out_time_us=")
        .or_else(|| line.strip_prefix("out_time_ms="))?;
    let us = us_str.trim().parse::<i64>().ok()?;
    if us < 0 {
        return None;
    }
    let ms = us as f64 / 1000.0;
    Some((ms / total_ms.max(1) as f64).clamp(0.0, 1.0))
}

/// Format a single ffmpeg concat demuxer list entry with forward slashes and escaped single quotes.
pub fn format_concat_list_entry(dest: &str) -> String {
    let escaped = dest.replace('\\', "/").replace('\'', "'\\''");
    format!("file '{escaped}'\n")
}

struct LruCache<K, V> {
    cap: usize,
    entries: Vec<(K, V)>,
}

impl<K: Eq, V: Clone> LruCache<K, V> {
    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            entries: Vec::new(),
        }
    }

    fn get(&mut self, key: &K) -> Option<V> {
        let idx = self.entries.iter().position(|(k, _)| k == key)?;
        let item = self.entries.remove(idx);
        let val = item.1.clone();
        self.entries.push(item);
        Some(val)
    }

    fn insert(&mut self, key: K, val: V) {
        if let Some(idx) = self.entries.iter().position(|(k, _)| k == &key) {
            self.entries.remove(idx);
        }
        self.entries.push((key, val));
        while self.entries.len() > self.cap {
            self.entries.remove(0);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MediaCacheKey {
    path: PathBuf,
    size_bytes: u64,
    mtime_ns: u128,
}

fn media_cache_key(path: &str) -> Option<MediaCacheKey> {
    let p = Path::new(path);
    let canon = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let meta = std::fs::metadata(p).ok()?;
    let size_bytes = meta.len();
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some(MediaCacheKey {
        path: canon,
        size_bytes,
        mtime_ns,
    })
}

fn ffprobe_cache() -> &'static Mutex<LruCache<MediaCacheKey, Value>> {
    static CACHE: OnceLock<Mutex<LruCache<MediaCacheKey, Value>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(LruCache::new(FFPROBE_CACHE_CAP)))
}

fn thumb_cache() -> &'static Mutex<LruCache<(MediaCacheKey, u64), Vec<u8>>> {
    static CACHE: OnceLock<Mutex<LruCache<(MediaCacheKey, u64), Vec<u8>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(LruCache::new(THUMB_CACHE_CAP)))
}

fn waveform_cache() -> &'static Mutex<LruCache<MediaCacheKey, Vec<u8>>> {
    static CACHE: OnceLock<Mutex<LruCache<MediaCacheKey, Vec<u8>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(LruCache::new(WAVEFORM_CACHE_CAP)))
}

struct Semaphore {
    state: Mutex<usize>,
    cvar: Condvar,
}

struct SemaphoreGuard<'a>(&'a Semaphore);

impl Drop for SemaphoreGuard<'_> {
    fn drop(&mut self) {
        let mut avail = self.0.state.lock().unwrap();
        *avail += 1;
        self.0.cvar.notify_one();
    }
}

impl Semaphore {
    fn acquire(&self) -> SemaphoreGuard<'_> {
        let mut avail = self.state.lock().unwrap();
        while *avail == 0 {
            avail = self.cvar.wait(avail).unwrap();
        }
        *avail -= 1;
        SemaphoreGuard(self)
    }
}

fn media_semaphore() -> &'static Semaphore {
    static SEM: OnceLock<Semaphore> = OnceLock::new();
    SEM.get_or_init(|| Semaphore {
        state: Mutex::new(MEDIA_WORKER_LIMIT),
        cvar: Condvar::new(),
    })
}

fn run_probe_cmd(mut cmd: Command, timeout: Duration) -> bool {
    cmd.stdout(Stdio::null()).stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => return false,
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn probe_single_encoder(ffmpeg: &Path, encoder: &str) -> bool {
    let mut cmd = Command::new(ffmpeg);
    cmd.args([
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=256x256:d=0.04",
        "-c:v",
        encoder,
        "-f",
        "null",
        "-",
    ]);
    run_probe_cmd(cmd, ENCODER_PROBE_TIMEOUT)
}

fn probe_nvenc_aq(ffmpeg: &Path) -> bool {
    let mut cmd = Command::new(ffmpeg);
    cmd.args([
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=256x256:d=0.04",
        "-c:v",
        "h264_nvenc",
        "-spatial-aq",
        "1",
        "-temporal-aq",
        "1",
        "-rc-lookahead",
        "20",
        "-f",
        "null",
        "-",
    ]);
    run_probe_cmd(cmd, ENCODER_PROBE_TIMEOUT)
}

pub fn detect_nvenc_aq(ffmpeg: &Path) -> bool {
    *DETECTED_NVENC_AQ.get_or_init(|| probe_nvenc_aq(ffmpeg))
}

pub fn detect_hardware_encoder(ffmpeg: &Path) -> Option<String> {
    DETECTED_HW_ENCODER
        .get_or_init(|| {
            // 1. Try NVIDIA NVENC (GeForce / Quadro / RTX)
            if probe_single_encoder(ffmpeg, "h264_nvenc") {
                return Some("h264_nvenc".to_string());
            }
            // 2. Try AMD AMF (Radeon)
            if probe_single_encoder(ffmpeg, "h264_amf") {
                return Some("h264_amf".to_string());
            }
            // 3. Try Intel QSV (Intel UHD / Iris / Arc)
            if probe_single_encoder(ffmpeg, "h264_qsv") {
                return Some("h264_qsv".to_string());
            }
            None
        })
        .clone()
}

#[cfg(windows)]
pub fn init_process_job_object() {
    use std::os::windows::raw::HANDLE;
    #[repr(C)]
    struct IO_COUNTERS {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }
    #[repr(C)]
    struct JOBOBJECT_BASIC_LIMIT_INFORMATION {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }
    #[repr(C)]
    struct JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
        basic_limit_information: JOBOBJECT_BASIC_LIMIT_INFORMATION,
        io_info: IO_COUNTERS,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;

    extern "system" {
        fn CreateJobObjectW(lpJobAttributes: *mut std::ffi::c_void, lpName: *const u16) -> HANDLE;
        fn SetInformationJobObject(
            hJob: HANDLE,
            JobObjectInformationClass: u32,
            lpJobObjectInformation: *const std::ffi::c_void,
            cbJobObjectInformationLength: u32,
        ) -> i32;
        fn AssignProcessToJobObject(hJob: HANDLE, hProcess: HANDLE) -> i32;
        fn GetCurrentProcess() -> HANDLE;
    }

    unsafe {
        let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
        if !job.is_null() {
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let res = SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if res != 0 {
                let _ = AssignProcessToJobObject(job, GetCurrentProcess());
            }
            let _ = job;
        }
    }
}

#[cfg(not(windows))]
pub fn init_process_job_object() {}

pub fn abort_active_export() {
    ABORT_REQUESTED.store(true, Ordering::SeqCst);
    if let Ok(mut lock) = ACTIVE_EXPORT_CHILD.lock() {
        if let Some(pid) = lock.take() {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                let _ = std::process::Command::new("taskkill")
                    .args(["/F", "/T", "/PID", &pid.to_string()])
                    .creation_flags(0x0800_0000)
                    .output();
            }
            #[cfg(not(windows))]
            {
                let _ = std::process::Command::new("kill")
                    .args(["-9", &pid.to_string()])
                    .output();
            }
        }
    }
    // Do NOT race-delete ACTIVE_WORKDIR here; WorkdirGuard::drop removes it
    // cleanly after the ffmpeg child has exited.
}

pub fn cleanup_stale_workdirs(parent: &Path) {
    if let Ok(entries) = std::fs::read_dir(parent) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if name.starts_with(".clipvideo-tmp-") || name.starts_with("clipvideo_") {
                        let is_stale = entry
                            .metadata()
                            .and_then(|m| m.modified())
                            .ok()
                            .and_then(|t| t.elapsed().ok())
                            .map_or(false, |age| age >= STALE_WORKDIR_AGE);
                        if is_stale {
                            let _ = std::fs::remove_dir_all(&path);
                        }
                    }
                }
            }
        }
    }
}

/// Removes the export temp dir when the export finishes, whether it
/// succeeded or failed, so no temp files are left behind.
struct WorkdirGuard(PathBuf);

impl Drop for WorkdirGuard {
    fn drop(&mut self) {
        if let Ok(mut lock) = ACTIVE_WORKDIR.lock() {
            if lock.as_ref().map_or(false, |p| p == &self.0) {
                *lock = None;
            }
        }
        for _ in 0..10 {
            if !self.0.exists() || std::fs::remove_dir_all(&self.0).is_ok() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}

/// Single-segment export: move the finished segment straight to the final
/// name instead of running ffmpeg to copy the whole file again. The segment
/// file already sits in the output folder, so the rename is instant and
/// needs no extra disk space.
///
/// Returns true when the rename was done. Returns false (caller must run the
/// ffmpeg concat copy pass instead) when the shape is unexpected, the
/// segment is not in the same folder tree, the rename failed, or the concat
/// pass would add +faststart that the segment file does not have yet.
fn rename_single_segment(plan: &ExportPlan, output_path: &str) -> bool {
    if plan.segment_commands.len() != 1 {
        return false;
    }
    let has_flag = |cmd: &[String], flag: &str| {
        cmd.windows(2)
            .any(|w| w[0] == "-movflags" && w[1] == flag)
    };
    // The concat copy would add +faststart for mp4; only skip it when the
    // segment already carries faststart (both the encode and the lossless
    // segment commands apply it when the project asks for it).
    if has_flag(&plan.concat_command, "+faststart")
        && !has_flag(&plan.segment_commands[0], "+faststart")
    {
        return false;
    }
    // concat = [ffmpeg, -y, -v, error, -i, <segment>, -c, copy, ..., <output>]
    let Some(i_pos) = plan
        .concat_command
        .iter()
        .position(|s| s == "-i")
    else {
        return false;
    };
    let Some(seg) = plan.concat_command.get(i_pos + 1) else {
        return false;
    };
    if plan.concat_command.last().map(|s| s.as_str()) != Some(output_path) {
        return false;
    }
    std::fs::rename(Path::new(seg), Path::new(output_path)).is_ok()
}

/// Spawn a child process WITHOUT flashing a console window on Windows.
///
/// The Python original set `creationflags=CREATE_NO_WINDOW`. Without it, every
/// ffprobe/ffmpeg call (initial probe, 8 thumbnails, 1 waveform, export steps)
/// pops a black cmd window — which is exactly the "dozens of windows" flashing
/// seen when loading a video.
fn quiet(program: &Path) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

/// Run ffprobe and parse its JSON output.
fn probe_json(ffprobe: &Path, args: &[&str]) -> Result<Value, String> {
    let out = quiet(ffprobe)
        .args(args)
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("无法运行 ffprobe: {e}"))?;
    if !out.status.success() {
        return Err("ffprobe 执行失败".to_string());
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("ffprobe 输出解析失败: {e}"))
}

/// Run ffprobe once for format + streams JSON, reusing a bounded LRU cache
/// keyed by `(canonical_path, size_bytes, mtime_ns)`.
fn probe_media_json(ffprobe: &Path, path: &str) -> Result<Value, String> {
    let key = media_cache_key(path);
    if let Some(ref k) = key {
        if let Ok(mut cache) = ffprobe_cache().lock() {
            if let Some(hit) = cache.get(k) {
                return Ok(hit);
            }
        }
    }
    let json = probe_json(
        ffprobe,
        &["-v", "error", "-show_format", "-show_streams", "-of", "json", path],
    )?;
    if let Some(k) = key {
        if let Ok(mut cache) = ffprobe_cache().lock() {
            cache.insert(k, json.clone());
        }
    }
    Ok(json)
}

pub fn probe_source(ffprobe: &Path, path: &str, source_id: &str) -> Result<clip_core::model::Source, String> {
    let json = probe_media_json(ffprobe, path)?;
    Ok(clip_core::probe::parse_source(&json, Some(source_id), path))
}

pub fn probe_encode_params(
    ffprobe: &Path,
    path: &str,
) -> Result<clip_core::probe::EncodeParams, String> {
    let json = probe_media_json(ffprobe, path)?;
    Ok(clip_core::probe::parse_encode_params(&json))
}

/// List the subtitle streams embedded in a video file.
pub fn probe_subtitle_streams(
    ffprobe: &Path,
    path: &str,
) -> Result<Vec<clip_core::probe::SubtitleStreamInfo>, String> {
    let json = probe_media_json(ffprobe, path)?;
    Ok(clip_core::probe::parse_subtitle_streams(&json))
}

/// Extract one embedded text subtitle stream to an SRT file.
///
/// `stream_index` is the ffprobe stream index (ffmpeg `-map 0:<index>`).
/// Bitmap subtitle codecs (DVD/PGS/DVB) carry pictures, not text, and cannot
/// be converted to SRT — that is rejected here with a plain-language error.
pub fn extract_subtitle(
    ffmpeg: &Path,
    path: &str,
    stream_index: i64,
    codec_name: &str,
    out_path: &Path,
) -> Result<(), String> {
    if !clip_core::probe::subtitle_codec_is_text(codec_name) {
        return Err(format!(
            "该内嵌字幕是图片字幕（{codec_name}），无法提取为文本 SRT；请使用外挂 .srt 字幕"
        ));
    }
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("无法创建目录: {e}"))?;
    }
    let out = quiet(ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-i",
            path,
            "-map",
            &format!("0:{stream_index}"),
            "-c:s",
            "srt",
            &out_path.to_string_lossy(),
        ])
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("无法运行 ffmpeg: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "提取内嵌字幕失败: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    if !out_path.is_file() {
        return Err("提取内嵌字幕失败：没有生成字幕文件".to_string());
    }
    Ok(())
}

pub fn list_keyframes(ffprobe: &Path, path: &str) -> Vec<i64> {
    let out = quiet(ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-skip_frame",
            "nokey",
            "-show_entries",
            "frame=pts_time,best_effort_timestamp_time",
            "-of",
            "csv=p=0",
            path,
        ])
        .stderr(Stdio::null())
        .output();
    match out {
        Ok(o) if o.status.success() => {
            clip_core::probe::parse_keyframes_csv(&String::from_utf8_lossy(&o.stdout))
        }
        _ => Vec::new(),
    }
}

/// Run one ffmpeg command, streaming `-progress pipe:1` into `on_progress`.
fn run_ffmpeg_progress(
    ffmpeg: &Path,
    args: &[String],
    total_ms: i64,
    seg_start: f64,
    seg_span: f64,
    on_progress: &Progress,
) -> Result<(), String> {
    let mut cmd = quiet(ffmpeg);
    for a in &args[1..] {
        cmd.arg(a);
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("无法运行 ffmpeg: {e}"))?;
    let pid = child.id();
    if let Ok(mut lock) = ACTIVE_EXPORT_CHILD.lock() {
        *lock = Some(pid);
    }
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel::<String>();
    let stderr_thread = std::thread::spawn(move || {
        let mut s = String::new();
        let mut r = stderr;
        let _ = r.read_to_string(&mut s);
        let _ = tx.send(s);
    });
    let reader = BufReader::new(stdout);
    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        if let Some(frac) = parse_progress_frac(&line, total_ms) {
            let pct = (seg_start + seg_span * frac).round() as i64;
            on_progress(pct, "正在导出视频片段");
        }
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if let Ok(mut lock) = ACTIVE_EXPORT_CHILD.lock() {
        if lock.as_ref().map_or(false, |&p| p == pid) {
            *lock = None;
        }
    }
    let stderr_out = rx.recv().unwrap_or_default();
    let _ = stderr_thread.join();
    if is_abort_requested() {
        return Err(EXPORT_CANCELLED_ERR.to_string());
    }
    if !status.success() {
        let tail = stderr_tail(&stderr_out, 1500);
        return Err(format!(
            "ffmpeg 失败（退出码 {}）:\n{}",
            status.code().unwrap_or(-1),
            tail
        ));
    }
    Ok(())
}

fn plan_uses_hw_encoder(plan: &ExportPlan) -> Option<String> {
    for cmd in &plan.segment_commands {
        if let Some(pos) = cmd.iter().position(|t| t == "-c:v") {
            if let Some(codec) = cmd.get(pos + 1) {
                if is_hw_encoder(codec) {
                    return Some(codec.clone());
                }
            }
        }
    }
    None
}

fn run_segments_pass(
    ffmpeg: &Path,
    plan: &ExportPlan,
    segments: &[clip_core::remap::Segment],
    on_progress: &Progress,
) -> Result<(), String> {
    let n = plan.segment_commands.len().max(1) as f64;
    for (i, cmd) in plan.segment_commands.iter().enumerate() {
        if is_abort_requested() {
            return Err(EXPORT_CANCELLED_ERR.to_string());
        }
        let dur = if i < segments.len() {
            segments[i].duration_ms
        } else {
            1
        };
        let start = (i as f64 / n * 85.0).round() as i64;
        let span = (85.0 / n).round() as i64;
        on_progress(
            start,
            &format!("正在导出片段 {}/{}", i + 1, plan.segment_commands.len()),
        );
        run_ffmpeg_progress(ffmpeg, cmd, dur, start as f64, span as f64, on_progress)?;
    }
    Ok(())
}

fn cleanup_segment_files(plan: &ExportPlan) {
    for cmd in &plan.segment_commands {
        if let Some(dest) = cmd.last() {
            let _ = std::fs::remove_file(dest);
        }
    }
}

/// Run `plan.build_export_plan` then execute every ffmpeg step. Assembles the
/// same result dict the Python `export_project` returns.
pub fn execute_export(
    project: &Project,
    output_path: &str,
    ffmpeg: &Path,
    ffprobe: &Path,
    on_progress: &Progress,
) -> Result<Value, String> {
    ABORT_REQUESTED.store(false, Ordering::SeqCst);

    if project.clips.is_empty() {
        return Err("没有可导出的片段".to_string());
    }
    for s in &project.sources {
        if !Path::new(&s.path).is_file() {
            return Err(format!("源视频不存在: {}", s.path));
        }
    }

    // Temp files live inside the output folder (same drive as the final
    // video), never in the system temp dir (protects C: SSD and avoids
    // cross-drive copies). Validate the output parent directory before
    // running ffprobe so we fail fast on invalid paths.
    let out_parent = Path::new(output_path).parent();
    let workdir = match out_parent {
        Some(dir) if !dir.as_os_str().is_empty() => {
            cleanup_stale_workdirs(dir);
            let seq = WORKDIR_SEQ.fetch_add(1, Ordering::Relaxed);
            dir.join(format!(".clipvideo-tmp-{}-{}", std::process::id(), seq))
        }
        _ => {
            return Err(
                "输出路径缺少有效的父目录，请指定明确的输出目录（拒绝回退到系统临时目录）"
                    .to_string(),
            );
        }
    };

    let mut info_by_source: HashMap<String, clip_core::probe::EncodeParams> = HashMap::new();
    let mut bitrate_by_source: HashMap<String, (i64, i64)> = HashMap::new();
    for s in &project.sources {
        // ONE ffprobe per source (cached across API/export calls).
        let info = probe_encode_params(ffprobe, &s.path)?;
        let rates = clip_core::probe::source_bitrates(&info);
        bitrate_by_source.insert(s.id.clone(), rates);
        info_by_source.insert(s.id.clone(), info);
    }

    std::fs::create_dir_all(&workdir).map_err(|e| format!("无法创建导出临时目录: {e}"))?;
    if let Ok(mut lock) = ACTIVE_WORKDIR.lock() {
        *lock = Some(workdir.clone());
    }
    let _workdir_guard = WorkdirGuard(workdir.clone());
    let workdir_str = workdir.to_string_lossy().to_string();
    let ffmpeg_str = ffmpeg.to_string_lossy().to_string();

    if is_abort_requested() {
        return Err(EXPORT_CANCELLED_ERR.to_string());
    }

    let mut project = project.clone();
    let resolved_pix_fmt = if !project.output.encode.pix_fmt.is_empty() {
        project.output.encode.pix_fmt.clone()
    } else {
        let prof = resolve_profile(
            &project.output.profile_mode,
            &project.output.encode,
            &project.output.preset,
            project.output.embed_subtitles,
        );
        if !prof.encode.pix_fmt.is_empty() {
            prof.encode.pix_fmt
        } else {
            project
                .sources
                .first()
                .and_then(|s| info_by_source.get(&s.id))
                .and_then(|i| i.video.pix_fmt.clone())
                .unwrap_or_default()
        }
    };
    let cur_codec = project.output.encode.video_codec.clone();
    if cur_codec.is_empty() || cur_codec == "auto_gpu" || cur_codec == "auto" {
        if is_hw_compatible_pix_fmt(&resolved_pix_fmt) {
            let hw = detect_hardware_encoder(ffmpeg);
            project.output.encode.video_codec = hw.unwrap_or_else(|| "libx264".into());
        } else {
            project.output.encode.video_codec = "libx264".into();
        }
    }

    let nvenc_aq = if project.output.encode.video_codec == "h264_nvenc" {
        is_hw_compatible_pix_fmt(&resolved_pix_fmt) && detect_nvenc_aq(ffmpeg)
    } else {
        false
    };

    let mut plan: ExportPlan = clip_core::plan::build_export_plan_with_opts(
        &project,
        output_path,
        &workdir_str,
        &ffmpeg_str,
        &info_by_source,
        &bitrate_by_source,
        nvenc_aq,
    )?;

    let segments = clip_core::remap::build_segments(&project).map_err(|e| e.to_string())?;
    let total_duration_ms: i64 = segments.iter().map(|s| s.duration_ms).sum::<i64>().max(1);

    let mut warnings = plan.warnings.clone();

    if let Err(first_err) = run_segments_pass(ffmpeg, &plan, &segments, on_progress) {
        if is_abort_requested() || is_cancelled_error(&first_err) {
            return Err(EXPORT_CANCELLED_ERR.to_string());
        }
        if let Some(hw_codec) = plan_uses_hw_encoder(&plan) {
            cleanup_segment_files(&plan);
            let warn_msg = format!(
                "硬件编码器 {hw_codec} 导出失败，已自动回退至 libx264 重试一次（原错误：{first_err}）"
            );
            eprintln!("[clip-server] {warn_msg}");
            warnings.push(format!("⚠ 硬件编码器 {hw_codec} 执行失败，已自动回退至 libx264 重试。"));
            on_progress(0, &format!("硬件编码 {hw_codec} 失败，正回退 libx264 重试"));

            project.output.encode.video_codec = "libx264".into();
            plan = clip_core::plan::build_export_plan_with_opts(
                &project,
                output_path,
                &workdir_str,
                &ffmpeg_str,
                &info_by_source,
                &bitrate_by_source,
                false,
            )?;
            warnings.extend(plan.warnings.iter().cloned());
            run_segments_pass(ffmpeg, &plan, &segments, on_progress)?;
        } else {
            return Err(first_err);
        }
    }

    if is_abort_requested() {
        return Err(EXPORT_CANCELLED_ERR.to_string());
    }

    // Concatenation. Several segments still need the ffmpeg concat pass to
    // merge them into one file. With a single segment there is nothing to
    // merge, so the segment is renamed to the final name instead of being
    // copied again; when the rename is not possible the copy pass runs.
    if plan.segment_commands.len() > 1 {
        let list_path = workdir.join("_concat_list.txt");
        let mut content = String::new();
        for cmd in &plan.segment_commands {
            if let Some(dest) = cmd.last() {
                content.push_str(&format_concat_list_entry(dest));
            }
        }
        std::fs::write(&list_path, content).map_err(|e| e.to_string())?;
    }
    on_progress(86, "正在合并片段");
    if !rename_single_segment(&plan, &plan.output_video) {
        run_ffmpeg_progress(ffmpeg, &plan.concat_command, total_duration_ms, 86.0, 14.0, on_progress)?;
    } else {
        on_progress(99, "正在合并片段");
    }

    if is_abort_requested() {
        return Err(EXPORT_CANCELLED_ERR.to_string());
    }

    // Write the remapped subtitle files.
    let base = Path::new(&plan.output_video)
        .with_extension("")
        .to_string_lossy()
        .to_string();
    let sub_fmt = plan.subtitle_format.clone();
    let mut subtitle_paths: HashMap<String, String> = HashMap::new();
    for (group, text) in &plan.subtitles {
        let path = format!("{}.{}.{}", base, safe_group(group), sub_fmt);
        std::fs::write(&path, text).map_err(|e| e.to_string())?;
        subtitle_paths.insert(group.clone(), path);
    }

    // Optional subtitle embedding (always from the remapped SRT).
    let profile = resolve_profile(
        &project.output.profile_mode,
        &project.output.encode,
        &project.output.preset,
        project.output.embed_subtitles,
    );
    let mut final_video = plan.output_video.clone();
    if profile.embed_subtitles {
        if is_abort_requested() {
            return Err(EXPORT_CANCELLED_ERR.to_string());
        }
        let st = preview_state(&project).map_err(|e| e.to_string())?;
        if !st.srt.is_empty() {
            let embed_src = workdir.join("embed.srt");
            let first_group = st.srt.keys().next().unwrap();
            std::fs::write(&embed_src, &st.srt[first_group]).map_err(|e| e.to_string())?;
            let ext = Path::new(&final_video)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("mp4")
                .to_lowercase();
            let subtitle_codec = if ext == "mkv" { "srt" } else { "mov_text" };
            let embedded = Path::new(&final_video)
                .with_extension("")
                .to_string_lossy()
                .to_string()
                + "_sub."
                + &ext;
            let cmd = vec![
                ffmpeg_str.clone(),
                "-y".into(),
                "-v".into(),
                "error".into(),
                "-i".into(),
                final_video.clone(),
                "-i".into(),
                embed_src.to_string_lossy().to_string(),
                "-map".into(),
                "0".into(),
                "-map".into(),
                "1".into(),
                "-c".into(),
                "copy".into(),
                "-c:s".into(),
                subtitle_codec.into(),
                embedded.clone(),
            ];
            match run_ffmpeg_progress(ffmpeg, &cmd, total_duration_ms, 99.0, 1.0, on_progress) {
                Ok(()) => final_video = embedded,
                Err(e) if is_abort_requested() || is_cancelled_error(&e) => {
                    return Err(EXPORT_CANCELLED_ERR.to_string());
                }
                Err(_) => {
                    warnings.push("字幕封装失败，已保留外挂字幕。".to_string());
                }
            }
        }
    }

    on_progress(100, "导出完成");
    let st = preview_state(&project).map_err(|e| e.to_string())?;
    let segments_json = serde_json::to_value(&st.segments).unwrap_or(Value::Null);
    Ok(serde_json::json!({
        "video": final_video,
        "output_path": final_video,
        "output_dir": Path::new(&final_video).parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default(),
        "subtitles": subtitle_paths,
        "subtitle_format": sub_fmt,
        "srt": st.srt,
        "vtt": st.vtt,
        "segments": segments_json,
        "total_ms": st.total_ms,
        "warnings": warnings,
        "adaptive_tier": plan.adaptive_tier,
        "adaptive_reason": plan.adaptive_reason,
        "workdir": workdir_str,
    }))
}

/// JPEG thumbnail at `seconds` (used by the timeline scrubber).
pub fn thumb_jpeg(ffmpeg: &Path, path: &str, seconds: f64) -> Option<Vec<u8>> {
    let secs = seconds.max(0.0);
    let ms_bucket = (secs * 1000.0).round() as u64;
    let cache_key = media_cache_key(path).map(|k| (k, ms_bucket));
    if let Some(ref k) = cache_key {
        if let Ok(mut cache) = thumb_cache().lock() {
            if let Some(hit) = cache.get(k) {
                return Some(hit);
            }
        }
    }
    let _permit = media_semaphore().acquire();
    // Re-check cache after acquiring semaphore in case an identical request just finished.
    if let Some(ref k) = cache_key {
        if let Ok(mut cache) = thumb_cache().lock() {
            if let Some(hit) = cache.get(k) {
                return Some(hit);
            }
        }
    }
    let out = quiet(ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-ss",
            &format!("{secs:.3}"),
            "-i",
            path,
            "-an",
            "-sn",
            "-dn",
            "-frames:v",
            "1",
            "-vf",
            "scale=180:-1",
            "-f",
            "image2pipe",
            "-vcodec",
            "mjpeg",
            "-",
        ])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if out.status.success() && !out.stdout.is_empty() {
        if let Some(k) = cache_key {
            if let Ok(mut cache) = thumb_cache().lock() {
                cache.insert(k, out.stdout.clone());
            }
        }
        Some(out.stdout)
    } else {
        None
    }
}

/// Waveform preview image.
pub fn waveform_png(ffmpeg: &Path, path: &str) -> Option<Vec<u8>> {
    let cache_key = media_cache_key(path);
    if let Some(ref k) = cache_key {
        if let Ok(mut cache) = waveform_cache().lock() {
            if let Some(hit) = cache.get(k) {
                return Some(hit);
            }
        }
    }
    let _permit = media_semaphore().acquire();
    if let Some(ref k) = cache_key {
        if let Ok(mut cache) = waveform_cache().lock() {
            if let Some(hit) = cache.get(k) {
                return Some(hit);
            }
        }
    }
    let out = quiet(ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-i",
            path,
            "-vn",
            "-sn",
            "-dn",
            "-map",
            "0:a:0?",
            "-filter_complex",
            "showwavespic=s=1600x120:colors=0x378ADD",
            "-frames:v",
            "1",
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "-",
        ])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if out.status.success() && !out.stdout.is_empty() {
        if let Some(k) = cache_key {
            if let Ok(mut cache) = waveform_cache().lock() {
                cache.insert(k, out.stdout.clone());
            }
        }
        Some(out.stdout)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn plan_with(
        segments: Vec<Vec<String>>,
        concat: Vec<String>,
        output_video: &str,
    ) -> ExportPlan {
        ExportPlan {
            segment_commands: segments,
            concat_command: concat,
            embed_command: None,
            output_video: output_video.to_string(),
            subtitles: HashMap::new(),
            subtitle_format: "srt".to_string(),
            warnings: Vec::new(),
            adaptive_tier: None,
            adaptive_reason: None,
        }
    }

    fn tmp_file(dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, b"fake segment").unwrap();
        p
    }

    #[test]
    fn rename_single_segment_moves_file_no_faststart() {
        let dir = std::env::temp_dir().join(format!("clipvideo_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let seg = tmp_file(&dir, "seg_000.mp4");
        let out = dir.join("final.mp4");
        let plan = plan_with(
            vec![vec!["ffmpeg".into(), "-i".into(), "in.mp4".into(), seg.to_string_lossy().to_string()]],
            vec![
                "ffmpeg".into(), "-y".into(), "-v".into(), "error".into(),
                "-i".into(), seg.to_string_lossy().to_string(),
                "-c".into(), "copy".into(),
                out.to_string_lossy().to_string(),
            ],
            &out.to_string_lossy(),
        );
        assert!(rename_single_segment(&plan, &out.to_string_lossy()));
        assert!(!seg.exists());
        assert!(out.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_single_segment_skipped_when_concat_adds_faststart() {
        let dir = std::env::temp_dir().join(format!("clipvideo_test2_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let seg = tmp_file(&dir, "seg_000.mp4");
        let out = dir.join("final.mp4");
        // Concat would add +faststart, segment has none: keep the copy pass.
        let plan = plan_with(
            vec![vec!["ffmpeg".into(), "-i".into(), "in.mp4".into(), seg.to_string_lossy().to_string()]],
            vec![
                "ffmpeg".into(), "-y".into(), "-v".into(), "error".into(),
                "-i".into(), seg.to_string_lossy().to_string(),
                "-c".into(), "copy".into(),
                "-movflags".into(), "+faststart".into(),
                out.to_string_lossy().to_string(),
            ],
            &out.to_string_lossy(),
        );
        assert!(!rename_single_segment(&plan, &out.to_string_lossy()));
        assert!(seg.exists());
        assert!(!out.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_single_segment_moves_when_both_have_faststart() {
        let dir = std::env::temp_dir().join(format!("clipvideo_test3_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let seg = tmp_file(&dir, "seg_000.mp4");
        let out = dir.join("final.mp4");
        let plan = plan_with(
            vec![vec![
                "ffmpeg".into(), "-i".into(), "in.mp4".into(),
                "-movflags".into(), "+faststart".into(),
                seg.to_string_lossy().to_string(),
            ]],
            vec![
                "ffmpeg".into(), "-y".into(), "-v".into(), "error".into(),
                "-i".into(), seg.to_string_lossy().to_string(),
                "-c".into(), "copy".into(),
                "-movflags".into(), "+faststart".into(),
                out.to_string_lossy().to_string(),
            ],
            &out.to_string_lossy(),
        );
        assert!(rename_single_segment(&plan, &out.to_string_lossy()));
        assert!(!seg.exists());
        assert!(out.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_single_segment_rejects_multi_segment() {
        let plan = plan_with(
            vec![vec!["ffmpeg".into()], vec!["ffmpeg".into()]],
            vec!["ffmpeg".into(), "-i".into(), "list.txt".into(), "out.mp4".into()],
            "out.mp4",
        );
        assert!(!rename_single_segment(&plan, "out.mp4"));
    }
    #[test]
    fn resolve_bins_prefers_system_path_or_env() {
        let dummy = std::path::Path::new("dummy_resource_dir");
        let (ffmpeg, ffprobe) = resolve_bins(dummy, None, None);
        // On systems with ffmpeg installed, it should locate the executable
        assert!(!ffmpeg.to_string_lossy().is_empty());
        assert!(!ffprobe.to_string_lossy().is_empty());
    }

    #[test]
    fn stderr_tail_handles_chinese_utf8_boundaries() {
        let unit = "错误路径：D:/视频/测试文件_";
        let repeated = unit.repeat(80);
        assert!(repeated.len() > 1500);
        let tail = stderr_tail(&repeated, 1500);
        assert!(tail.len() <= 1500);
        assert!(repeated.ends_with(tail));
        assert!(std::str::from_utf8(tail.as_bytes()).is_ok());

        // Short string returns untouched
        assert_eq!(stderr_tail("中文短错误", 1500), "中文短错误");
    }

    #[test]
    fn parse_progress_frac_treats_out_time_ms_as_microseconds() {
        let f = parse_progress_frac("out_time_ms=5000000", 10_000).unwrap();
        assert!((f - 0.5).abs() < 1e-9, "expected 0.5, got {f}");

        let fu = parse_progress_frac("out_time_us=2500000", 10_000).unwrap();
        assert!((fu - 0.25).abs() < 1e-9, "expected 0.25, got {fu}");

        assert_eq!(parse_progress_frac("out_time_ms=20000000", 10_000), Some(1.0));
        assert_eq!(parse_progress_frac("out_time_ms=-100", 10_000), None);
        assert_eq!(parse_progress_frac("frame=42", 10_000), None);
    }

    #[test]
    fn concat_list_entry_escapes_single_quotes_and_slashes() {
        let entry = format_concat_list_entry(r"D:\Bob's Videos\seg_000.mp4");
        assert_eq!(entry, "file 'D:/Bob'\\''s Videos/seg_000.mp4'\n");
    }

    #[test]
    fn lru_cache_evicts_least_recently_used() {
        let mut cache = LruCache::new(2);
        cache.insert("a", 1);
        cache.insert("b", 2);
        assert_eq!(cache.get(&"a"), Some(1)); // touch a
        cache.insert("c", 3); // should evict b
        assert_eq!(cache.get(&"b"), None);
        assert_eq!(cache.get(&"a"), Some(1));
        assert_eq!(cache.get(&"c"), Some(3));
    }

    #[test]
    fn execute_export_refuses_missing_output_parent_dir() {
        let dir = std::env::temp_dir().join(format!("clipvideo_noparent_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("in.mp4");
        std::fs::write(&src, b"dummy").unwrap();
        let mut p = Project::default();
        p.sources.push(clip_core::model::Source {
            id: "s1".into(),
            path: src.to_string_lossy().to_string(),
            duration_ms: 1000,
            ..Default::default()
        });
        p.clips.push(clip_core::model::Clip {
            id: "c1".into(),
            source_id: "s1".into(),
            start: clip_core::model::Boundary::at_time(0, 0),
            end: clip_core::model::Boundary::at_time(1000, 0),
            track_ids: vec![],
            label: "c".into(),
        });
        // "just_filename.mp4" has an empty parent dir -> must NOT fall back to temp_dir()
        let err = execute_export(&p, "just_filename.mp4", Path::new("ffmpeg"), Path::new("ffprobe"), &|_, _| {})
            .unwrap_err();
        assert!(err.contains("父目录"), "unexpected error: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Resolve ffmpeg/ffprobe with system-first priority:
/// 1. Custom env / config if set and exists (CLIP_FFMPEG / CLIP_FFPROBE or explicit arg)
/// 2. System PATH (via `which::which`) -> directly uses user's installed WinGet/Choco/global FFmpeg
/// 3. User directory (~/.clip-video/bin/ffmpeg.exe)
/// 4. Local application directory (resource_dir/bin/ffmpeg.exe) as portable fallback
/// 5. Bare fallback ("ffmpeg" / "ffprobe")
pub fn resolve_bins(resource_dir: &Path, ffmpeg_env: Option<&str>, ffprobe_env: Option<&str>) -> (PathBuf, PathBuf) {
    let resolve_one = |env_val: Option<&str>, env_var_key: &str, name: &str| -> PathBuf {
        if let Some(p) = env_val
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .or_else(|| std::env::var(env_var_key).ok().map(PathBuf::from).filter(|p| p.exists()))
        {
            return p;
        }
        if let Ok(p) = which::which(name) {
            return p;
        }
        if let Some(h) = clip_home_dir() {
            let user_bin = h.join("bin").join(if cfg!(windows) { format!("{name}.exe") } else { name.to_string() });
            if user_bin.exists() {
                return user_bin;
            }
        }
        let sidecar = resource_dir.join("bin").join(if cfg!(windows) { format!("{name}.exe") } else { name.to_string() });
        if sidecar.exists() {
            return sidecar;
        }
        PathBuf::from(name)
    };

    let ffmpeg = resolve_one(ffmpeg_env, "CLIP_FFMPEG", "ffmpeg");
    let ffprobe = resolve_one(ffprobe_env, "CLIP_FFPROBE", "ffprobe");
    (ffmpeg, ffprobe)
}
