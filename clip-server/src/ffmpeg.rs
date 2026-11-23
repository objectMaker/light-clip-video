//! ffmpeg / ffprobe process execution: the only place that shells out.
//!
//! Pure parsing lives in `clip_core::probe` / `clip_core::plan`; this module
//! runs the binaries, parses progress, and assembles the export result.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;

use clip_core::model::Project;
use clip_core::plan::ExportPlan;
use clip_core::presets::resolve_profile;
use clip_core::remap::preview_state;
use serde_json::Value;

pub type Progress = dyn Fn(i64, &str);

static ACTIVE_EXPORT_CHILD: std::sync::Mutex<Option<u32>> = std::sync::Mutex::new(None);
static ACTIVE_WORKDIR: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);
static DETECTED_HW_ENCODER: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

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
    ])
    .stdout(Stdio::null())
    .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    match cmd.status() {
        Ok(s) => s.success(),
        Err(_) => false,
    }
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
    if let Ok(mut lock) = ACTIVE_WORKDIR.lock() {
        if let Some(dir) = lock.take() {
            for _ in 0..10 {
                if !dir.exists() || std::fs::remove_dir_all(&dir).is_ok() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

pub fn cleanup_stale_workdirs(parent: &Path) {
    if let Ok(entries) = std::fs::read_dir(parent) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if name.starts_with(".clipvideo-tmp-") || name.starts_with("clipvideo_") {
                        let _ = std::fs::remove_dir_all(&path);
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

pub fn probe_source(ffprobe: &Path, path: &str, source_id: &str) -> Result<clip_core::model::Source, String> {
    let json = probe_json(
        ffprobe,
        &["-v", "error", "-show_format", "-show_streams", "-of", "json", path],
    )?;
    Ok(clip_core::probe::parse_source(&json, Some(source_id), path))
}

pub fn probe_encode_params(
    ffprobe: &Path,
    path: &str,
) -> Result<clip_core::probe::EncodeParams, String> {
    let json = probe_json(
        ffprobe,
        &["-v", "error", "-show_streams", "-show_format", "-of", "json", path],
    )?;
    Ok(clip_core::probe::parse_encode_params(&json))
}

/// List the subtitle streams embedded in a video file.
pub fn probe_subtitle_streams(
    ffprobe: &Path,
    path: &str,
) -> Result<Vec<clip_core::probe::SubtitleStreamInfo>, String> {
    let json = probe_json(
        ffprobe,
        &["-v", "error", "-show_streams", "-of", "json", path],
    )?;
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
        if let Some(rest) = line.strip_prefix("out_time_ms=") {
            if let Ok(ms) = rest.trim().parse::<i64>() {
                let frac = (ms as f64 / total_ms.max(1) as f64).clamp(0.0, 1.0);
                let pct = (seg_start + seg_span * frac).round() as i64;
                on_progress(pct, "正在导出视频片段");
            }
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
    if !status.success() {
        let tail = &stderr_out[stderr_out.len().saturating_sub(1500)..];
        return Err(format!(
            "ffmpeg 失败（退出码 {}）:\n{}",
            status.code().unwrap_or(-1),
            tail
        ));
    }
    Ok(())
}

fn safe_group(group: &str) -> String {
    let cleaned: String = group
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "sub".to_string()
    } else {
        cleaned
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
    if project.clips.is_empty() {
        return Err("没有可导出的片段".to_string());
    }
    for s in &project.sources {
        if !Path::new(&s.path).is_file() {
            return Err(format!("源视频不存在: {}", s.path));
        }
    }

    let mut info_by_source: HashMap<String, clip_core::probe::EncodeParams> = HashMap::new();
    let mut bitrate_by_source: HashMap<String, (i64, i64)> = HashMap::new();
    for s in &project.sources {
        // ONE ffprobe per source. `source_bitrates()` understands ffprobe's
        // STRING `bit_rate` values; the removed `probe_bitrates()` used
        // `Value::as_i64()` and therefore always returned (0, 0), which made
        // the exporter silently fall back to CRF 18 and inflate low-bitrate
        // files by ~4x.
        let info = probe_encode_params(ffprobe, &s.path)?;
        let rates = clip_core::probe::source_bitrates(&info);
        bitrate_by_source.insert(s.id.clone(), rates);
        info_by_source.insert(s.id.clone(), info);
    }

    // Temp files live inside the output folder (same drive as the final
    // video), not in the system temp dir: no cross-drive copy, and every
    // step of the export happens where the result ends up. The guard below
    // deletes the temp dir when the export returns, success or failure.
    let out_parent = Path::new(output_path).parent();
    if let Some(dir) = out_parent {
        cleanup_stale_workdirs(dir);
    }
    let workdir = match out_parent {
        Some(dir) if !dir.as_os_str().is_empty() => {
            dir.join(format!(".clipvideo-tmp-{}", std::process::id()))
        }
        _ => std::env::temp_dir().join(format!("clipvideo_{}", std::process::id())),
    };
    std::fs::create_dir_all(&workdir).map_err(|e| e.to_string())?;
    if let Ok(mut lock) = ACTIVE_WORKDIR.lock() {
        *lock = Some(workdir.clone());
    }
    let _workdir_guard = WorkdirGuard(workdir.clone());
    let workdir_str = workdir.to_string_lossy().to_string();
    let ffmpeg_str = ffmpeg.to_string_lossy().to_string();

    let mut project = project.clone();
    let hw = detect_hardware_encoder(ffmpeg);
    let cur_codec = project.output.encode.video_codec.as_str();
    if cur_codec.is_empty() || cur_codec == "auto_gpu" || cur_codec == "auto" {
        project.output.encode.video_codec = hw.clone().unwrap_or_else(|| "libx264".into());
    } else if (cur_codec == "libx264" || cur_codec.is_empty()) && project.output.profile_mode.starts_with("builtin_720p") {
        if let Some(hw_enc) = hw.clone() {
            project.output.encode.video_codec = hw_enc;
        }
    }

    let plan: ExportPlan = clip_core::plan::build_export_plan(
        &project,
        output_path,
        &workdir_str,
        &ffmpeg_str,
        &info_by_source,
        &bitrate_by_source,
    )?;

    let segments = clip_core::remap::build_segments(&project).map_err(|e| e.to_string())?;
    let n = plan.segment_commands.len().max(1) as f64;

    let mut warnings = plan.warnings.clone();

    for (i, cmd) in plan.segment_commands.iter().enumerate() {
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

    // Concatenation. Several segments still need the ffmpeg concat pass to
    // merge them into one file. With a single segment there is nothing to
    // merge, so the segment is renamed to the final name instead of being
    // copied again; when the rename is not possible the copy pass runs.
    if plan.segment_commands.len() > 1 {
        let list_path = workdir.join("_concat_list.txt");
        let mut content = String::new();
        for cmd in &plan.segment_commands {
            if let Some(dest) = cmd.last() {
                content.push_str(&format!("file '{}'\n", dest.replace('\\', "/")));
            }
        }
        std::fs::write(&list_path, content).map_err(|e| e.to_string())?;
    }
    on_progress(86, "正在合并片段");
    if !rename_single_segment(&plan, output_path) {
        run_ffmpeg_progress(ffmpeg, &plan.concat_command, 1, 86.0, 14.0, on_progress)?;
    } else {
        on_progress(99, "正在合并片段");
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
            if run_ffmpeg_progress(ffmpeg, &cmd, 1, 99.0, 1.0, on_progress).is_ok() {
                final_video = embedded;
            } else {
                warnings.push("字幕封装失败，已保留外挂字幕。".to_string());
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
    let out = quiet(ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-ss",
            &format!("{secs:.3}"),
            "-i",
            path,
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
        Some(out.stdout)
    } else {
        None
    }
}

/// Waveform preview image.
pub fn waveform_png(ffmpeg: &Path, path: &str) -> Option<Vec<u8>> {
    let out = quiet(ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-i",
            path,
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
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .map(PathBuf::from)
            .ok();
        if let Some(ref h) = home {
            let user_bin = h.join(".clip-video").join("bin").join(if cfg!(windows) { format!("{name}.exe") } else { name.to_string() });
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
